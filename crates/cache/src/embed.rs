//! Embedding abstraction for the L2 semantic cache.
//!
//! [`EmbeddingProvider`] is a thin async trait that converts a text string into
//! a floating-point vector. Two implementations are provided:
//!
//! - [`OpenAIEmbedder`] — wraps any [`tt_shared::Provider`] that supports the
//!   `embeddings()` call (e.g. [`tt_provider_openai::OpenAiProvider`]) and uses
//!   the `text-embedding-3-small` model by default (ADR-008 §v1).
//! - [`MockEmbedder`] — returns a fixed, pre-configured vector regardless of
//!   input, for use in unit tests without any I/O.
//!
//! # Swap path
//!
//! Because all callers depend only on the `EmbeddingProvider` trait, the
//! underlying embedding model can be changed without touching the L2 cache
//! logic: instantiate a different [`OpenAIEmbedder`] (e.g. with
//! `text-embedding-3-large`) or provide a custom `impl EmbeddingProvider`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dashmap::{mapref::entry::Entry, DashMap};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::watch;
use tt_shared::{
    context::ProviderCredentials,
    messages::{EmbeddingInput, EmbeddingsRequest},
    Provider, ProviderError,
};
use unicode_normalization::UnicodeNormalization as _;

// ---------------------------------------------------------------------------
// Embedding input truncation (Wave 14A — COGS & 8,191-token limit safeguard)
// ---------------------------------------------------------------------------

/// Maximum character length sent to the embedding provider (~1,024 tokens at
/// ~4 chars/token). Bounds per-embedding API spend on long multi-turn threads
/// and eliminates silent HTTP 400s from upstream embedding models with an
/// 8,191-token limit (e.g. `text-embedding-3-small`).
pub const MAX_EMBED_INPUT_CHARS: usize = 4_000;

/// Separator inserted between the preserved head and tail when an embedding
/// input exceeds `max_chars` (3 Unicode scalar values).
const TRUNCATE_SEPARATOR: &str = "\n…\n";
const TRUNCATE_SEPARATOR_CHARS: usize = 3;

/// Truncate `text` to at most `max_chars` Unicode scalar values for embedding,
/// preserving both the head (~37.5%, e.g. `[system]` prefix) and the tail
/// (remaining budget, e.g. final `[user]` question) separated by `"\n…\n"`.
///
/// - When `text.chars().count() <= max_chars`, returns `Cow::Borrowed(text)`
///   with zero allocation.
/// - When `text` exceeds `max_chars` and `max_chars >= 64`, keeps
///   `floor(max_chars * 3 / 8)` leading chars (`1_500` at `4_000`), then
///   `"\n…\n"` (3 chars), then `max_chars - head - 3` trailing chars (`2_497`
///   at `4_000`).
/// - For tiny caps (`max_chars < 64`), safely takes the `max_chars`-char
///   prefix.
/// - Always slices on UTF-8 character boundaries via [`str::char_indices`], so
///   multi-byte scripts (CJK, emoji, combining marks) never panic.
#[must_use]
pub fn truncate_for_embedding(text: &str, max_chars: usize) -> Cow<'_, str> {
    // Byte length is an upper bound on char count; skip the scan when even the
    // byte count is within the character cap.
    if text.len() <= max_chars {
        return Cow::Borrowed(text);
    }

    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return Cow::Borrowed(text);
    }

    if max_chars < 64 {
        let end_byte = text
            .char_indices()
            .nth(max_chars)
            .map_or(text.len(), |(idx, _)| idx);
        return Cow::Borrowed(&text[..end_byte]);
    }

    let head_chars = (max_chars / 8) * 3 + ((max_chars % 8) * 3) / 8;
    let tail_chars = max_chars - head_chars - TRUNCATE_SEPARATOR_CHARS;
    let tail_start_char = total_chars - tail_chars;

    let mut head_end_byte = 0;
    let mut tail_start_byte = text.len();
    for (char_idx, (byte_idx, _)) in text.char_indices().enumerate() {
        if char_idx == head_chars {
            head_end_byte = byte_idx;
        }
        if char_idx == tail_start_char {
            tail_start_byte = byte_idx;
            break;
        }
    }

    let head = &text[..head_end_byte];
    let tail = &text[tail_start_byte..];
    let mut out = String::with_capacity(head.len() + TRUNCATE_SEPARATOR.len() + tail.len());
    out.push_str(head);
    out.push_str(TRUNCATE_SEPARATOR);
    out.push_str(tail);
    Cow::Owned(out)
}

// ---------------------------------------------------------------------------
// EmbedError
// ---------------------------------------------------------------------------

