//! Live prompt-cache prefix-diff debugger for `tt proxy`.
//!
//! Normalizes wire-specific prompt-cache prefixes across Anthropic
//! (`/v1/messages`), OpenAI (`/v1/chat/completions` & `/v1/responses`), and
//! Google Gemini (`/v1beta/models/*`) into a bounded in-memory ring buffer
//! ([`PrefixTracker`], default 16 recent turns). When a turn experiences
//! provider prompt-cache thrashing or an unexpected cache miss/rewrite after a
//! prior turn, diffs Turn N against Turn N-1 with [`similar::TextDiff`] to emit
//! a value-free [`PrefixDiffDiagnostic`].
//!
//! Privacy invariant: raw prompt text is NEVER written to disk. Only stable,
//! value-free metadata (`cache_miss_cause` and `first_divergent_section`) is
//! eligible for JSONL session persistence; the optional `redacted_snippet` is
//! rendered only in the live terminal HUD when `--show-prefix-diff` is passed.

use std::collections::{BTreeMap, VecDeque};

use serde_json::Value;
use sha2::{Digest, Sha256};
use similar::{ChangeTag, TextDiff};

/// Default maximum number of recent turns kept in memory by [`PrefixTracker`].
pub const DEFAULT_PREFIX_TRACKER_CAPACITY: usize = 16;

/// Maximum leading conversation turns captured per request snapshot so huge
/// multi-hundred-turn transcripts stay bounded in memory and diff latency.
const MAX_LEADING_TURNS: usize = 8;

/// Maximum bytes retained per normalized section/turn text before capping
/// (full-content SHA-256 hashes are always computed prior to capping).
const MAX_SECTION_TEXT_BYTES: usize = 32 * 1024;
const MAX_TURN_TEXT_BYTES: usize = 8 * 1024;

/// Maximum input request body size (bytes) we attempt to parse for prefix
/// snapshots; larger requests fail open (`None`) to keep forwarding zero-cost.
const MAX_INSPECT_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Maximum compact diff lines and per-line characters in `redacted_snippet`.
const MAX_SNIPPET_LINES: usize = 4;
const MAX_SNIPPET_LINE_CHARS: usize = 96;

/// Canonical snake_case cache-miss cause vocabulary.
pub const CAUSE_TOOLS_REORDERED: &str = "tools_reordered";
pub const CAUSE_TOOLS_MUTATED: &str = "tools_mutated";
pub const CAUSE_SYSTEM_VOLATILE_LINE: &str = "system_volatile_line";
pub const CAUSE_CACHE_CONTROL_MOVED: &str = "cache_control_moved";
pub const CAUSE_PROMPT_CACHE_KEY_CHANGED: &str = "prompt_cache_key_changed";
pub const CAUSE_HISTORY_HEAD_EVICTED: &str = "history_head_evicted";
pub const CAUSE_PREFIX_REWRITTEN: &str = "prefix_rewritten";
pub const CAUSE_UNKNOWN_COLD_START: &str = "unknown_cold_start";

/// Plain-English explanation and concrete fix guidance for a prompt-cache miss
/// or thrash cause code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CauseGuidance {
    pub code: &'static str,
    pub title: &'static str,
    pub plain_english: &'static str,
    pub fix_action: &'static str,
    pub inspect_rule: Option<&'static str>,
}

/// Map a canonical prompt-cache miss cause code (such as `tools_reordered` or
/// `system_volatile_line`) to plain-English guidance and a concrete next step.
///
/// Always returns a sensible fallback for unrecognized or custom cause codes.
#[must_use]
pub fn explain_miss_cause(cause: &str) -> CauseGuidance {
    match cause.trim().to_ascii_lowercase().as_str() {
        CAUSE_TOOLS_REORDERED => CauseGuidance {
            code: CAUSE_TOOLS_REORDERED,
            title: "Tool list changed order",
            plain_english: "Your app sent the exact same tools in a different order than the previous turn, which forces the provider to rebuild the cached prefix from scratch.",
            fix_action: "Sort tool definitions deterministically before sending each request, or run `tt-inspect . --fix` to catch unstable tool arrays.",
            inspect_rule: Some("cache-non-deterministic-tools"),
        },
        CAUSE_TOOLS_MUTATED => CauseGuidance {
            code: CAUSE_TOOLS_MUTATED,
            title: "Tool definitions changed mid-session",
            plain_english: "One or more tool names, descriptions, or schemas changed between turns, invalidating the cached prefix at the tools section.",
            fix_action: "Keep tool schemas static across turns instead of adding, removing, or editing tools on the fly, or run `tt-inspect . --fix`.",
            inspect_rule: Some("cache-non-deterministic-tools"),
        },
        CAUSE_SYSTEM_VOLATILE_LINE => CauseGuidance {
            code: CAUSE_SYSTEM_VOLATILE_LINE,
            title: "Changing text inside the system prompt",
            plain_english: "A line inside your system prompt changed between turns (such as a timestamp, UUID, request ID, or turn counter), wiping out the entire cached prefix.",
            fix_action: "Move timestamps, IDs, and other per-turn values out of the system prompt into the latest user message, or run `tt-inspect . --fix`.",
            inspect_rule: Some("prompt-volatile-in-system-prompt"),
        },
        CAUSE_CACHE_CONTROL_MOVED => CauseGuidance {
            code: CAUSE_CACHE_CONTROL_MOVED,
            title: "Cache breakpoint moved or TTL changed",
            plain_english: "An Anthropic cache_control marker shifted to a different block or switched TTL (such as 5m to 1h), causing the provider to miss the existing cache entry.",
            fix_action: "Pin stable cache_control breakpoints at the end of your tools and system blocks with consistent TTLs (1h before 5m), or run `tt-inspect . --fix`.",
            inspect_rule: Some("cache-anthropic-ttl-order-invalid"),
        },
        CAUSE_PROMPT_CACHE_KEY_CHANGED => CauseGuidance {
            code: CAUSE_PROMPT_CACHE_KEY_CHANGED,
            title: "OpenAI cache key changed between turns",
            plain_english: "The request sent a different prompt_cache_key than the previous turn of the same conversation, routing the call away from the warm cache shard.",
            fix_action: "Reuse one stable prompt_cache_key per conversation or workflow instead of generating a new key per turn, or run `tt-inspect . --fix`.",
            inspect_rule: Some("cache-openai-volatile-prompt-cache-key"),
        },
        CAUSE_HISTORY_HEAD_EVICTED => CauseGuidance {
            code: CAUSE_HISTORY_HEAD_EVICTED,
            title: "Oldest chat messages were dropped from the front",
            plain_english: "Earlier messages were trimmed or summarized from the start of the conversation history, shifting every later message and breaking the cached prefix.",
            fix_action: "Avoid trimming from the front on every turn; keep the prefix append-only and compact history in occasional batches instead.",
            inspect_rule: None,
        },
        CAUSE_PREFIX_REWRITTEN => CauseGuidance {
            code: CAUSE_PREFIX_REWRITTEN,
            title: "Earlier prompt content was rewritten",
            plain_english: "Text in the system prompt, cached content handle, or an earlier message changed compared to the previous turn, invalidating everything cached after it.",
            fix_action: "Keep earlier turns and static instructions immutable across a session, and run `tt proxy --show-prefix-diff` or `tt-inspect . --fix` to locate the edit.",
            inspect_rule: Some("prompt-dynamic-prefix-breaks-cache"),
        },
        CAUSE_UNKNOWN_COLD_START => CauseGuidance {
            code: CAUSE_UNKNOWN_COLD_START,
            title: "Cold start or cache expired (TTL)",
            plain_english: "The prompt prefix matched the previous turn, so the cache miss was likely caused by an idle TTL timeout or a fresh provider worker rather than a prompt change.",
            fix_action: "No prompt bug detected; if idle gaps exceed 5 minutes on Anthropic, consider a 1h cache TTL or keep turns closer together.",
            inspect_rule: None,
        },
        _ => CauseGuidance {
            code: "unknown",
            title: "Unrecognized cache miss cause",
            plain_english: "A prompt-cache miss was logged with an unrecognized cause label, so the exact prefix change could not be classified automatically.",
            fix_action: "Run `tt proxy --show-prefix-diff` to inspect live prefix divergence and `tt-inspect . --fix` to check for static caching issues.",
            inspect_rule: None,
        },
    }
}

/// Wire protocol family for a proxied LLM route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RouteKind {
    AnthropicMessages,
    OpenAiChatCompletions,
    OpenAiResponses,
    GeminiGenerateContent,
}

impl RouteKind {
    /// Map a logged route label (e.g. `"POST /v1/messages"`) to a [`RouteKind`].
    #[must_use]
    pub fn from_route(route: &str) -> Option<Self> {
        let trimmed = route.trim();
        let path = trimmed
            .split_once(' ')
            .map_or(trimmed, |(_, rest)| rest.trim());
        let path = path.split('?').next().unwrap_or(path).trim();
        if path == "/v1/messages" {
            Some(Self::AnthropicMessages)
        } else if path == "/v1/chat/completions" {
            Some(Self::OpenAiChatCompletions)
        } else if path == "/v1/responses" {
            Some(Self::OpenAiResponses)
        } else if path.starts_with("/v1beta/models") {
            Some(Self::GeminiGenerateContent)
        } else {
            None
        }
    }

