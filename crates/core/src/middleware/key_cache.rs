//! In-process TTL cache for API key verification results.
//!
//! ## Purpose
//!
//! Argon2 is deliberately slow (~100 ms on default params). Running it on every
//! authenticated request would:
//!
//! * Blow the sub-30 ms p50 overhead target for the gateway.
//! * Create a CPU-exhaustion amplification vector: an adversary who knows any
//!   live `tt_live_*` prefix can spam requests with wrong suffixes and force
//!   argon2 work on every one.
//!
//! This cache short-circuits argon2 for both successful and failed verifications
//! within their respective TTL windows.
//!
//! ## Cache key
//!
//! The cache is keyed by the **blake3 hash** of the presented bearer token.
//! The plaintext token and the argon2 hash are NEVER stored — only the non-secret
//! `ApiKeyContext` (org_id, key_id) on the positive side, and nothing on the
//! negative side (the failure fact itself is the value).
//!
//! ## TTLs
//!
//! * Positive (verified OK): [`POSITIVE_TTL_SECS`] = 60 s.
//! * Negative (wrong secret or not-found): [`NEGATIVE_TTL_SECS`] = 10 s.
//!
//! ## Revocation staleness
//!
//! Because we skip argon2 for cached-positive entries, a key that is revoked
//! in the store would otherwise remain usable for up to `POSITIVE_TTL_SECS`
//! seconds from its last cache insertion.
//!
//! [`KeyVerifyCache::evict_key_id`] closes that window on the instance that
//! handles the revoke: the key-revocation path (the cloud admin route) must
//! call `verify_cache.evict_key_id(key_id)` after a successful `revoke_key`.
//! Revocation knows the key_id but never the token plaintext, so eviction is
//! by key_id (matching the cached `ApiKeyContext`), not by `blake3(token)`.
//! After eviction the next request re-runs the full argon2 verify, which the
//! revoked store row then rejects.
//!
//! **Multi-instance:** an in-process evict only invalidates the instance that
//! processed the revoke. The cross-instance invalidation channel is
//! [`RevocationRegistry`] — a short-TTL "revoked key ids" marker kept in the
//! same Redis the L1 cache uses. On revocation, `mark_revoked` SETs a marker
//! keyed on the `key_id` (TTL [`REVOCATION_MARKER_TTL_SECS`], chosen to outlive
//! any positive cache entry still live on a peer replica); the auth middleware
//! consults `is_revoked` on every positive cache hit and, if marked, evicts the
//! local entry and forces a fresh argon2 verify (which the revoked store row
//! then rejects). This fans a revoke out across replicas within one marker
//! round-trip instead of leaving the key usable for up to `POSITIVE_TTL_SECS`
//! on every replica that didn't process the revoke.
//!
//! When no registry is wired (Redis absent — dev/tests) the middleware degrades
//! cleanly to the per-replica behavior above: the revoking instance closes its
//! window via `evict_key_id`, and peers remain bounded by `POSITIVE_TTL_SECS`.
//! The check also fails open on a Redis error (honors the cached positive and
//! falls back to the documented 60 s window) so a transient Redis blip can't
//! 401 all authenticated traffic.
//!
//! ## Clock injection
//!
//! The cache accepts a `now_fn: impl Fn() -> std::time::Instant` at construction
//! time so tests can advance time deterministically without `thread::sleep`.
//!
//! ## Size bound
//!
//! The cache is soft-capped at [`MAX_ENTRIES`] entries to prevent unbounded memory
//! growth from token-flood attacks (distinct invalid tokens would otherwise create
//! permanent negative entries). At ~64 B per entry, 100 000 entries ≈ 6 MB ceiling.
//! Because argon2 is ~100 ms/call, filling 50 000 entries requires ~85 CPU-minutes,
//! which is far slower than the cache can be filled via HTTP — the cap is a safety
//! net, not the primary throttle.  Under concurrent inserts the cap is best-effort:
//! `len()` is a non-atomic per-shard sum, so it may transiently overshoot by the
//! number of concurrent inserters (bounded by in-flight auth requests).
//!
//! When the map reaches [`SWEEP_THRESHOLD`] entries, a full O(n) `retain` sweep is
//! run on every subsequent insert until enough entries expire.  This is bounded in
//! practice because every insert is gated behind the ~100 ms argon2 verify in
//! `auth.rs`, which dominates the scan cost.  If the map is still at or above
//! [`MAX_ENTRIES`] after the sweep, the new entry is silently dropped — the cache is
//! best-effort; a cold miss falls back to a full argon2 verify, which is the
//! pre-cache behaviour.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use tt_auth::ApiKeyContext;
use tt_cache::L1Cache;
use uuid::Uuid;

