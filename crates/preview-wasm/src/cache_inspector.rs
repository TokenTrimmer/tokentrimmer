//! Prompt-cache inspector for `tt-preview-wasm`.
//!
//! Analyzes a raw Anthropic/OpenAI payload (or structured fields) completely
//! client-side: tokenizes system/tools/dynamic turn with `tt-tokenize`, detects
//! common cache-busting and breakpoint misconfigurations, recommends optimal
//! breakpoints, and simulates multi-turn 5m vs 1h prompt-cache economics using
//! the embedded `pricing.toml` catalog.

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
    pub note: String,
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
    tools_val: Option<Value>,
    tools_raw_unsorted_keys: bool,
    user_message: Option<String>,
    breakpoint_count: usize,
    tools_has_cache_control: bool,
}

fn extract_text_from_value(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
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
            .join("\n"),
        Value::Object(obj) => obj
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_default(),
        _ => String::new(),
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
    if let Some(sys_val) = obj.get("system") {
        let s = extract_text_from_value(sys_val);
        if !s.is_empty() {
            system_parts.push(s);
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
                    system_parts.push(content_text);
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

// ---------------------------------------------------------------------------
// Main pure inspector entry point
// ---------------------------------------------------------------------------

pub(crate) fn inspect_prompt_cache_impl(input_json: &str) -> InspectPromptCacheOutput {
    let input: InspectPromptCacheInput = match serde_json::from_str(input_json) {
        Ok(v) => v,
        Err(e) => return error_output(format!("invalid input JSON: {e}")),
    };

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

    let system_text = input
        .system
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| raw_parsed.as_ref().and_then(|p| p.system.clone()))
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
    let mut volatile_hits = detect_volatile_markers(&system_text);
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
    );

    // -----------------------------------------------------------------------
    // Recommended breakpoints
    // -----------------------------------------------------------------------
    let mut recommended_breakpoints = Vec::new();
    if provider == "anthropic" {
        let preferred_ttl = if turns >= 6 && cost_projection.break_even_turns_1h.is_some() {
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
        recommended_breakpoints.push(RecommendedBreakpoint {
            target: "prompt_cache_key".to_string(),
            ttl: "in_memory / 24h".to_string(),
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
) -> CacheCostProjection {
    let Some(rate) = rate else {
        return CacheCostProjection {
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

    let cache_5m_usd = (p * r_write_5m + (n - 1.0) * p * r_read + n * d * r_in) / 1_000_000.0;
    let cache_1h_usd = (p * r_write_1h + (n - 1.0) * p * r_read + n * d * r_in) / 1_000_000.0;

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

    let note = format!(
        "Simulated {turns}-turn input-only projection assuming static prefix ({static_prefix} tokens, \
         threshold {min_cacheable_threshold}) writes on turn 1 and hits cache on turns 2..{turns}. \
         {tier_note}"
    );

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
        note,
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
}