    const fn system_section_name(self) -> &'static str {
        match self {
            Self::GeminiGenerateContent => "systemInstruction",
            Self::AnthropicMessages | Self::OpenAiChatCompletions | Self::OpenAiResponses => {
                "system"
            }
        }
    }

    const fn turn_prefix_name(self) -> &'static str {
        match self {
            Self::AnthropicMessages | Self::OpenAiChatCompletions => "messages",
            Self::OpenAiResponses => "input",
            Self::GeminiGenerateContent => "contents",
        }
    }
}

/// Key isolating recent turns per route family, model, and optional OpenAI
/// `prompt_cache_key`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PrefixBucket {
    pub route_kind: RouteKind,
    pub model: String,
    pub prompt_cache_key: Option<String>,
}

impl PrefixBucket {
    #[must_use]
    pub fn new(
        route_kind: RouteKind,
        model: impl Into<String>,
        prompt_cache_key: Option<String>,
    ) -> Self {
        Self {
            route_kind,
            model: model.into().trim().to_owned(),
            prompt_cache_key: prompt_cache_key
                .map(|k| k.trim().to_owned())
                .filter(|k| !k.is_empty()),
        }
    }
}

/// Structured, value-free root-cause diagnostic produced when Turn N diverges
/// from Turn N-1 on a prompt-cache miss or thrash event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixDiffDiagnostic {
    /// Stable snake_case cause identifier (persisted to JSONL).
    pub cause: String,
    /// First diverging prefix section (e.g. `tools`, `system`, `cache_control`,
    /// `prompt_cache_key`, `messages[0]`, `cachedContent`, `systemInstruction`).
    pub first_divergent_section: String,
    /// First diverging byte offset in the normalized prefix representation.
    pub byte_offset: usize,
    /// Concise 1-line value-free human diagnostic shown in the live HUD.
    pub summary: String,
    /// Optional compact redacted diff snippet ONLY shown in the live HUD when
    /// `--show-prefix-diff` is passed; NEVER written to JSONL logs.
    pub redacted_snippet: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedTool {
    name: String,
    canonical: String,
    hash: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheControlMark {
    path: String,
    cc_type: String,
    ttl: Option<String>,
}

impl CacheControlMark {
    fn render(&self) -> String {
        match &self.ttl {
            Some(ttl) => format!("{}: type={} ttl={ttl}", self.path, self.cc_type),
            None => format!("{}: type={}", self.path, self.cc_type),
        }
    }

    fn is_prefix_section(&self) -> bool {
        self.path == "top_level"
            || self.path.starts_with("tools")
            || self.path.starts_with("system")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedTurn {
    label: String,
    text: String,
    hash: [u8; 32],
}

#[derive(Debug, Clone, Default)]
struct SectionOffsets {
    prompt_cache_key: usize,
    cached_content: usize,
    tools: usize,
    system: usize,
    cache_control: usize,
    turns: Vec<usize>,
    turns_end: usize,
}

/// Bounded normalized prefix representation extracted cheaply from an outbound
/// request body prior to forwarding.
#[derive(Debug, Clone)]
pub struct PrefixSnapshot {
    route_kind: RouteKind,
    prompt_cache_key: Option<String>,
    cached_content: Option<String>,
    tools: Vec<NormalizedTool>,
    tools_text: String,
    system_section_name: &'static str,
    system_text: String,
    system_hash: [u8; 32],
    cache_controls: Vec<CacheControlMark>,
    cache_controls_text: String,
    turn_prefix_name: &'static str,
    turns: Vec<NormalizedTurn>,
    normalized_text: String,
    section_offsets: SectionOffsets,
}

impl PrefixSnapshot {
    /// Optional `prompt_cache_key` extracted from an OpenAI request payload.
    #[must_use]
    pub fn prompt_cache_key(&self) -> Option<&str> {
        self.prompt_cache_key.as_deref()
    }

    /// Route family this snapshot was extracted from.
    #[must_use]
    pub const fn route_kind(&self) -> RouteKind {
        self.route_kind
    }

    /// Normalized multi-section prefix text (in-memory only).
    #[must_use]
    pub fn normalized_text(&self) -> &str {
        &self.normalized_text
    }
}

#[derive(Debug, Clone)]
struct TrackedTurn {
    bucket: PrefixBucket,
    snapshot: PrefixSnapshot,
    cache_read_tokens: u64,
    #[allow(dead_code)]
    cache_creation_tokens: u64,
}

/// Bounded in-memory tracker storing the most recent turns across buckets so
/// `tt proxy` can diagnose prompt-cache misses in real time without touching
/// disk or growing unboundedly.
#[derive(Debug)]
pub struct PrefixTracker {
    capacity: usize,
    turns: VecDeque<TrackedTurn>,
}

impl Default for PrefixTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PrefixTracker {
    /// Create a tracker with [`DEFAULT_PREFIX_TRACKER_CAPACITY`] (16 turns).
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_PREFIX_TRACKER_CAPACITY)
    }

    /// Create a tracker retaining at most `capacity` recent turns (minimum 1).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            turns: VecDeque::with_capacity(cap),
        }
    }

    /// Number of turns currently buffered in memory.
    #[must_use]
    pub fn len(&self) -> usize {
        self.turns.len()
    }

    /// Returns `true` when no turns have been recorded yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.turns.is_empty()
    }

    /// Record a completed turn and return a [`PrefixDiffDiagnostic`] if the
    /// turn experienced prompt-cache thrashing or an unexpected cache miss.
    pub fn record_and_diagnose(
        &mut self,
        bucket: PrefixBucket,
        snapshot: PrefixSnapshot,
        cache_read_tokens: u64,
        cache_creation_tokens: u64,
    ) -> Option<PrefixDiffDiagnostic> {
        self.record_and_diagnose_with_status(
            bucket,
            snapshot,
            cache_read_tokens,
            cache_creation_tokens,
            None,
        )
    }

    /// Variant of [`Self::record_and_diagnose`] accepting an optional explicit
    /// provider cache status string (e.g. from gateway `X-TokenTrimmer-Provider-Cache-Status`).
    pub fn record_and_diagnose_with_status(
        &mut self,
        bucket: PrefixBucket,
        snapshot: PrefixSnapshot,
        cache_read_tokens: u64,
        cache_creation_tokens: u64,
        provider_cache_status: Option<&str>,
    ) -> Option<PrefixDiffDiagnostic> {
        let explicit_status = provider_cache_status
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let is_thrash = explicit_status.as_deref() == Some("thrash")
            || (cache_read_tokens > 0 && cache_creation_tokens > cache_read_tokens);
        let is_zero_read_write = cache_read_tokens == 0
            && (cache_creation_tokens > 0 || explicit_status.as_deref() == Some("write"));

        let prior_exact = self
            .turns
            .iter()
            .rev()
            .find(|t| t.bucket == bucket)
            .cloned();

        // Fallback lookup on `(route_kind, model)` when `prompt_cache_key`
        // rotated/changed between turns of the same conversation (identified by
        // sharing at least one non-empty prefix body section).
        let prior_key_drift = if prior_exact.is_none() {
            self.turns
                .iter()
                .rev()
                .find(|t| {
                    t.bucket.route_kind == bucket.route_kind
                        && t.bucket.model == bucket.model
                        && t.bucket.prompt_cache_key != bucket.prompt_cache_key
                        && shares_prefix_body(&t.snapshot, &snapshot)
                })
                .cloned()
        } else {
            None
        };

        let prior = prior_exact.or(prior_key_drift);

        // Implicit-cache providers (OpenAI / Gemini) report `cached_tokens` /
        // `cachedContentTokenCount` (`cache_read_tokens`) without emitting
        // `cache_creation_tokens`. Detect a miss when:
        //   1. A previously warm bucket (`prior.cache_read_tokens > 0`) drops
        //      to `cache_read_tokens == 0`, OR
        //   2. `prompt_cache_key` drifted on an OpenAI bucket with matching
        //      prefix body and `cache_read_tokens == 0`, OR
        //   3. `cachedContent` changed on a Gemini bucket with `cache_read_tokens == 0`.
        let is_implicit_miss = cache_read_tokens == 0
            && cache_creation_tokens == 0
            && prior.as_ref().is_some_and(|p| {
                p.cache_read_tokens > 0
                    || p.snapshot.prompt_cache_key != snapshot.prompt_cache_key
                    || (p.snapshot.cached_content.is_some()
                        && p.snapshot.cached_content != snapshot.cached_content)
            });

        let should_diagnose =
            is_thrash || (prior.is_some() && (is_zero_read_write || is_implicit_miss));

        let diagnostic = if should_diagnose {
            Some(match prior.as_ref() {
                Some(prev) => diff_snapshots(&prev.snapshot, &snapshot),
                None => cold_start_diagnostic(),
            })
        } else {
            None
        };

        self.push_turn(TrackedTurn {
            bucket,
            snapshot,
            cache_read_tokens,
            cache_creation_tokens,
        });

        diagnostic
    }

    fn push_turn(&mut self, turn: TrackedTurn) {
        if self.turns.len() >= self.capacity {
            self.turns.pop_front();
        }
        self.turns.push_back(turn);
    }
}

