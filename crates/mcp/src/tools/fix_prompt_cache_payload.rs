//! `fix_prompt_cache_payload` — deterministic pure-Rust autofixer for raw
//! Anthropic `/v1/messages` and OpenAI `/v1/chat/completions` payloads.
//!
//! Runs 100% offline using `tt-tokenize` and `tt_shared::pricing::catalog()`
//! (no API keys or network calls required). Applies up to 7 deterministic,
//! idempotent fixes and returns before/after findings and turn-gap-aware cost
//! projections:
//!
//! 1. `non_canonical_tool_keys` — stably sort tool definitions by name and
//!    recursively sort all nested JSON schema object keys via `BTreeMap`.
//! 2. `too_many_breakpoints` (Anthropic) — trim `> 4` `cache_control` markers
//!    down to 4 (keeping the first 2 and last 2).
//! 3. `volatile_prefix_timestamp` — isolate volatile lines (ISO dates, UUIDs,
//!    `current_time`, `today is`, `request_id`, `session_id`) out of static
//!    system content into a trailing uncached system block (Anthropic) or a
//!    dynamic `Runtime context:` user message (OpenAI / short Anthropic).
//! 4. `uncached_tools` (Anthropic) — attach an ephemeral `cache_control`
//!    breakpoint (5m or 1h based on `avg_turn_gap_minutes >= 5.0`) to
//!    `tools[last]` when tool tokens `>= 500` and breakpoints `< 4`.
//! 5. `missing_cache_control` (Anthropic) — attach an ephemeral `cache_control`
//!    breakpoint (5m or 1h) to the static system prefix when the prefix clears
//!    the model's minimum cacheable token threshold.
//! 6. `missing_prompt_cache_key` (OpenAI) — set a deterministic
//!    `prompt_cache_key` (`tt-cache-<model-slug>-v1`) for shard affinity.
//! 7. `openai_cache_retention_24h` (OpenAI) — set
//!    `prompt_cache_retention: "24h"` when `avg_turn_gap_minutes >= 10.0`.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::McpError;
use crate::protocol::ToolDef;
use crate::tools::inspect_prompt_cache::{
    count_cache_control_markers, count_tokens, detect_volatile_markers, extract_text_from_slice,
    extract_text_from_value, inspect_input, raw_payload_tools_has_unsorted_keys,
    CacheCostProjection, CacheFinding, Input as InspectInput,
};
use crate::tools::Tool;

/// Offline read-only MCP tool that deterministically repairs prompt-cache
/// anti-patterns in raw Anthropic or OpenAI JSON request payloads.
pub struct FixPromptCachePayloadTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(alias = "raw_payload_json")]
    payload: Value,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    turns: Option<u32>,
    #[serde(default)]
    avg_turn_gap_minutes: Option<f64>,
}

/// One deterministic fix applied to the payload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppliedCacheFix {
    pub id: String,
    pub summary: String,
}

/// Structured output returned by `fix_prompt_cache_payload`.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct FixPromptCachePayloadOutput {
    pub provider: String,
    pub model: String,
    pub model_found: bool,
    pub healthy_before: bool,
    pub healthy_after: bool,
    pub fixed_payload: Value,
    pub fixed_payload_json: String,
    pub applied_fixes: Vec<AppliedCacheFix>,
    pub before_findings: Vec<CacheFinding>,
    pub after_findings: Vec<CacheFinding>,
    pub before_projection: CacheCostProjection,
    pub after_projection: CacheCostProjection,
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

