//! Prompt-cache inspector for `tt-preview-wasm`.
//!
//! Analyzes a raw Anthropic/OpenAI payload (or structured fields) completely
//! client-side: tokenizes system/tools/dynamic turn with `tt-tokenize`, detects
//! common cache-busting and breakpoint misconfigurations, recommends optimal
//! breakpoints, and simulates multi-turn 5m vs 1h prompt-cache economics using
//! the embedded `pricing.toml` catalog.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer as _, Serialize};
use serde_json::Value;

use crate::{catalog, Rate};

#[derive(Debug, Deserialize)]
pub(crate) struct InspectPromptCacheInput {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub system: Option<String>,
    #[serde(default)]
    pub tools_json: Option<String>,
    #[serde(default)]
    pub user_message: Option<String>,
    #[serde(default)]
    pub raw_payload_json: Option<String>,
    #[serde(default)]
    pub turns: Option<u32>,
    #[serde(default)]
    pub has_cache_control: Option<bool>,
    #[serde(default)]
    pub avg_turn_gap_minutes: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct InspectPromptCacheOutput {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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
pub(crate) struct CacheTokenBreakdown {
    pub system: u32,
    pub tools: u32,
    pub static_prefix: u32,
    pub dynamic_turn: u32,
    pub min_cacheable_threshold: u32,
    pub meets_threshold: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CacheFinding {
    pub id: String,
    pub severity: String,
    pub title: String,
    pub detail: String,
    pub fix: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RecommendedBreakpoint {
    pub target: String,
    pub ttl: String,
    pub reason: String,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct CacheCostProjection {
    pub no_cache_usd: f64,
    pub cache_5m_usd: f64,
    pub cache_1h_usd: f64,
    pub savings_5m_usd: f64,
    /// Percentage savings (0..100; may be negative on 1-turn writes where the write surcharge exceeds reads).
    pub savings_5m_pct: f64,
    pub savings_1h_usd: f64,
    /// Percentage savings (0..100; may be negative before break-even turns).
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

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct AppliedCacheFix {
    pub id: String,
    pub summary: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct FixPromptCacheOutput {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub fixed_payload_json: String,
    pub applied_fixes: Vec<AppliedCacheFix>,
    pub before_findings: Vec<CacheFinding>,
    pub after_findings: Vec<CacheFinding>,
    pub before_projection: CacheCostProjection,
    pub after_projection: CacheCostProjection,
}

fn error_output(msg: String) -> InspectPromptCacheOutput {
    InspectPromptCacheOutput {
        ok: false,
        error: Some(msg),
        provider: "anthropic".to_string(),
        model: String::new(),
        model_found: false,
        tokens: CacheTokenBreakdown::default(),
        findings: Vec::new(),
        recommended_breakpoints: Vec::new(),
        turns: 10,
        cost_projection: CacheCostProjection::default(),
    }
}

fn count_tokens(provider: &str, model: &str, text: &str) -> u32 {
    if text.trim().is_empty() {
        0
    } else {
        tt_tokenize::estimate_tokens_for_model(provider, model, text)
    }
}

fn normalize_provider(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "anthropic" => Some("anthropic"),
        "openai" => Some("openai"),
        _ => None,
    }
}

struct ParsedRawPayload {
    detected_provider: Option<&'static str>,
    model: Option<String>,
    system: Option<String>,
    /// Static/cached portion of system text used for volatile-prefix scanning:
    /// for Anthropic `system` arrays containing `cache_control`, only blocks up
    /// to and including the last `cache_control` block are included (trailing
    /// uncached blocks after the breakpoint are excluded).
    system_cached_prefix: Option<String>,
    tools_val: Option<Value>,
    tools_raw_unsorted_keys: bool,
    user_message: Option<String>,
    breakpoint_count: usize,
    tools_has_cache_control: bool,
}

fn extract_text_from_slice(items: &[Value]) -> String {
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

fn extract_text_from_value(val: &Value) -> String {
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
/// block that carries a non-null `cache_control` marker (or all blocks if none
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

fn count_cache_control_markers(val: &Value) -> usize {
    match val {
        Value::Object(map) => {
            let here = usize::from(map.get("cache_control").is_some_and(|v| !v.is_null()));
            here + map.values().map(count_cache_control_markers).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(count_cache_control_markers).sum(),
        _ => 0,
    }
}

fn parse_raw_payload(raw_json: &str) -> Result<ParsedRawPayload, String> {
    let parsed: Value =
        serde_json::from_str(raw_json).map_err(|e| format!("invalid raw_payload_json: {e}"))?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| "raw_payload_json must be a JSON object".to_string())?;

    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let breakpoint_count = count_cache_control_markers(&parsed);

    let has_anthropic_system = obj.contains_key("system");
    let has_openai_cache_key =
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
    let tools_look_anthropic = obj
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools
                .iter()
                .any(|t| t.get("input_schema").is_some() || t.get("cache_control").is_some())
        });
    let tools_look_openai = obj
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| tools.iter().any(|t| t.get("function").is_some()));

    let model_lower = model.as_deref().unwrap_or("").to_ascii_lowercase();
    let detected_provider = if has_anthropic_system
        || breakpoint_count > 0
        || tools_look_anthropic
        || obj.contains_key("anthropic_version")
        || model_lower.starts_with("claude")
    {
        Some("anthropic")
    } else if has_openai_cache_key
        || has_openai_system_msg
        || tools_look_openai
        || model_lower.starts_with("gpt-")
        || model_lower.starts_with("o1")
        || model_lower.starts_with("o3")
        || model_lower.starts_with("o4")
        || model_lower.starts_with("chatgpt-")
    {
        Some("openai")
    } else {
        None
    };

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

    let tools_val = obj.get("tools").filter(|v| !v.is_null()).cloned();
    let tools_has_cache_control = tools_val
        .as_ref()
        .map(|v| count_cache_control_markers(v) > 0)
        .unwrap_or(false);
    let tools_raw_unsorted_keys = raw_payload_tools_has_unsorted_keys(raw_json);

    Ok(ParsedRawPayload {
        detected_provider,
        model,
        system,
        system_cached_prefix,
        tools_val,
        tools_raw_unsorted_keys,
        user_message,
        breakpoint_count,
        tools_has_cache_control,
    })
}

// ---------------------------------------------------------------------------
// Zero-copy raw JSON key-order checker (works regardless of serde_json preserve_order)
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

/// Returns `true` if any JSON object inside `raw_json` has keys out of
/// lexicographical order. Independent of `serde_json`'s `preserve_order` flag.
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

/// Returns `true` if any JSON object nested inside the top-level `"tools"`
/// field of `raw_payload_json` has unsorted keys.
fn raw_payload_tools_has_unsorted_keys(raw_payload_json: &str) -> bool {
    let mut unsorted = false;
    let mut de = serde_json::Deserializer::from_str(raw_payload_json);
    let _ = de.deserialize_map(RootToolsKeyOrderVisitor(&mut unsorted));
    unsorted
}

/// Returns `true` when the `tools` JSON array contains tool definitions whose
/// names (`tool.name` or `tool.function.name`) are not in ascending sorted order.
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
// Volatile prefix detector (pure Rust, zero regex crate overhead in WASM)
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

fn detect_volatile_markers(text: &str) -> Vec<&'static str> {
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
// Catalog rate & threshold resolution
// ---------------------------------------------------------------------------

fn lookup_rate(provider: &str, model: &str) -> Option<Rate> {
    let cat = catalog();
    // 1. Exact (provider, model) match.
    if let Some((rate, _)) = cat.rates.get(&(provider.to_string(), model.to_string())) {
        return Some(*rate);
    }
    // 2. Longest prefix match for dated wire ids (e.g. `claude-sonnet-4-6-20260101`).
    cat.rates
        .iter()
        .filter(|((p, id), _)| p == provider && model.starts_with(id.as_str()))
        .max_by_key(|((_, id), _)| id.len())
        .map(|(_, (rate, _))| *rate)
}

fn resolve_min_cacheable_threshold(provider: &str, model: &str, rate: Option<Rate>) -> u32 {
    if let Some(min) = rate.and_then(|r| r.prompt_cache_min_tokens) {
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

fn resolve_avg_turn_gap_minutes(raw: Option<f64>) -> f64 {
    match raw {
        Some(v) if v.is_finite() && v > 0.0 => v.clamp(0.0, 1440.0),
        _ => 1.0,
    }
}

// ---------------------------------------------------------------------------
// Main pure inspector entry point
// ---------------------------------------------------------------------------

pub(crate) fn inspect_prompt_cache_impl(input_json: &str) -> InspectPromptCacheOutput {
    let input: InspectPromptCacheInput = match serde_json::from_str(input_json) {
        Ok(v) => v,
        Err(e) => return error_output(format!("invalid input JSON: {e}")),
    };
    inspect_prompt_cache_parsed(input)
}

fn inspect_prompt_cache_parsed(input: InspectPromptCacheInput) -> InspectPromptCacheOutput {
    let raw_parsed = match input
        .raw_payload_json
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match parse_raw_payload(raw) {
            Ok(p) => Some(p),
            Err(e) => return error_output(e),
        },
        None => None,
    };

    // Resolve provider (explicit valid provider wins; empty/missing falls back to detected shape).
    let provider = input
        .provider
        .as_deref()
        .and_then(normalize_provider)
        .or_else(|| raw_parsed.as_ref().and_then(|p| p.detected_provider))
        .unwrap_or("anthropic")
        .to_string();

    // Resolve model (non-empty explicit input wins; empty falls back to raw payload).
    let model = input
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| raw_parsed.as_ref().and_then(|p| p.model.clone()))
        .unwrap_or_else(|| {
            if provider == "openai" {
                "gpt-5.5".to_string()
            } else {
                "claude-sonnet-4-6".to_string()
            }
        });

    let explicit_system = input
        .system
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let system_text = explicit_system
        .clone()
        .or_else(|| raw_parsed.as_ref().and_then(|p| p.system.clone()))
        .unwrap_or_default();
    let system_volatile_text = explicit_system
        .or_else(|| {
            raw_parsed
                .as_ref()
                .and_then(|p| p.system_cached_prefix.clone())
        })
        .unwrap_or_default();

    let user_text = input
        .user_message
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| raw_parsed.as_ref().and_then(|p| p.user_message.clone()))
        .unwrap_or_default();

    // Resolve tools: explicit `tools_json` overrides raw payload `tools`.
    let explicit_tools_str = input
        .tools_json
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (tools_text, tools_val, tools_unsorted_keys, tools_has_cc, extra_tool_breakpoints) =
        if let Some(raw_tools) = explicit_tools_str {
            let val: Value = match serde_json::from_str(raw_tools) {
                Ok(v) => v,
                Err(e) => return error_output(format!("invalid tools_json: {e}")),
            };
            let unsorted_keys = json_has_unsorted_keys(raw_tools);
            let tool_cc_count = count_cache_control_markers(&val);
            (
                raw_tools.to_string(),
                Some(val),
                unsorted_keys,
                tool_cc_count > 0,
                tool_cc_count,
            )
        } else if let Some(raw) = &raw_parsed {
            if let Some(val) = &raw.tools_val {
                let serialized = serde_json::to_string(val).unwrap_or_default();
                (
                    serialized,
                    Some(val.clone()),
                    raw.tools_raw_unsorted_keys,
                    raw.tools_has_cache_control,
                    0,
                )
            } else {
                (String::new(), None, false, false, 0)
            }
        } else {
            (String::new(), None, false, false, 0)
        };

    let raw_breakpoint_count = raw_parsed
        .as_ref()
        .map(|p| p.breakpoint_count)
        .unwrap_or(0)
        .max(extra_tool_breakpoints);
    let has_cache_control = raw_breakpoint_count > 0 || input.has_cache_control.unwrap_or(false);

    let turns = input.turns.unwrap_or(10).clamp(1, 100);
    let avg_turn_gap_minutes = resolve_avg_turn_gap_minutes(input.avg_turn_gap_minutes);

    // Pricing + min threshold lookup.
    let rate = lookup_rate(&provider, &model);
    let model_found = rate.is_some();
    let min_cacheable_threshold = resolve_min_cacheable_threshold(&provider, &model, rate);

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

    // 1. volatile_prefix_timestamp
    let mut volatile_hits = detect_volatile_markers(&system_volatile_text);
    for hit in detect_volatile_markers(&tools_text) {
        if !volatile_hits.contains(&hit) {
            volatile_hits.push(hit);
        }
    }
    if !volatile_hits.is_empty() {
        findings.push(CacheFinding {
            id: "volatile_prefix_timestamp".to_string(),
            severity: "high".to_string(),
            title: "Volatile value detected inside static prefix".to_string(),
            detail: format!(
                "Found volatile marker(s) ({}) inside system prompt or tool definitions. \
                 Per-request values in the cached prefix invalidate exact-prefix matching on every turn.",
                volatile_hits.join(", ")
            ),
            fix: "Move timestamps, UUIDs, request_id, and session_id into the dynamic user turn \
                  or into a trailing uncached system block after your cache_control breakpoint."
                .to_string(),
        });
    }

    // 2. non_canonical_tool_keys
    if let Some(val) = &tools_val {
        let unsorted_names = tool_names_unsorted(val);
        if tools_unsorted_keys || unsorted_names {
            let reason = match (unsorted_names, tools_unsorted_keys) {
                (true, true) => "both tool definitions and JSON schema object keys are unsorted",
                (true, false) => "tool definitions are not sorted by tool name",
                (false, true) => {
                    "tool schema JSON object keys are not in sorted lexicographical order"
                }
                (false, false) => unreachable!(),
            };
            findings.push(CacheFinding {
                id: "non_canonical_tool_keys".to_string(),
                severity: "medium".to_string(),
                title: "Non-canonical tool definition ordering".to_string(),
                detail: format!(
                    "Detected that {reason}. Non-deterministic key or tool ordering across builds \
                     or workers silently busts provider prefix caches."
                ),
                fix: "Sort tools stably by name and recursively sort JSON Schema object keys \
                      alphabetically (or send header `X-TokenTrimmer-Canonicalize-Tools: 1` through the gateway)."
                    .to_string(),
            });
        }
    }

    // 3. uncached_tools (Anthropic >= 500 tool tokens and no cache_control on tools)
    if provider == "anthropic" && tools_tokens >= 500 && !tools_has_cc {
        findings.push(CacheFinding {
            id: "uncached_tools".to_string(),
            severity: "high".to_string(),
            title: "Large tool definitions lack a cache_control breakpoint".to_string(),
            detail: format!(
                "Tool schemas account for ~{tools_tokens} tokens with no `cache_control` marker \
                 on the tools array, causing repeated full-price re-billing on every turn."
            ),
            fix: "Attach `\"cache_control\": {\"type\": \"ephemeral\"}` (or `\"ttl\": \"1h\"` for \
                  long-lived agent loops) to the final tool in the `tools` array."
                .to_string(),
        });
    }

    // 4. missing_cache_control (Anthropic meeting min threshold with !has_cache_control)
    if provider == "anthropic" && meets_threshold && !has_cache_control {
        findings.push(CacheFinding {
            id: "missing_cache_control".to_string(),
            severity: "high".to_string(),
            title: "Anthropic prefix qualifies for prompt caching but has no cache_control".to_string(),
            detail: format!(
                "Static prefix (~{static_prefix} tokens) clears {model}'s {min_cacheable_threshold}-token \
                 minimum, but no `cache_control` breakpoint is configured. Anthropic never auto-caches."
            ),
            fix: "Add `\"cache_control\": {\"type\": \"ephemeral\"}` to the last static system block \
                  (and last tool definition if tools are present) to cut cached input reads by ~90%."
                .to_string(),
        });
    }

    // 5. too_many_breakpoints (raw Anthropic payload containing > 4 cache_control blocks)
    if provider == "anthropic" && raw_breakpoint_count > 4 {
        findings.push(CacheFinding {
            id: "too_many_breakpoints".to_string(),
            severity: "high".to_string(),
            title: "More than 4 Anthropic cache_control breakpoints".to_string(),
            detail: format!(
                "Payload contains {raw_breakpoint_count} `cache_control` blocks, exceeding \
                 Anthropic's hard limit of 4 breakpoints per request (API will reject with HTTP 400)."
            ),
            fix: "Consolidate breakpoints to at most 4 strategic boundaries: tools[last], \
                  system[last], and up to 2 rolling conversation-history checkpoints."
                .to_string(),
        });
    }

    // 6. below_min_threshold
    if !meets_threshold {
        findings.push(CacheFinding {
            id: "below_min_threshold".to_string(),
            severity: "medium".to_string(),
            title: "Static prefix is below provider minimum cacheable threshold".to_string(),
            detail: format!(
                "Estimated static prefix ({static_prefix} tokens) is below {model}'s \
                 {min_cacheable_threshold}-token minimum; breakpoints below the threshold are ignored."
            ),
            fix: format!(
                "Move stable instructions, few-shot examples, or static tool schemas into the \
                 prefix until it reaches at least {min_cacheable_threshold} tokens, or skip \
                 manual breakpoints until the prefix grows."
            ),
        });
    }

    // -----------------------------------------------------------------------
    // Cost projection across `turns`
    // -----------------------------------------------------------------------
    let cost_projection = build_cost_projection(
        &provider,
        &model,
        rate,
        static_prefix,
        dynamic_turn,
        min_cacheable_threshold,
        meets_threshold,
        turns,
        avg_turn_gap_minutes,
    );

    // -----------------------------------------------------------------------
    // Recommended breakpoints
    // -----------------------------------------------------------------------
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

    InspectPromptCacheOutput {
        ok: true,
        error: None,
        provider,
        model,
        model_found,
        tokens,
        findings,
        recommended_breakpoints,
        turns,
        cost_projection,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_cost_projection(
    provider: &str,
    model: &str,
    rate: Option<Rate>,
    static_prefix: u32,
    dynamic_turn: u32,
    min_cacheable_threshold: u32,
    meets_threshold: bool,
    turns: u32,
    avg_turn_gap_minutes: f64,
) -> CacheCostProjection {
    let Some(rate) = rate else {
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
    let r_in = rate.input_per_million;
    let no_cache_usd = n * (p + d) * r_in / 1_000_000.0;

    let Some(r_read) = rate.cached_input_per_million else {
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
        let w5 = rate.cache_write_per_million.unwrap_or(r_in * 1.25);
        let w1h = r_in * 2.0;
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

// ---------------------------------------------------------------------------
// Deterministic pure-Rust payload autofix (`fix_prompt_cache_payload`)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct FixPromptCacheWrapper {
    raw_payload_json: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    turns: Option<u32>,
    #[serde(default)]
    avg_turn_gap_minutes: Option<f64>,
}

fn fix_error_output(msg: String) -> FixPromptCacheOutput {
    FixPromptCacheOutput {
        ok: false,
        error: Some(msg),
        fixed_payload_json: String::new(),
        applied_fixes: Vec::new(),
        before_findings: Vec::new(),
        after_findings: Vec::new(),
        before_projection: CacheCostProjection::default(),
        after_projection: CacheCostProjection::default(),
    }
}

/// Recursively rebuild all JSON objects in lexicographically sorted key order
/// via `BTreeMap`, so canonical key order holds regardless of `serde_json`'s
/// `preserve_order` feature.
fn canonicalize_json_value(val: Value) -> Value {
    match val {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> = map
                .into_iter()
                .map(|(k, v)| (k, canonicalize_json_value(v)))
                .collect();
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(canonicalize_json_value).collect())
        }
        other => other,
    }
}

fn extract_tool_name(tool: &Value) -> Option<&str> {
    tool.get("name").and_then(Value::as_str).or_else(|| {
        tool.get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
    })
}

fn anthropic_cache_control(avg_turn_gap_minutes: f64) -> Value {
    let mut map = serde_json::Map::new();
    if avg_turn_gap_minutes >= 5.0 {
        map.insert("ttl".to_string(), Value::String("1h".to_string()));
    }
    map.insert("type".to_string(), Value::String("ephemeral".to_string()));
    Value::Object(map)
}

fn partition_volatile_lines(text: &str) -> (Vec<String>, Vec<String>) {
    let mut static_lines = Vec::new();
    let mut volatile_lines = Vec::new();
    for line in text.lines() {
        if detect_volatile_markers(line).is_empty() {
            static_lines.push(line.to_string());
        } else {
            volatile_lines.push(line.to_string());
        }
    }
    (static_lines, volatile_lines)
}

fn join_trimmed_lines(lines: &[String]) -> String {
    let start = lines.iter().position(|l| !l.trim().is_empty());
    let end = lines.iter().rposition(|l| !l.trim().is_empty());
    match (start, end) {
        (Some(s), Some(e)) => lines[s..=e].join("\n"),
        _ => String::new(),
    }
}

fn make_text_block(text: String, cache_control: Option<Value>) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(cc) = cache_control {
        map.insert("cache_control".to_string(), cc);
    }
    map.insert("text".to_string(), Value::String(text));
    map.insert("type".to_string(), Value::String("text".to_string()));
    Value::Object(map)
}

fn insert_runtime_context_message(
    root_obj: &mut serde_json::Map<String, Value>,
    volatile_text: &str,
) {
    let mut msg = serde_json::Map::new();
    msg.insert(
        "content".to_string(),
        Value::String(format!("Runtime context:\n{volatile_text}")),
    );
    msg.insert("role".to_string(), Value::String("user".to_string()));
    let runtime_msg = Value::Object(msg);

    let messages = root_obj
        .entry("messages".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(arr) = messages.as_array_mut() {
        if let Some(user_idx) = arr
            .iter()
            .position(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        {
            arr.insert(user_idx, runtime_msg);
        } else {
            arr.push(runtime_msg);
        }
    } else {
        *messages = Value::Array(vec![runtime_msg]);
    }
}

fn collect_top_level_order(obj: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut keys = Vec::with_capacity(obj.len());
    for preferred in ["tools", "system", "messages"] {
        if obj.contains_key(preferred) {
            keys.push(preferred.to_string());
        }
    }
    let mut rest: Vec<String> = obj
        .keys()
        .filter(|k| !matches!(k.as_str(), "tools" | "system" | "messages"))
        .cloned()
        .collect();
    rest.sort();
    keys.extend(rest);
    keys
}

fn strip_breakpoints_in_value(val: &mut Value, idx: &mut usize, total: usize) {
    match val {
        Value::Object(map) => {
            if map.get("cache_control").is_some_and(|v| !v.is_null()) {
                let keep = *idx < 2 || *idx >= total - 2;
                *idx += 1;
                if !keep {
                    map.remove("cache_control");
                }
            }
            let mut child_keys: Vec<String> = map.keys().cloned().collect();
            child_keys.sort();
            for k in child_keys {
                if k == "cache_control" {
                    continue;
                }
                if let Some(child) = map.get_mut(&k) {
                    strip_breakpoints_in_value(child, idx, total);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                strip_breakpoints_in_value(item, idx, total);
            }
        }
        _ => {}
    }
}

fn trim_anthropic_breakpoints(root_obj: &mut serde_json::Map<String, Value>) -> Option<usize> {
    let total = usize::from(root_obj.get("cache_control").is_some_and(|v| !v.is_null()))
        + root_obj
            .values()
            .map(count_cache_control_markers)
            .sum::<usize>();
    if total <= 4 {
        return None;
    }
    let mut idx = 0usize;
    let keys = collect_top_level_order(root_obj);
    for k in keys {
        if k == "cache_control" {
            if root_obj.get("cache_control").is_some_and(|v| !v.is_null()) {
                let keep = idx < 2 || idx >= total - 2;
                idx += 1;
                if !keep {
                    root_obj.remove("cache_control");
                }
            }
            continue;
        }
        if let Some(child) = root_obj.get_mut(&k) {
            strip_breakpoints_in_value(child, &mut idx, total);
        }
    }
    Some(total)
}

fn sanitize_model_slug(model: &str) -> String {
    let mut out = String::with_capacity(model.len());
    let mut prev_dash = false;
    for ch in model.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "openai".to_string()
    } else {
        out
    }
}

fn current_static_tokens(
    root_obj: &serde_json::Map<String, Value>,
    provider: &str,
    model: &str,
) -> (u32, u32) {
    let mut sys_parts = Vec::new();
    if let Some(sys_val) = root_obj.get("system") {
        let s = extract_text_from_value(sys_val);
        if !s.is_empty() {
            sys_parts.push(s);
        }
    }
    if let Some(msgs) = root_obj.get("messages").and_then(Value::as_array) {
        for m in msgs {
            if matches!(
                m.get("role").and_then(Value::as_str),
                Some("system" | "developer")
            ) {
                let c = m
                    .get("content")
                    .map(extract_text_from_value)
                    .unwrap_or_default();
                if !c.is_empty() {
                    sys_parts.push(c);
                }
            }
        }
    }
    let system_text = sys_parts.join("\n");
    let tools_text = root_obj
        .get("tools")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::to_string(v).ok())
        .unwrap_or_default();
    let system_tokens = count_tokens(provider, model, &system_text);
    let tools_tokens = count_tokens(provider, model, &tools_text);
    (system_tokens, tools_tokens)
}

fn fix_anthropic_volatile_system(
    root_obj: &mut serde_json::Map<String, Value>,
) -> Option<(Option<usize>, bool, String)> {
    let sys_val = root_obj.get("system")?.clone();
    match sys_val {
        Value::String(s) => {
            if detect_volatile_markers(&s).is_empty() {
                return None;
            }
            let (static_lines, volatile_lines) = partition_volatile_lines(&s);
            let static_text = join_trimmed_lines(&static_lines);
            let volatile_text = join_trimmed_lines(&volatile_lines);
            if volatile_text.is_empty() {
                return None;
            }
            if !static_text.is_empty() {
                root_obj.insert(
                    "system".to_string(),
                    Value::Array(vec![
                        make_text_block(static_text, None),
                        make_text_block(volatile_text, None),
                    ]),
                );
                Some((
                    Some(1),
                    true,
                    "Partitioned volatile lines out of static system prompt into a trailing uncached system block"
                        .to_string(),
                ))
            } else {
                root_obj.remove("system");
                insert_runtime_context_message(root_obj, &volatile_text);
                Some((
                    None,
                    false,
                    "Moved fully volatile system prompt into a dynamic user Runtime context message"
                        .to_string(),
                ))
            }
        }
        Value::Array(items) => {
            let last_cc_idx = items
                .iter()
                .rposition(|item| count_cache_control_markers(item) > 0);
            let scan_end = match last_cc_idx {
                Some(idx) => idx + 1,
                None => items.len(),
            };
            if detect_volatile_markers(&extract_text_from_slice(&items[..scan_end])).is_empty() {
                return None;
            }

            let mut new_prefix: Vec<Value> = Vec::new();
            let mut collected_volatile: Vec<String> = Vec::new();
            let mut orphaned_cc: Option<Value> = None;

            for item in &items[..scan_end] {
                match item {
                    Value::Object(map) => {
                        if let Some(t) = map.get("text").and_then(Value::as_str) {
                            if !detect_volatile_markers(t).is_empty() {
                                let (s_lines, v_lines) = partition_volatile_lines(t);
                                let s_text = join_trimmed_lines(&s_lines);
                                let v_text = join_trimmed_lines(&v_lines);
                                if !v_text.is_empty() {
                                    collected_volatile.push(v_text);
                                }
                                if !s_text.is_empty() {
                                    let mut updated = map.clone();
                                    updated.insert("text".to_string(), Value::String(s_text));
                                    new_prefix.push(Value::Object(updated));
                                } else if let Some(cc) =
                                    map.get("cache_control").filter(|v| !v.is_null())
                                {
                                    orphaned_cc = Some(cc.clone());
                                }
                                continue;
                            }
                        }
                        new_prefix.push(item.clone());
                    }
                    Value::String(t) => {
                        if !detect_volatile_markers(t).is_empty() {
                            let (s_lines, v_lines) = partition_volatile_lines(t);
                            let s_text = join_trimmed_lines(&s_lines);
                            let v_text = join_trimmed_lines(&v_lines);
                            if !v_text.is_empty() {
                                collected_volatile.push(v_text);
                            }
                            if !s_text.is_empty() {
                                new_prefix.push(make_text_block(s_text, None));
                            }
                        } else {
                            new_prefix.push(item.clone());
                        }
                    }
                    _ => new_prefix.push(item.clone()),
                }
            }

            if collected_volatile.is_empty() {
                return None;
            }

            if let Some(cc) = orphaned_cc {
                let prefix_has_cc = new_prefix
                    .iter()
                    .any(|item| count_cache_control_markers(item) > 0);
                if !prefix_has_cc {
                    if let Some(Value::Object(last_obj)) =
                        new_prefix.iter_mut().rev().find(|v| v.is_object())
                    {
                        last_obj.insert("cache_control".to_string(), cc);
                    }
                }
            }

            let trailing = items[scan_end..].to_vec();
            let volatile_text = collected_volatile.join("\n");
            if !new_prefix.is_empty() {
                let static_limit = new_prefix.len();
                let mut combined = new_prefix;
                combined.extend(trailing);
                combined.push(make_text_block(volatile_text, None));
                root_obj.insert("system".to_string(), Value::Array(combined));
                Some((
                    Some(static_limit),
                    true,
                    "Partitioned volatile lines out of cached system blocks into a trailing uncached system block"
                        .to_string(),
                ))
            } else {
                if trailing.is_empty() {
                    root_obj.remove("system");
                } else {
                    root_obj.insert("system".to_string(), Value::Array(trailing));
                }
                insert_runtime_context_message(root_obj, &volatile_text);
                Some((
                    None,
                    false,
                    "Moved fully volatile system blocks into a dynamic user Runtime context message"
                        .to_string(),
                ))
            }
        }
        _ => None,
    }
}

fn fix_openai_volatile_system(root_obj: &mut serde_json::Map<String, Value>) -> Option<String> {
    let msgs = root_obj.get_mut("messages")?.as_array_mut()?;
    let mut collected_volatile: Vec<String> = Vec::new();
    let mut keep_indices: Vec<bool> = vec![true; msgs.len()];

    for (idx, msg) in msgs.iter_mut().enumerate() {
        let is_sys = matches!(
            msg.get("role").and_then(Value::as_str),
            Some("system" | "developer")
        );
        if !is_sys {
            continue;
        }
        let Some(content) = msg.get_mut("content") else {
            continue;
        };
        match content {
            Value::String(s) => {
                if detect_volatile_markers(s).is_empty() {
                    continue;
                }
                let (s_lines, v_lines) = partition_volatile_lines(s);
                let s_text = join_trimmed_lines(&s_lines);
                let v_text = join_trimmed_lines(&v_lines);
                if !v_text.is_empty() {
                    collected_volatile.push(v_text);
                }
                if s_text.is_empty() {
                    keep_indices[idx] = false;
                } else {
                    *s = s_text;
                }
            }
            Value::Array(parts) => {
                let mut new_parts = Vec::with_capacity(parts.len());
                let mut mutated = false;
                for part in parts.drain(..) {
                    match part {
                        Value::Object(mut pmap) => {
                            if let Some(t) = pmap.get("text").and_then(Value::as_str) {
                                if !detect_volatile_markers(t).is_empty() {
                                    mutated = true;
                                    let (s_lines, v_lines) = partition_volatile_lines(t);
                                    let s_text = join_trimmed_lines(&s_lines);
                                    let v_text = join_trimmed_lines(&v_lines);
                                    if !v_text.is_empty() {
                                        collected_volatile.push(v_text);
                                    }
                                    if !s_text.is_empty() {
                                        pmap.insert("text".to_string(), Value::String(s_text));
                                        new_parts.push(Value::Object(pmap));
                                    }
                                    continue;
                                }
                            }
                            new_parts.push(Value::Object(pmap));
                        }
                        Value::String(t) => {
                            if !detect_volatile_markers(&t).is_empty() {
                                mutated = true;
                                let (s_lines, v_lines) = partition_volatile_lines(&t);
                                let s_text = join_trimmed_lines(&s_lines);
                                let v_text = join_trimmed_lines(&v_lines);
                                if !v_text.is_empty() {
                                    collected_volatile.push(v_text);
                                }
                                if !s_text.is_empty() {
                                    new_parts.push(Value::String(s_text));
                                }
                            } else {
                                new_parts.push(Value::String(t));
                            }
                        }
                        other => new_parts.push(other),
                    }
                }
                if mutated && new_parts.is_empty() {
                    keep_indices[idx] = false;
                } else {
                    *parts = new_parts;
                }
            }
            _ => {}
        }
    }

    if collected_volatile.is_empty() {
        return None;
    }

    let mut filtered = Vec::with_capacity(msgs.len());
    for (msg, keep) in msgs.drain(..).zip(keep_indices) {
        if keep {
            filtered.push(msg);
        }
    }
    *msgs = filtered;

    let volatile_text = collected_volatile.join("\n");
    insert_runtime_context_message(root_obj, &volatile_text);
    Some(
        "Moved volatile lines out of system/developer message into a separate Runtime context user message"
            .to_string(),
    )
}

pub(crate) fn fix_prompt_cache_payload_impl(input_json: &str) -> FixPromptCacheOutput {
    let outer_val: Value = match serde_json::from_str(input_json) {
        Ok(v) => v,
        Err(e) => return fix_error_output(format!("invalid input JSON: {e}")),
    };
    let Some(outer_obj) = outer_val.as_object() else {
        return fix_error_output("input JSON must be an object".to_string());
    };

    let (raw_str, override_provider, override_model, override_turns, override_gap) =
        if outer_obj.contains_key("raw_payload_json") {
            let wrapper: FixPromptCacheWrapper = match serde_json::from_str(input_json) {
                Ok(w) => w,
                Err(e) => return fix_error_output(format!("invalid autofix input: {e}")),
            };
            if wrapper.raw_payload_json.trim().is_empty() {
                return fix_error_output("raw_payload_json must not be empty".to_string());
            }
            (
                wrapper.raw_payload_json,
                wrapper.provider,
                wrapper.model,
                wrapper.turns,
                wrapper.avg_turn_gap_minutes,
            )
        } else {
            (input_json.to_string(), None, None, None, None)
        };

    let mut fixed_val: Value = match serde_json::from_str(&raw_str) {
        Ok(v) => v,
        Err(e) => return fix_error_output(format!("invalid raw_payload_json: {e}")),
    };
    if !fixed_val.is_object() {
        return fix_error_output("raw_payload_json must be a JSON object".to_string());
    }

    // Inspect original payload for `before_*` state and resolved metadata.
    let before_out = inspect_prompt_cache_parsed(InspectPromptCacheInput {
        provider: override_provider.clone(),
        model: override_model.clone(),
        system: None,
        tools_json: None,
        user_message: None,
        raw_payload_json: Some(raw_str.clone()),
        turns: override_turns,
        has_cache_control: None,
        avg_turn_gap_minutes: override_gap,
    });
    if !before_out.ok {
        return fix_error_output(
            before_out
                .error
                .unwrap_or_else(|| "failed to inspect input payload".to_string()),
        );
    }

    let provider = before_out.provider.clone();
    let model = before_out.model.clone();
    let avg_gap = before_out.cost_projection.avg_turn_gap_minutes;
    let min_threshold = before_out.tokens.min_cacheable_threshold;

    let raw_tools_unsorted_keys = raw_payload_tools_has_unsorted_keys(&raw_str);
    let mut applied_fixes: Vec<AppliedCacheFix> = Vec::new();

    let root_obj = fixed_val
        .as_object_mut()
        .expect("fixed_val validated as JSON object");

    // 1. `non_canonical_tool_keys`: stably sort tools by name + recursively sort all object keys via BTreeMap.
    if let Some(tools_val) = root_obj.get_mut("tools") {
        if let Some(arr) = tools_val.as_array_mut() {
            if !arr.is_empty() {
                let mut indexed: Vec<(usize, Value)> = arr.drain(..).enumerate().collect();
                indexed.sort_by(|(_, a), (_, b)| {
                    let ka = extract_tool_name(a);
                    let kb = extract_tool_name(b);
                    (ka.is_none(), ka.unwrap_or("")).cmp(&(kb.is_none(), kb.unwrap_or("")))
                });
                let order_changed = indexed
                    .iter()
                    .enumerate()
                    .any(|(new_idx, (old_idx, _))| new_idx != *old_idx);
                let canonical_items: Vec<Value> = indexed
                    .into_iter()
                    .map(|(_, item)| canonicalize_json_value(item))
                    .collect();
                *arr = canonical_items;

                if order_changed || raw_tools_unsorted_keys {
                    let summary = match (order_changed, raw_tools_unsorted_keys) {
                        (true, true) => {
                            "Sorted tool definitions by name and recursively sorted JSON schema object keys"
                        }
                        (true, false) => "Sorted tool definitions stably by name",
                        (false, true) => {
                            "Recursively sorted tool JSON schema object keys alphabetically"
                        }
                        (false, false) => unreachable!(),
                    };
                    applied_fixes.push(AppliedCacheFix {
                        id: "non_canonical_tool_keys".to_string(),
                        summary: summary.to_string(),
                    });
                }
            }
        }
    }

    // 2. `too_many_breakpoints` (Anthropic): trim > 4 markers before placing new breakpoints.
    if provider == "anthropic" {
        if let Some(prev_total) = trim_anthropic_breakpoints(root_obj) {
            applied_fixes.push(AppliedCacheFix {
                id: "too_many_breakpoints".to_string(),
                summary: format!(
                    "Trimmed Anthropic cache_control breakpoints from {prev_total} to 4 (kept first 2 and last 2)"
                ),
            });
        }
    }

    // 3. `volatile_prefix_timestamp`: isolate volatile lines out of static system content.
    let mut static_system_block_limit: Option<usize> = None;
    let mut trailing_volatile_block_added = false;
    if provider == "anthropic" {
        if let Some((limit, trailing_added, summary)) = fix_anthropic_volatile_system(root_obj) {
            static_system_block_limit = limit;
            trailing_volatile_block_added = trailing_added;
            applied_fixes.push(AppliedCacheFix {
                id: "volatile_prefix_timestamp".to_string(),
                summary,
            });
        }
    } else if let Some(summary) = fix_openai_volatile_system(root_obj) {
        applied_fixes.push(AppliedCacheFix {
            id: "volatile_prefix_timestamp".to_string(),
            summary,
        });
    }

    let (current_system_tokens, current_tools_tokens) =
        current_static_tokens(root_obj, &provider, &model);
    let current_static_prefix = current_system_tokens.saturating_add(current_tools_tokens);
    let current_meets_threshold = current_static_prefix >= min_threshold;

    // 4. `uncached_tools` (Anthropic): >= 500 tool tokens, no cache_control in tools, total breakpoints < 4.
    if provider == "anthropic" && current_tools_tokens >= 500 {
        let total_cc = usize::from(root_obj.get("cache_control").is_some_and(|v| !v.is_null()))
            + root_obj
                .values()
                .map(count_cache_control_markers)
                .sum::<usize>();
        let tools_has_cc = root_obj
            .get("tools")
            .is_some_and(|v| count_cache_control_markers(v) > 0);
        if !tools_has_cc && total_cc < 4 {
            let cc_val = anthropic_cache_control(avg_gap);
            let ttl_label = if avg_gap >= 5.0 { "1h" } else { "5m" };
            let attached = root_obj
                .get_mut("tools")
                .and_then(Value::as_array_mut)
                .and_then(|arr| arr.last_mut())
                .and_then(Value::as_object_mut)
                .map(|last_tool| {
                    last_tool.insert("cache_control".to_string(), cc_val);
                })
                .is_some();
            if attached {
                if let Some(tools_val) = root_obj.get_mut("tools") {
                    *tools_val = canonicalize_json_value(tools_val.take());
                }
                applied_fixes.push(AppliedCacheFix {
                    id: "uncached_tools".to_string(),
                    summary: format!(
                        "Attached {ttl_label} ephemeral cache_control breakpoint to tools[last] (~{current_tools_tokens} tokens)"
                    ),
                });
            }
        }
    }

    // 5. `missing_cache_control` (Anthropic): attach cache_control to static system when qualifying.
    if provider == "anthropic" && current_meets_threshold {
        let total_cc = usize::from(root_obj.get("cache_control").is_some_and(|v| !v.is_null()))
            + root_obj
                .values()
                .map(count_cache_control_markers)
                .sum::<usize>();
        let system_has_cc = root_obj
            .get("system")
            .is_some_and(|v| count_cache_control_markers(v) > 0);
        let system_has_static_text = root_obj.get("system").is_some_and(|sys| match sys {
            Value::String(s) => !s.trim().is_empty(),
            Value::Array(items) => {
                let limit = static_system_block_limit
                    .unwrap_or(items.len())
                    .min(items.len());
                !extract_text_from_slice(&items[..limit]).trim().is_empty()
            }
            Value::Object(_) => !extract_text_from_value(sys).trim().is_empty(),
            _ => false,
        });

        if total_cc == 0 || (!system_has_cc && total_cc < 4 && system_has_static_text) {
            let cc_val = anthropic_cache_control(avg_gap);
            let ttl_label = if avg_gap >= 5.0 { "1h" } else { "5m" };
            let mut attached = false;

            if let Some(sys_val) = root_obj.get_mut("system") {
                match sys_val {
                    Value::String(s) if !s.trim().is_empty() => {
                        let text = std::mem::take(s);
                        *sys_val = Value::Array(vec![make_text_block(text, Some(cc_val.clone()))]);
                        attached = true;
                    }
                    Value::Array(items) => {
                        let limit = static_system_block_limit
                            .unwrap_or(items.len())
                            .min(items.len());
                        if let Some(target) = items[..limit].iter_mut().rev().find(|item| {
                            item.is_object() || item.as_str().is_some_and(|s| !s.trim().is_empty())
                        }) {
                            match target {
                                Value::Object(map) => {
                                    map.insert("cache_control".to_string(), cc_val.clone());
                                    attached = true;
                                }
                                Value::String(s) => {
                                    let text = std::mem::take(s);
                                    *target = make_text_block(text, Some(cc_val.clone()));
                                    attached = true;
                                }
                                _ => {}
                            }
                        }
                    }
                    Value::Object(map) => {
                        map.insert("cache_control".to_string(), cc_val.clone());
                        attached = true;
                    }
                    _ => {}
                }
            }

            if !attached && total_cc == 0 {
                if let Some(last_tool) = root_obj
                    .get_mut("tools")
                    .and_then(Value::as_array_mut)
                    .and_then(|arr| arr.last_mut())
                    .and_then(Value::as_object_mut)
                {
                    last_tool.insert("cache_control".to_string(), cc_val);
                    if let Some(tools_val) = root_obj.get_mut("tools") {
                        *tools_val = canonicalize_json_value(tools_val.take());
                    }
                    attached = true;
                }
            }

            if attached {
                applied_fixes.push(AppliedCacheFix {
                    id: "missing_cache_control".to_string(),
                    summary: format!(
                        "Added {ttl_label} ephemeral cache_control breakpoint to static system prefix"
                    ),
                });
            }
        }
    }

    // If Anthropic volatile partitioning created a trailing uncached system block,
    // verify `system` actually carries a `cache_control` breakpoint before it; if not
    // (e.g. prefix below threshold or 4 breakpoints already used elsewhere), move that
    // trailing volatile block into a dynamic user message so `system` stays clean & idempotent.
    if provider == "anthropic" && trailing_volatile_block_added {
        let system_has_cc = root_obj
            .get("system")
            .is_some_and(|v| count_cache_control_markers(v) > 0);
        if !system_has_cc {
            let popped_text = root_obj
                .get_mut("system")
                .and_then(Value::as_array_mut)
                .and_then(|items| items.pop())
                .map(|block| extract_text_from_value(&block))
                .filter(|s| !s.trim().is_empty());
            if let Some(volatile_text) = popped_text {
                insert_runtime_context_message(root_obj, &volatile_text);
            }
        }
    }

    // 6. `missing_prompt_cache_key` & `openai_cache_retention_24h` (OpenAI).
    if provider == "openai" {
        let has_prompt_cache_key = root_obj
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if current_static_prefix > 0 && !has_prompt_cache_key {
            let key = format!("tt-cache-{}-v1", sanitize_model_slug(&model));
            root_obj.insert("prompt_cache_key".to_string(), Value::String(key.clone()));
            applied_fixes.push(AppliedCacheFix {
                id: "missing_prompt_cache_key".to_string(),
                summary: format!(
                    "Set deterministic prompt_cache_key \"{key}\" for OpenAI cache shard affinity"
                ),
            });
        }

        let has_retention = root_obj
            .get("prompt_cache_retention")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if avg_gap >= 10.0 && !has_retention {
            root_obj.insert(
                "prompt_cache_retention".to_string(),
                Value::String("24h".to_string()),
            );
            applied_fixes.push(AppliedCacheFix {
                id: "openai_cache_retention_24h".to_string(),
                summary: format!(
                    "Set prompt_cache_retention to \"24h\" because avg_turn_gap_minutes ({avg_gap:.1}m) >= 10m in_memory window"
                ),
            });
        }
    }

    let fixed_payload_json = match serde_json::to_string_pretty(&fixed_val) {
        Ok(s) => s,
        Err(e) => return fix_error_output(format!("serialize fixed payload: {e}")),
    };

    let after_out = inspect_prompt_cache_parsed(InspectPromptCacheInput {
        provider: override_provider,
        model: override_model,
        system: None,
        tools_json: None,
        user_message: None,
        raw_payload_json: Some(fixed_payload_json.clone()),
        turns: override_turns,
        has_cache_control: None,
        avg_turn_gap_minutes: override_gap,
    });
    if !after_out.ok {
        return fix_error_output(
            after_out
                .error
                .unwrap_or_else(|| "failed to inspect fixed payload".to_string()),
        );
    }

    FixPromptCacheOutput {
        ok: true,
        error: None,
        fixed_payload_json,
        applied_fixes,
        before_findings: before_out.findings,
        after_findings: after_out.findings,
        before_projection: before_out.cost_projection,
        after_projection: after_out.cost_projection,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn long_text(words: usize) -> String {
        "architecture specification guideline constraint ".repeat(words / 4 + 1)
    }

    #[test]
    fn anthropic_raw_payload_detects_shape_counts_tokens_and_projects_5m_vs_1h() {
        let sys = long_text(2500);
        let raw = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 512,
            "system": [
                {
                    "type": "text",
                    "text": sys,
                    "cache_control": { "type": "ephemeral", "ttl": "1h" }
                }
            ],
            "tools": [
                {
                    "name": "alpha_search",
                    "description": "Search docs",
                    "input_schema": { "properties": { "q": { "type": "string" } }, "type": "object" },
                    "cache_control": { "type": "ephemeral" }
                }
            ],
            "messages": [
                { "role": "user", "content": "Explain caching." }
            ]
        });

        let input = json!({
            "raw_payload_json": raw.to_string(),
            "turns": 10
        });
        let out = inspect_prompt_cache_impl(&input.to_string());
        assert!(out.ok, "expected ok, got {:?}", out.error);
        assert_eq!(out.provider, "anthropic");
        assert_eq!(out.model, "claude-sonnet-4-6");
        assert!(out.model_found);
        assert_eq!(out.tokens.min_cacheable_threshold, 2048);
        assert!(out.tokens.meets_threshold);
        assert!(out.tokens.system >= 2048);
        assert!(out.tokens.dynamic_turn > 0);
        assert_eq!(out.turns, 10);

        // Cost projection: 5m is slightly cheaper than 1h when both stay warm across 10 turns
        // because 5m write is 1.25× vs 1h write 2.0× while read is 0.1× for both.
        assert!(out.cost_projection.no_cache_usd > 0.0);
        assert!(out.cost_projection.cache_5m_usd < out.cost_projection.no_cache_usd);
        assert!(out.cost_projection.cache_1h_usd < out.cost_projection.no_cache_usd);
        assert!(out.cost_projection.cache_5m_usd < out.cost_projection.cache_1h_usd);
        assert!(out.cost_projection.savings_5m_pct > 50.0);
        assert!(out.cost_projection.savings_1h_pct > 50.0);
        assert_eq!(out.cost_projection.break_even_turns_5m, Some(2));
        assert_eq!(out.cost_projection.break_even_turns_1h, Some(3));

        // Has cache_control on both system & tools, sorted tool keys, no volatile tokens -> 0 findings!
        assert!(
            out.findings.is_empty(),
            "clean cached payload should have 0 findings, got {:?}",
            out.findings
        );
    }

    #[test]
    fn openai_raw_payload_detects_shape_and_projects_auto_cache() {
        let sys = long_text(1400);
        let raw = json!({
            "model": "gpt-5.5",
            "prompt_cache_key": "agent-v2",
            "messages": [
                { "role": "system", "content": sys },
                { "role": "user", "content": "Summarize." }
            ]
        });

        let input = json!({
            "raw_payload_json": raw.to_string(),
            "turns": 8
        });
        let out = inspect_prompt_cache_impl(&input.to_string());
        assert!(out.ok);
        assert_eq!(out.provider, "openai");
        assert_eq!(out.model, "gpt-5.5");
        assert!(out.model_found);
        assert_eq!(out.tokens.min_cacheable_threshold, 1024);
        assert!(out.tokens.meets_threshold);
        assert_eq!(out.cost_projection.break_even_turns_5m, Some(2));
        assert_eq!(out.cost_projection.break_even_turns_1h, Some(2));
        assert!(out.cost_projection.savings_5m_usd > 0.0);
        assert!(out
            .recommended_breakpoints
            .iter()
            .any(|b| b.target == "prompt_cache_key"));
        // OpenAI should NEVER trigger Anthropic-only findings like `missing_cache_control`.
        assert!(!out.findings.iter().any(|f| f.id == "missing_cache_control"));
    }

    #[test]
    fn detects_volatile_prefix_timestamps_uuids_and_keywords() {
        let input = json!({
            "provider": "anthropic",
            "model": "claude-sonnet-4-6",
            "system": "You are helpful. Today is 2026-12-18 and session_id=550e8400-e29b-41d4-a716-446655440000.",
            "turns": 5
        });
        let out = inspect_prompt_cache_impl(&input.to_string());
        assert!(out.ok);
        let f = out
            .findings
            .iter()
            .find(|f| f.id == "volatile_prefix_timestamp")
            .expect("volatile finding must fire");
        assert!(f.detail.contains("ISO date/timestamp"));
        assert!(f.detail.contains("UUID"));
        assert!(f.detail.contains("session_id"));
    }

    #[test]
    fn detects_non_canonical_tool_keys_and_unsorted_tool_names() {
        // Unsorted keys inside input_schema (`type` before `properties`) and unsorted tool names (`zeta` before `alpha`).
        let raw_tools = r#"[
            {
                "name": "zeta",
                "input_schema": { "type": "object", "properties": { "z": { "type": "string" }, "a": { "type": "string" } } }
            },
            {
                "name": "alpha",
                "input_schema": { "properties": {}, "type": "object" }
            }
        ]"#;
        let input = json!({
            "provider": "anthropic",
            "model": "claude-sonnet-4-6",
            "tools_json": raw_tools,
            "turns": 5
        });
        let out = inspect_prompt_cache_impl(&input.to_string());
        assert!(out.ok);
        assert!(
            out.findings
                .iter()
                .any(|f| f.id == "non_canonical_tool_keys"),
            "expected non_canonical_tool_keys in {:?}",
            out.findings
        );

        // Even with sorted tool names, unsorted schema keys inside raw_payload_json must be caught!
        let raw_payload = r#"{
            "model": "claude-sonnet-4-6",
            "system": "Short",
            "tools": [
                {
                    "name": "alpha",
                    "input_schema": { "z_field": 1, "a_field": 2 }
                }
            ],
            "messages": [{"role": "user", "content": "hi"}]
        }"#;
        let out_raw =
            inspect_prompt_cache_impl(&json!({ "raw_payload_json": raw_payload }).to_string());
        assert!(out_raw.ok);
        assert!(
            out_raw
                .findings
                .iter()
                .any(|f| f.id == "non_canonical_tool_keys"),
            "unsorted keys inside raw payload tools must be caught: {:?}",
            out_raw.findings
        );
    }

    #[test]
    fn detects_too_many_breakpoints_uncached_tools_and_missing_cache_control() {
        let raw_too_many = json!({
            "model": "claude-sonnet-4-6",
            "system": [
                { "type": "text", "text": "a", "cache_control": { "type": "ephemeral" } }
            ],
            "tools": [
                { "name": "t1", "input_schema": {}, "cache_control": { "type": "ephemeral" } },
                { "name": "t2", "input_schema": {}, "cache_control": { "type": "ephemeral" } },
                { "name": "t3", "input_schema": {}, "cache_control": { "type": "ephemeral" } },
                { "name": "t4", "input_schema": {}, "cache_control": { "type": "ephemeral" } }
            ],
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let out_many = inspect_prompt_cache_impl(
            &json!({ "raw_payload_json": raw_too_many.to_string() }).to_string(),
        );
        assert!(out_many.ok);
        assert!(out_many
            .findings
            .iter()
            .any(|f| f.id == "too_many_breakpoints"));

        // Large uncached tools (>= 500 tokens) + total prefix >= 2048 without cache_control.
        let big_desc = long_text(600);
        let tools_json = json!([
            {
                "description": big_desc,
                "input_schema": { "properties": {}, "type": "object" },
                "name": "query_warehouse"
            }
        ])
        .to_string();
        let out_uncached = inspect_prompt_cache_impl(
            &json!({
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "system": long_text(1800),
                "tools_json": tools_json,
                "has_cache_control": false,
                "turns": 10
            })
            .to_string(),
        );
        assert!(out_uncached.ok);
        assert!(out_uncached.tokens.tools >= 500);
        assert!(out_uncached.tokens.meets_threshold);
        assert!(out_uncached
            .findings
            .iter()
            .any(|f| f.id == "uncached_tools"));
        assert!(out_uncached
            .findings
            .iter()
            .any(|f| f.id == "missing_cache_control"));
    }

    #[test]
    fn below_min_threshold_returns_null_break_even_and_zero_savings() {
        let input = json!({
            "provider": "anthropic",
            "model": "claude-opus-4-8",
            "system": "Short system prompt.",
            "user_message": "Hello",
            "turns": 10
        });
        let out = inspect_prompt_cache_impl(&input.to_string());
        assert!(out.ok);
        assert_eq!(out.tokens.min_cacheable_threshold, 4096);
        assert!(!out.tokens.meets_threshold);
        assert!(out.findings.iter().any(|f| f.id == "below_min_threshold"));
        assert_eq!(out.cost_projection.break_even_turns_5m, None);
        assert_eq!(out.cost_projection.break_even_turns_1h, None);
        assert_eq!(out.cost_projection.savings_5m_usd, 0.0);
        assert_eq!(out.cost_projection.savings_1h_usd, 0.0);
        assert!(
            (out.cost_projection.cache_5m_usd - out.cost_projection.no_cache_usd).abs() < 1e-12
        );
    }

    #[test]
    fn turns_clamped_and_single_turn_shows_write_premium() {
        let input = json!({
            "provider": "anthropic",
            "model": "claude-sonnet-4-6",
            "system": long_text(2500),
            "turns": 0
        });
        let out = inspect_prompt_cache_impl(&input.to_string());
        assert!(out.ok);
        assert_eq!(out.turns, 1, "turns must clamp to 1..=100");
        // On a 1-turn request, writing the cache costs 1.25× (5m) or 2.0× (1h) with 0 reads.
        assert!(out.cost_projection.cache_5m_usd > out.cost_projection.no_cache_usd);
        assert!(out.cost_projection.cache_1h_usd > out.cost_projection.cache_5m_usd);
        assert!(out.cost_projection.savings_5m_usd < 0.0);
        assert!(out.cost_projection.savings_1h_usd < 0.0);

        let high = inspect_prompt_cache_impl(
            &json!({
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "system": "hi",
                "turns": 500
            })
            .to_string(),
        );
        assert_eq!(high.turns, 100);
    }

    #[test]
    fn invalid_json_returns_ok_false_with_error() {
        let out = inspect_prompt_cache_impl("{not json");
        assert!(!out.ok);
        assert!(out.error.is_some());
    }

    #[test]
    fn default_turn_gap_preserves_legacy_math_with_zero_expirations() {
        let sys = long_text(2500);
        let out_default = inspect_prompt_cache_impl(
            &json!({
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "system": sys,
                "user_message": "Summarize this spec.",
                "turns": 10
            })
            .to_string(),
        );
        assert!(out_default.ok);
        let proj = &out_default.cost_projection;
        assert_eq!(proj.avg_turn_gap_minutes, 1.0);
        assert_eq!(proj.cache_5m_expirations, 0);
        assert_eq!(proj.cache_1h_expirations, 0);
        assert_eq!(proj.recommended_ttl, "5m");
        assert!(proj.cache_5m_usd < proj.cache_1h_usd);

        // Verify exact legacy formula against embedded pricing.toml rate.
        let rate = lookup_rate("anthropic", "claude-sonnet-4-6").unwrap();
        let p = f64::from(out_default.tokens.static_prefix);
        let d = f64::from(out_default.tokens.dynamic_turn);
        let r_in = rate.input_per_million;
        let r_read = rate.cached_input_per_million.unwrap();
        let r_w5 = rate.cache_write_per_million.unwrap_or(r_in * 1.25);
        let r_w1h = r_in * 2.0;
        let expected_5m = (p * r_w5 + 9.0 * p * r_read + 10.0 * d * r_in) / 1_000_000.0;
        let expected_1h = (p * r_w1h + 9.0 * p * r_read + 10.0 * d * r_in) / 1_000_000.0;
        assert!((proj.cache_5m_usd - expected_5m).abs() < 1e-12);
        assert!((proj.cache_1h_usd - expected_1h).abs() < 1e-12);

        // Non-positive gaps default to 1.0; > 1440 clamps to 1440.0.
        let out_neg = inspect_prompt_cache_impl(
            &json!({
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "system": sys,
                "turns": 10,
                "avg_turn_gap_minutes": -5.0
            })
            .to_string(),
        );
        assert_eq!(out_neg.cost_projection.avg_turn_gap_minutes, 1.0);
        assert_eq!(out_neg.cost_projection.cache_5m_expirations, 0);

        let out_huge = inspect_prompt_cache_impl(
            &json!({
                "provider": "openai",
                "model": "gpt-5.5",
                "system": long_text(1400),
                "turns": 5,
                "avg_turn_gap_minutes": 9999.0
            })
            .to_string(),
        );
        assert_eq!(out_huge.cost_projection.avg_turn_gap_minutes, 1440.0);
        assert_eq!(out_huge.cost_projection.cache_5m_expirations, 4);
        assert_eq!(out_huge.cost_projection.cache_1h_expirations, 4);
    }

    #[test]
    fn anthropic_15m_turn_gap_expires_5m_cache_and_recommends_1h() {
        let out = inspect_prompt_cache_impl(
            &json!({
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "system": long_text(2500),
                "user_message": "Next step.",
                "turns": 10,
                "avg_turn_gap_minutes": 15.0
            })
            .to_string(),
        );
        assert!(out.ok);
        let proj = &out.cost_projection;
        assert_eq!(proj.avg_turn_gap_minutes, 15.0);
        assert_eq!(proj.cache_5m_expirations, 9);
        assert_eq!(proj.cache_1h_expirations, 0);
        assert!(
            proj.cache_1h_usd < proj.cache_5m_usd,
            "1h ({}) must beat expired 5m ({}) at 15m gap",
            proj.cache_1h_usd,
            proj.cache_5m_usd
        );
        assert!(proj.cache_5m_usd > proj.no_cache_usd);
        assert!(proj.cache_1h_usd < proj.no_cache_usd);
        assert_eq!(proj.recommended_ttl, "1h");
        assert!(
            proj.note.contains("expires 9 time(s)"),
            "note should explain expirations: {}",
            proj.note
        );
        // Recommended breakpoints align with recommended_ttl.
        let sys_bp = out
            .recommended_breakpoints
            .iter()
            .find(|b| b.target == "system[last]")
            .expect("system[last] breakpoint expected");
        assert_eq!(sys_bp.ttl, "1h");
    }

    #[test]
    fn openai_15m_turn_gap_expires_in_memory_and_recommends_24h() {
        let out = inspect_prompt_cache_impl(
            &json!({
                "provider": "openai",
                "model": "gpt-5.5",
                "system": long_text(1400),
                "user_message": "Continue review.",
                "turns": 10,
                "avg_turn_gap_minutes": 15.0
            })
            .to_string(),
        );
        assert!(out.ok);
        let proj = &out.cost_projection;
        assert_eq!(proj.avg_turn_gap_minutes, 15.0);
        assert_eq!(proj.cache_5m_expirations, 9);
        assert_eq!(proj.cache_1h_expirations, 0);
        assert!(
            proj.cache_1h_usd < proj.cache_5m_usd,
            "24h ({}) must beat expired in_memory ({}) at 15m gap",
            proj.cache_1h_usd,
            proj.cache_5m_usd
        );
        assert!((proj.cache_5m_usd - proj.no_cache_usd).abs() < 1e-12);
        assert_eq!(proj.recommended_ttl, "24h");
        assert!(
            proj.note.contains("in_memory retention expires 9 time(s)"),
            "note should explain expirations: {}",
            proj.note
        );
        let bp = out
            .recommended_breakpoints
            .iter()
            .find(|b| b.target == "prompt_cache_key")
            .expect("prompt_cache_key breakpoint expected");
        assert_eq!(bp.ttl, "24h");
    }

    #[test]
    fn anthropic_trailing_uncached_system_block_is_excluded_from_volatile_scan() {
        let sys = long_text(2500);
        let clean_trailing = json!({
            "model": "claude-sonnet-4-6",
            "system": [
                {
                    "type": "text",
                    "text": sys,
                    "cache_control": { "type": "ephemeral" }
                },
                {
                    "type": "text",
                    "text": "Today is 2026-12-18 and session_id=550e8400-e29b-41d4-a716-446655440000."
                }
            ],
            "messages": [{ "role": "user", "content": "Hello." }]
        });
        let out_clean = inspect_prompt_cache_impl(
            &json!({ "raw_payload_json": clean_trailing.to_string() }).to_string(),
        );
        assert!(out_clean.ok);
        assert!(
            !out_clean
                .findings
                .iter()
                .any(|f| f.id == "volatile_prefix_timestamp"),
            "trailing uncached system block after cache_control must not fire volatile_prefix_timestamp: {:?}",
            out_clean.findings
        );

        // Volatile block BEFORE cache_control must still fire!
        let volatile_before = json!({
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
        });
        let out_dirty = inspect_prompt_cache_impl(
            &json!({ "raw_payload_json": volatile_before.to_string() }).to_string(),
        );
        assert!(out_dirty.ok);
        assert!(out_dirty
            .findings
            .iter()
            .any(|f| f.id == "volatile_prefix_timestamp"));
    }

    #[test]
    fn fix_prompt_cache_payload_fixes_broken_anthropic_payload_and_is_idempotent() {
        let static_sys = long_text(2200);
        let big_tool_desc = long_text(600);
        // Construct raw JSON with deliberately unsorted tool names AND unsorted schema keys,
        // volatile ISO date inside system, and zero cache_control markers.
        let raw_payload = format!(
            r#"{{
                "model": "claude-sonnet-4-6",
                "system": "{static_sys}\nToday is 2026-12-18 and request_id=req-99.",
                "tools": [
                    {{
                        "name": "zeta_tool",
                        "description": "{big_tool_desc}",
                        "input_schema": {{ "type": "object", "properties": {{ "z_arg": {{ "type": "string" }}, "a_arg": {{ "type": "string" }} }} }}
                    }},
                    {{
                        "name": "alpha_tool",
                        "description": "Quick lookup",
                        "input_schema": {{ "type": "object", "properties": {{ "b": {{ "type": "string" }}, "a": {{ "type": "string" }} }} }}
                    }}
                ],
                "messages": [
                    {{ "role": "user", "content": "Audit this service." }}
                ]
            }}"#
        );

        let wrapper = json!({
            "raw_payload_json": raw_payload,
            "turns": 10,
            "avg_turn_gap_minutes": 15.0
        });

        let out = fix_prompt_cache_payload_impl(&wrapper.to_string());
        assert!(out.ok, "expected ok, got {:?}", out.error);

        // Before findings should catch all 4 cache-busting issues.
        let before_ids: Vec<&str> = out.before_findings.iter().map(|f| f.id.as_str()).collect();
        assert!(
            before_ids.contains(&"non_canonical_tool_keys"),
            "{before_ids:?}"
        );
        assert!(
            before_ids.contains(&"volatile_prefix_timestamp"),
            "{before_ids:?}"
        );
        assert!(before_ids.contains(&"uncached_tools"), "{before_ids:?}");
        assert!(
            before_ids.contains(&"missing_cache_control"),
            "{before_ids:?}"
        );

        // Applied fixes should include all 4 fixes.
        let fix_ids: Vec<&str> = out.applied_fixes.iter().map(|f| f.id.as_str()).collect();
        assert!(fix_ids.contains(&"non_canonical_tool_keys"), "{fix_ids:?}");
        assert!(
            fix_ids.contains(&"volatile_prefix_timestamp"),
            "{fix_ids:?}"
        );
        assert!(fix_ids.contains(&"uncached_tools"), "{fix_ids:?}");
        assert!(fix_ids.contains(&"missing_cache_control"), "{fix_ids:?}");

        // After findings must have 0 high/medium cache-busting findings!
        assert!(
            out.after_findings.is_empty(),
            "expected 0 after_findings, got {:?}",
            out.after_findings
        );

        // Verify fixed JSON structure: tools sorted alpha -> zeta, 1h TTL on cache_control,
        // system partitioned into [cached static block, trailing uncached volatile block].
        let fixed_val: Value = serde_json::from_str(&out.fixed_payload_json).unwrap();
        let tools = fixed_val["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "alpha_tool");
        assert_eq!(tools[1]["name"], "zeta_tool");
        assert_eq!(tools[1]["cache_control"]["type"], "ephemeral");
        assert_eq!(tools[1]["cache_control"]["ttl"], "1h");
        assert!(!raw_payload_tools_has_unsorted_keys(
            &out.fixed_payload_json
        ));

        let sys_blocks = fixed_val["system"].as_array().unwrap();
        assert_eq!(sys_blocks.len(), 2);
        assert_eq!(sys_blocks[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(sys_blocks[0]["cache_control"]["ttl"], "1h");
        assert!(sys_blocks[1].get("cache_control").is_none());
        assert!(sys_blocks[1]["text"]
            .as_str()
            .unwrap()
            .contains("2026-12-18"));

        // Strict idempotency: running a second time (both wrapped and direct raw JSON) applies 0 fixes!
        let second_wrapped = fix_prompt_cache_payload_impl(
            &json!({
                "raw_payload_json": out.fixed_payload_json,
                "turns": 10,
                "avg_turn_gap_minutes": 15.0
            })
            .to_string(),
        );
        assert!(second_wrapped.ok);
        assert!(
            second_wrapped.applied_fixes.is_empty(),
            "second run must be idempotent, got {:?}",
            second_wrapped.applied_fixes
        );
        assert_eq!(second_wrapped.fixed_payload_json, out.fixed_payload_json);

        let second_direct = fix_prompt_cache_payload_impl(&out.fixed_payload_json);
        assert!(second_direct.ok);
        assert!(
            second_direct.applied_fixes.is_empty(),
            "direct raw second run must be idempotent, got {:?}",
            second_direct.applied_fixes
        );
        assert_eq!(second_direct.fixed_payload_json, out.fixed_payload_json);
    }

    #[test]
    fn fix_prompt_cache_payload_trims_six_anthropic_breakpoints_to_four() {
        let sys = long_text(2500);
        let raw_six = json!({
            "model": "claude-sonnet-4-6",
            "tools": [
                { "name": "t1", "input_schema": {}, "cache_control": { "type": "ephemeral" } },
                { "name": "t2", "input_schema": {}, "cache_control": { "type": "ephemeral" } },
                { "name": "t3", "input_schema": {}, "cache_control": { "type": "ephemeral" } }
            ],
            "system": [
                { "type": "text", "text": sys, "cache_control": { "type": "ephemeral" } }
            ],
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "turn 1", "cache_control": { "type": "ephemeral" } },
                        { "type": "text", "text": "turn 2", "cache_control": { "type": "ephemeral" } }
                    ]
                }
            ]
        });

        // Pass raw payload directly without wrapper to exercise direct input ergonomics.
        let out = fix_prompt_cache_payload_impl(&raw_six.to_string());
        assert!(out.ok, "expected ok, got {:?}", out.error);
        assert!(out
            .before_findings
            .iter()
            .any(|f| f.id == "too_many_breakpoints"));
        assert!(out
            .applied_fixes
            .iter()
            .any(|f| f.id == "too_many_breakpoints"));
        assert!(!out
            .after_findings
            .iter()
            .any(|f| f.id == "too_many_breakpoints"));

        let fixed_val: Value = serde_json::from_str(&out.fixed_payload_json).unwrap();
        assert_eq!(count_cache_control_markers(&fixed_val), 4);
        // Deterministic traversal order (`tools`, `system`, `messages`): kept indices 0,1 (`t1`,`t2`) and 4,5 (both message blocks).
        assert!(fixed_val["tools"][0].get("cache_control").is_some());
        assert!(fixed_val["tools"][1].get("cache_control").is_some());
        assert!(fixed_val["tools"][2].get("cache_control").is_none());
        assert!(fixed_val["system"][0].get("cache_control").is_none());
        assert!(fixed_val["messages"][0]["content"][0]
            .get("cache_control")
            .is_some());
        assert!(fixed_val["messages"][0]["content"][1]
            .get("cache_control")
            .is_some());

        // Idempotent on second call.
        let second = fix_prompt_cache_payload_impl(&out.fixed_payload_json);
        assert!(second.ok);
        assert!(second.applied_fixes.is_empty());
        assert_eq!(second.fixed_payload_json, out.fixed_payload_json);
    }

    #[test]
    fn fix_prompt_cache_payload_fixes_openai_payload_and_is_idempotent() {
        let static_sys = long_text(1400);
        let raw_openai = format!(
            r#"{{
                "model": "gpt-5.5",
                "messages": [
                    {{ "role": "system", "content": "{static_sys}\nToday is 2026-12-18.\nsession_id=550e8400-e29b-41d4-a716-446655440000" }},
                    {{ "role": "user", "content": "Summarize the diff." }}
                ],
                "tools": [
                    {{
                        "type": "function",
                        "function": {{
                            "name": "write_file",
                            "parameters": {{ "type": "object", "properties": {{ "z": {{ "type": "string" }}, "a": {{ "type": "string" }} }} }}
                        }}
                    }},
                    {{
                        "type": "function",
                        "function": {{
                            "name": "read_file",
                            "parameters": {{ "type": "object", "properties": {{}} }}
                        }}
                    }}
                ]
            }}"#
        );

        let wrapper = json!({
            "raw_payload_json": raw_openai,
            "turns": 10,
            "avg_turn_gap_minutes": 15.0
        });
        let out = fix_prompt_cache_payload_impl(&wrapper.to_string());
        assert!(out.ok, "expected ok, got {:?}", out.error);

        let fix_ids: Vec<&str> = out.applied_fixes.iter().map(|f| f.id.as_str()).collect();
        assert!(fix_ids.contains(&"non_canonical_tool_keys"), "{fix_ids:?}");
        assert!(
            fix_ids.contains(&"volatile_prefix_timestamp"),
            "{fix_ids:?}"
        );
        assert!(fix_ids.contains(&"missing_prompt_cache_key"), "{fix_ids:?}");
        assert!(
            fix_ids.contains(&"openai_cache_retention_24h"),
            "{fix_ids:?}"
        );
        assert!(
            out.after_findings.is_empty(),
            "expected 0 after_findings, got {:?}",
            out.after_findings
        );

        let fixed_val: Value = serde_json::from_str(&out.fixed_payload_json).unwrap();
        assert_eq!(fixed_val["prompt_cache_key"], "tt-cache-gpt-5-5-v1");
        assert_eq!(fixed_val["prompt_cache_retention"], "24h");
        assert_eq!(fixed_val["tools"][0]["function"]["name"], "read_file");
        assert_eq!(fixed_val["tools"][1]["function"]["name"], "write_file");
        assert!(!raw_payload_tools_has_unsorted_keys(
            &out.fixed_payload_json
        ));

        let msgs = fixed_val["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "system");
        assert!(!msgs[0]["content"].as_str().unwrap().contains("2026-12-18"));
        assert_eq!(msgs[1]["role"], "user");
        assert!(msgs[1]["content"]
            .as_str()
            .unwrap()
            .starts_with("Runtime context:\n"));
        assert!(msgs[1]["content"].as_str().unwrap().contains("2026-12-18"));
        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(msgs[2]["content"], "Summarize the diff.");

        // Idempotent on second call.
        let second = fix_prompt_cache_payload_impl(
            &json!({
                "raw_payload_json": out.fixed_payload_json,
                "turns": 10,
                "avg_turn_gap_minutes": 15.0
            })
            .to_string(),
        );
        assert!(second.ok);
        assert!(
            second.applied_fixes.is_empty(),
            "second OpenAI run must be idempotent, got {:?}",
            second.applied_fixes
        );
        assert_eq!(second.fixed_payload_json, out.fixed_payload_json);
    }

    #[test]
    fn fix_prompt_cache_payload_short_anthropic_volatile_falls_back_cleanly_and_is_idempotent() {
        let raw = json!({
            "model": "claude-sonnet-4-6",
            "system": "Be concise.\nToday is 2026-12-18.",
            "messages": [{ "role": "user", "content": "Hello." }]
        });
        let out = fix_prompt_cache_payload_impl(&raw.to_string());
        assert!(out.ok);
        assert!(out
            .applied_fixes
            .iter()
            .any(|f| f.id == "volatile_prefix_timestamp"));
        assert!(!out
            .after_findings
            .iter()
            .any(|f| f.id == "volatile_prefix_timestamp"));

        let second = fix_prompt_cache_payload_impl(&out.fixed_payload_json);
        assert!(second.ok);
        assert!(second.applied_fixes.is_empty());
        assert_eq!(second.fixed_payload_json, out.fixed_payload_json);
    }
}