/// Extract a normalized [`PrefixSnapshot`] from a raw JSON request body.
///
/// Always fail-open: returns `None` on oversized bodies, malformed JSON, or
/// non-object JSON payloads so forwarding is never disrupted.
#[must_use]
pub fn extract_prefix_snapshot(route_kind: RouteKind, body: &[u8]) -> Option<PrefixSnapshot> {
    if body.is_empty() || body.len() > MAX_INSPECT_BODY_BYTES {
        return None;
    }
    let root: Value = serde_json::from_slice(body).ok()?;
    let obj = root.as_object()?;

    let mut prompt_cache_key: Option<String> = None;
    let mut cached_content: Option<String> = None;
    let mut tools: Vec<NormalizedTool> = Vec::new();
    let mut system_parts: Vec<String> = Vec::new();
    let mut cache_controls: Vec<CacheControlMark> = Vec::new();
    let mut turns: Vec<NormalizedTurn> = Vec::new();

    match route_kind {
        RouteKind::AnthropicMessages => {
            if let Some(cc) = obj.get("cache_control") {
                push_cache_control(&mut cache_controls, "top_level", cc);
            }
            if let Some(arr) = obj.get("tools").and_then(Value::as_array) {
                for (idx, item) in arr.iter().enumerate() {
                    if let Some(cc) = item.get("cache_control") {
                        push_cache_control(&mut cache_controls, &format!("tools[{idx}]"), cc);
                    }
                    let stripped = strip_cache_control_shallow(item);
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .or_else(|| item.get("type").and_then(Value::as_str))
                        .unwrap_or("tool")
                        .to_owned();
                    tools.push(make_normalized_tool(name, &stripped));
                }
            }
            if let Some(sys) = obj.get("system") {
                match sys {
                    Value::String(s) => system_parts.push(s.clone()),
                    Value::Array(blocks) => {
                        for (idx, block) in blocks.iter().enumerate() {
                            if let Some(cc) = block.get("cache_control") {
                                push_cache_control(
                                    &mut cache_controls,
                                    &format!("system[{idx}]"),
                                    cc,
                                );
                            }
                            let stripped = strip_cache_control_shallow(block);
                            system_parts.push(normalize_content_block(&stripped));
                        }
                    }
                    other => system_parts.push(canonical_json(other)),
                }
            }
            if let Some(msgs) = obj.get("messages").and_then(Value::as_array) {
                for (idx, msg) in msgs.iter().enumerate() {
                    if let Some(cc) = msg.get("cache_control") {
                        push_cache_control(&mut cache_controls, &format!("messages[{idx}]"), cc);
                    }
                    if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                        for (bidx, block) in blocks.iter().enumerate() {
                            if let Some(cc) = block.get("cache_control") {
                                push_cache_control(
                                    &mut cache_controls,
                                    &format!("messages[{idx}].content[{bidx}]"),
                                    cc,
                                );
                            }
                        }
                    }
                    if idx < MAX_LEADING_TURNS {
                        let role = msg.get("role").and_then(Value::as_str).unwrap_or("unknown");
                        let content = msg
                            .get("content")
                            .map(normalize_anthropic_message_content)
                            .unwrap_or_default();
                        turns.push(make_normalized_turn(
                            format!("messages[{idx}]"),
                            format!("{role}: {content}"),
                        ));
                    }
                }
            }
        }
        RouteKind::OpenAiChatCompletions => {
            prompt_cache_key = opt_non_empty_str(obj.get("prompt_cache_key"));
            if let Some(arr) = obj.get("tools").and_then(Value::as_array) {
                for item in arr {
                    let name = item
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .or_else(|| item.get("name").and_then(Value::as_str))
                        .or_else(|| item.get("type").and_then(Value::as_str))
                        .unwrap_or("tool")
                        .to_owned();
                    tools.push(make_normalized_tool(name, item));
                }
            }
            if let Some(msgs) = obj.get("messages").and_then(Value::as_array) {
                let mut leading_system_phase = true;
                let mut turn_idx = 0usize;
                for msg in msgs {
                    let role = msg.get("role").and_then(Value::as_str).unwrap_or("unknown");
                    if leading_system_phase && matches!(role, "system" | "developer") {
                        let content = msg
                            .get("content")
                            .map(normalize_openai_content)
                            .unwrap_or_default();
                        system_parts.push(content);
                    } else {
                        leading_system_phase = false;
                        if turn_idx < MAX_LEADING_TURNS {
                            let content = normalize_openai_message(msg);
                            turns.push(make_normalized_turn(
                                format!("messages[{turn_idx}]"),
                                format!("{role}: {content}"),
                            ));
                        }
                        turn_idx += 1;
                    }
                }
            }
        }
        RouteKind::OpenAiResponses => {
            prompt_cache_key = opt_non_empty_str(obj.get("prompt_cache_key"));
            if let Some(arr) = obj.get("tools").and_then(Value::as_array) {
                for item in arr {
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            item.get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(Value::as_str)
                        })
                        .or_else(|| item.get("type").and_then(Value::as_str))
                        .unwrap_or("tool")
                        .to_owned();
                    tools.push(make_normalized_tool(name, item));
                }
            }
            if let Some(instr) = obj.get("instructions").and_then(Value::as_str) {
                if !instr.is_empty() {
                    system_parts.push(instr.to_owned());
                }
            }
            if let Some(input) = obj.get("input") {
                match input {
                    Value::String(s) => {
                        turns.push(make_normalized_turn(
                            "input[0]".to_owned(),
                            format!("user: {s}"),
                        ));
                    }
                    Value::Array(items) => {
                        let mut leading_system_phase = true;
                        let mut turn_idx = 0usize;
                        for item in items {
                            let role = item.get("role").and_then(Value::as_str);
                            if leading_system_phase && matches!(role, Some("system" | "developer"))
                            {
                                let content = item
                                    .get("content")
                                    .map(normalize_openai_content)
                                    .unwrap_or_else(|| canonical_json(item));
                                system_parts.push(content);
                            } else {
                                leading_system_phase = false;
                                if turn_idx < MAX_LEADING_TURNS {
                                    let text = if let Some(r) = role {
                                        let content = item
                                            .get("content")
                                            .map(normalize_openai_content)
                                            .unwrap_or_else(|| canonical_json(item));
                                        format!("{r}: {content}")
                                    } else {
                                        canonical_json(item)
                                    };
                                    turns.push(make_normalized_turn(
                                        format!("input[{turn_idx}]"),
                                        text,
                                    ));
                                }
                                turn_idx += 1;
                            }
                        }
                    }
                    other => {
                        turns.push(make_normalized_turn(
                            "input[0]".to_owned(),
                            canonical_json(other),
                        ));
                    }
                }
            }
        }
        RouteKind::GeminiGenerateContent => {
            cached_content = opt_non_empty_str(
                obj.get("cachedContent")
                    .or_else(|| obj.get("cached_content")),
            );
            if let Some(sys) = obj
                .get("systemInstruction")
                .or_else(|| obj.get("system_instruction"))
            {
                system_parts.push(normalize_gemini_content(sys));
            }
            if let Some(arr) = obj.get("tools").and_then(Value::as_array) {
                for item in arr {
                    let decls = item
                        .get("functionDeclarations")
                        .or_else(|| item.get("function_declarations"))
                        .and_then(Value::as_array);
                    if let Some(decls) = decls {
                        for decl in decls {
                            let name = decl
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("function")
                                .to_owned();
                            tools.push(make_normalized_tool(name, decl));
                        }
                    } else {
                        let name = item
                            .as_object()
                            .and_then(|m| m.keys().next())
                            .cloned()
                            .unwrap_or_else(|| "tool".to_owned());
                        tools.push(make_normalized_tool(name, item));
                    }
                }
            }
            if let Some(contents) = obj.get("contents").and_then(Value::as_array) {
                for (idx, item) in contents.iter().take(MAX_LEADING_TURNS).enumerate() {
                    let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
                    let body_text = normalize_gemini_content(item);
                    turns.push(make_normalized_turn(
                        format!("contents[{idx}]"),
                        format!("{role}: {body_text}"),
                    ));
                }
            }
        }
    }

    let tools_full = tools
        .iter()
        .map(|t| format!("{}: {}", t.name, t.canonical))
        .collect::<Vec<_>>()
        .join("\n");
    let tools_text = cap_utf8(&tools_full, MAX_SECTION_TEXT_BYTES);

    let system_full = system_parts.join("\n");
    let system_hash = sha256_bytes(system_full.as_bytes());
    let system_text = cap_utf8(&system_full, MAX_SECTION_TEXT_BYTES);

    let cache_controls_text = cache_controls
        .iter()
        .map(CacheControlMark::render)
        .collect::<Vec<_>>()
        .join("\n");

    let system_section_name = route_kind.system_section_name();
    let turn_prefix_name = route_kind.turn_prefix_name();

    let (normalized_text, section_offsets) = build_normalized_representation(
        prompt_cache_key.as_deref(),
        cached_content.as_deref(),
        &tools_text,
        system_section_name,
        &system_text,
        &cache_controls_text,
        &turns,
    );

    Some(PrefixSnapshot {
        route_kind,
        prompt_cache_key,
        cached_content,
        tools,
        tools_text,
        system_section_name,
        system_text,
        system_hash,
        cache_controls,
        cache_controls_text,
        turn_prefix_name,
        turns,
        normalized_text,
        section_offsets,
    })
}