/// TTL for a successfully-verified key (positive cache).
pub const POSITIVE_TTL_SECS: u64 = 60;

/// TTL for a failed verification (negative cache / DoS mitigation).
///
/// Kept short so a newly-issued or rotated key is usable quickly after a stale
/// failure entry expires.
pub const NEGATIVE_TTL_SECS: u64 = 10;

/// TTL for a cross-instance revocation marker ([`RevocationRegistry`]).
///
/// Must outlive any positive cache entry that could still be honoring the
/// revoked key on a peer replica. A peer's positive entry survives at most
/// [`POSITIVE_TTL_SECS`] after it was inserted, and in the worst case it is
/// inserted at the very instant of revocation — so the marker must remain
/// readable for at least `POSITIVE_TTL_SECS` from the revoke. The extra margin
/// absorbs clock skew between replicas (the marker SET and the peer's entry
/// insert are timed by different clocks), so the marker never expires a hair
/// before the stale entry it is meant to shadow.
pub const REVOCATION_MARKER_TTL_SECS: u64 = POSITIVE_TTL_SECS + 30;

/// Soft upper bound on cache entries. Inserts beyond this limit are silently
/// dropped (best-effort cache). At ~64 B/entry this is roughly a 6 MB ceiling.
///
/// **Concurrency note:** `len()` is a non-atomic per-shard sum computed by
/// summing across DashMap shards under per-shard read locks.  Under concurrent
/// inserts the cap is best-effort and may transiently overshoot by the number
/// of concurrent inserters (bounded by in-flight auth requests).
pub const MAX_ENTRIES: usize = 100_000;

/// Minimum interval between `KeyStore::touch_last_used` database writes per API
/// key (per gateway replica). Bounds Postgres write amplification on high-RPS
/// keys while keeping the dashboard's informational "Last used" column fresh.
pub const LAST_USED_DEBOUNCE_SECS: u64 = 300;

/// When the map reaches this size, a full O(n) `retain` sweep is run on every
/// subsequent insert until enough entries expire.  While `len() >= SWEEP_THRESHOLD`,
/// each insert runs the sweep — the O(n) scan is bounded in practice because every
/// insert is gated behind a ~100 ms argon2 verify in `auth.rs`, which dominates
/// the scan cost and limits concurrent inserters.
pub const SWEEP_THRESHOLD: usize = 50_000;

/// A single entry in the verify cache.
#[derive(Clone, Debug)]
enum CacheEntry {
    /// Argon2 said OK. Carries the non-secret context and the insertion instant.
    Hit {
        ctx: ApiKeyContext,
        inserted_at: Instant,
    },
    /// Argon2 said NO (wrong secret, not-found, revoked). Only stores insertion time.
    Failure { inserted_at: Instant },
}

impl CacheEntry {
    fn inserted_at(&self) -> Instant {
        match self {
            CacheEntry::Hit { inserted_at, .. } | CacheEntry::Failure { inserted_at } => {
                *inserted_at
            }
        }
    }

    /// Returns `true` if this entry has outlived its TTL as of `now`.
    fn is_expired(&self, now: Instant, positive_ttl: Duration, negative_ttl: Duration) -> bool {
        let age = now.duration_since(self.inserted_at());
        match self {
            CacheEntry::Hit { .. } => age > positive_ttl,
            CacheEntry::Failure { .. } => age > negative_ttl,
        }
    }
}

/// The result of a cache lookup — what the caller can do with it.
#[derive(Debug, Clone)]
pub enum CacheLookup {
    /// Cache says this token is valid; use the context, skip argon2.
    Hit(ApiKeyContext),
    /// Cache says this token recently failed; return 401, skip argon2.
    Failure,
    /// Cache miss — must run argon2.
    Miss,
}

type TokenHash = [u8; 32];