fn fix_input(inp: Input) -> Result<FixPromptCachePayloadOutput, McpError> {
    let (mut fixed_val, before_payload_arg, raw_tools_unsorted_keys) = match inp.payload {
        Value::Object(map) => {
            let val = Value::Object(map);
            (val.clone(), val, false)
        }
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
            (parsed, Value::String(trimmed.to_string()), unsorted)
        }
        _ => {
            return Err(McpError::InvalidParams(
                "payload must be a JSON object or JSON string".into(),
            ));
        }
    };

    let before_out = inspect_input(InspectInput {
        payload: Some(before_payload_arg),
        provider: inp.provider.clone(),
        model: inp.model.clone(),
        system: None,
        tools: None,
        user_message: None,
        turns: inp.turns,
        has_cache_control: None,
        avg_turn_gap_minutes: inp.avg_turn_gap_minutes,
    })?;

    let provider = before_out.provider.clone();
    let model = before_out.model.clone();
    let avg_gap = before_out.cost_projection.avg_turn_gap_minutes;
    let min_threshold = before_out.tokens.min_cacheable_threshold;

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

    let fixed_payload_json = serde_json::to_string_pretty(&fixed_val)
        .map_err(|e| McpError::Internal(format!("serialize fixed payload: {e}")))?;

    let after_out = inspect_input(InspectInput {
        payload: Some(Value::String(fixed_payload_json.clone())),
        provider: inp.provider,
        model: inp.model,
        system: None,
        tools: None,
        user_message: None,
        turns: inp.turns,
        has_cache_control: None,
        avg_turn_gap_minutes: inp.avg_turn_gap_minutes,
    })?;

    Ok(FixPromptCachePayloadOutput {
        provider: after_out.provider,
        model: after_out.model,
        model_found: after_out.model_found,
        healthy_before: before_out.healthy,
        healthy_after: after_out.healthy,
        fixed_payload: fixed_val,
        fixed_payload_json,
        applied_fixes,
        before_findings: before_out.findings,
        after_findings: after_out.findings,
        before_projection: before_out.cost_projection,
        after_projection: after_out.cost_projection,
    })
}

