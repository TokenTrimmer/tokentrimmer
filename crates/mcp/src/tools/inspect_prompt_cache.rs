//! `inspect_prompt_cache` — offline prompt-cache diagnostics & multi-turn
//! 5m vs 1h economics simulator.
//!
//! Analyzes a raw Anthropic `/v1/messages` or OpenAI `/v1/chat/completions`
//! payload (or structured `system` / `tools` / `user_message` fields) 100%
//! offline using `tt-tokenize` and `tt_shared::pricing::catalog()`:
//!
//! - Detects cache-busting issues (volatile system prefixes, unsorted tool
//!   names or JSON schema keys, Anthropic `> 4` breakpoint overflow, missing
//!   Anthropic `cache_control`, missing OpenAI `prompt_cache_key`, and prefixes
//!   below the model's minimum cacheable token threshold).
//! - Recommends optimal breakpoints (`tools[last]`, `system[last]`,
//!   `messages[last]`, or `prompt_cache_key`).
//! - Projects multi-turn input cost for no-cache, 5m cache, and 1h cache tiers
//!   using real `pricing.toml` rates (never fabricating rates for unknown
//!   models).

use std::fmt;

use async_trait::async_trait;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer as _, Serialize};
use serde_json::{json, Value};
use tt_shared::pricing::{catalog, CacheWriteTier, ModelPricing};

use crate::error::McpError;
use crate::protocol::ToolDef;
use crate::tools::Tool;

const DEFAULT_TURNS: u32 = 10;
const MIN_TURNS: u32 = 1;
const MAX_TURNS: u32 = 200;
const DEFAULT_AVG_TURN_GAP_MINUTES: f64 = 1.0;
const MIN_AVG_TURN_GAP_MINUTES: f64 = 0.0;
const MAX_AVG_TURN_GAP_MINUTES: f64 = 1440.0;

/// Read-only MCP tool: inspect a prompt payload for cache-busting patterns and
/// simulate multi-turn prompt-cache economics.
pub struct InspectPromptCacheTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    #[serde(default)]
    pub(crate) payload: Option<Value>,
    #[serde(default)]
    pub(crate) provider: Option<String>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) system: Option<String>,
    #[serde(default)]
    pub(crate) tools: Option<Value>,
    #[serde(default)]
    pub(crate) user_message: Option<String>,
    #[serde(default)]
    pub(crate) turns: Option<u32>,
    #[serde(default)]
    pub(crate) has_cache_control: Option<bool>,
    #[serde(default)]
    pub(crate) avg_turn_gap_minutes: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct InspectPromptCacheOutput {
    pub healthy: bool,
    pub provider: String,
    pub model: String,
    pub model_found: bool,
    pub tokens: CacheTokenBreakdown,
    pub findings: Vec<CacheFinding>,
    pub recommended_breakpoints: Vec<RecommendedBreakpoint>,
    pub turns: u32,
    pub cost_projection: CacheCostProjection,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheTokenBreakdown {
    pub system: u32,
    pub tools: u32,
    pub static_prefix: u32,
    pub dynamic_turn: u32,
    pub min_cacheable_threshold: u32,
    pub meets_threshold: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheFinding {
    pub id: String,
    pub severity: String,
    pub title: String,
    pub detail: String,
    pub fix: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecommendedBreakpoint {
    pub target: String,
    pub ttl: String,
    pub reason: String,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CacheCostProjection {
    pub no_cache_usd: f64,
    pub cache_5m_usd: f64,
    pub cache_1h_usd: f64,
    pub savings_5m_usd: f64,
    pub savings_5m_pct: f64,
    pub savings_1h_usd: f64,
    pub savings_1h_pct: f64,
    pub break_even_turns_5m: Option<u32>,
    pub break_even_turns_1h: Option<u32>,
    #[serde(default)]
    pub avg_turn_gap_minutes: f64,
    #[serde(default)]
    pub cache_5m_expirations: u32,
    #[serde(default)]
    pub cache_1h_expirations: u32,
    #[serde(default)]
    pub recommended_ttl: String,
    pub note: String,
}

struct ParsedPayload {
    has_anthropic_signal: bool,
    has_openai_signal: bool,
    model: Option<String>,
    system: Option<String>,
    system_cached_prefix: Option<String>,
    tools_val: Option<Value>,
    tools_raw_unsorted_keys: bool,
    user_message: Option<String>,
    total_breakpoints: usize,
    non_tool_breakpoints: usize,
    has_prompt_cache_key: bool,
}

fn normalize_provider(raw: &str) -> Result<&'static str, McpError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "anthropic" => Ok("anthropic"),
        "openai" => Ok("openai"),
        other => Err(McpError::InvalidParams(format!(
            "unsupported provider '{other}'; expected 'anthropic' or 'openai'"
        ))),
    }
}

fn detect_provider_from_model(model: &str) -> Option<&'static str> {
    let lower = model.trim().to_ascii_lowercase();
    let bare = lower
        .strip_prefix("anthropic/")
        .or_else(|| lower.strip_prefix("openai/"))
        .unwrap_or(&lower);
    if bare.starts_with("claude") {
        Some("anthropic")
    } else if bare.starts_with("gpt-")
        || bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
        || bare.starts_with("chatgpt-")
    {
        Some("openai")
    } else {
        None
    }
}

fn tools_provider_signals(tools_val: &Value) -> (bool, bool) {
    let Some(arr) = tools_val.as_array() else {
        return (false, false);
    };
    let looks_anthropic = arr
        .iter()
        .any(|t| t.get("input_schema").is_some() || t.get("cache_control").is_some());
    let looks_openai = arr.iter().any(|t| t.get("function").is_some());
    (looks_anthropic, looks_openai)
}

pub(crate) fn extract_text_from_slice(items: &[Value]) -> String {
    items
        .iter()
        .filter_map(|item| {
            if let Some(s) = item.as_str() {
                Some(s.to_string())
            } else if let Some(t) = item.get("text").and_then(Value::as_str) {
                Some(t.to_string())
            } else if let Some(c) = item.get("content") {
                let inner = extract_text_from_value(c);
                (!inner.is_empty()).then_some(inner)
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn extract_text_from_value(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(items) => extract_text_from_slice(items),
        Value::Object(obj) => obj
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// Extract text from an Anthropic `system` value up to and including the last
/// block carrying a non-null `cache_control` marker (or all blocks if none
/// have `cache_control`).
fn extract_cached_system_text(sys_val: &Value) -> String {
    if let Some(items) = sys_val.as_array() {
        let last_cc_idx = items
            .iter()
            .rposition(|item| count_cache_control_markers(item) > 0);
        let slice = match last_cc_idx {
            Some(idx) => &items[..=idx],
            None => items.as_slice(),
        };
        extract_text_from_slice(slice)
    } else {
        extract_text_from_value(sys_val)
    }
}

pub(crate) fn count_cache_control_markers(val: &Value) -> usize {
    match val {
        Value::Object(map) => {
            let here = usize::from(map.get("cache_control").is_some_and(|v| !v.is_null()));
            here + map.values().map(count_cache_control_markers).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(count_cache_control_markers).sum(),
        _ => 0,
    }
}

fn parse_payload(payload: Value) -> Result<ParsedPayload, McpError> {
    let (parsed, tools_raw_unsorted_keys) = match payload {
        Value::Object(map) => (Value::Object(map), false),
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(McpError::InvalidParams(
                    "payload JSON string must not be empty".into(),
                ));
            }
            let parsed: Value = serde_json::from_str(trimmed)
                .map_err(|e| McpError::InvalidParams(format!("invalid payload JSON: {e}")))?;
            if !parsed.is_object() {
                return Err(McpError::InvalidParams(
                    "payload must be a JSON object".into(),
                ));
            }
            let unsorted = raw_payload_tools_has_unsorted_keys(trimmed);
            (parsed, unsorted)
        }
        _ => {
            return Err(McpError::InvalidParams(
                "payload must be a JSON object or JSON string".into(),
            ));
        }
    };

    let obj = parsed
        .as_object()
        .expect("payload validated as JSON object");

    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let total_breakpoints = count_cache_control_markers(&parsed);
    let tools_val = obj.get("tools").filter(|v| !v.is_null()).cloned();
    let tool_breakpoints = tools_val
        .as_ref()
        .map(count_cache_control_markers)
        .unwrap_or(0);
    let non_tool_breakpoints = total_breakpoints.saturating_sub(tool_breakpoints);

    let has_anthropic_system = obj.contains_key("system");
    let has_prompt_cache_key = obj
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let has_openai_cache_key_field =
        obj.contains_key("prompt_cache_key") || obj.contains_key("prompt_cache_retention");
    let has_openai_system_msg = obj
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|msgs| {
            msgs.iter().any(|m| {
                matches!(
                    m.get("role").and_then(Value::as_str),
                    Some("system" | "developer")
                )
            })
        });
    let (tools_look_anthropic, tools_look_openai) = tools_val
        .as_ref()
        .map(tools_provider_signals)
        .unwrap_or((false, false));

    let has_anthropic_signal = has_anthropic_system
        || total_breakpoints > 0
        || tools_look_anthropic
        || obj.contains_key("anthropic_version");
    let has_openai_signal =
        has_openai_cache_key_field || has_openai_system_msg || tools_look_openai;

    // Extract system text (Anthropic top-level `system` or OpenAI `messages[role=system|developer]`).
    let mut system_parts: Vec<String> = Vec::new();
    let mut cached_system_parts: Vec<String> = Vec::new();
    if let Some(sys_val) = obj.get("system") {
        let s = extract_text_from_value(sys_val);
        if !s.is_empty() {
            system_parts.push(s);
        }
        let cached_s = extract_cached_system_text(sys_val);
        if !cached_s.is_empty() {
            cached_system_parts.push(cached_s);
        }
    }
    let mut non_system_parts: Vec<String> = Vec::new();
    if let Some(msgs) = obj.get("messages").and_then(Value::as_array) {
        for m in msgs {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("");
            let content_text = m
                .get("content")
                .map(extract_text_from_value)
                .unwrap_or_default();
            if matches!(role, "system" | "developer") {
                if !content_text.is_empty() {
                    system_parts.push(content_text.clone());
                    cached_system_parts.push(content_text);
                }
            } else if !content_text.is_empty() {
                non_system_parts.push(content_text);
            }
        }
    }

    let system = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n"))
    };
    let system_cached_prefix = if cached_system_parts.is_empty() {
        None
    } else {
        Some(cached_system_parts.join("\n"))
    };
    let user_message = if non_system_parts.is_empty() {
        None
    } else {
        Some(non_system_parts.join("\n"))
    };

    Ok(ParsedPayload {
        has_anthropic_signal,
        has_openai_signal,
        model,
        system,
        system_cached_prefix,
        tools_val,
        tools_raw_unsorted_keys,
        user_message,
        total_breakpoints,
        non_tool_breakpoints,
        has_prompt_cache_key,
    })
}

// ---------------------------------------------------------------------------
// Zero-copy raw JSON key-order checker (independent of serde_json BTreeMap)
// ---------------------------------------------------------------------------

struct AnyKeyOrderSeed<'a>(&'a mut bool);

impl<'de> DeserializeSeed<'de> for AnyKeyOrderSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: de::Deserializer<'de>,
    {
        deserializer.deserialize_any(AnyKeyOrderVisitor(self.0))
    }
}

struct AnyKeyOrderVisitor<'a>(&'a mut bool);