/// Errors returned by [`EmbeddingProvider::embed`].
#[derive(Debug, Error)]
pub enum EmbedError {
    /// The underlying provider returned an error.
    #[error("provider: {0}")]
    Provider(#[from] ProviderError),
    /// The provider returned an empty embedding vector.
    #[error("empty embedding returned by provider")]
    EmptyInput,
}

// ---------------------------------------------------------------------------
// EmbeddingProvider trait
// ---------------------------------------------------------------------------

/// Embed a text string into a dense floating-point vector.
///
/// Implementations are expected to return L2-normalized vectors (as OpenAI
/// `text-embedding-3` models do), but the general cosine-similarity formula
/// in [`crate::l2`] does not assume normalization.
#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    /// Embed a single text string.
    ///
    /// Returns a vector whose length matches the dimensionality of the
    /// underlying model (e.g. 1536 for `text-embedding-3-small`).
    ///
    /// # Errors
    ///
    /// Returns [`EmbedError::Provider`] if the upstream provider fails, or
    /// [`EmbedError::EmptyInput`] if the provider returns an empty vector.
    async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError>;

    /// Stable identifier for the embedding model.
    ///
    /// Used in `cache_entries.model` to ensure that similarity searches are
    /// scoped to entries produced by the same embedding space.
    fn model(&self) -> &str;
}

// ---------------------------------------------------------------------------
// OpenAIEmbedder
// ---------------------------------------------------------------------------

/// An [`EmbeddingProvider`] backed by any [`Provider`] that supports the
/// `embeddings()` call.
///
/// Construct with [`OpenAIEmbedder::new`], passing an `Arc<dyn Provider>` and
/// the desired embedding model name (e.g. `"text-embedding-3-small"`).
pub struct OpenAIEmbedder {
    provider: Arc<dyn Provider>,
    model_name: String,
    credentials: ProviderCredentials,
}

impl OpenAIEmbedder {
    /// Create a new embedder wrapping `provider`.
    ///
    /// `model` is the embedding model to request from the provider
    /// (e.g. `"text-embedding-3-small"`).
    /// `credentials` are forwarded verbatim to the provider on every call.
    pub fn new(
        provider: Arc<dyn Provider>,
        model: impl Into<String>,
        credentials: ProviderCredentials,
    ) -> Self {
        Self {
            provider,
            model_name: model.into(),
            credentials,
        }
    }
}

#[async_trait]
impl EmbeddingProvider for OpenAIEmbedder {
    /// Embed `text` by calling `provider.embeddings()` with a single-input request.
    ///
    /// # Errors
    ///
    /// - [`EmbedError::Provider`] if the provider call fails.
    /// - [`EmbedError::EmptyInput`] if the response contains no embedding data.
    async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
        use tt_shared::context::RequestContext;
        use uuid::Uuid;

        let ctx = RequestContext {
            budget_dispatch: tt_shared::context::BudgetDispatchState::default(),
            trace_id: Uuid::new_v4(),
            org_id: Uuid::nil(),
            api_key_id: Uuid::nil(),
            credentials: self.credentials.clone(),
            tag: None,
            deadline: None,
            run_id: None,
            node_id: None,
        };

        let truncated = truncate_for_embedding(text, MAX_EMBED_INPUT_CHARS);
        let req = EmbeddingsRequest {
            model: self.model_name.clone(),
            input: EmbeddingInput::Single(truncated.into_owned()),
            dimensions: None,
            encoding_format: None,
        };

        let resp = self.provider.embeddings(req, &ctx).await?;

        resp.data
            .into_iter()
            .next()
            .map(|d| d.embedding)
            .filter(|v| !v.is_empty())
            .ok_or(EmbedError::EmptyInput)
    }

    fn model(&self) -> &str {
        &self.model_name
    }
}

// ---------------------------------------------------------------------------
// MockEmbedder
// ---------------------------------------------------------------------------

/// A deterministic [`EmbeddingProvider`] for unit tests.
///
/// Returns [`MockEmbedder::fixed_vec`] for every call to [`embed`], regardless
/// of the input text. This makes tests fully deterministic without any I/O.
///
/// # Example
///
/// ```rust
/// use tt_cache::embed::{EmbeddingProvider, MockEmbedder};
///
/// # #[tokio::main]
/// # async fn main() {
/// let embedder = MockEmbedder {
///     fixed_vec: vec![1.0, 0.0, 0.0],
///     model: "mock-v1".to_string(),
/// };
/// let v = embedder.embed("any text at all").await.unwrap();
/// assert_eq!(v, vec![1.0, 0.0, 0.0]);
/// # }
/// ```
pub struct MockEmbedder {
    /// The vector returned by every `embed()` call.
    pub fixed_vec: Vec<f32>,
    /// Identifier returned by [`EmbeddingProvider::model`].
    pub model: String,
}

#[async_trait]
impl EmbeddingProvider for MockEmbedder {
    /// Always returns `self.fixed_vec`, ignoring `text`.
    async fn embed(&self, _text: &str) -> Result<Vec<f32>, EmbedError> {
        Ok(self.fixed_vec.clone())
    }

    fn model(&self) -> &str {
        &self.model
    }
}

// ---------------------------------------------------------------------------
// MemoizingEmbedder — in-process LRU memoization (COST-4)
// ---------------------------------------------------------------------------