/// In-process verified-key cache with configurable clock.
///
/// Shared across requests via `Arc`; `DashMap` provides lock-free per-shard
/// concurrent access. The cache never stores the plaintext token or the argon2
/// hash string — only the `ApiKeyContext` (key_id, org_id) on hits, and nothing
/// but the timestamp on failures.
pub struct KeyVerifyCache<C = SystemClock> {
    map: DashMap<TokenHash, CacheEntry>,
    positive_ttl: Duration,
    negative_ttl: Duration,
    clock: C,
}

/// Marker trait for clock providers (makes `C` bounds readable).
pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> Instant;
}

/// Production clock — delegates to `Instant::now()`.
#[derive(Clone, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Test clock — wraps an `Arc<Mutex<Instant>>` so tests can advance time.
#[cfg(test)]
#[derive(Clone)]
pub struct FakeClock(pub Arc<std::sync::Mutex<Instant>>);

#[cfg(test)]
impl FakeClock {
    pub fn new(start: Instant) -> Self {
        Self(Arc::new(std::sync::Mutex::new(start)))
    }

    /// Advance the clock by `dur`.
    pub fn advance(&self, dur: Duration) {
        let mut t = self.0.lock().expect("FakeClock poisoned");
        *t += dur;
    }
}

#[cfg(test)]
impl Clock for FakeClock {
    fn now(&self) -> Instant {
        *self.0.lock().expect("FakeClock poisoned")
    }
}

impl KeyVerifyCache<SystemClock> {
    /// Create a production cache with the system clock and default TTLs.
    pub fn new() -> Self {
        Self::with_clock(SystemClock)
    }
}

impl Default for KeyVerifyCache<SystemClock> {
    fn default() -> Self {
        Self::new()
    }
}

/// Hash a bearer token to its 32-byte blake3 cache key.
///
/// This is a free function (not a method) so it can be called without knowing
/// the clock type parameter of [`KeyVerifyCache`]. The plaintext never appears
/// in the cache map — only this digest is stored as the key.
pub fn hash_token(token: &str) -> TokenHash {
    *blake3::hash(token.as_bytes()).as_bytes()
}

impl<C: Clock> KeyVerifyCache<C> {
    /// Create with a custom clock (useful for tests).
    pub fn with_clock(clock: C) -> Self {
        Self {
            map: DashMap::new(),
            positive_ttl: Duration::from_secs(POSITIVE_TTL_SECS),
            negative_ttl: Duration::from_secs(NEGATIVE_TTL_SECS),
            clock,
        }
    }

    /// Look up the cache for a given token hash.
    ///
    /// Fresh entries are returned immediately. Expired entries are removed from the
    /// map (lazy eviction) and reported as a Miss. The DashMap read guard is dropped
    /// before calling `remove` to avoid holding a shard lock across two operations.
    pub fn get(&self, hash: &TokenHash) -> CacheLookup {
        let now = self.clock.now();
        if let Some(entry) = self.map.get(hash) {
            let age = now.duration_since(entry.inserted_at());
            match entry.value() {
                CacheEntry::Hit { ctx, .. } => {
                    if age <= self.positive_ttl {
                        return CacheLookup::Hit(ctx.clone());
                    }
                    // Expired — drop the read guard before removing (DashMap
                    // deadlock safety: never hold a shard ref across remove).
                }
                CacheEntry::Failure { .. } => {
                    if age <= self.negative_ttl {
                        return CacheLookup::Failure;
                    }
                    // Expired — drop the read guard before removing.
                }
            }
        } else {
            return CacheLookup::Miss;
        }
        // Entry was found but is expired: remove it, then report Miss.
        self.map.remove(hash);
        CacheLookup::Miss
    }

    /// Insert a successful verification result.
    ///
    /// Runs an opportunistic sweep when the map is large, and skips the insert
    /// entirely if the map is still at [`MAX_ENTRIES`] after the sweep.
    pub fn insert_hit(&self, hash: TokenHash, ctx: ApiKeyContext) {
        let now = self.clock.now();
        if !self.maybe_sweep_and_cap(now) {
            return;
        }
        self.map.insert(
            hash,
            CacheEntry::Hit {
                ctx,
                inserted_at: now,
            },
        );
    }

    /// Insert a failed verification (wrong secret, not found, revoked).
    ///
    /// Runs an opportunistic sweep when the map is large, and skips the insert
    /// entirely if the map is still at [`MAX_ENTRIES`] after the sweep.
    pub fn insert_failure(&self, hash: TokenHash) {
        let now = self.clock.now();
        if !self.maybe_sweep_and_cap(now) {
            return;
        }
        self.map
            .insert(hash, CacheEntry::Failure { inserted_at: now });
    }