impl<'de> Visitor<'de> for AnyKeyOrderVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_string<E>(self, _: String) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_none<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq.next_element_seed(AnyKeyOrderSeed(self.0))?.is_some() {}
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut prev_key: Option<String> = None;
        while let Some(key) = map.next_key::<String>()? {
            if let Some(prev) = &prev_key {
                if prev.as_str() > key.as_str() {
                    *self.0 = true;
                }
            }
            prev_key = Some(key);
            map.next_value_seed(AnyKeyOrderSeed(self.0))?;
        }
        Ok(())
    }
}

fn json_has_unsorted_keys(raw_json: &str) -> bool {
    let mut unsorted = false;
    let mut de = serde_json::Deserializer::from_str(raw_json);
    let _ = AnyKeyOrderSeed(&mut unsorted).deserialize(&mut de);
    unsorted
}

struct RootToolsKeyOrderVisitor<'a>(&'a mut bool);

impl<'de> Visitor<'de> for RootToolsKeyOrderVisitor<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("root JSON object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        while let Some(key) = map.next_key::<String>()? {
            if key == "tools" {
                map.next_value_seed(AnyKeyOrderSeed(self.0))?;
            } else {
                let _ = map.next_value::<de::IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

pub(crate) fn raw_payload_tools_has_unsorted_keys(raw_payload_json: &str) -> bool {
    let mut unsorted = false;
    let mut de = serde_json::Deserializer::from_str(raw_payload_json);
    let _ = de.deserialize_map(RootToolsKeyOrderVisitor(&mut unsorted));
    unsorted
}

/// Returns `true` when `tools` contains tool definitions whose names
/// (`tool.name` or `tool.function.name`) are not in ascending sorted order.
fn tool_names_unsorted(tools_val: &Value) -> bool {
    let Some(arr) = tools_val.as_array() else {
        return false;
    };
    let names: Vec<&str> = arr
        .iter()
        .filter_map(|t| {
            t.get("name").and_then(Value::as_str).or_else(|| {
                t.get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
            })
        })
        .collect();
    names.windows(2).any(|w| w[0] > w[1])
}

// ---------------------------------------------------------------------------
// Volatile prefix detector (pure Rust, zero external regex dependency)
// ---------------------------------------------------------------------------

fn contains_iso_date_202x(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 10 {
        return false;
    }
    for i in 0..=b.len() - 10 {
        if &b[i..i + 3] == b"202"
            && b[i + 3].is_ascii_digit()
            && b[i + 4] == b'-'
            && b[i + 5].is_ascii_digit()
            && b[i + 6].is_ascii_digit()
            && b[i + 7] == b'-'
            && b[i + 8].is_ascii_digit()
            && b[i + 9].is_ascii_digit()
        {
            let before_ok = i == 0 || !b[i - 1].is_ascii_digit();
            let after_ok = i + 10 == b.len() || !b[i + 10].is_ascii_digit();
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

fn contains_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 36 {
        return false;
    }
    for i in 0..=b.len() - 36 {
        let seg = &b[i..i + 36];
        if seg[8] != b'-' || seg[13] != b'-' || seg[18] != b'-' || seg[23] != b'-' {
            continue;
        }
        let all_hex = seg
            .iter()
            .enumerate()
            .all(|(idx, &ch)| matches!(idx, 8 | 13 | 18 | 23) || ch.is_ascii_hexdigit());
        if !all_hex {
            continue;
        }
        let before_ok = i == 0 || !b[i - 1].is_ascii_hexdigit();
        let after_ok = i + 36 == b.len() || !b[i + 36].is_ascii_hexdigit();
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

pub(crate) fn detect_volatile_markers(text: &str) -> Vec<&'static str> {
    let mut hits = Vec::new();
    if contains_iso_date_202x(text) {
        hits.push("ISO date/timestamp (202x-xx-xx)");
    }
    if contains_uuid(text) {
        hits.push("UUID");
    }
    let lower = text.to_ascii_lowercase();
    for (needle, label) in [
        ("current_time", "current_time"),
        ("today is", "\"today is\""),
        ("request_id", "request_id"),
        ("session_id", "session_id"),
    ] {
        if lower.contains(needle) {
            hits.push(label);
        }
    }
    hits
}

// ---------------------------------------------------------------------------
// Pricing catalog lookup, thresholds, and multi-turn cost math
// ---------------------------------------------------------------------------

pub(crate) fn count_tokens(provider: &str, model: &str, text: &str) -> u32 {
    if text.trim().is_empty() {
        0
    } else {
        tt_tokenize::estimate_tokens_for_model(provider, model, text)
    }
}

/// Resolve a model's latest [`ModelPricing`] from the embedded catalog using
/// exact match first, then longest-prefix match for dated wire IDs
/// (e.g. `claude-sonnet-4-6-20260501`).
fn lookup_pricing(provider: &str, model: &str) -> Option<ModelPricing> {
    let cat = catalog();
    if let Some(p) = cat.latest(provider, model) {
        return Some(p);
    }
    cat.pairs()
        .into_iter()
        .filter(|(p, id)| p == provider && model.starts_with(id.as_str()))
        .max_by_key(|(_, id)| id.len())
        .and_then(|(_, id)| cat.latest(provider, &id))
}

fn resolve_min_cacheable_threshold(
    provider: &str,
    model: &str,
    pricing: Option<&ModelPricing>,
) -> u32 {
    if let Some(min) = pricing.and_then(|p| p.prompt_cache_min_tokens) {
        return min;
    }
    if provider == "openai" {
        return 1024;
    }
    let lower = model.to_ascii_lowercase();
    if lower.contains("opus-4-7")
        || lower.contains("opus-4.7")
        || lower.contains("opus-4-8")
        || lower.contains("opus-4.8")
        || lower.contains("opus-5")
        || lower.contains("haiku-4-5")
        || lower.contains("haiku-4.5")
        || lower.contains("haiku-5")
        || lower.contains("fable")
        || lower.contains("mythos")
    {
        4096
    } else if lower.contains("sonnet-4-6")
        || lower.contains("sonnet-4.6")
        || lower.contains("sonnet-5")
        || lower.contains("haiku")
    {
        2048
    } else if lower.contains("sonnet") || lower.contains("opus") {
        1024
    } else {
        4096
    }
}

fn break_even_turns(r_in: f64, r_write: f64, r_read: f64) -> Option<u32> {
    if r_in <= 0.0 || r_read >= r_in {
        return None;
    }
    // Minimum integer k >= 1 where r_write + (k - 1) * r_read < k * r_in.
    // Equivalent to k > (r_write - r_read) / (r_in - r_read).
    let ratio = (r_write - r_read) / (r_in - r_read);
    if !ratio.is_finite() {
        return None;
    }
    if ratio < 0.0 {
        return Some(1);
    }
    let k = (ratio + 1e-12).floor() as u32 + 1;
    Some(k.max(1))
}

#[allow(clippy::too_many_arguments)]
fn build_cost_projection(
    provider: &str,
    model: &str,
    pricing: Option<&ModelPricing>,
    static_prefix: u32,
    dynamic_turn: u32,
    min_cacheable_threshold: u32,
    meets_threshold: bool,
    turns: u32,
    avg_turn_gap_minutes: f64,
) -> CacheCostProjection {
    let Some(pricing) = pricing else {
        return CacheCostProjection {
            avg_turn_gap_minutes,
            recommended_ttl: "none".to_string(),
            note: format!(
                "Model '{model}' is not in the embedded pricing catalog; token counts and \
                 threshold ({min_cacheable_threshold} tokens) are estimated, but USD projection is unavailable."
            ),
            ..CacheCostProjection::default()
        };
    };

    let p = f64::from(static_prefix);
    let d = f64::from(dynamic_turn);
    let n = f64::from(turns);
    let r_in = pricing.input_per_million;
    let no_cache_usd = n * (p + d) * r_in / 1_000_000.0;

    let Some(r_read) = pricing.cached_input_per_million else {
        return CacheCostProjection {
            no_cache_usd,
            cache_5m_usd: no_cache_usd,
            cache_1h_usd: no_cache_usd,
            savings_5m_usd: 0.0,
            savings_5m_pct: 0.0,
            savings_1h_usd: 0.0,
            savings_1h_pct: 0.0,
            break_even_turns_5m: None,
            break_even_turns_1h: None,
            avg_turn_gap_minutes,
            cache_5m_expirations: 0,
            cache_1h_expirations: 0,
            recommended_ttl: "none".to_string(),
            note: format!(
                "Model '{model}' has no published cached-input read rate in pricing.toml \
                 (base input ${r_in:.3}/1M); simulated {turns}-turn input cost shown without cache discounts."
            ),
        };
    };

    if !meets_threshold || static_prefix == 0 {
        return CacheCostProjection {
            no_cache_usd,
            cache_5m_usd: no_cache_usd,
            cache_1h_usd: no_cache_usd,
            savings_5m_usd: 0.0,
            savings_5m_pct: 0.0,
            savings_1h_usd: 0.0,
            savings_1h_pct: 0.0,
            break_even_turns_5m: None,
            break_even_turns_1h: None,
            avg_turn_gap_minutes,
            cache_5m_expirations: 0,
            cache_1h_expirations: 0,
            recommended_ttl: "none".to_string(),
            note: format!(
                "Simulated {turns}-turn input math using {min_cacheable_threshold}-token minimum \
                 threshold for {model}: static prefix ({static_prefix} tokens) is below minimum, \
                 so provider prompt caching does not activate."
            ),
        };
    }

    let (r_write_5m, r_write_1h, tier_note) = if provider == "anthropic" {
        let w5 = pricing
            .cache_write_rate_per_million(CacheWriteTier::FiveMin)
            .unwrap_or(r_in * 1.25);
        let w1h = pricing
            .cache_write_rate_per_million(CacheWriteTier::OneHour)
            .unwrap_or(r_in * 2.0);
        (
            w5,
            w1h,
            format!(
                "Anthropic rates: base ${r_in:.3}/1M, 5m write ${w5:.3}/1M (1.25×), \
                 1h write ${w1h:.3}/1M (2.0×), cached read ${r_read:.3}/1M."
            ),
        )
    } else {
        // OpenAI automatic prompt caching has no cache-write surcharge on Turn 1.
        (
            r_in,
            r_in,
            format!(
                "OpenAI rates: base ${r_in:.3}/1M (no write surcharge), cached read ${r_read:.3}/1M \
                 (in_memory and 24h retention share the same read rate)."
            ),
        )
    };

    let subsequent_turns = turns.saturating_sub(1);
    let (cache_5m_expirations, cache_1h_expirations) = if provider == "anthropic" {
        (
            if avg_turn_gap_minutes >= 5.0 {
                subsequent_turns
            } else {
                0
            },
            if avg_turn_gap_minutes >= 60.0 {
                subsequent_turns
            } else {
                0
            },
        )
    } else {
        (
            if avg_turn_gap_minutes >= 10.0 {
                subsequent_turns
            } else {
                0
            },
            if avg_turn_gap_minutes >= 1440.0 {
                subsequent_turns
            } else {
                0
            },
        )
    };

    let writes_5m = 1u32.saturating_add(cache_5m_expirations);
    let hits_5m = turns.saturating_sub(writes_5m);
    let writes_1h = 1u32.saturating_add(cache_1h_expirations);
    let hits_1h = turns.saturating_sub(writes_1h);

    let cache_5m_usd =
        (f64::from(writes_5m) * p * r_write_5m + f64::from(hits_5m) * p * r_read + n * d * r_in)
            / 1_000_000.0;
    let cache_1h_usd =
        (f64::from(writes_1h) * p * r_write_1h + f64::from(hits_1h) * p * r_read + n * d * r_in)
            / 1_000_000.0;

    let savings_5m_usd = no_cache_usd - cache_5m_usd;
    let savings_1h_usd = no_cache_usd - cache_1h_usd;
    let savings_5m_pct = if no_cache_usd > 0.0 {
        savings_5m_usd / no_cache_usd * 100.0
    } else {
        0.0
    };
    let savings_1h_pct = if no_cache_usd > 0.0 {
        savings_1h_usd / no_cache_usd * 100.0
    } else {
        0.0
    };

    let break_even_turns_5m = break_even_turns(r_in, r_write_5m, r_read);
    let break_even_turns_1h = break_even_turns(r_in, r_write_1h, r_read);

    let recommended_ttl = if provider == "anthropic" {
        if cache_1h_usd < cache_5m_usd
            || (turns >= 6
                && (4.0..60.0).contains(&avg_turn_gap_minutes)
                && break_even_turns_1h.is_some())
        {
            "1h"
        } else {
            "5m"
        }
    } else if cache_1h_usd < cache_5m_usd || (10.0..1440.0).contains(&avg_turn_gap_minutes) {
        "24h"
    } else {
        "in_memory"
    }
    .to_string();

    let note = if cache_5m_expirations > 0 || cache_1h_expirations > 0 {
        if provider == "anthropic" {
            format!(
                "Simulated {turns}-turn input-only projection at {avg_turn_gap_minutes:.1}m avg turn gap \
                 (static prefix {static_prefix} tokens, threshold {min_cacheable_threshold}): \
                 5m TTL expires {cache_5m_expirations} time(s) ({writes_5m} writes, {hits_5m} hits); \
                 1h TTL expires {cache_1h_expirations} time(s) ({writes_1h} writes, {hits_1h} hits). \
                 Recommended TTL: {recommended_ttl}. {tier_note}"
            )
        } else {
            format!(
                "Simulated {turns}-turn input-only projection at {avg_turn_gap_minutes:.1}m avg turn gap \
                 (static prefix {static_prefix} tokens, threshold {min_cacheable_threshold}): \
                 in_memory retention expires {cache_5m_expirations} time(s) ({writes_5m} uncached writes, {hits_5m} hits); \
                 24h retention expires {cache_1h_expirations} time(s) ({writes_1h} uncached writes, {hits_1h} hits). \
                 Recommended retention: {recommended_ttl}. {tier_note}"
            )
        }
    } else {
        format!(
            "Simulated {turns}-turn input-only projection assuming static prefix ({static_prefix} tokens, \
             threshold {min_cacheable_threshold}) writes on turn 1 and hits cache on turns 2..{turns}. \
             {tier_note}"
        )
    };

    CacheCostProjection {
        no_cache_usd,
        cache_5m_usd,
        cache_1h_usd,
        savings_5m_usd,
        savings_5m_pct,
        savings_1h_usd,
        savings_1h_pct,
        break_even_turns_5m,
        break_even_turns_1h,
        avg_turn_gap_minutes,
        cache_5m_expirations,
        cache_1h_expirations,
        recommended_ttl,
        note,
    }
}

pub(crate) fn inspect_input(inp: Input) -> Result<InspectPromptCacheOutput, McpError> {
    let has_any_content = inp.payload.is_some()
        || inp.tools.is_some()
        || inp.system.as_deref().is_some_and(|s| !s.trim().is_empty())
        || inp
            .user_message
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    if !has_any_content {
        return Err(McpError::InvalidParams(
            "at least one of payload, system, tools, or user_message must be provided".into(),
        ));
    }

    let explicit_provider = match inp.provider.as_deref() {
        Some(raw) => Some(normalize_provider(raw)?),
        None => None,
    };

    let turns = match inp.turns {
        None => DEFAULT_TURNS,
        Some(t) if (MIN_TURNS..=MAX_TURNS).contains(&t) => t,
        Some(t) => {
            return Err(McpError::InvalidParams(format!(
                "turns must be an integer between {MIN_TURNS} and {MAX_TURNS} (got {t})"
            )));
        }
    };

    let avg_turn_gap_minutes = match inp.avg_turn_gap_minutes {
        None => DEFAULT_AVG_TURN_GAP_MINUTES,
        Some(gap)
            if gap.is_finite()
                && (MIN_AVG_TURN_GAP_MINUTES..=MAX_AVG_TURN_GAP_MINUTES).contains(&gap) =>
        {
            gap
        }
        Some(gap) => {
            return Err(McpError::InvalidParams(format!(
                "avg_turn_gap_minutes must be a finite number between {MIN_AVG_TURN_GAP_MINUTES} and {MAX_AVG_TURN_GAP_MINUTES} (got {gap})"
            )));
        }
    };

    let parsed_payload = match inp.payload {
        Some(p) => Some(parse_payload(p)?),
        None => None,
    };

    // Parse explicit `tools` if supplied (overrides payload.tools).
    let explicit_tools = match inp.tools {
        Some(Value::Array(arr)) => {
            let val = Value::Array(arr);
            let serialized = serde_json::to_string(&val).unwrap_or_default();
            let cc = count_cache_control_markers(&val);
            Some((serialized, val, false, cc))
        }
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(McpError::InvalidParams(
                    "tools JSON string must not be empty".into(),
                ));
            }
            let val: Value = serde_json::from_str(trimmed)
                .map_err(|e| McpError::InvalidParams(format!("invalid tools JSON: {e}")))?;
            if !val.is_array() {
                return Err(McpError::InvalidParams("tools must be a JSON array".into()));
            }
            let unsorted_keys = json_has_unsorted_keys(trimmed);
            let cc = count_cache_control_markers(&val);
            Some((trimmed.to_string(), val, unsorted_keys, cc))
        }
        Some(_) => {
            return Err(McpError::InvalidParams(
                "tools must be a JSON array or JSON string".into(),
            ));
        }
        None => None,
    };

    let candidate_model = inp
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| parsed_payload.as_ref().and_then(|p| p.model.clone()));

    let (explicit_tools_anthropic, explicit_tools_openai) = explicit_tools
        .as_ref()
        .map(|(_, v, _, _)| tools_provider_signals(v))
        .unwrap_or((false, false));

    let payload_anthropic = parsed_payload
        .as_ref()
        .is_some_and(|p| p.has_anthropic_signal);
    let payload_openai = parsed_payload.as_ref().is_some_and(|p| p.has_openai_signal);

    let provider = explicit_provider
        .or_else(|| {
            if payload_anthropic || explicit_tools_anthropic {
                Some("anthropic")
            } else if payload_openai || explicit_tools_openai {
                Some("openai")
            } else {
                candidate_model
                    .as_deref()
                    .and_then(detect_provider_from_model)
            }
        })
        .unwrap_or("anthropic")
        .to_string();

    let model = candidate_model.unwrap_or_else(|| {
        if provider == "openai" {
            "gpt-5.4".to_string()
        } else {
            "claude-sonnet-4-6".to_string()
        }
    });

    let explicit_system = inp
        .system
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let system_text = explicit_system
        .clone()
        .or_else(|| parsed_payload.as_ref().and_then(|p| p.system.clone()))
        .unwrap_or_default();
    let system_volatile_text = explicit_system
        .or_else(|| {
            parsed_payload
                .as_ref()
                .and_then(|p| p.system_cached_prefix.clone())
        })
        .unwrap_or_default();

    let user_text = inp
        .user_message
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| parsed_payload.as_ref().and_then(|p| p.user_message.clone()))
        .unwrap_or_default();

    let (tools_text, tools_val, tools_unsorted_keys, breakpoint_count) =
        if let Some((text, val, unsorted_keys, explicit_cc)) = explicit_tools {
            let base_cc = parsed_payload
                .as_ref()
                .map(|p| p.non_tool_breakpoints)
                .unwrap_or(0);
            (text, Some(val), unsorted_keys, base_cc + explicit_cc)
        } else if let Some(raw) = &parsed_payload {
            let (text, val) = match &raw.tools_val {
                Some(v) => (
                    serde_json::to_string(v).unwrap_or_default(),
                    Some(v.clone()),
                ),
                None => (String::new(), None),
            };
            (
                text,
                val,
                raw.tools_raw_unsorted_keys,
                raw.total_breakpoints,
            )
        } else {
            (String::new(), None, false, 0)
        };

    // Catalog lookup + threshold resolution.
    let pricing = lookup_pricing(&provider, &model);
    let model_found = pricing.is_some();
    let min_cacheable_threshold =
        resolve_min_cacheable_threshold(&provider, &model, pricing.as_ref());

    // Tokenize with tt-tokenize.
    let system_tokens = count_tokens(&provider, &model, &system_text);
    let tools_tokens = count_tokens(&provider, &model, &tools_text);
    let static_prefix = system_tokens.saturating_add(tools_tokens);
    let dynamic_turn = count_tokens(&provider, &model, &user_text);
    let meets_threshold = static_prefix >= min_cacheable_threshold;

    let tokens = CacheTokenBreakdown {
        system: system_tokens,
        tools: tools_tokens,
        static_prefix,
        dynamic_turn,
        min_cacheable_threshold,
        meets_threshold,
    };

    // -----------------------------------------------------------------------
    // Findings
    // -----------------------------------------------------------------------
    let mut findings: Vec<CacheFinding> = Vec::new();

    // 1. volatile-system-prefix (high)
    let volatile_hits = detect_volatile_markers(&system_volatile_text);
    if !volatile_hits.is_empty() {
        findings.push(CacheFinding {
            id: "volatile-system-prefix".to_string(),
            severity: "high".to_string(),
            title: "Volatile value detected inside system prompt prefix".to_string(),
            detail: format!(
                "Found volatile marker(s) ({}) inside the system prompt. Per-request values in \
                 the cached prefix invalidate exact-prefix matching on every turn.",
                volatile_hits.join(", ")
            ),
            fix: "Move timestamps, UUIDs, request_id, and session_id out of the static system \
                  prompt into the dynamic user turn or a trailing uncached system block."
                .to_string(),
        });
    }

    // 2. unsorted-tool-definitions (high)
    if let Some(val) = &tools_val {
        let unsorted_names = tool_names_unsorted(val);
        if unsorted_names || tools_unsorted_keys {
            let reason = match (unsorted_names, tools_unsorted_keys) {
                (true, true) => "both tool definitions and JSON schema object keys are unsorted",
                (true, false) => "tool definitions are not sorted ascending by tool name",
                (false, true) => {
                    "tool schema JSON object keys are not in sorted lexicographical order"
                }
                (false, false) => unreachable!(),
            };
            findings.push(CacheFinding {
                id: "unsorted-tool-definitions".to_string(),
                severity: "high".to_string(),
                title: "Tool definitions or schema keys are not canonically sorted".to_string(),
                detail: format!(
                    "Detected that {reason}. Non-deterministic tool or schema key ordering across \
                     workers or builds silently busts provider prefix caches."
                ),
                fix: "Sort tools stably in ascending order by name and recursively sort JSON \
                      schema object keys alphabetically (or run `tt-inspect --fix`)."
                    .to_string(),
            });
        }
    }

    // 3. anthropic-breakpoint-overflow (high)
    if provider == "anthropic" && breakpoint_count > 4 {
        findings.push(CacheFinding {
            id: "anthropic-breakpoint-overflow".to_string(),
            severity: "high".to_string(),
            title: "More than 4 Anthropic cache_control breakpoints".to_string(),
            detail: format!(
                "Payload contains {breakpoint_count} `cache_control` blocks, exceeding \
                 Anthropic's hard limit of 4 breakpoints per request (API rejects with HTTP 400)."
            ),
            fix: "Consolidate breakpoints to at most 4 strategic boundaries: tools[last], \
                  system[last], and up to 2 rolling conversation-history checkpoints."
                .to_string(),
        });
    }

    // 4. anthropic-missing-cache-control (medium)
    let has_cc = breakpoint_count > 0 || inp.has_cache_control == Some(true);
    if provider == "anthropic" && meets_threshold && !has_cc {
        findings.push(CacheFinding {
            id: "anthropic-missing-cache-control".to_string(),
            severity: "medium".to_string(),
            title: "Anthropic prefix qualifies for prompt caching but has no cache_control"
                .to_string(),
            detail: format!(
                "Static prefix (~{static_prefix} tokens) clears {model}'s \
                 {min_cacheable_threshold}-token minimum, but 0 `cache_control` blocks are \
                 configured. Anthropic never auto-caches without explicit breakpoints."
            ),
            fix:
                "Add `\"cache_control\": {\"type\": \"ephemeral\"}` (or `\"ttl\": \"1h\"` for \
                  long-lived sessions) to the last static system block and/or last tool definition."
                    .to_string(),
        });
    }

    // 5. openai-missing-prompt-cache-key (medium)
    if provider == "openai" && meets_threshold {
        if let Some(raw) = &parsed_payload {
            if !raw.has_prompt_cache_key {
                findings.push(CacheFinding {
                    id: "openai-missing-prompt-cache-key".to_string(),
                    severity: "medium".to_string(),
                    title: "OpenAI payload lacks prompt_cache_key for shard affinity".to_string(),
                    detail: format!(
                        "Static prefix (~{static_prefix} tokens) clears OpenAI's \
                         {min_cacheable_threshold}-token minimum, but the request omits \
                         `prompt_cache_key`, reducing cache-routing affinity across workers."
                    ),
                    fix: "Set a stable, tenant- or agent-scoped `prompt_cache_key` (and optional \
                          `prompt_cache_retention: \"24h\"`) so repeated turns route to the same \
                          warm cache shard."
                        .to_string(),
                });
            }
        }
    }

    // 6. below-min-cache-threshold (medium)
    if static_prefix > 0 && static_prefix < min_cacheable_threshold {
        findings.push(CacheFinding {
            id: "below-min-cache-threshold".to_string(),
            severity: "medium".to_string(),
            title: "Static prefix is below provider minimum cacheable threshold".to_string(),
            detail: format!(
                "Estimated static prefix ({static_prefix} tokens) is below {model}'s \
                 {min_cacheable_threshold}-token minimum; prompt caching will not activate."
            ),
            fix: format!(
                "Consolidate stable instructions, reference examples, or tool schemas into the \
                 static prefix until it reaches at least {min_cacheable_threshold} tokens, or \
                 skip cache breakpoints until the prefix grows."
            ),
        });
    }

    // Cost projection.
    let cost_projection = build_cost_projection(
        &provider,
        &model,
        pricing.as_ref(),
        static_prefix,
        dynamic_turn,
        min_cacheable_threshold,
        meets_threshold,
        turns,
        avg_turn_gap_minutes,
    );

    // Recommended breakpoints.
    let mut recommended_breakpoints = Vec::new();
    if provider == "anthropic" {
        let preferred_ttl = if cost_projection.recommended_ttl == "1h" {
            "1h"
        } else {
            "5m"
        };
        if tools_tokens > 0 {
            recommended_breakpoints.push(RecommendedBreakpoint {
                target: "tools[last]".to_string(),
                ttl: preferred_ttl.to_string(),
                reason: format!(
                    "Anchors ~{tools_tokens} tool-schema tokens at the start of the prefix so \
                     system or message edits do not invalidate tool caching."
                ),
            });
        }
        if system_tokens > 0 {
            recommended_breakpoints.push(RecommendedBreakpoint {
                target: "system[last]".to_string(),
                ttl: preferred_ttl.to_string(),
                reason: format!(
                    "Caches the ~{system_tokens}-token static system prompt (and preceding tools) \
                     at ~0.1× read rate on turns 2..{turns}."
                ),
            });
        }
        if turns >= 3 {
            recommended_breakpoints.push(RecommendedBreakpoint {
                target: "messages[last]".to_string(),
                ttl: "5m".to_string(),
                reason: "Rolling 5m breakpoint caches accumulated multi-turn conversation history \
                         without paying the 2.0× 1h write premium on rapidly changing turns."
                    .to_string(),
            });
        }
    } else if static_prefix > 0 {
        let preferred_ttl = match cost_projection.recommended_ttl.as_str() {
            "24h" => "24h",
            "in_memory" => "in_memory",
            _ => "in_memory / 24h",
        };
        recommended_breakpoints.push(RecommendedBreakpoint {
            target: "prompt_cache_key".to_string(),
            ttl: preferred_ttl.to_string(),
            reason: format!(
                "OpenAI caches static prefixes >= {min_cacheable_threshold} tokens automatically; \
                 set a stable `prompt_cache_key` (and optional `prompt_cache_retention: \"24h\"`) \
                 to improve shard routing consistency."
            ),
        });
    }

    let healthy = !findings.iter().any(|f| f.severity == "high") && meets_threshold;

    Ok(InspectPromptCacheOutput {
        healthy,
        provider,
        model,
        model_found,
        tokens,
        findings,
        recommended_breakpoints,
        turns,
        cost_projection,
    })
}

#[async_trait]
impl Tool for InspectPromptCacheTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "inspect_prompt_cache",
            description:
                "Inspect an Anthropic /v1/messages or OpenAI /v1/chat/completions payload \
                (or structured system/tools/user_message fields) offline for prompt-cache issues: \
                volatile system prefixes (timestamps, UUIDs, request/session IDs), unsorted tool \
                definitions or schema keys, Anthropic >4 breakpoint overflow, missing \
                cache_control / prompt_cache_key, and prefixes below the model's minimum cacheable \
                token threshold. Returns token breakdown, actionable findings, recommended \
                breakpoints, and 5m vs 1h multi-turn cost projections using the embedded pricing \
                catalog. 100% offline — no API keys or network calls required.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "payload": {
                        "type": ["object", "string"],
                        "description": "Raw Anthropic /v1/messages or OpenAI /v1/chat/completions request payload as a JSON object or JSON string. Passing a raw JSON string also checks nested tool-schema key ordering."
                    },
                    "provider": {
                        "type": "string",
                        "enum": ["anthropic", "openai"],
                        "description": "Optional provider override; auto-detected from payload keys or model prefix when omitted."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional model identifier (e.g. 'claude-sonnet-4-6', 'gpt-5.4')."
                    },
                    "system": {
                        "type": "string",
                        "description": "Optional system prompt text when passing structured fields instead of a raw payload."
                    },
                    "tools": {
                        "type": ["array", "string"],
                        "description": "Optional OpenAI or Anthropic tool definitions as a JSON array or raw JSON string."
                    },
                    "user_message": {
                        "type": "string",
                        "description": "Optional dynamic user turn text."
                    },
                    "turns": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "default": 10,
                        "description": "Number of conversation turns to project for 5m vs 1h prompt-cache savings (1..=200, default 10)."
                    },
                    "has_cache_control": {
                        "type": "boolean",
                        "description": "Optional flag indicating whether Anthropic cache_control breakpoints are already configured."
                    },
                    "avg_turn_gap_minutes": {
                        "type": "number",
                        "minimum": 0,
                        "maximum": 1440,
                        "default": 1.0,
                        "description": "Optional average elapsed minutes between consecutive turns (0..=1440, default 1.0). Simulates TTL expirations (Anthropic 5m vs 1h; OpenAI in_memory 10m vs 24h)."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, params: Value) -> Result<Value, McpError> {
        let inp: Input =
            serde_json::from_value(params).map_err(|e| McpError::InvalidParams(e.to_string()))?;
        let out = inspect_input(inp)?;
        serde_json::to_value(out)
            .map_err(|e| McpError::Internal(format!("serialize inspect_prompt_cache output: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{methods, JsonRpcRequest};
    use crate::Server;

    fn long_text(words: usize) -> String {
        "architecture specification guideline constraint ".repeat(words / 4 + 1)
    }

    #[test]
    fn schema_declares_object_with_additional_properties_false() {
        let def = InspectPromptCacheTool.def();
        assert_eq!(def.name, "inspect_prompt_cache");
        assert_eq!(def.input_schema["type"], "object");
        assert_eq!(def.input_schema["additionalProperties"], false);
        let props = def.input_schema["properties"].as_object().unwrap();
        for key in [
            "payload",
            "provider",
            "model",
            "system",
            "tools",
            "user_message",
            "turns",
            "has_cache_control",
            "avg_turn_gap_minutes",
        ] {
            assert!(props.contains_key(key), "schema missing property {key}");
        }
    }

    #[tokio::test]
    async fn detects_volatile_system_prefix_as_high_and_unhealthy() {
        let sys = format!(
            "You are a coding assistant. Today is 2026-12-18 and request_id=550e8400-e29b-41d4-a716-446655440000. {}",
            long_text(2500)
        );
        let out = InspectPromptCacheTool
            .call(json!({
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "system": sys,
                "has_cache_control": true,
                "turns": 10
            }))
            .await
            .unwrap();
        assert_eq!(out["healthy"], false);
        let findings = out["findings"].as_array().unwrap();
        let f = findings
            .iter()
            .find(|f| f["id"] == "volatile-system-prefix")
            .expect("volatile-system-prefix finding must fire");
        assert_eq!(f["severity"], "high");
        let detail = f["detail"].as_str().unwrap();
        assert!(detail.contains("ISO date/timestamp"), "{detail}");
        assert!(detail.contains("UUID"), "{detail}");
        assert!(detail.contains("request_id"), "{detail}");
    }

    #[tokio::test]
    async fn detects_unsorted_anthropic_and_openai_tool_names_and_raw_keys_as_high() {
        // 1. Unsorted Anthropic tool names (JSON array).
        let out_anth = InspectPromptCacheTool
            .call(json!({
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "system": long_text(2500),
                "has_cache_control": true,
                "tools": [
                    { "name": "zeta_tool", "input_schema": { "type": "object" } },
                    { "name": "alpha_tool", "input_schema": { "type": "object" } }
                ]
            }))
            .await
            .unwrap();
        assert_eq!(out_anth["healthy"], false);
        let f = out_anth["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "unsorted-tool-definitions")
            .expect("unsorted Anthropic tool names must fire");
        assert_eq!(f["severity"], "high");

        // 2. Unsorted OpenAI tool names (`tool.function.name`).
        let out_oai = InspectPromptCacheTool
            .call(json!({
                "payload": {
                    "model": "gpt-5.4",
                    "prompt_cache_key": "agent-v1",
                    "messages": [
                        { "role": "system", "content": long_text(1400) },
                        { "role": "user", "content": "hi" }
                    ],
                    "tools": [
                        { "type": "function", "function": { "name": "write_file", "parameters": {} } },
                        { "type": "function", "function": { "name": "read_file", "parameters": {} } }
                    ]
                }
            }))
            .await
            .unwrap();
        assert_eq!(out_oai["provider"], "openai");
        assert_eq!(out_oai["healthy"], false);
        let f_oai = out_oai["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "unsorted-tool-definitions")
            .expect("unsorted OpenAI tool names must fire");
        assert_eq!(f_oai["severity"], "high");

        // 3. Sorted tool names, but unsorted JSON keys inside raw JSON string `tools`.
        let raw_tools = r#"[
            {
                "description": "Lookup",
                "input_schema": { "type": "object", "properties": { "z": { "type": "string" }, "a": { "type": "string" } } },
                "name": "alpha_tool"
            }
        ]"#;
        let out_keys = InspectPromptCacheTool
            .call(json!({
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "system": long_text(2500),
                "tools": raw_tools,
                "has_cache_control": true
            }))
            .await
            .unwrap();
        assert_eq!(out_keys["healthy"], false);
        let f_keys = out_keys["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "unsorted-tool-definitions")
            .expect("unsorted JSON keys in raw tools string must fire");
        assert_eq!(f_keys["severity"], "high");

        // 4. Unsorted JSON keys nested inside `payload` raw JSON string.
        let raw_payload = format!(
            r#"{{
                "model": "claude-sonnet-4-6",
                "system": "{}",
                "tools": [
                    {{
                        "description": "Search",
                        "input_schema": {{ "z_key": 1, "a_key": 2 }},
                        "name": "alpha"
                    }}
                ],
                "messages": [{{"role": "user", "content": "hi"}}]
            }}"#,
            long_text(100)
        );
        let out_payload_keys = InspectPromptCacheTool
            .call(json!({ "payload": raw_payload }))
            .await
            .unwrap();
        assert!(out_payload_keys["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "unsorted-tool-definitions" && f["severity"] == "high"));
    }

    #[tokio::test]
    async fn detects_anthropic_breakpoint_overflow() {
        let out = InspectPromptCacheTool
            .call(json!({
                "payload": {
                    "model": "claude-sonnet-4-6",
                    "system": [
                        { "type": "text", "text": long_text(2500), "cache_control": { "type": "ephemeral" } }
                    ],
                    "tools": [
                        { "name": "t1", "input_schema": {}, "cache_control": { "type": "ephemeral" } },
                        { "name": "t2", "input_schema": {}, "cache_control": { "type": "ephemeral" } },
                        { "name": "t3", "input_schema": {}, "cache_control": { "type": "ephemeral" } },
                        { "name": "t4", "input_schema": {}, "cache_control": { "type": "ephemeral" } }
                    ],
                    "messages": [{ "role": "user", "content": "hello" }]
                }
            }))
            .await
            .unwrap();
        assert_eq!(out["healthy"], false);
        let f = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "anthropic-breakpoint-overflow")
            .expect("anthropic-breakpoint-overflow must fire for 5 blocks");
        assert_eq!(f["severity"], "high");
    }

    #[tokio::test]
    async fn detects_missing_anthropic_cache_control_above_threshold() {
        let out = InspectPromptCacheTool
            .call(json!({
                "payload": {
                    "model": "claude-sonnet-4-6",
                    "system": long_text(2500),
                    "messages": [{ "role": "user", "content": "hello" }]
                }
            }))
            .await
            .unwrap();
        assert_eq!(out["provider"], "anthropic");
        assert_eq!(out["tokens"]["meets_threshold"], true);
        let f = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "anthropic-missing-cache-control")
            .expect("anthropic-missing-cache-control must fire");
        assert_eq!(f["severity"], "medium");
        // No high findings and meets threshold -> healthy is still true per contract
        // (only high findings or below-threshold flip healthy=false).
        assert_eq!(out["healthy"], true);
    }

    #[tokio::test]
    async fn detects_missing_openai_prompt_cache_key_above_threshold() {
        let out = InspectPromptCacheTool
            .call(json!({
                "payload": {
                    "model": "gpt-5.4",
                    "messages": [
                        { "role": "developer", "content": long_text(1400) },
                        { "role": "user", "content": "summarize" }
                    ]
                }
            }))
            .await
            .unwrap();
        assert_eq!(out["provider"], "openai");
        assert_eq!(out["tokens"]["meets_threshold"], true);
        let f = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "openai-missing-prompt-cache-key")
            .expect("openai-missing-prompt-cache-key must fire");
        assert_eq!(f["severity"], "medium");
        // Must NOT fire Anthropic-only finding.
        assert!(!out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "anthropic-missing-cache-control"));
    }

    #[tokio::test]
    async fn clean_cached_anthropic_and_openai_payloads_report_healthy_and_positive_savings() {
        // Clean Anthropic payload (dated wire ID tests longest-prefix catalog match!).
        let anth = InspectPromptCacheTool
            .call(json!({
                "payload": {
                    "model": "claude-sonnet-4-6-20260501",
                    "system": [
                        {
                            "type": "text",
                            "text": long_text(2500),
                            "cache_control": { "type": "ephemeral", "ttl": "1h" }
                        }
                    ],
                    "tools": [
                        {
                            "name": "alpha_search",
                            "description": "Search docs",
                            "input_schema": { "properties": { "q": { "type": "string" } }, "type": "object" },
                            "cache_control": { "type": "ephemeral" }
                        },
                        {
                            "name": "beta_read",
                            "description": "Read file",
                            "input_schema": { "properties": { "path": { "type": "string" } }, "type": "object" }
                        }
                    ],
                    "messages": [{ "role": "user", "content": "Explain caching." }]
                },
                "turns": 10
            }))
            .await
            .unwrap();
        assert_eq!(anth["healthy"], true);
        assert_eq!(anth["provider"], "anthropic");
        assert_eq!(anth["model_found"], true);
        assert_eq!(anth["tokens"]["min_cacheable_threshold"], 2048);
        assert_eq!(anth["tokens"]["meets_threshold"], true);
        assert!(anth["tokens"]["system"].as_u64().unwrap() >= 2048);
        assert!(anth["tokens"]["tools"].as_u64().unwrap() > 0);
        assert!(anth["tokens"]["dynamic_turn"].as_u64().unwrap() > 0);
        assert!(
            anth["findings"].as_array().unwrap().is_empty(),
            "expected 0 findings, got {}",
            anth["findings"]
        );
        assert!(anth["cost_projection"]["savings_5m_usd"].as_f64().unwrap() > 0.0);
        assert!(anth["cost_projection"]["savings_1h_usd"].as_f64().unwrap() > 0.0);
        assert!(anth["cost_projection"]["savings_5m_pct"].as_f64().unwrap() > 50.0);
        assert!(anth["cost_projection"]["savings_1h_pct"].as_f64().unwrap() > 50.0);
        assert_eq!(anth["cost_projection"]["break_even_turns_5m"], 2);
        assert_eq!(anth["cost_projection"]["break_even_turns_1h"], 3);
        assert!(!anth["recommended_breakpoints"]
            .as_array()
            .unwrap()
            .is_empty());

        // Clean OpenAI payload.
        let oai = InspectPromptCacheTool
            .call(json!({
                "payload": {
                    "model": "gpt-5.4",
                    "prompt_cache_key": "coding-agent-v1",
                    "messages": [
                        { "role": "system", "content": long_text(1400) },
                        { "role": "user", "content": "Refactor this module." }
                    ]
                },
                "turns": 10
            }))
            .await
            .unwrap();
        assert_eq!(oai["healthy"], true);
        assert_eq!(oai["provider"], "openai");
        assert_eq!(oai["model_found"], true);
        assert_eq!(oai["tokens"]["min_cacheable_threshold"], 1024);
        assert_eq!(oai["tokens"]["meets_threshold"], true);
        assert!(
            oai["findings"].as_array().unwrap().is_empty(),
            "expected 0 findings, got {}",
            oai["findings"]
        );
        assert!(oai["cost_projection"]["savings_5m_usd"].as_f64().unwrap() > 0.0);
        assert_eq!(oai["cost_projection"]["break_even_turns_5m"], 2);
        assert_eq!(oai["cost_projection"]["break_even_turns_1h"], 2);
        assert!(oai["recommended_breakpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["target"] == "prompt_cache_key"));

        // Clean raw JSON string payload with canonically sorted tool keys.
        let raw_clean = format!(
            r#"{{
                "model": "claude-sonnet-4-6",
                "system": [
                    {{"cache_control": {{"type": "ephemeral"}}, "text": "{}", "type": "text"}}
                ],
                "tools": [
                    {{
                        "description": "Read a file",
                        "input_schema": {{"properties": {{"a_path": {{"type": "string"}}, "b_encoding": {{"type": "string"}}}}, "type": "object"}},
                        "name": "alpha_read"
                    }}
                ],
                "messages": [{{"role": "user", "content": "hi"}}]
            }}"#,
            long_text(2500)
        );
        let raw_out = InspectPromptCacheTool
            .call(json!({ "payload": raw_clean, "turns": 10 }))
            .await
            .unwrap();
        assert_eq!(raw_out["healthy"], true);
        assert!(
            raw_out["findings"].as_array().unwrap().is_empty(),
            "clean raw JSON string payload should have 0 findings, got {}",
            raw_out["findings"]
        );
    }

    #[tokio::test]
    async fn detects_below_min_cache_threshold_and_unknown_model_never_fabricates_rates() {
        let short = InspectPromptCacheTool
            .call(json!({
                "provider": "anthropic",
                "model": "claude-opus-4-8",
                "system": "Short system prompt.",
                "user_message": "Hi",
                "turns": 10
            }))
            .await
            .unwrap();
        assert_eq!(short["healthy"], false);
        assert_eq!(short["tokens"]["min_cacheable_threshold"], 4096);
        assert_eq!(short["tokens"]["meets_threshold"], false);
        assert!(short["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "below-min-cache-threshold"));
        assert_eq!(short["cost_projection"]["savings_5m_usd"], 0.0);
        assert!(short["cost_projection"]["break_even_turns_5m"].is_null());

        let unknown = InspectPromptCacheTool
            .call(json!({
                "provider": "anthropic",
                "model": "claude-future-unknown-99",
                "system": long_text(4500),
                "has_cache_control": true
            }))
            .await
            .unwrap();
        assert_eq!(unknown["model_found"], false);
        assert_eq!(unknown["cost_projection"]["no_cache_usd"], 0.0);
        assert!(unknown["cost_projection"]["break_even_turns_5m"].is_null());
        assert!(unknown["cost_projection"]["note"]
            .as_str()
            .unwrap()
            .contains("not in the embedded pricing catalog"));
    }

    #[tokio::test]
    async fn invalid_params_rejected() {
        for bad in [
            json!({}),
            json!({ "model": "claude-sonnet-4-6" }),
            json!({ "payload": "{not valid json" }),
            json!({ "payload": "[1, 2, 3]" }),
            json!({ "tools": "{not valid json" }),
            json!({ "tools": "{\"not\": \"an array\"}" }),
            json!({ "provider": "gemini", "system": "hello" }),
            json!({ "system": "hello", "turns": 0 }),
            json!({ "system": "hello", "turns": 201 }),
            json!({ "system": "hello", "unexpected_field": true }),
        ] {
            let err = InspectPromptCacheTool
                .call(bad.clone())
                .await
                .expect_err(&format!("expected InvalidParams for {bad}"));
            assert!(
                matches!(err, McpError::InvalidParams(_)),
                "expected InvalidParams for {bad}, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn dispatch_tools_list_and_call_end_to_end() {
        let mut server = Server::new();
        server.tools.register(Box::new(InspectPromptCacheTool));

        let list_resp = server
            .dispatch(JsonRpcRequest {
                jsonrpc: "2.0".into(),
                method: methods::TOOLS_LIST.into(),
                params: json!({}),
                id: Some(json!(1)),
            })
            .await;
        let list_val = serde_json::to_value(&list_resp).unwrap();
        let tools = list_val["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "inspect_prompt_cache");
        assert_eq!(tools[0]["inputSchema"]["additionalProperties"], false);

        let call_resp = server
            .dispatch(JsonRpcRequest {
                jsonrpc: "2.0".into(),
                method: methods::TOOLS_CALL.into(),
                params: json!({
                    "name": "inspect_prompt_cache",
                    "arguments": {
                        "model": "gpt-5.4",
                        "system": long_text(1400),
                        "user_message": "hello",
                        "turns": 5
                    }
                }),
                id: Some(json!(2)),
            })
            .await;
        let call_val = serde_json::to_value(&call_resp).unwrap();
        assert!(call_val["error"].is_null(), "unexpected error: {call_val}");
        assert_eq!(call_val["result"]["provider"], "openai");
        assert_eq!(call_val["result"]["healthy"], true);
        assert_eq!(call_val["result"]["turns"], 5);
    }

    #[tokio::test]
    async fn turn_gap_15m_crossover_recommends_1h_for_anthropic_and_24h_for_openai() {
        // Anthropic 15m gap across 10 turns: 5m expires 9 times, 1h stays warm (0 expirations).
        let anth = InspectPromptCacheTool
            .call(json!({
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "system": long_text(2500),
                "user_message": "Next turn.",
                "has_cache_control": true,
                "turns": 10,
                "avg_turn_gap_minutes": 15.0
            }))
            .await
            .unwrap();
        let aproj = &anth["cost_projection"];
        assert_eq!(aproj["avg_turn_gap_minutes"], 15.0);
        assert_eq!(aproj["cache_5m_expirations"], 9);
        assert_eq!(aproj["cache_1h_expirations"], 0);
        assert!(
            aproj["cache_1h_usd"].as_f64().unwrap() < aproj["cache_5m_usd"].as_f64().unwrap(),
            "Anthropic 1h must beat 5m at 15m turn gap: {aproj}"
        );
        assert_eq!(aproj["recommended_ttl"], "1h");
        assert!(aproj["note"]
            .as_str()
            .unwrap()
            .contains("expires 9 time(s)"));
        assert!(anth["recommended_breakpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["target"] == "system[last]" && b["ttl"] == "1h"));

        // OpenAI 15m gap across 10 turns: in_memory expires 9 times, 24h stays warm (0 expirations).
        let oai = InspectPromptCacheTool
            .call(json!({
                "provider": "openai",
                "model": "gpt-5.4",
                "system": long_text(1400),
                "user_message": "Next turn.",
                "turns": 10,
                "avg_turn_gap_minutes": 15.0
            }))
            .await
            .unwrap();
        let oproj = &oai["cost_projection"];
        assert_eq!(oproj["avg_turn_gap_minutes"], 15.0);
        assert_eq!(oproj["cache_5m_expirations"], 9);
        assert_eq!(oproj["cache_1h_expirations"], 0);
        assert!(
            oproj["cache_1h_usd"].as_f64().unwrap() < oproj["cache_5m_usd"].as_f64().unwrap(),
            "OpenAI 24h must beat in_memory at 15m turn gap: {oproj}"
        );
        assert_eq!(oproj["recommended_ttl"], "24h");
        assert!(oproj["note"]
            .as_str()
            .unwrap()
            .contains("in_memory retention expires 9 time(s)"));
        assert!(oai["recommended_breakpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["target"] == "prompt_cache_key" && b["ttl"] == "24h"));
    }

    #[tokio::test]
    async fn omitted_turn_gap_preserves_backward_compatible_zero_expiry_math() {
        let anth = InspectPromptCacheTool
            .call(json!({
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "system": long_text(2500),
                "user_message": "Hello.",
                "has_cache_control": true,
                "turns": 10
            }))
            .await
            .unwrap();
        let aproj = &anth["cost_projection"];
        assert_eq!(aproj["avg_turn_gap_minutes"], 1.0);
        assert_eq!(aproj["cache_5m_expirations"], 0);
        assert_eq!(aproj["cache_1h_expirations"], 0);
        assert_eq!(aproj["recommended_ttl"], "5m");
        assert!(aproj["cache_5m_usd"].as_f64().unwrap() < aproj["cache_1h_usd"].as_f64().unwrap());

        let oai = InspectPromptCacheTool
            .call(json!({
                "provider": "openai",
                "model": "gpt-5.4",
                "system": long_text(1400),
                "user_message": "Hello.",
                "turns": 10
            }))
            .await
            .unwrap();
        let oproj = &oai["cost_projection"];
        assert_eq!(oproj["avg_turn_gap_minutes"], 1.0);
        assert_eq!(oproj["cache_5m_expirations"], 0);
        assert_eq!(oproj["cache_1h_expirations"], 0);
        assert_eq!(oproj["recommended_ttl"], "in_memory");
        assert!(
            (oproj["cache_5m_usd"].as_f64().unwrap() - oproj["cache_1h_usd"].as_f64().unwrap())
                .abs()
                < 1e-12
        );
    }

    #[tokio::test]
    async fn invalid_avg_turn_gap_minutes_rejected() {
        for bad in [
            json!({ "system": "hello", "avg_turn_gap_minutes": -0.1 }),
            json!({ "system": "hello", "avg_turn_gap_minutes": 1440.1 }),
            json!({ "system": "hello", "avg_turn_gap_minutes": "fast" }),
        ] {
            let err = InspectPromptCacheTool
                .call(bad.clone())
                .await
                .expect_err(&format!("expected InvalidParams for {bad}"));
            assert!(
                matches!(err, McpError::InvalidParams(_)),
                "expected InvalidParams for {bad}, got {err:?}"
            );
        }

        // Non-finite floats rejected directly in `inspect_input`.
        for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = inspect_input(Input {
                payload: None,
                provider: Some("anthropic".to_string()),
                model: None,
                system: Some("hello".to_string()),
                tools: None,
                user_message: None,
                turns: None,
                has_cache_control: None,
                avg_turn_gap_minutes: Some(non_finite),
            })
            .expect_err("non-finite avg_turn_gap_minutes must fail");
            assert!(matches!(err, McpError::InvalidParams(_)));
        }
    }

    #[tokio::test]
    async fn anthropic_trailing_uncached_system_block_excluded_from_volatile_check() {
        let sys = long_text(2500);
        let clean = InspectPromptCacheTool
            .call(json!({
                "payload": {
                    "model": "claude-sonnet-4-6",
                    "system": [
                        {
                            "type": "text",
                            "text": sys,
                            "cache_control": { "type": "ephemeral" }
                        },
                        {
                            "type": "text",
                            "text": "Today is 2026-12-18 and request_id=550e8400-e29b-41d4-a716-446655440000."
                        }
                    ],
                    "messages": [{ "role": "user", "content": "Hello." }]
                }
            }))
            .await
            .unwrap();
        assert_eq!(clean["healthy"], true);
        assert!(
            !clean["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["id"] == "volatile-system-prefix"),
            "trailing uncached system block after cache_control must not fire volatile-system-prefix: {}",
            clean["findings"]
        );

        let dirty = InspectPromptCacheTool
            .call(json!({
                "payload": {
                    "model": "claude-sonnet-4-6",
                    "system": [
                        {
                            "type": "text",
                            "text": "Today is 2026-12-18."
                        },
                        {
                            "type": "text",
                            "text": sys,
                            "cache_control": { "type": "ephemeral" }
                        }
                    ],
                    "messages": [{ "role": "user", "content": "Hello." }]
                }
            }))
            .await
            .unwrap();
        assert_eq!(dirty["healthy"], false);
        assert!(dirty["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "volatile-system-prefix"));
    }
}