/// Default capacity of the in-process embedding memoization cache. A few
/// hundred entries is enough to absorb the dominant repeated-prompt case
/// (identical context text re-embedded turn after turn) while staying cheap
/// (each `text-embedding-3-small` vector is ~6 KiB, so 512 entries ≈ 3 MiB).
pub const DEFAULT_EMBED_CACHE_CAPACITY: usize = 512;

/// Maximum time a coalesced waiter will wait on an in-flight leader embedding
/// call before falling back to calling the inner embedder directly. Bounds
/// tail latency if a leader stalls while remaining generous enough for normal
/// upstream embedding calls.
pub const DEFAULT_EMBED_COALESCE_TIMEOUT: Duration = Duration::from_secs(5);

/// Normalize embedding input for cache identity (NFC + trailing-whitespace
/// trim), mirroring the L1 cache-key normalization in [`crate::key`]. Two
/// inputs that differ only in Unicode encoding form or trailing whitespace
/// share one cached vector — the same cache-identity contract the gateway
/// already applies at the L1 key layer.
///
/// Pure-ASCII inputs are already in Unicode NFC form, so they take a
/// zero-allocation borrowed fast path.
fn normalize_embed_input(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        return Cow::Borrowed(text.trim_end_matches([' ', '\t', '\n', '\r']));
    }
    let mut nfc: String = text.nfc().collect();
    let trimmed_len = nfc.trim_end_matches([' ', '\t', '\n', '\r']).len();
    nfc.truncate(trimmed_len);
    Cow::Owned(nfc)
}

/// 32-byte SHA-256 content key of the normalized embedding input. Collision-
/// resistant so distinct prompts never share a cached vector.
fn embed_cache_key(text: &str) -> [u8; 32] {
    Sha256::digest(normalize_embed_input(text).as_bytes()).into()
}

/// A bounded least-recently-used map from a content key to a cached embedding
/// vector. Eviction targets the entry with the smallest access tick (true LRU);
/// the O(n) victim scan runs only when an insert overflows the bound, which is
/// negligible at the few-hundred-entry scale this cache operates at.
struct EmbedLru {
    cap: usize,
    clock: u64,
    map: HashMap<[u8; 32], (Vec<f32>, u64)>,
}

impl EmbedLru {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            clock: 0,
            map: HashMap::new(),
        }
    }

    /// Return a clone of the cached vector for `key`, marking it most-recently
    /// used. `None` on a miss.
    fn get(&mut self, key: &[u8; 32]) -> Option<Vec<f32>> {
        self.clock += 1;
        let tick = self.clock;
        let entry = self.map.get_mut(key)?;
        entry.1 = tick;
        Some(entry.0.clone())
    }

    /// Insert `value` under `key`, evicting the least-recently-used entry first
    /// when the bound would be exceeded by a new key.
    fn put(&mut self, key: [u8; 32], value: Vec<f32>) {
        self.clock += 1;
        let tick = self.clock;
        if !self.map.contains_key(&key) && self.map.len() >= self.cap {
            if let Some(victim) = self
                .map
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| *k)
            {
                self.map.remove(&victim);
            }
        }
        self.map.insert(key, (value, tick));
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }
}

type InFlightSender = Arc<watch::Sender<Option<Vec<f32>>>>;

/// RAII guard for the single-flight leader of an in-flight embedding call.
///
/// Guarantees that on every exit path — normal completion, provider error,
/// task cancellation (future drop), or panic unwind — the `in_flight` entry is
/// removed and the sender is dropped so waiting callers wake immediately and
/// never wedge.
struct InFlightGuard<'a> {
    in_flight: &'a DashMap<[u8; 32], InFlightSender>,
    key: [u8; 32],
    tx: InFlightSender,
}

impl InFlightGuard<'_> {
    fn publish(&self, vector: Vec<f32>) {
        // Ignore send errors — they only mean no waiters are subscribed.
        let _ = self.tx.send(Some(vector));
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        // Identity-check with `Arc::ptr_eq` so a guard can never accidentally
        // evict a newer leader's entry for the same key.
        self.in_flight
            .remove_if(&self.key, |_, existing| Arc::ptr_eq(existing, &self.tx));
    }
}