fn build_normalized_representation(
    prompt_cache_key: Option<&str>,
    cached_content: Option<&str>,
    tools_text: &str,
    system_section_name: &str,
    system_text: &str,
    cache_controls_text: &str,
    turns: &[NormalizedTurn],
) -> (String, SectionOffsets) {
    let mut out = String::new();
    let mut offsets = SectionOffsets::default();

    if let Some(key) = prompt_cache_key {
        out.push_str("[prompt_cache_key]\n");
        offsets.prompt_cache_key = out.len();
        out.push_str(key);
        out.push('\n');
    } else {
        offsets.prompt_cache_key = out.len();
    }

    if let Some(cc) = cached_content {
        out.push_str("[cachedContent]\n");
        offsets.cached_content = out.len();
        out.push_str(cc);
        out.push('\n');
    } else {
        offsets.cached_content = out.len();
    }

    if !tools_text.is_empty() {
        out.push_str("[tools]\n");
        offsets.tools = out.len();
        out.push_str(tools_text);
        out.push('\n');
    } else {
        offsets.tools = out.len();
    }

    if !system_text.is_empty() {
        out.push('[');
        out.push_str(system_section_name);
        out.push_str("]\n");
        offsets.system = out.len();
        out.push_str(system_text);
        out.push('\n');
    } else {
        offsets.system = out.len();
    }

    if !cache_controls_text.is_empty() {
        out.push_str("[cache_control]\n");
        offsets.cache_control = out.len();
        out.push_str(cache_controls_text);
        out.push('\n');
    } else {
        offsets.cache_control = out.len();
    }

    for turn in turns {
        out.push('[');
        out.push_str(&turn.label);
        out.push_str("]\n");
        offsets.turns.push(out.len());
        out.push_str(&turn.text);
        out.push('\n');
    }
    offsets.turns_end = out.len();

    (out, offsets)
}

fn shares_prefix_body(prev: &PrefixSnapshot, curr: &PrefixSnapshot) -> bool {
    if !prev.tools.is_empty() && prev.tools == curr.tools {
        return true;
    }
    if !prev.system_text.is_empty() && prev.system_hash == curr.system_hash {
        return true;
    }
    if !prev.turns.is_empty() && !curr.turns.is_empty() && prev.turns[0].hash == curr.turns[0].hash
    {
        return true;
    }
    false
}

fn cold_start_diagnostic() -> PrefixDiffDiagnostic {
    PrefixDiffDiagnostic {
        cause: CAUSE_UNKNOWN_COLD_START.to_owned(),
        first_divergent_section: "none".to_owned(),
        byte_offset: 0,
        summary: "cold start or TTL expiry (no prior prefix divergence detected)".to_owned(),
        redacted_snippet: None,
    }
}

/// Diff two consecutive normalized snapshots and classify the first diverging
/// section and root cause.
#[must_use]
pub fn diff_snapshots(prev: &PrefixSnapshot, curr: &PrefixSnapshot) -> PrefixDiffDiagnostic {
    // 1. OpenAI `prompt_cache_key`
    if prev.prompt_cache_key != curr.prompt_cache_key {
        let prev_val = prev.prompt_cache_key.as_deref().unwrap_or("");
        let curr_val = curr.prompt_cache_key.as_deref().unwrap_or("");
        let base = prev
            .section_offsets
            .prompt_cache_key
            .min(curr.section_offsets.prompt_cache_key);
        let byte_offset = base + first_diff_byte(prev_val, curr_val);
        return PrefixDiffDiagnostic {
            cause: CAUSE_PROMPT_CACHE_KEY_CHANGED.to_owned(),
            first_divergent_section: "prompt_cache_key".to_owned(),
            byte_offset,
            summary: format!(
                "prompt_cache_key diverged at byte {byte_offset} (prompt cache key changed)"
            ),
            redacted_snippet: build_redacted_snippet(prev_val, curr_val),
        };
    }

    // 2. Gemini `cachedContent`
    if prev.cached_content != curr.cached_content {
        let prev_val = prev.cached_content.as_deref().unwrap_or("");
        let curr_val = curr.cached_content.as_deref().unwrap_or("");
        let base = prev
            .section_offsets
            .cached_content
            .min(curr.section_offsets.cached_content);
        let byte_offset = base + first_diff_byte(prev_val, curr_val);
        return PrefixDiffDiagnostic {
            cause: CAUSE_PREFIX_REWRITTEN.to_owned(),
            first_divergent_section: "cachedContent".to_owned(),
            byte_offset,
            summary: format!(
                "cachedContent diverged at byte {byte_offset} (cached content reference changed)"
            ),
            redacted_snippet: build_redacted_snippet(prev_val, curr_val),
        };
    }

    // 3. Tools (order or definition mutation, independent of `cache_control`)
    if prev.tools != curr.tools {
        let base = prev.section_offsets.tools.min(curr.section_offsets.tools);
        let byte_offset = base + first_diff_byte(&prev.tools_text, &curr.tools_text);
        let reordered = is_same_tool_multiset(&prev.tools, &curr.tools);
        let (cause, reason) = if reordered {
            (CAUSE_TOOLS_REORDERED, "tool definitions reordered")
        } else {
            (CAUSE_TOOLS_MUTATED, "tool definitions mutated")
        };
        let snippet = if reordered {
            let prev_order = prev
                .tools
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let curr_order = curr
                .tools
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            build_redacted_snippet(&prev_order, &curr_order)
        } else {
            build_redacted_snippet(&prev.tools_text, &curr.tools_text)
        };
        return PrefixDiffDiagnostic {
            cause: cause.to_owned(),
            first_divergent_section: "tools".to_owned(),
            byte_offset,
            summary: format!("tools diverged at byte {byte_offset} ({reason})"),
            redacted_snippet: snippet,
        };
    }

    // 4. System / Instructions / Gemini `systemInstruction`
    if prev.system_hash != curr.system_hash || prev.system_text != curr.system_text {
        let section = curr.system_section_name;
        let base = prev.section_offsets.system.min(curr.section_offsets.system);
        let byte_offset = base + first_diff_byte(&prev.system_text, &curr.system_text);
        let volatile = is_volatile_system_diff(&prev.system_text, &curr.system_text);
        let (cause, reason) = if volatile {
            (CAUSE_SYSTEM_VOLATILE_LINE, "volatile line changed")
        } else {
            (CAUSE_PREFIX_REWRITTEN, "system prefix rewritten")
        };
        return PrefixDiffDiagnostic {
            cause: cause.to_owned(),
            first_divergent_section: section.to_owned(),
            byte_offset,
            summary: format!("{section} diverged at byte {byte_offset} ({reason})"),
            redacted_snippet: build_redacted_snippet(&prev.system_text, &curr.system_text),
        };
    }

    // 5. Prefix-level `cache_control` breakpoints (top_level / tools / system)
    let prev_prefix_cc: Vec<&CacheControlMark> = prev
        .cache_controls
        .iter()
        .filter(|m| m.is_prefix_section())
        .collect();
    let curr_prefix_cc: Vec<&CacheControlMark> = curr
        .cache_controls
        .iter()
        .filter(|m| m.is_prefix_section())
        .collect();
    if prev_prefix_cc != curr_prefix_cc {
        let base = prev
            .section_offsets
            .cache_control
            .min(curr.section_offsets.cache_control);
        let byte_offset =
            base + first_diff_byte(&prev.cache_controls_text, &curr.cache_controls_text);
        return PrefixDiffDiagnostic {
            cause: CAUSE_CACHE_CONTROL_MOVED.to_owned(),
            first_divergent_section: "cache_control".to_owned(),
            byte_offset,
            summary: format!(
                "cache_control diverged at byte {byte_offset} (breakpoint position or TTL changed)"
            ),
            redacted_snippet: build_redacted_snippet(
                &prev.cache_controls_text,
                &curr.cache_controls_text,
            ),
        };
    }

    // 6. Leading conversation turns (`messages[0..]`, `input[0..]`, `contents[0..]`)
    let common_len = prev.turns.len().min(curr.turns.len());
    for idx in 0..common_len {
        if prev.turns[idx].hash != curr.turns[idx].hash
            || prev.turns[idx].text != curr.turns[idx].text
        {
            let section = format!("{}[{idx}]", curr.turn_prefix_name);
            let prev_off = prev
                .section_offsets
                .turns
                .get(idx)
                .copied()
                .unwrap_or(prev.section_offsets.turns_end);
            let curr_off = curr
                .section_offsets
                .turns
                .get(idx)
                .copied()
                .unwrap_or(curr.section_offsets.turns_end);
            let base = prev_off.min(curr_off);
            let byte_offset = base + first_diff_byte(&prev.turns[idx].text, &curr.turns[idx].text);

            let head_evicted = idx == 0 && is_history_head_evicted(&prev.turns, &curr.turns);
            let (cause, reason) = if head_evicted {
                (CAUSE_HISTORY_HEAD_EVICTED, "leading history turn evicted")
            } else {
                (CAUSE_PREFIX_REWRITTEN, "leading turn content changed")
            };
            return PrefixDiffDiagnostic {
                cause: cause.to_owned(),
                first_divergent_section: section.clone(),
                byte_offset,
                summary: format!("{section} diverged at byte {byte_offset} ({reason})"),
                redacted_snippet: build_redacted_snippet(
                    &prev.turns[idx].text,
                    &curr.turns[idx].text,
                ),
            };
        }
    }

    // 7. Remaining `cache_control` breakpoints (e.g. moved on `messages[*]`)
    if prev.cache_controls != curr.cache_controls {
        let base = prev
            .section_offsets
            .cache_control
            .min(curr.section_offsets.cache_control);
        let byte_offset =
            base + first_diff_byte(&prev.cache_controls_text, &curr.cache_controls_text);
        return PrefixDiffDiagnostic {
            cause: CAUSE_CACHE_CONTROL_MOVED.to_owned(),
            first_divergent_section: "cache_control".to_owned(),
            byte_offset,
            summary: format!(
                "cache_control diverged at byte {byte_offset} (breakpoint position or TTL changed)"
            ),
            redacted_snippet: build_redacted_snippet(
                &prev.cache_controls_text,
                &curr.cache_controls_text,
            ),
        };
    }

    // 8. Truncated history (Turn N dropped trailing turns relative to Turn N-1)
    if curr.turns.len() < prev.turns.len() {
        let idx = curr.turns.len();
        let section = format!("{}[{idx}]", curr.turn_prefix_name);
        let byte_offset = curr.section_offsets.turns_end;
        return PrefixDiffDiagnostic {
            cause: CAUSE_PREFIX_REWRITTEN.to_owned(),
            first_divergent_section: section.clone(),
            byte_offset,
            summary: format!("{section} diverged at byte {byte_offset} (prefix history truncated)"),
            redacted_snippet: build_redacted_snippet(&prev.turns[idx].text, ""),
        };
    }

    // 9. Entire previous prefix is intact (e.g. normal multi-turn append + TTL expiry).
    cold_start_diagnostic()
}