    /// Sweep expired entries and check the soft cap.
    ///
    /// Returns `true` if the caller should proceed with the insert, `false` if
    /// the cache is at or above [`MAX_ENTRIES`] after the sweep and the entry
    /// should be dropped (best-effort cache).
    fn maybe_sweep_and_cap(&self, now: Instant) -> bool {
        if self.map.len() >= SWEEP_THRESHOLD {
            let pos_ttl = self.positive_ttl;
            let neg_ttl = self.negative_ttl;
            self.map.retain(|_, e| !e.is_expired(now, pos_ttl, neg_ttl));
        }
        self.map.len() < MAX_ENTRIES
    }

    /// Remove a specific entry — used after explicit revocation to shorten
    /// the staleness window when the caller knows a key was just revoked.
    pub fn evict(&self, hash: &TokenHash) {
        self.map.remove(hash);
    }

    /// Evict every cached positive entry for `key_id`. Called when a key is
    /// revoked: revocation knows the key_id (not the token plaintext), so the
    /// `blake3(token)` cache key cannot be recomputed — we match on the cached
    /// `ApiKeyContext.key_id` instead. After eviction the next request for that
    /// key is a cache miss → full argon2 verify → store reports revoked → 401.
    ///
    /// Negative entries carry no key_id and are left as-is (they expire in
    /// `NEGATIVE_TTL_SECS`). O(n) over a bounded cache; revocation is rare.
    pub fn evict_key_id(&self, key_id: Uuid) {
        self.map.retain(
            |_, entry| !matches!(entry, CacheEntry::Hit { ctx, .. } if ctx.key_id == key_id),
        );
    }

    /// Return the number of entries currently in the map (including expired).
    /// Intended for metrics / tests only.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Return `true` when the cache contains no entries.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Type alias for the production cache used by [`AppState`].
pub type VerifyCache = Arc<KeyVerifyCache<SystemClock>>;

/// In-process per-key debouncer for `KeyStore::touch_last_used` updates.
///
/// Shared across requests via `Arc` on [`AppState`](crate::AppState). The hot
/// path takes only a `DashMap` shard read lock and returns `false` when the key
/// was touched less than [`LAST_USED_DEBOUNCE_SECS`] ago, avoiding both write
/// contention and a Postgres `UPDATE` per request.
///
/// Soft-capped at [`MAX_ENTRIES`] with an expired-entry `retain` sweep before
/// admitting new keys at the cap (matching [`KeyVerifyCache`]).
pub struct LastUsedDebouncer<C = SystemClock> {
    map: DashMap<Uuid, Instant>,
    window: Duration,
    max_entries: usize,
    clock: C,
}

impl LastUsedDebouncer<SystemClock> {
    /// Create a production debouncer with the system clock and the default
    /// [`LAST_USED_DEBOUNCE_SECS`] window.
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(SystemClock)
    }
}

impl Default for LastUsedDebouncer<SystemClock> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C: Clock> LastUsedDebouncer<C> {
    /// Create a debouncer with a custom clock (useful for tests).
    #[must_use]
    pub fn with_clock(clock: C) -> Self {
        Self {
            map: DashMap::new(),
            window: Duration::from_secs(LAST_USED_DEBOUNCE_SECS),
            max_entries: MAX_ENTRIES,
            clock,
        }
    }

    #[cfg(test)]
    fn with_clock_and_cap(clock: C, max_entries: usize) -> Self {
        Self {
            map: DashMap::new(),
            window: Duration::from_secs(LAST_USED_DEBOUNCE_SECS),
            max_entries,
            clock,
        }
    }