/// An [`EmbeddingProvider`] that wraps another provider with a bounded,
/// thread-safe, in-process LRU memoization layer and single-flight coalescing
/// keyed on a hash of the normalized input text.
///
/// Repeated identical text — the dominant case inside a loop or a hot prompt —
/// reuses the one already-computed vector instead of re-calling the embedding
/// API, cutting both latency and embedding spend. Concurrent cold bursts for
/// the same prompt coalesce onto a single in-flight leader call so N identical
/// concurrent misses pay for **1** upstream embedding call instead of N.
///
/// The wrapper preserves the public [`EmbeddingProvider`] contract verbatim
/// (same `embed` signature, same `model()`), so it is a drop-in around an
/// existing embedder (e.g.
/// `MemoizingEmbedder::new(Arc::new(OpenAIEmbedder::new(..)))`).
///
/// The cache is scoped to the wrapped embedder, so every entry belongs to one
/// embedding model — the key need not include the model name.
///
/// # Example
///
/// ```rust
/// use std::sync::Arc;
/// use tt_cache::embed::{EmbeddingProvider, MemoizingEmbedder, MockEmbedder};
///
/// # #[tokio::main]
/// # async fn main() {
/// let inner = Arc::new(MockEmbedder { fixed_vec: vec![1.0, 0.0], model: "m".into() });
/// let embedder = MemoizingEmbedder::new(inner);
/// let a = embedder.embed("hello").await.unwrap();
/// let b = embedder.embed("hello").await.unwrap(); // served from cache
/// assert_eq!(a, b);
/// # }
/// ```
pub struct MemoizingEmbedder {
    inner: Arc<dyn EmbeddingProvider>,
    cache: Mutex<EmbedLru>,
    in_flight: DashMap<[u8; 32], InFlightSender>,
    coalesce_wait_timeout: Duration,
}

impl MemoizingEmbedder {
    /// Wrap `inner` with a memoization cache of [`DEFAULT_EMBED_CACHE_CAPACITY`]
    /// entries.
    #[must_use]
    pub fn new(inner: Arc<dyn EmbeddingProvider>) -> Self {
        Self::with_capacity(inner, DEFAULT_EMBED_CACHE_CAPACITY)
    }

    /// Wrap `inner` with a memoization cache bounded to `capacity` entries
    /// (floored at 1).
    #[must_use]
    pub fn with_capacity(inner: Arc<dyn EmbeddingProvider>, capacity: usize) -> Self {
        Self {
            inner,
            cache: Mutex::new(EmbedLru::new(capacity)),
            in_flight: DashMap::new(),
            coalesce_wait_timeout: DEFAULT_EMBED_COALESCE_TIMEOUT,
        }
    }

    /// Override the bounded timeout waiters spend awaiting an in-flight leader
    /// before falling back directly to the inner embedder.
    #[must_use]
    pub fn with_coalesce_wait_timeout(mut self, timeout: Duration) -> Self {
        self.coalesce_wait_timeout = timeout;
        self
    }

    fn cache_get(&self, key: &[u8; 32]) -> Option<Vec<f32>> {
        self.cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
    }

    fn cache_put(&self, key: [u8; 32], vector: Vec<f32>) {
        self.cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .put(key, vector);
    }
}

#[async_trait]
impl EmbeddingProvider for MemoizingEmbedder {
    /// Return the memoized vector for `text` when present; otherwise coalesce
    /// concurrent misses onto a single in-flight call to the wrapped embedder
    /// and cache the result.
    ///
    /// Neither the LRU mutex nor any `DashMap` shard lock is ever held across
    /// an `.await`. Leaders own an RAII drop guard that cleans up the
    /// `in_flight` slot and drops the broadcast channel on error, panic, or
    /// cancellation so waiters wake immediately and fall back cleanly. Waiters
    /// also bound their wait by `coalesce_wait_timeout` before falling back.
    async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
        let truncated = truncate_for_embedding(text, MAX_EMBED_INPUT_CHARS);
        let key = embed_cache_key(&truncated);
        if let Some(hit) = self.cache_get(&key) {
            return Ok(hit);
        }

        enum Role<'a> {
            Leader(InFlightGuard<'a>),
            Waiter(watch::Receiver<Option<Vec<f32>>>),
        }

        let role = match self.in_flight.entry(key) {
            Entry::Occupied(occ) => Role::Waiter(occ.get().subscribe()),
            Entry::Vacant(vac) => {
                let (tx, _rx) = watch::channel(None);
                let tx = Arc::new(tx);
                vac.insert(Arc::clone(&tx));
                Role::Leader(InFlightGuard {
                    in_flight: &self.in_flight,
                    key,
                    tx,
                })
            }
        };

        match role {
            Role::Leader(guard) => {
                // Close the window where a prior leader populated the LRU and
                // dropped its `in_flight` entry between our initial `cache_get`
                // and our `in_flight.entry(key)` claim.
                if let Some(hit) = self.cache_get(&key) {
                    guard.publish(hit.clone());
                    return Ok(hit);
                }
                let vector = self.inner.embed(&truncated).await?;
                // Populate the LRU BEFORE publishing / removing `in_flight` so
                // subsequent arrivals observe the cached vector immediately.
                self.cache_put(key, vector.clone());
                guard.publish(vector.clone());
                Ok(vector)
            }
            Role::Waiter(mut rx) => {
                // The leader may have published between our subscribe and now.
                if let Some(hit) = rx.borrow_and_update().clone() {
                    return Ok(hit);
                }

                // Wait (bounded) for the leader to publish or drop.
                let _ = tokio::time::timeout(self.coalesce_wait_timeout, rx.changed()).await;

                if let Some(hit) = rx.borrow().clone() {
                    return Ok(hit);
                }

                // Leader failed, was cancelled/panicked, or timed out. Re-check
                // the LRU first (another fallback caller may have filled it),
                // then fall back directly to the inner embedder.
                if let Some(hit) = self.cache_get(&key) {
                    return Ok(hit);
                }
                let vector = self.inner.embed(&truncated).await?;
                self.cache_put(key, vector.clone());
                Ok(vector)
            }
        }
    }

    fn model(&self) -> &str {
        self.inner.model()
    }
}