fn is_same_tool_multiset(prev: &[NormalizedTool], curr: &[NormalizedTool]) -> bool {
    if prev.len() != curr.len() {
        return false;
    }
    let mut prev_hashes: Vec<[u8; 32]> = prev.iter().map(|t| t.hash).collect();
    let mut curr_hashes: Vec<[u8; 32]> = curr.iter().map(|t| t.hash).collect();
    prev_hashes.sort_unstable();
    curr_hashes.sort_unstable();
    prev_hashes == curr_hashes
}

fn is_history_head_evicted(prev: &[NormalizedTurn], curr: &[NormalizedTurn]) -> bool {
    if prev.len() < 2 || curr.is_empty() {
        return false;
    }
    // Direct sliding window eviction: new head matches a later prior turn.
    if prev[1..].iter().any(|p| p.hash == curr[0].hash) {
        return true;
    }
    // Head compaction/summarization: new head is a summary, followed by a
    // surviving later turn shifted to a strictly earlier index.
    for (curr_idx, c) in curr.iter().enumerate().skip(1) {
        if prev
            .iter()
            .enumerate()
            .any(|(prev_idx, p)| prev_idx > curr_idx && p.hash == c.hash)
        {
            return true;
        }
    }
    false
}

fn is_volatile_system_diff(prev: &str, curr: &str) -> bool {
    if prev.is_empty() || curr.is_empty() {
        return false;
    }
    let diff = TextDiff::from_lines(prev, curr);
    let mut changed_lines: Vec<&str> = Vec::new();
    let mut equal_lines = 0usize;
    let mut delete_lines = 0usize;
    let mut insert_lines = 0usize;

    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Equal => equal_lines += 1,
            ChangeTag::Delete => {
                delete_lines += 1;
                changed_lines.push(change.value());
            }
            ChangeTag::Insert => {
                insert_lines += 1;
                changed_lines.push(change.value());
            }
        }
    }

    if changed_lines.iter().any(|line| looks_volatile_line(line)) {
        return true;
    }

    // Small surgical edit inside a multi-line static prompt (e.g. active file
    // or workspace state line changing inside an otherwise identical prompt).
    let changed_pairs = delete_lines.max(insert_lines);
    equal_lines > 0 && changed_pairs <= 2 && diff.ratio() >= 0.6
}

fn looks_volatile_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    const VOLATILE_KEYWORDS: &[&str] = &[
        "timestamp",
        "current time",
        "current_time",
        "current date",
        "current_date",
        "date:",
        "time:",
        "now:",
        "utc",
        "request_id",
        "request id",
        "req_id",
        "trace_id",
        "session_id",
        "session id",
        "correlation_id",
        "nonce",
        "uuid",
        "turn:",
        "turn_id",
        "iteration:",
        "clock",
    ];
    if VOLATILE_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
        return true;
    }
    contains_iso_date_or_clock(line) || contains_uuid(line) || contains_epoch_seconds(line)
}

fn contains_iso_date_or_clock(s: &str) -> bool {
    let bytes = s.as_bytes();
    // YYYY-MM-DD
    if bytes.len() >= 10 {
        for w in bytes.windows(10) {
            if w[0..4].iter().all(u8::is_ascii_digit)
                && w[4] == b'-'
                && w[5..7].iter().all(u8::is_ascii_digit)
                && w[7] == b'-'
                && w[8..10].iter().all(u8::is_ascii_digit)
            {
                return true;
            }
        }
    }
    // HH:MM:SS
    if bytes.len() >= 8 {
        for w in bytes.windows(8) {
            if w[0..2].iter().all(u8::is_ascii_digit)
                && w[2] == b':'
                && w[3..5].iter().all(u8::is_ascii_digit)
                && w[5] == b':'
                && w[6..8].iter().all(u8::is_ascii_digit)
            {
                return true;
            }
        }
    }
    false
}

fn contains_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 36 {
        return false;
    }
    for w in bytes.windows(36) {
        if w[8] == b'-'
            && w[13] == b'-'
            && w[18] == b'-'
            && w[23] == b'-'
            && w[0..8].iter().all(u8::is_ascii_hexdigit)
            && w[9..13].iter().all(u8::is_ascii_hexdigit)
            && w[14..18].iter().all(u8::is_ascii_hexdigit)
            && w[19..23].iter().all(u8::is_ascii_hexdigit)
            && w[24..36].iter().all(u8::is_ascii_hexdigit)
        {
            return true;
        }
    }
    false
}

fn contains_epoch_seconds(s: &str) -> bool {
    for token in s.split(|c: char| !c.is_ascii_digit()) {
        if (token.len() == 10 || token.len() == 13)
            && (token.starts_with("16")
                || token.starts_with("17")
                || token.starts_with("18")
                || token.starts_with("19")
                || token.starts_with("20"))
        {
            return true;
        }
    }
    false
}

fn first_diff_byte(a: &str, b: &str) -> usize {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let min_len = ab.len().min(bb.len());
    for i in 0..min_len {
        if ab[i] != bb[i] {
            return i;
        }
    }
    min_len
}

/// Build a compact, redacted line-diff snippet using [`similar::TextDiff`].
///
/// Only rendered in the live HUD when `--show-prefix-diff` is explicitly set;
/// NEVER persisted to JSONL session logs.
#[must_use]
pub fn build_redacted_snippet(prev: &str, curr: &str) -> Option<String> {
    let diff = TextDiff::from_lines(prev, curr);
    let mut lines: Vec<String> = Vec::new();
    for change in diff.iter_all_changes() {
        let prefix = match change.tag() {
            ChangeTag::Delete => '-',
            ChangeTag::Insert => '+',
            ChangeTag::Equal => continue,
        };
        let cleaned = redact_snippet_line(change.value());
        if !cleaned.is_empty() {
            lines.push(format!("{prefix} {cleaned}"));
            if lines.len() >= MAX_SNIPPET_LINES {
                break;
            }
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

/// Redact secret-looking tokens, key=value credentials, long opaque strings,
/// and terminal control characters from a single diff line.
#[must_use]
pub fn redact_snippet_line(raw: &str) -> String {
    // Strip ANSI escape sequences and control chars so untrusted prompt text
    // can never inject escape codes into the operator's terminal HUD.
    let stripped = strip_ansi_and_controls(raw);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let mut out_words: Vec<String> = Vec::new();
    let mut redact_next = false;

    for word in trimmed.split_whitespace() {
        if redact_next {
            out_words.push("[REDACTED]".to_owned());
            redact_next = false;
            continue;
        }

        let lower = word.to_ascii_lowercase();
        if lower == "bearer" || lower == "basic" {
            out_words.push(word.to_owned());
            redact_next = true;
            continue;
        }

        if let Some(redacted_kv) = redact_sensitive_kv(word) {
            out_words.push(redacted_kv);
            continue;
        }

        if is_sensitive_label_token(&lower) {
            out_words.push(word.to_owned());
            redact_next = true;
            continue;
        }

        if looks_secret_or_long_opaque(word) {
            out_words.push("[REDACTED]".to_owned());
        } else {
            out_words.push(word.to_owned());
        }
    }

    let joined = out_words.join(" ");
    truncate_chars(&joined, MAX_SNIPPET_LINE_CHARS)
}

fn strip_ansi_and_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        if ch.is_control() {
            if matches!(ch, '\t' | '\n' | '\r') {
                out.push(' ');
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn is_sensitive_key_name(key: &str) -> bool {
    let cleaned = key
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .to_ascii_lowercase();
    matches!(
        cleaned.as_str(),
        "api_key"
            | "apikey"
            | "x-api-key"
            | "x-goog-api-key"
            | "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "auth_token"
            | "secret"
            | "client_secret"
            | "password"
            | "passwd"
            | "authorization"
            | "credential"
            | "credentials"
            | "private_key"
            | "cookie"
            | "access_key"
    )
}

fn is_sensitive_label_token(lower: &str) -> bool {
    if let Some(stem) = lower.strip_suffix(':') {
        is_sensitive_key_name(stem)
    } else {
        false
    }
}

fn redact_sensitive_kv(word: &str) -> Option<String> {
    for sep in ['=', ':'] {
        if let Some((k, v)) = word.split_once(sep) {
            if !v.is_empty() && is_sensitive_key_name(k) {
                return Some(format!("{k}{sep}[REDACTED]"));
            }
        }
    }
    None
}

fn looks_secret_or_long_opaque(word: &str) -> bool {
    let trimmed =
        word.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | '(' | ')' | ']'));
    const SECRET_PREFIXES: &[&str] = &[
        "sk-",
        "sk_",
        "pk_",
        "tt_live_",
        "tt_test_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "github_pat_",
        "aiza",
        "akia",
        "xoxb-",
        "xoxp-",
        "eyj",
    ];
    let lower = trimmed.to_ascii_lowercase();
    if SECRET_PREFIXES.iter().any(|p| lower.starts_with(p)) && trimmed.len() >= 10 {
        return true;
    }
    // Redact long unbroken opaque values (UUIDs, hashes, base64 blobs, long keys).
    if trimmed.len() >= 28
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '/' | '=' | '.'))
    {
        return true;
    }
    false
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_owned();
    }
    let keep = max_chars.saturating_sub(3);
    let prefix: String = s.chars().take(keep).collect();
    format!("{prefix}...")
}