    /// Return `true` if `key_id` should trigger a `touch_last_used` write now,
    /// recording the current timestamp so subsequent calls within the debounce
    /// window return `false`.
    pub fn should_touch(&self, key_id: Uuid) -> bool {
        let now = self.clock.now();

        // Fast path: shard read lock only. Drop the guard before any write or
        // sweep to avoid DashMap same-thread shard deadlocks.
        if let Some(last) = self.map.get(&key_id) {
            if now.saturating_duration_since(*last) < self.window {
                return false;
            }
        }

        // Sweep expired entries before acquiring a shard write lock via
        // `entry()` (`len()` / `retain()` visit all shards).
        if self.map.len() >= self.max_entries {
            let window = self.window;
            self.map
                .retain(|_, last| now.saturating_duration_since(*last) < window);
        }
        let at_cap = self.map.len() >= self.max_entries;

        // Slow path: re-check under the shard write lock so concurrent requests
        // for the same key only trigger one write per window.
        match self.map.entry(key_id) {
            dashmap::mapref::entry::Entry::Occupied(mut occ) => {
                if now.saturating_duration_since(*occ.get()) < self.window {
                    return false;
                }
                occ.insert(now);
                true
            }
            dashmap::mapref::entry::Entry::Vacant(vac) => {
                if !at_cap {
                    vac.insert(now);
                }
                true
            }
        }
    }

    /// Number of tracked key timestamps currently in the map (including
    /// expired entries not yet swept). Intended for metrics / tests only.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Return `true` when no key timestamps are currently tracked.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Cross-instance API-key revocation registry, backed by the same Redis the L1
/// cache uses (any [`L1Cache`] backend — production Redis, or an in-memory mock
/// in tests).
///
/// The local [`KeyVerifyCache::evict_key_id`] only invalidates the replica that
/// processed a revoke. This registry fans the revoke out: revocation
/// [`mark_revoked`](Self::mark_revoked)s a short-TTL marker keyed on the
/// `key_id`, and the auth middleware [`is_revoked`](Self::is_revoked)s it on
/// every positive verify-cache hit before honoring the cached identity. A
/// marked hit is evicted locally and forced back through a full argon2 verify,
/// which the revoked store row then rejects.
///
/// All operations are **best-effort**: a backend error is logged and treated as
/// "not revoked" (`is_revoked` fails open) or "fan-out skipped" (`mark_revoked`
/// swallows the error), so a Redis blip degrades to the documented per-replica
/// staleness window rather than failing authenticated traffic.
pub struct RevocationRegistry {
    backend: Arc<dyn L1Cache>,
}

impl RevocationRegistry {
    /// Wrap an [`L1Cache`] backend (the shared Redis) as a revocation registry.
    #[must_use]
    pub fn new(backend: Arc<dyn L1Cache>) -> Self {
        Self { backend }
    }

    /// The marker key for `key_id`. Namespaced under `revoked:key:` so it never
    /// collides with the L1 cache's request-hash keys (which are hex digests).
    fn marker_key(key_id: Uuid) -> String {
        format!("revoked:key:{key_id}")
    }

    /// Publish a revocation: SET the marker so every replica's next positive
    /// hit on this `key_id` is forced to re-verify. Best-effort — a backend
    /// error is logged and the cross-instance fan-out is skipped (the revoking
    /// replica's local `evict_key_id` still closes its own window).
    pub async fn mark_revoked(&self, key_id: Uuid) {
        if let Err(e) = self
            .backend
            .set(&Self::marker_key(key_id), b"1", REVOCATION_MARKER_TTL_SECS)
            .await
        {
            tracing::warn!(
                error = %e,
                key_id = %key_id,
                "failed to publish revocation marker — cross-instance fan-out skipped"
            );
        }
    }