#[async_trait]
impl Tool for FixPromptCachePayloadTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "fix_prompt_cache_payload",
            description:
                "Deterministically autofix prompt-cache issues in a raw Anthropic /v1/messages \
                or OpenAI /v1/chat/completions JSON payload offline. Repairs unsorted tool \
                definitions & schema keys (`non_canonical_tool_keys`), Anthropic >4 breakpoint \
                overflow (`too_many_breakpoints`), volatile system timestamps/UUIDs \
                (`volatile_prefix_timestamp`), uncached tools (`uncached_tools`), missing \
                Anthropic `cache_control` (`missing_cache_control`), missing OpenAI \
                `prompt_cache_key` (`missing_prompt_cache_key`), and OpenAI 24h retention \
                (`openai_cache_retention_24h`). Returns the repaired payload, applied fix list, \
                and before/after findings and turn-gap-aware cost projections. 100% offline — \
                no API keys or network calls required.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "payload": {
                        "type": ["object", "string"],
                        "description": "Raw Anthropic /v1/messages or OpenAI /v1/chat/completions request payload as a JSON object or raw JSON string (passing a raw JSON string also detects non-canonical nested tool-schema key ordering)."
                    },
                    "provider": {
                        "type": "string",
                        "enum": ["anthropic", "openai"],
                        "description": "Optional provider override; auto-detected from payload keys or model prefix when omitted."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional model identifier override (e.g. 'claude-sonnet-4-6', 'gpt-5.4')."
                    },
                    "turns": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "default": 10,
                        "description": "Number of conversation turns for before/after cost projection (1..=200, default 10)."
                    },
                    "avg_turn_gap_minutes": {
                        "type": "number",
                        "minimum": 0,
                        "maximum": 1440,
                        "default": 1.0,
                        "description": "Average elapsed minutes between consecutive turns (0..=1440, default 1.0). Controls Anthropic 5m vs 1h TTL and OpenAI in_memory vs 24h retention."
                    }
                },
                "required": ["payload"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, params: Value) -> Result<Value, McpError> {
        let inp: Input =
            serde_json::from_value(params).map_err(|e| McpError::InvalidParams(e.to_string()))?;
        let out = fix_input(inp)?;
        serde_json::to_value(out).map_err(|e| {
            McpError::Internal(format!("serialize fix_prompt_cache_payload output: {e}"))
        })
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
    fn schema_declares_required_payload_and_additional_properties_false() {
        let def = FixPromptCachePayloadTool.def();
        assert_eq!(def.name, "fix_prompt_cache_payload");
        assert_eq!(def.input_schema["type"], "object");
        assert_eq!(def.input_schema["additionalProperties"], false);
        assert_eq!(def.input_schema["required"], json!(["payload"]));
    }

    #[tokio::test]
    async fn fixes_broken_anthropic_payload_to_zero_findings_and_is_idempotent() {
        let static_system = long_text(2200);
        // Raw JSON string with intentionally unsorted nested object keys inside `tools`.
        let tool_desc = long_text(600);
        let raw_payload = format!(
            r#"{{"model":"claude-sonnet-4-6","system":"You are a coding assistant.\nToday is 2026-12-18 and request_id=550e8400-e29b-41d4-a716-446655440000.\n{static_system}","tools":[{{"name":"zeta_tool","input_schema":{{"z_prop":"last","a_prop":"first","type":"object"}},"description":"{tool_desc}"}},{{"name":"alpha_tool","input_schema":{{"type":"object"}},"description":"First tool alphabetically"}}],"messages":[{{"role":"user","content":"Summarize the diff."}}]}}"#
        );

        let first = FixPromptCachePayloadTool
            .call(json!({
                "payload": raw_payload,
                "turns": 10,
                "avg_turn_gap_minutes": 10.0
            }))
            .await
            .unwrap();

        let out: FixPromptCachePayloadOutput = serde_json::from_value(first).unwrap();
        assert_eq!(out.provider, "anthropic");
        assert_eq!(out.model, "claude-sonnet-4-6");
        assert!(out.model_found);
        assert!(!out.healthy_before);
        assert!(out.healthy_after);
        assert!(
            !out.before_findings.is_empty(),
            "broken payload must produce before_findings"
        );
        assert!(
            out.after_findings.is_empty(),
            "repaired Anthropic payload must have 0 after_findings, got: {:?}",
            out.after_findings
        );

        let fix_ids: Vec<&str> = out.applied_fixes.iter().map(|f| f.id.as_str()).collect();
        assert!(fix_ids.contains(&"non_canonical_tool_keys"), "{fix_ids:?}");
        assert!(
            fix_ids.contains(&"volatile_prefix_timestamp"),
            "{fix_ids:?}"
        );
        assert!(fix_ids.contains(&"uncached_tools"), "{fix_ids:?}");
        assert!(fix_ids.contains(&"missing_cache_control"), "{fix_ids:?}");

        // Tools sorted alpha_tool -> zeta_tool and zeta_tool carries 1h cache_control because gap = 10m >= 5m.
        let tools = out.fixed_payload["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "alpha_tool");
        assert_eq!(tools[1]["name"], "zeta_tool");
        assert_eq!(tools[1]["cache_control"]["ttl"], "1h");

        // System split into static block (with 1h cache_control) + trailing uncached volatile block.
        let sys = out.fixed_payload["system"].as_array().unwrap();
        assert_eq!(sys.len(), 2);
        assert_eq!(sys[0]["cache_control"]["ttl"], "1h");
        assert!(sys[1].get("cache_control").is_none());
        assert!(sys[1]["text"].as_str().unwrap().contains("2026-12-18"));

        // Cost projection uses catalog pricing and recommends 1h at 10m turn gap.
        assert_eq!(out.after_projection.recommended_ttl, "1h");
        assert!(out.after_projection.cache_1h_usd < out.after_projection.cache_5m_usd);

        // Idempotency check: re-running on fixed_payload_json applies 0 fixes and stays clean.
        let second = FixPromptCachePayloadTool
            .call(json!({
                "payload": out.fixed_payload_json,
                "turns": 10,
                "avg_turn_gap_minutes": 10.0
            }))
            .await
            .unwrap();
        let out2: FixPromptCachePayloadOutput = serde_json::from_value(second).unwrap();
        assert!(
            out2.applied_fixes.is_empty(),
            "second pass must be idempotent, got: {:?}",
            out2.applied_fixes
        );
        assert!(out2.after_findings.is_empty());
        assert_eq!(out2.fixed_payload_json, out.fixed_payload_json);
    }

    #[tokio::test]
    async fn trims_six_anthropic_breakpoints_to_four_and_is_idempotent() {
        let sys = long_text(2200);
        let payload = json!({
            "model": "claude-sonnet-4-6",
            "tools": [
                { "name": "a_tool", "input_schema": { "type": "object" }, "cache_control": { "type": "ephemeral" } }
            ],
            "system": [
                { "type": "text", "text": sys, "cache_control": { "type": "ephemeral" } }
            ],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "m1", "cache_control": { "type": "ephemeral" } }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "m2", "cache_control": { "type": "ephemeral" } }] },
                { "role": "user", "content": [{ "type": "text", "text": "m3", "cache_control": { "type": "ephemeral" } }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "m4", "cache_control": { "type": "ephemeral" } }] }
            ]
        });

        let res = FixPromptCachePayloadTool
            .call(json!({ "payload": payload }))
            .await
            .unwrap();
        let out: FixPromptCachePayloadOutput = serde_json::from_value(res).unwrap();
        assert!(out
            .applied_fixes
            .iter()
            .any(|f| f.id == "too_many_breakpoints"));
        assert_eq!(count_cache_control_markers(&out.fixed_payload), 4);
        assert!(out.after_findings.is_empty());

        let second = FixPromptCachePayloadTool
            .call(json!({ "payload": out.fixed_payload_json }))
            .await
            .unwrap();
        let out2: FixPromptCachePayloadOutput = serde_json::from_value(second).unwrap();
        assert!(out2.applied_fixes.is_empty());
    }

    #[tokio::test]
    async fn fixes_openai_payload_with_15m_gap_adds_key_and_24h_retention_and_is_idempotent() {
        let sys = long_text(1300);
        let raw_payload = format!(
            r#"{{"model":"gpt-5.4","messages":[{{"role":"system","content":"You are a Rust code reviewer.\nToday is 2026-12-18 session_id=abc123\n{sys}"}},{{"role":"user","content":"Review PR #42"}}],"tools":[{{"type":"function","function":{{"name":"z_search","parameters":{{"z":1,"a":2}}}}}},{{"type":"function","function":{{"name":"a_read","parameters":{{"type":"object"}}}}}}]}}"#
        );

        let res = FixPromptCachePayloadTool
            .call(json!({
                "payload": raw_payload,
                "turns": 10,
                "avg_turn_gap_minutes": 15.0
            }))
            .await
            .unwrap();
        let out: FixPromptCachePayloadOutput = serde_json::from_value(res).unwrap();
        assert_eq!(out.provider, "openai");
        assert_eq!(out.model, "gpt-5.4");
        assert!(out.model_found);
        assert!(!out.healthy_before);
        assert!(out.healthy_after);
        assert!(
            out.after_findings.is_empty(),
            "repaired OpenAI payload must have 0 findings, got: {:?}",
            out.after_findings
        );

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

        assert_eq!(out.fixed_payload["prompt_cache_key"], "tt-cache-gpt-5-4-v1");
        assert_eq!(out.fixed_payload["prompt_cache_retention"], "24h");
        assert_eq!(out.after_projection.recommended_ttl, "24h");
        assert!(out.after_projection.cache_1h_usd < out.after_projection.cache_5m_usd);

        // Tools sorted a_read -> z_search.
        let tools = out.fixed_payload["tools"].as_array().unwrap();
        assert_eq!(tools[0]["function"]["name"], "a_read");
        assert_eq!(tools[1]["function"]["name"], "z_search");

        // Volatile line moved into a Runtime context user message before the original user message.
        let msgs = out.fixed_payload["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "system");
        assert!(!msgs[0]["content"].as_str().unwrap().contains("2026-12-18"));
        assert_eq!(msgs[1]["role"], "user");
        assert!(msgs[1]["content"]
            .as_str()
            .unwrap()
            .starts_with("Runtime context:"));
        assert_eq!(msgs[2]["content"], "Review PR #42");

        // Second pass is 100% idempotent.
        let second = FixPromptCachePayloadTool
            .call(json!({
                "payload": out.fixed_payload_json,
                "turns": 10,
                "avg_turn_gap_minutes": 15.0
            }))
            .await
            .unwrap();
        let out2: FixPromptCachePayloadOutput = serde_json::from_value(second).unwrap();
        assert!(out2.applied_fixes.is_empty());
        assert!(out2.after_findings.is_empty());
        assert_eq!(out2.fixed_payload_json, out.fixed_payload_json);
    }

    #[tokio::test]
    async fn server_dispatch_exposes_and_calls_fix_prompt_cache_payload() {
        let mut server = Server::new();
        server.tools.register(Box::new(FixPromptCachePayloadTool));

        let list = server
            .dispatch(JsonRpcRequest {
                jsonrpc: "2.0".into(),
                method: methods::TOOLS_LIST.into(),
                params: json!({}),
                id: Some(json!(1)),
            })
            .await;
        assert!(list.error.is_none());
        assert_eq!(
            list.result.unwrap()["tools"][0]["name"],
            "fix_prompt_cache_payload"
        );

        let call = server
            .dispatch(JsonRpcRequest {
                jsonrpc: "2.0".into(),
                method: methods::TOOLS_CALL.into(),
                params: json!({
                    "name": "fix_prompt_cache_payload",
                    "arguments": {
                        "payload": {
                            "model": "gpt-5.4",
                            "messages": [
                                { "role": "system", "content": long_text(1300) },
                                { "role": "user", "content": "hi" }
                            ]
                        }
                    }
                }),
                id: Some(json!(2)),
            })
            .await;
        assert!(call.error.is_none());
        let res = call.result.unwrap();
        assert_eq!(res["healthy_after"], true);
        assert_eq!(
            res["fixed_payload"]["prompt_cache_key"],
            "tt-cache-gpt-5-4-v1"
        );
    }
}