fn cap_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn sha256_short_hex(bytes: &[u8]) -> String {
    let digest = sha256_bytes(bytes);
    hex::encode(&digest[..6])
}

fn opt_non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn push_cache_control(out: &mut Vec<CacheControlMark>, path: &str, val: &Value) {
    let Some(obj) = val.as_object() else {
        return;
    };
    let cc_type = obj
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("ephemeral")
        .to_owned();
    let ttl = obj
        .get("ttl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    out.push(CacheControlMark {
        path: path.to_owned(),
        cc_type,
        ttl,
    });
}

fn strip_cache_control_shallow(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut copy = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if k != "cache_control" {
                    copy.insert(k.clone(), v.clone());
                }
            }
            Value::Object(copy)
        }
        other => other.clone(),
    }
}

fn make_normalized_tool(name: String, val: &Value) -> NormalizedTool {
    let canonical = canonical_json(val);
    let hash = sha256_bytes(canonical.as_bytes());
    NormalizedTool {
        name,
        canonical,
        hash,
    }
}

fn make_normalized_turn(label: String, full_text: String) -> NormalizedTurn {
    let hash = sha256_bytes(full_text.as_bytes());
    let text = cap_utf8(&full_text, MAX_TURN_TEXT_BYTES);
    NormalizedTurn { label, text, hash }
}

fn normalize_content_block(block: &Value) -> String {
    if let Some(text) = block.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    canonical_json(block)
}

fn normalize_anthropic_message_content(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| {
                let stripped = strip_cache_control_shallow(b);
                normalize_content_block(&stripped)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => canonical_json(other),
    }
}

fn normalize_openai_content(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(normalize_content_block)
            .collect::<Vec<_>>()
            .join("\n"),
        other => canonical_json(other),
    }
}

fn normalize_openai_message(msg: &Value) -> String {
    if let Some(content) = msg.get("content") {
        let mut text = normalize_openai_content(content);
        if let Some(tool_calls) = msg.get("tool_calls") {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&canonical_json(tool_calls));
        }
        if let Some(tool_call_id) = msg.get("tool_call_id").and_then(Value::as_str) {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str("tool_call_id=");
            text.push_str(tool_call_id);
        }
        text
    } else {
        canonical_json(msg)
    }
}