    /// Whether `key_id` is currently marked revoked. Fails open on a backend
    /// error (returns `false`): a transient Redis failure must not 401 all
    /// authenticated traffic — the worst case degrades to the per-replica
    /// `POSITIVE_TTL_SECS` window.
    pub async fn is_revoked(&self, key_id: Uuid) -> bool {
        match self.backend.get(&Self::marker_key(key_id)).await {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    key_id = %key_id,
                    "revocation marker lookup failed — failing open to per-replica TTL"
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use tt_auth::ApiKeyContext;
    use uuid::Uuid;

    use super::*;

    fn ctx() -> ApiKeyContext {
        ApiKeyContext {
            key_id: Uuid::new_v4(),
            org_id: Uuid::new_v4(),
            tier: None,
            skip_shadow: false,
        }
    }

    fn cache_with_fake_clock() -> (KeyVerifyCache<FakeClock>, FakeClock) {
        let start = Instant::now();
        let clock = FakeClock::new(start);
        let cache = KeyVerifyCache::with_clock(clock.clone());
        (cache, clock)
    }

    // -----------------------------------------------------------------------
    // Basic hit / failure / miss
    // -----------------------------------------------------------------------

    #[test]
    fn hit_within_ttl_returns_hit() {
        let (cache, _clock) = cache_with_fake_clock();
        let hash = hash_token("tt_live_abc123");
        let c = ctx();
        cache.insert_hit(hash, c.clone());

        match cache.get(&hash) {
            CacheLookup::Hit(got) => {
                assert_eq!(got.key_id, c.key_id);
                assert_eq!(got.org_id, c.org_id);
            }
            other => panic!("expected Hit, got {other:?}"),
        }
    }

    #[test]
    fn failure_within_negative_ttl_returns_failure() {
        let (cache, _clock) = cache_with_fake_clock();
        let hash = hash_token("tt_live_bad");
        cache.insert_failure(hash);

        assert!(matches!(cache.get(&hash), CacheLookup::Failure));
    }

    #[test]
    fn unknown_hash_returns_miss() {
        let (cache, _clock) = cache_with_fake_clock();
        let hash = hash_token("tt_live_unknown");
        assert!(matches!(cache.get(&hash), CacheLookup::Miss));
    }

    // -----------------------------------------------------------------------
    // TTL expiry
    // -----------------------------------------------------------------------

    #[test]
    fn hit_expires_after_positive_ttl() {
        let (cache, clock) = cache_with_fake_clock();
        let hash = hash_token("tt_live_expiring");
        cache.insert_hit(hash, ctx());

        // Advance just past positive TTL.
        clock.advance(Duration::from_secs(POSITIVE_TTL_SECS + 1));

        assert!(matches!(cache.get(&hash), CacheLookup::Miss));
    }

    #[test]
    fn failure_expires_after_negative_ttl() {
        let (cache, clock) = cache_with_fake_clock();
        let hash = hash_token("tt_live_failexpire");
        cache.insert_failure(hash);

        // Advance just past negative TTL but within positive TTL (to show the
        // two TTLs are independent).
        clock.advance(Duration::from_secs(NEGATIVE_TTL_SECS + 1));

        assert!(matches!(cache.get(&hash), CacheLookup::Miss));
    }

    #[test]
    fn hit_still_valid_just_before_ttl() {
        let (cache, clock) = cache_with_fake_clock();
        let hash = hash_token("tt_live_edge");
        cache.insert_hit(hash, ctx());

        // Advance to exactly the TTL boundary (≤ positive_ttl is fresh).
        clock.advance(Duration::from_secs(POSITIVE_TTL_SECS));

        assert!(matches!(cache.get(&hash), CacheLookup::Hit(_)));
    }

    // -----------------------------------------------------------------------
    // Eviction
    // -----------------------------------------------------------------------

    #[test]
    fn evict_removes_entry() {
        let (cache, _clock) = cache_with_fake_clock();
        let hash = hash_token("tt_live_evict_me");
        cache.insert_hit(hash, ctx());
        assert!(matches!(cache.get(&hash), CacheLookup::Hit(_)));
        cache.evict(&hash);
        assert!(matches!(cache.get(&hash), CacheLookup::Miss));
    }

    #[test]
    fn evict_key_id_removes_matching_hit() {
        let (cache, _clock) = cache_with_fake_clock();
        let c = ctx();
        let hash = hash_token("tt_live_by_keyid");
        cache.insert_hit(hash, c.clone());
        assert!(matches!(cache.get(&hash), CacheLookup::Hit(_)));
        cache.evict_key_id(c.key_id);
        assert!(matches!(cache.get(&hash), CacheLookup::Miss));
    }

    #[test]
    fn evict_key_id_is_targeted() {
        let (cache, _clock) = cache_with_fake_clock();
        let a = ctx();
        let b = ctx();
        let ha = hash_token("tt_live_keyA");
        let hb = hash_token("tt_live_keyB");
        cache.insert_hit(ha, a.clone());
        cache.insert_hit(hb, b.clone());

        cache.evict_key_id(a.key_id);

        assert!(
            matches!(cache.get(&ha), CacheLookup::Miss),
            "A should be evicted"
        );
        assert!(
            matches!(cache.get(&hb), CacheLookup::Hit(_)),
            "B should remain"
        );
    }

    #[test]
    fn evict_key_id_leaves_negative_entries() {
        let (cache, _clock) = cache_with_fake_clock();
        let hn = hash_token("tt_live_wrong_secret");
        cache.insert_failure(hn);
        assert!(matches!(cache.get(&hn), CacheLookup::Failure));
        cache.evict_key_id(Uuid::new_v4());
        assert!(matches!(cache.get(&hn), CacheLookup::Failure));
    }

    // -----------------------------------------------------------------------
    // Token → hash is deterministic and doesn't store plaintext
    // -----------------------------------------------------------------------

    #[test]
    fn same_token_yields_same_hash() {
        let token = "tt_live_deterministic_token";
        let h1 = hash_token(token);
        let h2 = hash_token(token);
        assert_eq!(h1, h2);
    }

    #[test]
    fn different_tokens_yield_different_hashes() {
        let h1 = hash_token("tt_live_aaa");
        let h2 = hash_token("tt_live_bbb");
        assert_ne!(h1, h2);
    }

    // -----------------------------------------------------------------------
    // Lazy eviction + size bounding (DoS resistance)
    // -----------------------------------------------------------------------

    /// Expired entries must be removed from the map on the next `get()` call
    /// (lazy eviction). After expiry + get, `len()` must be 0.
    #[test]
    fn expired_entry_removed_on_get() {
        let (cache, clock) = cache_with_fake_clock();
        let hash = hash_token("tt_live_lazy_evict");
        cache.insert_failure(hash);
        assert_eq!(cache.len(), 1, "entry should be present before expiry");

        // Advance past negative TTL so the entry is expired.
        clock.advance(Duration::from_secs(NEGATIVE_TTL_SECS + 1));

        let result = cache.get(&hash);
        assert!(
            matches!(result, CacheLookup::Miss),
            "expired entry must report Miss, got {result:?}"
        );
        assert_eq!(
            cache.len(),
            0,
            "expired entry must be removed from the map on get()"
        );
    }

    /// Inserting more than MAX_ENTRIES distinct failure hashes (with no clock
    /// advancement so none expire) must not grow the map past MAX_ENTRIES.
    #[test]
    fn insert_is_bounded_under_token_flood() {
        let (cache, _clock) = cache_with_fake_clock();

        // Use a smaller ceiling for this test so it runs fast, by directly
        // exercising the real MAX_ENTRIES constant with a fixed extra.
        // We insert MAX_ENTRIES + 500 distinct tokens.
        let flood = MAX_ENTRIES + 500;
        for i in 0..flood {
            // Each token string is unique → each blake3 hash is unique.
            let hash = hash_token(&format!("tt_live_flood_{i:09}"));
            cache.insert_failure(hash);
        }

        assert!(
            cache.len() <= MAX_ENTRIES,
            "cache grew to {} entries, expected <= {MAX_ENTRIES}",
            cache.len()
        );
    }

    /// After filling the map past SWEEP_THRESHOLD with entries that have all
    /// expired, a single further insert should trigger a sweep that reclaims the
    /// expired entries, leaving the map very small.
    #[test]
    fn sweep_reclaims_expired_on_insert() {
        let (cache, clock) = cache_with_fake_clock();

        // Fill just past the sweep threshold with failure entries.
        let fill = SWEEP_THRESHOLD + 1;
        for i in 0..fill {
            let hash = hash_token(&format!("tt_live_sweep_{i:09}"));
            cache.insert_failure(hash);
        }
        assert!(
            cache.len() >= SWEEP_THRESHOLD,
            "pre-condition: map must be at/above threshold"
        );

        // Advance clock so every entry is expired.
        clock.advance(Duration::from_secs(NEGATIVE_TTL_SECS + 1));

        // One more insert triggers the sweep.
        let trigger_hash = hash_token("tt_live_sweep_trigger");
        cache.insert_failure(trigger_hash);

        // All the old entries were expired and should have been reclaimed.
        // Only the newly inserted entry remains.
        assert!(
            cache.len() <= 1,
            "sweep should have reclaimed all expired entries; len = {}",
            cache.len()
        );
    }

    // -----------------------------------------------------------------------
    // RevocationRegistry (cross-instance revocation marker)
    // -----------------------------------------------------------------------

    use tt_cache::memory::InMemoryL1Cache;

    #[tokio::test]
    async fn unmarked_key_is_not_revoked() {
        let reg = RevocationRegistry::new(Arc::new(InMemoryL1Cache::new()));
        assert!(
            !reg.is_revoked(Uuid::new_v4()).await,
            "a key with no marker must not read as revoked"
        );
    }

    #[tokio::test]
    async fn mark_revoked_then_is_revoked() {
        let reg = RevocationRegistry::new(Arc::new(InMemoryL1Cache::new()));
        let key_id = Uuid::new_v4();
        reg.mark_revoked(key_id).await;
        assert!(
            reg.is_revoked(key_id).await,
            "a marked key must read as revoked"
        );
    }

    #[tokio::test]
    async fn mark_revoked_is_targeted() {
        let reg = RevocationRegistry::new(Arc::new(InMemoryL1Cache::new()));
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        reg.mark_revoked(a).await;
        assert!(reg.is_revoked(a).await, "A should be revoked");
        assert!(
            !reg.is_revoked(b).await,
            "B must be untouched by A's revocation"
        );
    }

    /// A revocation marker shares the backend with the L1 request cache but uses
    /// a `revoked:key:` namespace, so it never collides with a request-hash key.
    #[tokio::test]
    async fn marker_key_is_namespaced() {
        let key_id = Uuid::new_v4();
        let k = RevocationRegistry::marker_key(key_id);
        assert!(k.starts_with("revoked:key:"));
        assert!(k.contains(&key_id.to_string()));
    }

    // -----------------------------------------------------------------------
    // LastUsedDebouncer (Wave 14A — 5-minute touch_last_used debounce)
    // -----------------------------------------------------------------------

    #[test]
    fn last_used_debouncer_allows_first_then_suppresses_until_window_elapses() {
        let clock = FakeClock::new(Instant::now());
        let debouncer = LastUsedDebouncer::with_clock(clock.clone());
        let key_id = Uuid::new_v4();

        assert!(debouncer.should_touch(key_id), "first touch must fire");
        assert!(
            !debouncer.should_touch(key_id),
            "immediate repeat must be suppressed"
        );

        // Just before the 300s window expires → still suppressed.
        clock.advance(Duration::from_secs(LAST_USED_DEBOUNCE_SECS - 1));
        assert!(
            !debouncer.should_touch(key_id),
            "touch at 299s must still be suppressed"
        );

        // At exact 300s boundary → allowed again and timestamp refreshed.
        clock.advance(Duration::from_secs(1));
        assert!(
            debouncer.should_touch(key_id),
            "touch at 300s must fire again"
        );
        assert!(
            !debouncer.should_touch(key_id),
            "repeat right after refresh must be suppressed"
        );

        // Another full window → fires again.
        clock.advance(Duration::from_secs(LAST_USED_DEBOUNCE_SECS));
        assert!(debouncer.should_touch(key_id));
    }

    #[test]
    fn last_used_debouncer_tracks_keys_independently() {
        let clock = FakeClock::new(Instant::now());
        let debouncer = LastUsedDebouncer::with_clock(clock);
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();

        assert!(debouncer.should_touch(a));
        assert!(debouncer.should_touch(b));
        assert!(!debouncer.should_touch(a));
        assert!(!debouncer.should_touch(b));
        assert_eq!(debouncer.len(), 2);
    }

    #[test]
    fn last_used_debouncer_sweeps_expired_and_respects_soft_cap() {
        assert_eq!(LastUsedDebouncer::new().max_entries, MAX_ENTRIES);

        let clock = FakeClock::new(Instant::now());
        let debouncer = LastUsedDebouncer::with_clock_and_cap(clock.clone(), 32);

        for _ in 0..32 {
            assert!(debouncer.should_touch(Uuid::new_v4()));
        }
        assert_eq!(debouncer.len(), 32);

        // Unexpired keys at cap: new keys do not grow the map past max_entries.
        for _ in 0..10 {
            assert!(debouncer.should_touch(Uuid::new_v4()));
        }
        assert_eq!(
            debouncer.len(),
            32,
            "map must stay bounded at max_entries when entries are unexpired"
        );

        // Advance past the window: next touch triggers retain sweep, reclaiming
        // all 32 expired entries and recording the new key.
        clock.advance(Duration::from_secs(LAST_USED_DEBOUNCE_SECS));
        let fresh = Uuid::new_v4();
        assert!(debouncer.should_touch(fresh));
        assert_eq!(
            debouncer.len(),
            1,
            "expired entries must be swept when hitting cap"
        );
        assert!(
            !debouncer.should_touch(fresh),
            "newly admitted key after sweep must be debounced"
        );
    }
}