#[cfg(test)]
mod memoize_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// An embedder that counts its underlying calls and returns a deterministic
    /// length-keyed vector, so a test can prove the memoizer suppressed a call.
    struct CountingEmbedder {
        calls: AtomicUsize,
        model: String,
    }

    impl CountingEmbedder {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                model: "mock-v1".to_string(),
            })
        }
        fn count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl EmbeddingProvider for CountingEmbedder {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![text.len() as f32, 1.0])
        }
        fn model(&self) -> &str {
            &self.model
        }
    }

    /// Repeated identical text calls the underlying embedder exactly once; a
    /// distinct text calls it again.
    #[tokio::test]
    async fn repeated_text_calls_inner_once() {
        let counter = CountingEmbedder::new();
        let mem = MemoizingEmbedder::new(counter.clone());

        let v1 = mem.embed("hello world").await.unwrap();
        let v2 = mem.embed("hello world").await.unwrap();
        assert_eq!(v1, v2, "the cached vector must match the original");
        assert_eq!(
            counter.count(),
            1,
            "identical text must hit the cache (one underlying embed call)"
        );

        let _ = mem.embed("a different prompt").await.unwrap();
        assert_eq!(
            counter.count(),
            2,
            "distinct text must miss the cache and call the inner embedder"
        );
        // model() is forwarded from the wrapped embedder.
        assert_eq!(mem.model(), "mock-v1");
    }

    /// Inputs differing only by Unicode form / trailing whitespace normalize to
    /// one cache entry (same cache-identity contract as the L1 key layer).
    #[tokio::test]
    async fn trailing_whitespace_and_nfc_share_one_entry() {
        let counter = CountingEmbedder::new();
        let mem = MemoizingEmbedder::new(counter.clone());

        let first = mem.embed("same text").await.unwrap();
        let second = mem.embed("same text\n  ").await.unwrap();
        assert_eq!(
            counter.count(),
            1,
            "trailing-whitespace-only variant must reuse the cached vector"
        );
        assert_eq!(
            first, second,
            "the normalized variant must return the first cached vector"
        );
    }

    /// LRU eviction: filling past capacity evicts the least-recently-used entry;
    /// a recently-touched entry survives.
    #[tokio::test]
    async fn eviction_drops_least_recently_used() {
        let counter = CountingEmbedder::new();
        let mem = MemoizingEmbedder::with_capacity(counter.clone(), 2);

        mem.embed("A").await.unwrap(); // calls=1, cache {A}
        mem.embed("B").await.unwrap(); // calls=2, cache {A,B}
        mem.embed("A").await.unwrap(); // hit, A now most-recently-used (B is LRU)
        assert_eq!(counter.count(), 2, "A must be served from cache");

        // Inserting C overflows cap=2 → evict the LRU entry (B), keeping A.
        mem.embed("C").await.unwrap(); // calls=3, cache {A,C}
        assert_eq!(counter.count(), 3);

        // A survived the C-insert eviction → still a cache hit (no new call).
        mem.embed("A").await.unwrap();
        assert_eq!(
            counter.count(),
            3,
            "the recently-used entry must survive eviction"
        );
        // C is also present.
        mem.embed("C").await.unwrap();
        assert_eq!(counter.count(), 3, "the just-inserted entry is cached");

        // B was the evicted victim → re-embedding it calls the inner embedder.
        mem.embed("B").await.unwrap(); // calls=4
        assert_eq!(counter.count(), 4, "the evicted entry must be recomputed");
    }

    /// The bound is honored: the cache never exceeds its capacity.
    #[tokio::test]
    async fn cache_never_exceeds_capacity() {
        let counter = CountingEmbedder::new();
        let mem = MemoizingEmbedder::with_capacity(counter.clone(), 3);
        for i in 0..50 {
            mem.embed(&format!("prompt-{i}")).await.unwrap();
        }
        let len = mem.cache.lock().unwrap().len();
        assert_eq!(len, 3, "the cache must stay within its bound");
    }

    // -----------------------------------------------------------------------
    // truncate_for_embedding + MemoizingEmbedder truncation forwarding
    // -----------------------------------------------------------------------

    #[test]
    fn truncate_under_and_at_cap_returns_borrowed_passthrough() {
        assert!(matches!(
            truncate_for_embedding("", MAX_EMBED_INPUT_CHARS),
            Cow::Borrowed("")
        ));

        let short = "hello world";
        let out = truncate_for_embedding(short, MAX_EMBED_INPUT_CHARS);
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(out.as_ref(), short);

        let exact = "a".repeat(MAX_EMBED_INPUT_CHARS);
        let out_exact = truncate_for_embedding(&exact, MAX_EMBED_INPUT_CHARS);
        assert!(matches!(out_exact, Cow::Borrowed(_)));
        assert_eq!(out_exact.as_ref(), exact.as_str());

        // Multi-byte text whose byte length exceeds MAX_EMBED_INPUT_CHARS
        // (16,000 bytes) but whose char count is exactly MAX_EMBED_INPUT_CHARS
        // must still pass through borrowed without truncation.
        let exact_emoji = "🚀".repeat(MAX_EMBED_INPUT_CHARS);
        assert!(exact_emoji.len() > MAX_EMBED_INPUT_CHARS);
        let out_emoji = truncate_for_embedding(&exact_emoji, MAX_EMBED_INPUT_CHARS);
        assert!(matches!(out_emoji, Cow::Borrowed(_)));
        assert_eq!(out_emoji.as_ref(), exact_emoji.as_str());
    }

    #[test]
    fn truncate_over_cap_preserves_head_and_tail() {
        let system_prefix = "[system] You are a careful assistant.\n";
        let final_question = "\n[user] What is the exact final answer?";
        let head_fill = "H".repeat(1_600);
        let middle = "M".repeat(5_000);
        let tail_fill = "T".repeat(2_600);
        let full = format!("{system_prefix}{head_fill}{middle}{tail_fill}{final_question}");
        assert!(full.chars().count() > MAX_EMBED_INPUT_CHARS);

        let out = truncate_for_embedding(&full, MAX_EMBED_INPUT_CHARS);
        assert!(matches!(out, Cow::Owned(_)));
        assert_eq!(
            out.chars().count(),
            MAX_EMBED_INPUT_CHARS,
            "truncated output must be exactly MAX_EMBED_INPUT_CHARS chars"
        );
        assert!(
            out.starts_with(system_prefix),
            "head ([system] prefix) must survive"
        );
        assert!(
            out.ends_with(final_question),
            "tail (final [user] question) must survive"
        );
        assert!(
            out.contains("\n…\n"),
            "head and tail must be joined by ellipsis separator"
        );
        // Verify exact 1_500 + 3 + 2_497 split.
        let expected_head: String = full.chars().take(1_500).collect();
        let expected_tail: String = full.chars().skip(full.chars().count() - 2_497).collect();
        assert_eq!(out.as_ref(), format!("{expected_head}\n…\n{expected_tail}"));
    }

    #[test]
    fn truncate_handles_multibyte_utf8_boundaries_safely() {
        // Mix 1-byte ASCII, 3-byte CJK, and 4-byte emoji so byte offsets never
        // align with char offsets at either the 1_500-char head cut or the
        // 2_497-char tail cut.
        let pattern = "a漢🚀b語✨"; // 6 chars, 16 bytes
        let full = pattern.repeat(1_000); // 6,000 chars, 16,000 bytes
        let out = truncate_for_embedding(&full, MAX_EMBED_INPUT_CHARS);
        assert_eq!(out.chars().count(), MAX_EMBED_INPUT_CHARS);
        let expected_head: String = full.chars().take(1_500).collect();
        let expected_tail: String = full.chars().skip(6_000 - 2_497).collect();
        assert_eq!(out.as_ref(), format!("{expected_head}\n…\n{expected_tail}"));

        // Tiny cap (< 64) on multi-byte text takes a safe UTF-8 prefix.
        let tiny = truncate_for_embedding("漢🚀語✨hello", 3);
        assert_eq!(tiny.as_ref(), "漢🚀語");
        assert_eq!(tiny.chars().count(), 3);

        // Zero cap yields empty string safely.
        assert_eq!(truncate_for_embedding("🚀abc", 0).as_ref(), "");
    }

    /// An embedder that records every input string it receives.
    struct RecordingEmbedder {
        seen: Mutex<Vec<String>>,
        model: String,
    }

    impl RecordingEmbedder {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                seen: Mutex::new(Vec::new()),
                model: "mock-v1".to_string(),
            })
        }
        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl EmbeddingProvider for RecordingEmbedder {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
            self.seen.lock().unwrap().push(text.to_owned());
            Ok(vec![text.chars().count() as f32])
        }
        fn model(&self) -> &str {
            &self.model
        }
    }

    #[tokio::test]
    async fn memoizing_embedder_forwards_truncated_text_and_coalesces_middle() {
        let recorder = RecordingEmbedder::new();
        let mem = MemoizingEmbedder::new(recorder.clone());

        let head = format!("[system] {}", "A".repeat(1_600));
        let tail = format!("{} [user] final?", "Z".repeat(2_600));
        let long_a = format!("{head}{}{tail}", "1".repeat(2_000));
        let long_b = format!("{head}{}{tail}", "2".repeat(3_500));

        let expected = truncate_for_embedding(&long_a, MAX_EMBED_INPUT_CHARS).into_owned();
        assert_eq!(expected.chars().count(), MAX_EMBED_INPUT_CHARS);

        let v1 = mem.embed(&long_a).await.unwrap();
        let v2 = mem.embed(&long_b).await.unwrap();

        assert_eq!(v1, vec![MAX_EMBED_INPUT_CHARS as f32]);
        assert_eq!(
            v1, v2,
            "prompts identical after head+tail truncation must share one memoized vector"
        );
        let seen = recorder.seen();
        assert_eq!(
            seen.len(),
            1,
            "second prompt with identical truncated head+tail must hit memo cache"
        );
        assert_eq!(
            seen[0], expected,
            "MemoizingEmbedder must forward truncated text to inner embedder"
        );
    }

    // -----------------------------------------------------------------------
    // Single-flight coalescing + ASCII fast-path equivalence (Wave 16A-2)
    // -----------------------------------------------------------------------

    /// Embedder whose first `gate_first_n` calls block on a `Notify` gate (and
    /// optionally return an error on the first call), enabling deterministic
    /// concurrent coalescing tests without flaky sleeps.
    struct GatedCountingEmbedder {
        calls: AtomicUsize,
        first_entered: tokio::sync::Notify,
        release_first: tokio::sync::Notify,
        fail_first: bool,
        model: String,
    }

    impl GatedCountingEmbedder {
        fn new(fail_first: bool) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                first_entered: tokio::sync::Notify::new(),
                release_first: tokio::sync::Notify::new(),
                fail_first,
                model: "gated-v1".to_string(),
            })
        }

        fn count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl EmbeddingProvider for GatedCountingEmbedder {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
            let call_idx = self.calls.fetch_add(1, Ordering::SeqCst);
            if call_idx == 0 {
                self.first_entered.notify_one();
                self.release_first.notified().await;
                if self.fail_first {
                    return Err(EmbedError::EmptyInput);
                }
            }
            Ok(vec![text.len() as f32, (call_idx + 1) as f32])
        }

        fn model(&self) -> &str {
            &self.model
        }
    }

    /// Wait until the single-flight slot for `key` has at least `expected`
    /// subscribed waiters, guaranteeing deterministic fan-in before releasing
    /// the leader gate.
    async fn wait_for_waiters(mem: &MemoizingEmbedder, key: &[u8; 32], expected: usize) {
        for _ in 0..500 {
            if let Some(sender) = mem.in_flight.get(key) {
                if sender.receiver_count() >= expected {
                    return;
                }
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("timed out waiting for {expected} coalesced waiters to subscribe");
    }

    #[tokio::test]
    async fn concurrent_cold_burst_coalesces_to_single_inner_call() {
        let inner = GatedCountingEmbedder::new(false);
        let mem = Arc::new(MemoizingEmbedder::new(inner.clone()));
        let prompt = "identical cold prompt under concurrent burst";
        let key = embed_cache_key(prompt);

        let mut handles = Vec::with_capacity(8);
        for _ in 0..8 {
            let mem = Arc::clone(&mem);
            handles.push(tokio::spawn(async move { mem.embed(prompt).await }));
        }

        // Wait until the leader is inside `inner.embed` and all 7 waiters are
        // subscribed to its watch channel.
        tokio::time::timeout(Duration::from_secs(2), inner.first_entered.notified())
            .await
            .expect("leader should enter inner embedder");
        wait_for_waiters(&mem, &key, 7).await;

        // Release the leader — all 8 tasks must resolve with the leader's vector.
        inner.release_first.notify_one();

        let expected = vec![prompt.len() as f32, 1.0];
        for handle in handles {
            let vec = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("task must not hang")
                .expect("task must not panic")
                .expect("embed must succeed");
            assert_eq!(vec, expected);
        }

        assert_eq!(
            inner.count(),
            1,
            "8 concurrent identical cold requests must trigger exactly 1 inner embed() call"
        );
        assert!(
            mem.in_flight.is_empty(),
            "in_flight map must be drained after leader completes"
        );
    }

    #[tokio::test]
    async fn failed_leader_allows_waiters_to_fall_back_without_hanging() {
        let inner = GatedCountingEmbedder::new(true);
        let mem = Arc::new(MemoizingEmbedder::new(inner.clone()));
        let prompt = "transiently failing cold prompt";
        let key = embed_cache_key(prompt);

        let leader = {
            let mem = Arc::clone(&mem);
            tokio::spawn(async move { mem.embed(prompt).await })
        };
        tokio::time::timeout(Duration::from_secs(2), inner.first_entered.notified())
            .await
            .expect("leader should enter inner embedder");

        let waiter = {
            let mem = Arc::clone(&mem);
            tokio::spawn(async move { mem.embed(prompt).await })
        };
        wait_for_waiters(&mem, &key, 1).await;

        // Release leader so call #0 fails with EmptyInput; waiter must wake up
        // immediately and succeed via fallback (call #1).
        inner.release_first.notify_one();

        let leader_res = tokio::time::timeout(Duration::from_secs(2), leader)
            .await
            .expect("leader must not hang")
            .unwrap();
        assert!(
            matches!(leader_res, Err(EmbedError::EmptyInput)),
            "leader should propagate its error"
        );

        let waiter_vec = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter must not hang when leader fails")
            .unwrap()
            .expect("waiter fallback should succeed");
        assert_eq!(waiter_vec, vec![prompt.len() as f32, 2.0]);
        assert!(
            mem.in_flight.is_empty(),
            "failed leader's RAII guard must clear in_flight"
        );

        // Waiter's fallback populated the LRU cache, so a subsequent call hits.
        let cached = mem.embed(prompt).await.unwrap();
        assert_eq!(cached, waiter_vec);
        assert_eq!(inner.count(), 2);
    }

    #[tokio::test]
    async fn cancelled_leader_does_not_wedge_waiters() {
        let inner = GatedCountingEmbedder::new(false);
        let mem = Arc::new(MemoizingEmbedder::new(inner.clone()));
        let prompt = "cancelled leader prompt";
        let key = embed_cache_key(prompt);

        let leader = {
            let mem = Arc::clone(&mem);
            tokio::spawn(async move { mem.embed(prompt).await })
        };
        tokio::time::timeout(Duration::from_secs(2), inner.first_entered.notified())
            .await
            .expect("leader should enter inner embedder");

        let waiter = {
            let mem = Arc::clone(&mem);
            tokio::spawn(async move { mem.embed(prompt).await })
        };
        wait_for_waiters(&mem, &key, 1).await;

        // Cancel the leader mid-flight; its RAII guard must unblock the waiter.
        leader.abort();
        let _ = leader.await;

        let waiter_vec = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter must not wedge when leader is cancelled")
            .unwrap()
            .expect("waiter fallback should succeed");
        assert_eq!(waiter_vec, vec![prompt.len() as f32, 2.0]);
        assert!(
            mem.in_flight.is_empty(),
            "cancelled leader's RAII guard must clear in_flight"
        );
    }

    #[tokio::test]
    async fn waiter_timeout_falls_back_cleanly_when_leader_stalls() {
        let inner = GatedCountingEmbedder::new(false);
        let mem = Arc::new(
            MemoizingEmbedder::new(inner.clone())
                .with_coalesce_wait_timeout(Duration::from_millis(25)),
        );
        let prompt = "stalled leader prompt";
        let key = embed_cache_key(prompt);

        let leader = {
            let mem = Arc::clone(&mem);
            tokio::spawn(async move { mem.embed(prompt).await })
        };
        tokio::time::timeout(Duration::from_secs(2), inner.first_entered.notified())
            .await
            .expect("leader should enter inner embedder");

        let waiter = {
            let mem = Arc::clone(&mem);
            tokio::spawn(async move { mem.embed(prompt).await })
        };
        wait_for_waiters(&mem, &key, 1).await;

        // Do NOT release the leader yet: waiter must time out after 25ms and
        // succeed via its own fallback call.
        let waiter_vec = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter must time out and fall back rather than hang")
            .unwrap()
            .expect("waiter fallback must succeed");
        assert_eq!(waiter_vec, vec![prompt.len() as f32, 2.0]);

        // Clean up the leader task.
        inner.release_first.notify_one();
        let _ = leader.await;
        assert!(mem.in_flight.is_empty());
    }

    #[test]
    fn normalize_embed_input_ascii_fast_path_matches_legacy() {
        fn legacy_normalize(text: &str) -> String {
            let nfc: String = text.nfc().collect();
            nfc.trim_end_matches([' ', '\t', '\n', '\r']).to_owned()
        }

        // Pure ASCII cases must borrow without allocating AND match legacy.
        for ascii in [
            "",
            "   \t\r\n",
            "hello world",
            "hello world   \t\r\n",
            "  leading preserved\nmiddle\n\n  ",
            "[system] Be brief.\n[user] Explain ownership.\n",
        ] {
            let out = normalize_embed_input(ascii);
            assert!(
                matches!(out, Cow::Borrowed(_)),
                "pure ASCII input {ascii:?} must borrow without allocating"
            );
            let expected = legacy_normalize(ascii);
            assert_eq!(out.as_ref(), expected);
            assert_eq!(
                embed_cache_key(ascii),
                <[u8; 32]>::from(Sha256::digest(expected.as_bytes()))
            );
        }

        // Non-ASCII cases (NFC, NFD, CJK, emoji, Hangul Jamo) must match legacy.
        for unicode in [
            "caf\u{00E9}",
            "cafe\u{0301}",
            "cafe\u{0301}   \n\t",
            "\u{1100}\u{1161}\r\n",
            "日本語 🚀  ",
            "a\u{0308}b\u{0301} ",
        ] {
            let out = normalize_embed_input(unicode);
            let expected = legacy_normalize(unicode);
            assert_eq!(out.as_ref(), expected);
            assert_eq!(
                embed_cache_key(unicode),
                <[u8; 32]>::from(Sha256::digest(expected.as_bytes()))
            );
        }

        // NFC and NFD forms still hash to the identical 32-byte key.
        assert_eq!(
            embed_cache_key("caf\u{00E9}"),
            embed_cache_key("cafe\u{0301}  \n")
        );
    }
}