fn normalize_gemini_content(val: &Value) -> String {
    if let Some(s) = val.as_str() {
        return s.to_owned();
    }
    if let Some(parts) = val.get("parts").and_then(Value::as_array) {
        return parts
            .iter()
            .map(|p| {
                if let Some(text) = p.get("text").and_then(Value::as_str) {
                    text.to_owned()
                } else {
                    canonical_json(p)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    canonical_json(val)
}

/// Produce deterministic, key-sorted JSON while collapsing large inline binary
/// payloads (base64 images/documents) to compact content hashes.
fn canonical_json(val: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(val, &mut out);
    out
}

fn write_canonical_json(val: &Value, out: &mut String) {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            if s.len() > 256 && looks_like_inline_binary(s) {
                let placeholder =
                    format!("[binary:{}B:{}]", s.len(), sha256_short_hex(s.as_bytes()));
                out.push_str(&serde_json::to_string(&placeholder).unwrap_or_default());
            } else {
                out.push_str(&serde_json::to_string(s).unwrap_or_default());
            }
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            out.push('{');
            for (idx, (k, v)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                if matches!(k, "data") && v.as_str().is_some_and(|s| s.len() > 256) {
                    let s = v.as_str().unwrap_or("");
                    let placeholder =
                        format!("[binary:{}B:{}]", s.len(), sha256_short_hex(s.as_bytes()));
                    out.push_str(&serde_json::to_string(&placeholder).unwrap_or_default());
                } else {
                    write_canonical_json(v, out);
                }
            }
            out.push('}');
        }
    }
}

fn looks_like_inline_binary(s: &str) -> bool {
    if s.starts_with("data:") && s.contains(";base64,") {
        return true;
    }
    !s.contains(' ')
        && !s.contains('\n')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn anthropic_tool_reordering_diagnosed_as_tools_reordered() {
        let mut tracker = PrefixTracker::new();
        let bucket = PrefixBucket::new(RouteKind::AnthropicMessages, "claude-sonnet-4-6", None);

        let tool_a = json!({
            "name": "read_file",
            "description": "Read a file from disk",
            "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } }
        });
        let tool_b = json!({
            "name": "run_tests",
            "description": "Execute test suite",
            "input_schema": { "type": "object", "properties": { "filter": { "type": "string" } } }
        });

        let body_1 = json!({
            "model": "claude-sonnet-4-6",
            "tools": [tool_a, tool_b],
            "system": "You are a coding assistant.",
            "messages": [{"role": "user", "content": "hi"}]
        })
        .to_string();

        let body_2 = json!({
            "model": "claude-sonnet-4-6",
            "tools": [tool_b, tool_a],
            "system": "You are a coding assistant.",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"},
                {"role": "user", "content": "next"}
            ]
        })
        .to_string();

        let snap_1 = extract_prefix_snapshot(RouteKind::AnthropicMessages, body_1.as_bytes())
            .expect("turn 1 snapshot");
        // Cold start write on turn 1 -> no miss diagnostic yet.
        assert_eq!(
            tracker.record_and_diagnose(bucket.clone(), snap_1, 0, 4_000),
            None
        );

        let snap_2 = extract_prefix_snapshot(RouteKind::AnthropicMessages, body_2.as_bytes())
            .expect("turn 2 snapshot");
        // Turn 2 finishes with thrash (200 read, 3800 write).
        let diag = tracker
            .record_and_diagnose(bucket, snap_2, 200, 3_800)
            .expect("thrash must produce diagnostic");

        assert_eq!(diag.cause, CAUSE_TOOLS_REORDERED);
        assert_eq!(diag.first_divergent_section, "tools");
        assert!(diag.byte_offset > 0);
        assert!(diag.summary.contains("tools diverged at byte"));
        assert!(diag.summary.contains("reordered"));
        // Value-free summary never leaks tool names or prompt text.
        assert!(!diag.summary.contains("read_file"));
        assert!(!diag.summary.contains("run_tests"));
        assert!(diag.redacted_snippet.is_some());
    }

    #[test]
    fn anthropic_tool_mutation_diagnosed_as_tools_mutated() {
        let mut tracker = PrefixTracker::new();
        let bucket = PrefixBucket::new(RouteKind::AnthropicMessages, "claude-sonnet-4-6", None);

        let body_1 = json!({
            "model": "claude-sonnet-4-6",
            "tools": [{"name": "read_file", "description": "Read v1"}],
            "system": "Static prompt",
            "messages": [{"role": "user", "content": "hi"}]
        })
        .to_string();
        let body_2 = json!({
            "model": "claude-sonnet-4-6",
            "tools": [{"name": "read_file", "description": "Read v2"}],
            "system": "Static prompt",
            "messages": [{"role": "user", "content": "hi"}]
        })
        .to_string();

        let snap_1 =
            extract_prefix_snapshot(RouteKind::AnthropicMessages, body_1.as_bytes()).unwrap();
        let snap_2 =
            extract_prefix_snapshot(RouteKind::AnthropicMessages, body_2.as_bytes()).unwrap();

        assert!(tracker
            .record_and_diagnose(bucket.clone(), snap_1, 0, 2_000)
            .is_none());
        // Unexpected zero-read write on turn 2.
        let diag = tracker
            .record_and_diagnose(bucket, snap_2, 0, 2_000)
            .expect("zero-read write after prior turn must diagnose");
        assert_eq!(diag.cause, CAUSE_TOOLS_MUTATED);
        assert_eq!(diag.first_divergent_section, "tools");
    }

    #[test]
    fn anthropic_volatile_system_timestamp_diagnosed_as_system_volatile_line() {
        let mut tracker = PrefixTracker::new();
        let bucket = PrefixBucket::new(RouteKind::AnthropicMessages, "claude-sonnet-4-6", None);

        let body_1 = json!({
            "model": "claude-sonnet-4-6",
            "system": [
                {
                    "type": "text",
                    "text": "You are a careful Rust engineer.\nCurrent time: 2026-12-18T10:00:00Z\nAlways write tests.",
                    "cache_control": { "type": "ephemeral", "ttl": "5m" }
                }
            ],
            "messages": [{"role": "user", "content": "fix bug"}]
        })
        .to_string();

        let body_2 = json!({
            "model": "claude-sonnet-4-6",
            "system": [
                {
                    "type": "text",
                    "text": "You are a careful Rust engineer.\nCurrent time: 2026-12-18T10:01:12Z\nAlways write tests.",
                    "cache_control": { "type": "ephemeral", "ttl": "5m" }
                }
            ],
            "messages": [
                {"role": "user", "content": "fix bug"},
                {"role": "assistant", "content": "working"},
                {"role": "user", "content": "continue"}
            ]
        })
        .to_string();

        let snap_1 =
            extract_prefix_snapshot(RouteKind::AnthropicMessages, body_1.as_bytes()).unwrap();
        let snap_2 =
            extract_prefix_snapshot(RouteKind::AnthropicMessages, body_2.as_bytes()).unwrap();

        assert!(tracker
            .record_and_diagnose(bucket.clone(), snap_1, 0, 3_000)
            .is_none());
        let diag = tracker
            .record_and_diagnose(bucket, snap_2, 0, 3_200)
            .expect("volatile system line must diagnose");

        assert_eq!(diag.cause, CAUSE_SYSTEM_VOLATILE_LINE);
        assert_eq!(diag.first_divergent_section, "system");
        assert!(diag.byte_offset > 0);
        assert!(diag.summary.contains("system diverged at byte"));
        assert!(diag.summary.contains("volatile line changed"));
        assert!(!diag.summary.contains("2026-12-18"));
        let snippet = diag.redacted_snippet.as_deref().unwrap();
        assert!(snippet.contains("- Current time: 2026-12-18T10:00:00Z"));
        assert!(snippet.contains("+ Current time: 2026-12-18T10:01:12Z"));
    }

    #[test]
    fn anthropic_moved_cache_control_breakpoint_and_ttl_change_diagnosed() {
        let mut tracker = PrefixTracker::new();
        let bucket = PrefixBucket::new(RouteKind::AnthropicMessages, "claude-opus-4-8", None);

        let body_1 = json!({
            "model": "claude-opus-4-8",
            "system": [
                {"type": "text", "text": "Block A", "cache_control": {"type": "ephemeral", "ttl": "5m"}},
                {"type": "text", "text": "Block B"}
            ],
            "messages": [{"role": "user", "content": "hello"}]
        })
        .to_string();
        let body_2 = json!({
            "model": "claude-opus-4-8",
            "system": [
                {"type": "text", "text": "Block A"},
                {"type": "text", "text": "Block B", "cache_control": {"type": "ephemeral", "ttl": "5m"}}
            ],
            "messages": [{"role": "user", "content": "hello"}]
        })
        .to_string();
        let body_3 = json!({
            "model": "claude-opus-4-8",
            "system": [
                {"type": "text", "text": "Block A"},
                {"type": "text", "text": "Block B", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
            ],
            "messages": [{"role": "user", "content": "hello"}]
        })
        .to_string();

        let s1 = extract_prefix_snapshot(RouteKind::AnthropicMessages, body_1.as_bytes()).unwrap();
        let s2 = extract_prefix_snapshot(RouteKind::AnthropicMessages, body_2.as_bytes()).unwrap();
        let s3 = extract_prefix_snapshot(RouteKind::AnthropicMessages, body_3.as_bytes()).unwrap();

        assert!(tracker
            .record_and_diagnose(bucket.clone(), s1, 0, 5_000)
            .is_none());

        let diag_moved = tracker
            .record_and_diagnose(bucket.clone(), s2, 500, 4_500)
            .expect("moved cache_control must diagnose");
        assert_eq!(diag_moved.cause, CAUSE_CACHE_CONTROL_MOVED);
        assert_eq!(diag_moved.first_divergent_section, "cache_control");

        let diag_ttl = tracker
            .record_and_diagnose(bucket, s3, 0, 5_000)
            .expect("changed TTL must diagnose");
        assert_eq!(diag_ttl.cause, CAUSE_CACHE_CONTROL_MOVED);
        assert_eq!(diag_ttl.first_divergent_section, "cache_control");
    }

    #[test]
    fn openai_prompt_cache_key_drift_diagnosed_without_cross_contaminating_unrelated_sessions() {
        let mut tracker = PrefixTracker::new();

        let body_1 = json!({
            "model": "gpt-5.4",
            "prompt_cache_key": "sess-turn-1",
            "instructions": "You are a coding assistant.",
            "input": [{"role": "user", "content": "list files"}]
        })
        .to_string();
        let body_2 = json!({
            "model": "gpt-5.4",
            "prompt_cache_key": "sess-turn-2",
            "instructions": "You are a coding assistant.",
            "input": [
                {"role": "user", "content": "list files"},
                {"role": "assistant", "content": "src/main.rs"},
                {"role": "user", "content": "open it"}
            ]
        })
        .to_string();
        let unrelated_body = json!({
            "model": "gpt-5.4",
            "prompt_cache_key": "other-agent-99",
            "instructions": "Completely different marketing copywriter persona.",
            "input": [{"role": "user", "content": "write a blog post"}]
        })
        .to_string();

        let s1 = extract_prefix_snapshot(RouteKind::OpenAiResponses, body_1.as_bytes()).unwrap();
        let b1 = PrefixBucket::new(
            RouteKind::OpenAiResponses,
            "gpt-5.4",
            s1.prompt_cache_key().map(str::to_owned),
        );
        assert!(tracker.record_and_diagnose(b1, s1, 4_000, 0).is_none());

        // Same conversation with rotated prompt_cache_key -> diagnosed even with
        // OpenAI's zero `cache_creation_tokens`!
        let s2 = extract_prefix_snapshot(RouteKind::OpenAiResponses, body_2.as_bytes()).unwrap();
        let b2 = PrefixBucket::new(
            RouteKind::OpenAiResponses,
            "gpt-5.4",
            s2.prompt_cache_key().map(str::to_owned),
        );
        let diag = tracker
            .record_and_diagnose(b2, s2, 0, 0)
            .expect("prompt_cache_key drift must diagnose");
        assert_eq!(diag.cause, CAUSE_PROMPT_CACHE_KEY_CHANGED);
        assert_eq!(diag.first_divergent_section, "prompt_cache_key");
        assert!(!diag.summary.contains("sess-turn-1"));
        assert!(!diag.summary.contains("sess-turn-2"));

        // Completely unrelated session with distinct prompt_cache_key must NOT
        // falsely trigger prompt_cache_key_changed.
        let s3 =
            extract_prefix_snapshot(RouteKind::OpenAiResponses, unrelated_body.as_bytes()).unwrap();
        let b3 = PrefixBucket::new(
            RouteKind::OpenAiResponses,
            "gpt-5.4",
            s3.prompt_cache_key().map(str::to_owned),
        );
        assert_eq!(tracker.record_and_diagnose(b3, s3, 0, 0), None);
    }

    #[test]
    fn openai_history_head_eviction_diagnosed_as_history_head_evicted() {
        let mut tracker = PrefixTracker::new();
        let bucket = PrefixBucket::new(
            RouteKind::OpenAiChatCompletions,
            "gpt-5.4",
            Some("stable-key".into()),
        );

        let body_1 = json!({
            "model": "gpt-5.4",
            "prompt_cache_key": "stable-key",
            "messages": [
                {"role": "system", "content": "Static system instructions."},
                {"role": "user", "content": "turn 0 question"},
                {"role": "assistant", "content": "turn 0 answer"},
                {"role": "user", "content": "turn 1 question"}
            ]
        })
        .to_string();

        // Turn 2 evicts the leading user/assistant pair (`turn 0`).
        let body_2 = json!({
            "model": "gpt-5.4",
            "prompt_cache_key": "stable-key",
            "messages": [
                {"role": "system", "content": "Static system instructions."},
                {"role": "user", "content": "turn 1 question"},
                {"role": "assistant", "content": "turn 1 answer"},
                {"role": "user", "content": "turn 2 question"}
            ]
        })
        .to_string();

        let s1 =
            extract_prefix_snapshot(RouteKind::OpenAiChatCompletions, body_1.as_bytes()).unwrap();
        let s2 =
            extract_prefix_snapshot(RouteKind::OpenAiChatCompletions, body_2.as_bytes()).unwrap();

        // Turn 1 had warm cache hit; Turn 2 drops to 0 cached reads.
        assert!(tracker
            .record_and_diagnose(bucket.clone(), s1, 8_000, 0)
            .is_none());
        let diag = tracker
            .record_and_diagnose(bucket, s2, 0, 0)
            .expect("history head eviction must diagnose");

        assert_eq!(diag.cause, CAUSE_HISTORY_HEAD_EVICTED);
        assert_eq!(diag.first_divergent_section, "messages[0]");
        assert!(diag.summary.contains("messages[0] diverged at byte"));
        assert!(diag.summary.contains("evicted"));
    }

    #[test]
    fn gemini_system_instruction_mutation_and_cached_content_and_tool_reorder() {
        let mut tracker = PrefixTracker::new();
        let bucket = PrefixBucket::new(RouteKind::GeminiGenerateContent, "gemini-3.5-flash", None);

        let body_1 = json!({
            "cachedContent": "cachedContents/abc123",
            "systemInstruction": { "parts": [{ "text": "You are a concise Rust tutor." }] },
            "tools": [{ "functionDeclarations": [
                {"name": "alpha", "description": "A"},
                {"name": "beta", "description": "B"}
            ]}],
            "contents": [{ "role": "user", "parts": [{ "text": "explain lifetimes" }] }]
        })
        .to_string();

        // Mutate systemInstruction completely.
        let body_2 = json!({
            "cachedContent": "cachedContents/abc123",
            "systemInstruction": { "parts": [{ "text": "You are a verbose Python data analyst." }] },
            "tools": [{ "functionDeclarations": [
                {"name": "alpha", "description": "A"},
                {"name": "beta", "description": "B"}
            ]}],
            "contents": [{ "role": "user", "parts": [{ "text": "explain lifetimes" }] }]
        })
        .to_string();

        let s1 =
            extract_prefix_snapshot(RouteKind::GeminiGenerateContent, body_1.as_bytes()).unwrap();
        let s2 =
            extract_prefix_snapshot(RouteKind::GeminiGenerateContent, body_2.as_bytes()).unwrap();

        assert!(tracker
            .record_and_diagnose(bucket.clone(), s1, 10_000, 0)
            .is_none());
        let diag = tracker
            .record_and_diagnose(bucket.clone(), s2, 0, 0)
            .expect("Gemini systemInstruction rewrite must diagnose");
        assert_eq!(diag.cause, CAUSE_PREFIX_REWRITTEN);
        assert_eq!(diag.first_divergent_section, "systemInstruction");

        // Reorder Gemini functionDeclarations after a warm turn.
        let body_3 = json!({
            "cachedContent": "cachedContents/abc123",
            "systemInstruction": { "parts": [{ "text": "You are a verbose Python data analyst." }] },
            "tools": [{ "functionDeclarations": [
                {"name": "beta", "description": "B"},
                {"name": "alpha", "description": "A"}
            ]}],
            "contents": [{ "role": "user", "parts": [{ "text": "explain lifetimes" }] }]
        })
        .to_string();
        let s2_warm =
            extract_prefix_snapshot(RouteKind::GeminiGenerateContent, body_2.as_bytes()).unwrap();
        let s3 =
            extract_prefix_snapshot(RouteKind::GeminiGenerateContent, body_3.as_bytes()).unwrap();
        assert!(tracker
            .record_and_diagnose(bucket.clone(), s2_warm, 10_000, 0)
            .is_none());
        let diag_tools = tracker
            .record_and_diagnose(bucket.clone(), s3, 0, 0)
            .expect("Gemini functionDeclarations reorder must diagnose");
        assert_eq!(diag_tools.cause, CAUSE_TOOLS_REORDERED);
        assert_eq!(diag_tools.first_divergent_section, "tools");

        // Change cachedContent handle.
        let body_4 = json!({
            "cachedContent": "cachedContents/xyz999",
            "systemInstruction": { "parts": [{ "text": "You are a verbose Python data analyst." }] },
            "contents": [{ "role": "user", "parts": [{ "text": "explain lifetimes" }] }]
        })
        .to_string();
        let s4 =
            extract_prefix_snapshot(RouteKind::GeminiGenerateContent, body_4.as_bytes()).unwrap();
        let diag_cc = tracker
            .record_and_diagnose(bucket, s4, 0, 0)
            .expect("Gemini cachedContent change must diagnose");
        assert_eq!(diag_cc.cause, CAUSE_PREFIX_REWRITTEN);
        assert_eq!(diag_cc.first_divergent_section, "cachedContent");
    }

    #[test]
    fn identical_prefix_append_on_ttl_expiry_reports_unknown_cold_start() {
        let mut tracker = PrefixTracker::new();
        let bucket = PrefixBucket::new(RouteKind::AnthropicMessages, "claude-sonnet-4-6", None);

        let body_1 = json!({
            "model": "claude-sonnet-4-6",
            "system": "Static instructions.",
            "messages": [{"role": "user", "content": "turn 1"}]
        })
        .to_string();
        let body_2 = json!({
            "model": "claude-sonnet-4-6",
            "system": "Static instructions.",
            "messages": [
                {"role": "user", "content": "turn 1"},
                {"role": "assistant", "content": "reply 1"},
                {"role": "user", "content": "turn 2"}
            ]
        })
        .to_string();

        let s1 = extract_prefix_snapshot(RouteKind::AnthropicMessages, body_1.as_bytes()).unwrap();
        let s2 = extract_prefix_snapshot(RouteKind::AnthropicMessages, body_2.as_bytes()).unwrap();

        assert!(tracker
            .record_and_diagnose(bucket.clone(), s1, 4_000, 0)
            .is_none());
        let diag = tracker
            .record_and_diagnose(bucket, s2, 0, 4_500)
            .expect("unexpected write on identical prefix must diagnose cold start");
        assert_eq!(diag.cause, CAUSE_UNKNOWN_COLD_START);
        assert_eq!(diag.first_divergent_section, "none");
        assert_eq!(diag.byte_offset, 0);
    }

    #[test]
    fn bounded_capacity_evicts_oldest_turns_and_malformed_json_fails_open() {
        assert!(extract_prefix_snapshot(RouteKind::AnthropicMessages, b"{not json").is_none());
        assert!(extract_prefix_snapshot(RouteKind::OpenAiResponses, b"[1,2,3]").is_none());
        assert!(extract_prefix_snapshot(RouteKind::GeminiGenerateContent, b"").is_none());

        let mut tracker = PrefixTracker::with_capacity(2);
        for i in 0..5 {
            let body = json!({
                "model": format!("model-{i}"),
                "system": "static",
                "messages": [{"role": "user", "content": "hi"}]
            })
            .to_string();
            let snap =
                extract_prefix_snapshot(RouteKind::AnthropicMessages, body.as_bytes()).unwrap();
            let bucket =
                PrefixBucket::new(RouteKind::AnthropicMessages, format!("model-{i}"), None);
            let _ = tracker.record_and_diagnose(bucket, snap, 1000, 0);
            assert!(tracker.len() <= 2);
        }
        assert_eq!(tracker.len(), 2);
    }

    #[test]
    fn redactor_strips_secrets_long_opaque_tokens_and_ansi_escapes() {
        let raw = "\x1b[31mAuthorization: Bearer sk-ant-api03-1234567890abcdef api_key=tt_live_secret999999999999 nonce=550e8400-e29b-41d4-a716-446655440000\x1b[0m";
        let cleaned = redact_snippet_line(raw);
        assert!(!cleaned.contains('\x1b'), "cleaned = {cleaned:?}");
        assert!(!cleaned.contains("sk-ant-api03"), "cleaned = {cleaned:?}");
        assert!(!cleaned.contains("tt_live_secret"), "cleaned = {cleaned:?}");
        assert!(!cleaned.contains("550e8400-e29b"), "cleaned = {cleaned:?}");
        assert!(cleaned.contains("[REDACTED]"), "cleaned = {cleaned:?}");
    }

    #[test]
    fn explain_miss_cause_covers_all_eight_causes_and_unknown_fallback() {
        use std::collections::BTreeSet;

        let all_causes = [
            CAUSE_TOOLS_REORDERED,
            CAUSE_TOOLS_MUTATED,
            CAUSE_SYSTEM_VOLATILE_LINE,
            CAUSE_CACHE_CONTROL_MOVED,
            CAUSE_PROMPT_CACHE_KEY_CHANGED,
            CAUSE_HISTORY_HEAD_EVICTED,
            CAUSE_PREFIX_REWRITTEN,
            CAUSE_UNKNOWN_COLD_START,
        ];

        let mut titles = BTreeSet::new();
        let mut explanations = BTreeSet::new();
        let mut fixes = BTreeSet::new();

        for cause in all_causes {
            let g = explain_miss_cause(cause);
            assert_eq!(g.code, cause);
            assert!(!g.title.trim().is_empty(), "{cause} missing title");
            assert!(
                !g.plain_english.trim().is_empty(),
                "{cause} missing plain_english"
            );
            assert!(
                !g.fix_action.trim().is_empty(),
                "{cause} missing fix_action"
            );
            // Zero prose em-dashes in plain-English copy.
            assert!(!g.title.contains('—'), "{cause} title contains em-dash");
            assert!(
                !g.plain_english.contains('—'),
                "{cause} plain_english contains em-dash"
            );
            assert!(
                !g.fix_action.contains('—'),
                "{cause} fix_action contains em-dash"
            );
            // Case-insensitive and whitespace-trimmed lookup resolves identically.
            assert_eq!(
                explain_miss_cause(&format!("  {}  ", cause.to_uppercase())),
                g
            );

            assert!(titles.insert(g.title), "duplicate title for {cause}");
            assert!(
                explanations.insert(g.plain_english),
                "duplicate plain_english for {cause}"
            );
            assert!(
                fixes.insert(g.fix_action),
                "duplicate fix_action for {cause}"
            );
        }

        assert_eq!(titles.len(), 8);
        assert_eq!(explanations.len(), 8);
        assert_eq!(fixes.len(), 8);

        // Verify key static inspect rule links.
        assert_eq!(
            explain_miss_cause(CAUSE_TOOLS_REORDERED).inspect_rule,
            Some("cache-non-deterministic-tools")
        );
        assert_eq!(
            explain_miss_cause(CAUSE_SYSTEM_VOLATILE_LINE).inspect_rule,
            Some("prompt-volatile-in-system-prompt")
        );
        assert_eq!(
            explain_miss_cause(CAUSE_PROMPT_CACHE_KEY_CHANGED).inspect_rule,
            Some("cache-openai-volatile-prompt-cache-key")
        );
        assert_eq!(
            explain_miss_cause(CAUSE_UNKNOWN_COLD_START).inspect_rule,
            None
        );

        // Unknown / custom cause returns a non-empty fallback without em-dashes.
        let fallback = explain_miss_cause("some_future_cause");
        assert_eq!(fallback.code, "unknown");
        assert!(!fallback.title.is_empty());
        assert!(!fallback.plain_english.is_empty());
        assert!(!fallback.fix_action.is_empty());
        assert!(!fallback.title.contains('—'));
        assert!(!fallback.plain_english.contains('—'));
        assert!(!fallback.fix_action.contains('—'));
        assert_eq!(fallback.inspect_rule, None);
    }
}
