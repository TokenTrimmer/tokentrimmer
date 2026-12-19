//! Opt-in `--canonicalize-tools` prompt-cache stabilizer for `tt proxy`.
//!
//! Many coding-agent harnesses and MCP tool registries serialize `tools[]` in
//! non-deterministic iteration order or emit schema objects with shuffled key
//! order, silently busting provider prompt caches on every turn.
//!
//! When explicitly enabled (`--canonicalize-tools`), this pure module:
//! - Stably sorts `tools[]` by canonical tool name across Anthropic
//!   `/v1/messages`, OpenAI `/v1/chat/completions`, and OpenAI `/v1/responses`.
//! - Preserves Anthropic's trailing tool-prefix `cache_control` breakpoint by
//!   migrating it onto the post-sort last tool when sorting moves the pre-sort
//!   last tool away from the end (and the new last tool does not already carry
//!   a `cache_control` breakpoint).
//! - Recursively canonicalizes JSON object keys inside each tool object and its
//!   schema (`input_schema` / `parameters` / nested objects) via `BTreeMap`.
//! - Splices only the canonicalized `tools[]` JSON span back into the original
//!   request payload so every other field (`model`, `system`, `messages`,
//!   `input`, numeric formatting, etc.) stays byte-for-byte untouched.
//! - Fails open on oversized (`> 8 MiB`), invalid JSON, non-object, or
//!   missing/empty `tools` bodies, returning the original bytes untouched.
//! - Leaves requests bit-for-bit untouched when disabled (default `false`) or
//!   when `tools[]` is already in canonical form.

use std::collections::BTreeMap;

use axum::body::Bytes;
use serde_json::Value;

/// Maximum JSON request body size eligible for tool canonicalization (8 MiB).
pub const MAX_CANONICALIZE_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Response header stamped on proxied replies whenever `--canonicalize-tools`
/// rewrote the outbound `tools[]` payload.
pub const CANONICALIZED_TOOLS_HEADER: &str = "x-tt-proxy-canonicalized-tools";

/// Supported provider wire routes for opt-in tool canonicalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRoute {
    AnthropicMessages,
    OpenAiChatCompletions,
    OpenAiResponses,
}

/// Result of running [`maybe_canonicalize_tools`] / [`canonicalize_tools_body`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalizeOutcome {
    pub body: Bytes,
    pub changed: bool,
}

/// Apply tool canonicalization only when `enabled == true`.
///
/// When `enabled == false` (default), returns `body` bit-for-bit untouched with
/// zero parsing overhead.
#[must_use]
pub fn maybe_canonicalize_tools(
    enabled: bool,
    route: ToolRoute,
    body: Bytes,
) -> CanonicalizeOutcome {
    if !enabled {
        return CanonicalizeOutcome {
            body,
            changed: false,
        };
    }
    canonicalize_tools_body(route, body)
}

/// Canonicalize `tools[]` inside a JSON LLM request body.
///
/// Always fails open: oversized bodies (`> 8 MiB`), malformed JSON, non-object
/// roots, or requests without a non-empty `tools` array return the exact
/// original [`Bytes`] untouched with `changed: false`.
#[must_use]
pub fn canonicalize_tools_body(route: ToolRoute, body: Bytes) -> CanonicalizeOutcome {
    if body.is_empty() || body.len() > MAX_CANONICALIZE_BODY_BYTES {
        return CanonicalizeOutcome {
            body,
            changed: false,
        };
    }

    let Ok(mut root_val) = serde_json::from_slice::<Value>(&body) else {
        return CanonicalizeOutcome {
            body,
            changed: false,
        };
    };

    let Some(root_obj) = root_val.as_object_mut() else {
        return CanonicalizeOutcome {
            body,
            changed: false,
        };
    };

    let Some(Value::Array(tools)) = root_obj.get_mut("tools") else {
        return CanonicalizeOutcome {
            body,
            changed: false,
        };
    };

    if tools.is_empty() {
        return CanonicalizeOutcome {
            body,
            changed: false,
        };
    }

    let count = tools.len();
    let mut indexed: Vec<(usize, Value)> = std::mem::take(tools).into_iter().enumerate().collect();

    // Stable sort by canonical tool name, breaking ties by tool type while
    // preserving original relative order for identical keys.
    indexed.sort_by(|(_, a), (_, b)| {
        let key_a = (canonical_tool_name(a), tool_type(a));
        let key_b = (canonical_tool_name(b), tool_type(b));
        key_a.cmp(&key_b)
    });

    // CRITICAL Anthropic cache_control preservation:
    // If the pre-sort last tool carried a `cache_control` breakpoint and
    // sorting moved a different tool into the last index (which does not
    // already carry its own `cache_control` breakpoint), migrate
    // `cache_control` onto the post-sort last tool so Anthropic's tool-prefix
    // cache breakpoint stays pinned at the end of `tools[]`.
    if route == ToolRoute::AnthropicMessages && count >= 2 {
        let orig_last_idx = count - 1;
        let last_moved = indexed
            .last()
            .is_some_and(|(orig_pos, _)| *orig_pos != orig_last_idx);
        let new_last_has_cc = indexed
            .last()
            .and_then(|(_, v)| v.as_object())
            .is_some_and(|obj| obj.contains_key("cache_control"));

        if last_moved && !new_last_has_cc {
            if let Some(moved_pos) = indexed
                .iter()
                .position(|(orig_pos, _)| *orig_pos == orig_last_idx)
            {
                let extracted_cc = indexed[moved_pos]
                    .1
                    .as_object_mut()
                    .and_then(|obj| obj.remove("cache_control"));
                if let Some(cc_val) = extracted_cc {
                    if let Some(new_last_obj) =
                        indexed.last_mut().and_then(|(_, v)| v.as_object_mut())
                    {
                        new_last_obj.insert("cache_control".to_owned(), cc_val);
                    } else if let Some(orig_obj) = indexed[moved_pos].1.as_object_mut() {
                        // Roll back if the new last entry wasn't a JSON object.
                        orig_obj.insert("cache_control".to_owned(), cc_val);
                    }
                }
            }
        }
    }

    let canonical_tools: Vec<Value> = indexed
        .into_iter()
        .map(|(_, val)| canonicalize_json_value(val))
        .collect();

    let Ok(canonical_tools_bytes) = serde_json::to_vec(&canonical_tools) else {
        return CanonicalizeOutcome {
            body,
            changed: false,
        };
    };

    // Surgically splice only the top-level `"tools"` value span when unique,
    // leaving every other byte in the request body verbatim (preserving
    // `model`, `system`, `messages`, numeric formatting, and key order outside
    // `tools[]`).
    if let Some((start, end)) = find_unique_top_level_field_span(&body, "tools") {
        if &body[start..end] == canonical_tools_bytes.as_slice() {
            return CanonicalizeOutcome {
                body,
                changed: false,
            };
        }
        let mut rebuilt = Vec::with_capacity(
            body.len()
                .saturating_sub(end - start)
                .saturating_add(canonical_tools_bytes.len()),
        );
        rebuilt.extend_from_slice(&body[..start]);
        rebuilt.extend_from_slice(&canonical_tools_bytes);
        rebuilt.extend_from_slice(&body[end..]);
        return CanonicalizeOutcome {
            body: Bytes::from(rebuilt),
            changed: true,
        };
    }

    // Fallback (e.g. duplicate `"tools"` keys in input): serialize the whole root.
    *tools = canonical_tools;
    match serde_json::to_vec(&root_val) {
        Ok(serialized) if serialized.as_slice() != body.as_ref() => CanonicalizeOutcome {
            body: Bytes::from(serialized),
            changed: true,
        },
        _ => CanonicalizeOutcome {
            body,
            changed: false,
        },
    }
}

fn canonical_tool_name(tool: &Value) -> &str {
    if let Some(name) = tool.get("name").and_then(Value::as_str) {
        return name;
    }
    if let Some(name) = tool
        .get("function")
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
    {
        return name;
    }
    if let Some(kind) = tool.get("type").and_then(Value::as_str) {
        return kind;
    }
    ""
}

fn tool_type(tool: &Value) -> &str {
    tool.get("type").and_then(Value::as_str).unwrap_or("")
}

fn canonicalize_json_value(value: Value) -> Value {
    match value {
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

/// Locate the exact `(start, end)` byte range of the value for a unique
/// top-level JSON object key `target_key` inside valid JSON `bytes`.
///
/// Returns `None` if `bytes` is not a JSON object or if `target_key` appears
/// zero or multiple times at top level.
fn find_unique_top_level_field_span(bytes: &[u8], target_key: &str) -> Option<(usize, usize)> {
    let mut i = skip_ws(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;

    let mut found: Option<(usize, usize)> = None;

    loop {
        i = skip_ws(bytes, i);
        match bytes.get(i) {
            Some(&b'}') => break,
            Some(&b'"') => {}
            _ => return None,
        }

        let key_start = i;
        let key_end = skip_json_string(bytes, i)?;
        let decoded_key: String = serde_json::from_slice(&bytes[key_start..key_end]).ok()?;
        i = skip_ws(bytes, key_end);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(bytes, i + 1);

        let val_start = i;
        let val_end = skip_json_value(bytes, val_start)?;
        if decoded_key == target_key {
            if found.is_some() {
                // Duplicate top-level key; fall back to full serialization.
                return None;
            }
            found = Some((val_start, val_end));
        }

        i = skip_ws(bytes, val_end);
        match bytes.get(i) {
            Some(&b',') => i += 1,
            Some(&b'}') => break,
            _ => return None,
        }
    }

    found
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while let Some(&b) = bytes.get(i) {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        } else {
            break;
        }
    }
    i
}

fn skip_json_string(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

fn skip_json_value(bytes: &[u8], start: usize) -> Option<usize> {
    let first = *bytes.get(start)?;
    match first {
        b'"' => skip_json_string(bytes, start),
        b'{' | b'[' => {
            let mut i = start;
            let mut depth: usize = 0;
            while i < bytes.len() {
                match bytes[i] {
                    b'"' => i = skip_json_string(bytes, i)?,
                    b'{' | b'[' => {
                        depth += 1;
                        i += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.checked_sub(1)?;
                        i += 1;
                        if depth == 0 {
                            return Some(i);
                        }
                    }
                    _ => i += 1,
                }
            }
            None
        }
        _ => {
            let mut i = start;
            while let Some(&b) = bytes.get(i) {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']') {
                    break;
                }
                i += 1;
            }
            (i > start).then_some(i)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_default_leaves_bytes_bit_for_bit_identical() {
        let raw = Bytes::from_static(
            br#"{  "model": "claude-sonnet-4-6", "tools": [{"name": "zeta"}, {"name": "alpha"}]  }"#,
        );
        let out = maybe_canonicalize_tools(false, ToolRoute::AnthropicMessages, raw.clone());
        assert!(!out.changed);
        assert_eq!(out.body, raw);
    }

    #[test]
    fn reordered_anthropic_tools_and_shuffled_schema_keys_serialize_byte_identically() {
        let req_a = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","tools":[{"name":"zeta","description":"last","input_schema":{"type":"object","properties":{"z_arg":{"type":"string"},"a_arg":{"type":"integer"}}}},{"name":"alpha","description":"first","input_schema":{"properties":{"b":{"type":"boolean"},"a":{"type":"string"}},"type":"object"}}],"messages":[{"role":"user","content":"hi"}]}"#,
        );
        let req_b = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","tools":[{"input_schema":{"type":"object","properties":{"a":{"type":"string"},"b":{"type":"boolean"}}},"description":"first","name":"alpha"},{"description":"last","input_schema":{"properties":{"a_arg":{"type":"integer"},"z_arg":{"type":"string"}},"type":"object"},"name":"zeta"}],"messages":[{"role":"user","content":"hi"}]}"#,
        );

        let out_a = canonicalize_tools_body(ToolRoute::AnthropicMessages, req_a);
        let out_b = canonicalize_tools_body(ToolRoute::AnthropicMessages, req_b);
        assert!(out_a.changed);
        assert!(out_b.changed);
        assert_eq!(out_a.body, out_b.body);

        // Non-tools fields remain byte-for-byte untouched ("role" stays before "content").
        let out_text = std::str::from_utf8(&out_a.body).unwrap();
        assert!(
            out_text.ends_with(r#","messages":[{"role":"user","content":"hi"}]}"#),
            "out_text = {out_text}"
        );

        // Already-canonical payload returns changed = false and exact same bytes.
        let out_c = canonicalize_tools_body(ToolRoute::AnthropicMessages, out_a.body.clone());
        assert!(!out_c.changed);
        assert_eq!(out_c.body, out_a.body);

        let parsed: Value = serde_json::from_slice(&out_a.body).unwrap();
        assert_eq!(parsed["tools"][0]["name"], "alpha");
        assert_eq!(parsed["tools"][1]["name"], "zeta");
        // Nested schema keys are sorted lexicographically.
        let alpha_text = serde_json::to_string(&parsed["tools"][0]["input_schema"]).unwrap();
        assert!(
            alpha_text.find("\"a\"").unwrap() < alpha_text.find("\"b\"").unwrap(),
            "alpha_text = {alpha_text}"
        );
    }

    #[test]
    fn anthropic_trailing_cache_control_migrates_to_post_sort_last_tool() {
        let req = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","tools":[{"name":"zebra","input_schema":{"type":"object"}},{"name":"alpha","input_schema":{"type":"object"},"cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[]}"#,
        );

        let out = canonicalize_tools_body(ToolRoute::AnthropicMessages, req);
        assert!(out.changed);

        let parsed: Value = serde_json::from_slice(&out.body).unwrap();
        let tools = parsed["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "alpha");
        assert!(
            tools[0].get("cache_control").is_none(),
            "cache_control must migrate off moved alpha tool: {}",
            tools[0]
        );
        assert_eq!(tools[1]["name"], "zebra");
        assert_eq!(
            tools[1]["cache_control"],
            serde_json::json!({"ttl": "1h", "type": "ephemeral"})
        );
    }

    #[test]
    fn anthropic_cache_control_not_clobbered_when_new_last_tool_already_has_breakpoint() {
        let req = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","tools":[{"name":"zebra","cache_control":{"type":"ephemeral","ttl":"5m"}},{"name":"alpha","cache_control":{"type":"ephemeral","ttl":"1h"}}]}"#,
        );

        let out = canonicalize_tools_body(ToolRoute::AnthropicMessages, req);
        assert!(out.changed);

        let parsed: Value = serde_json::from_slice(&out.body).unwrap();
        let tools = parsed["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "alpha");
        assert_eq!(tools[0]["cache_control"]["ttl"], "1h");
        assert_eq!(tools[1]["name"], "zebra");
        assert_eq!(tools[1]["cache_control"]["ttl"], "5m");
    }

    #[test]
    fn openai_chat_and_responses_tools_sort_by_function_name_or_name_or_type() {
        // OpenAI Chat Completions: tool.function.name + recursive parameters keys.
        let chat_a = Bytes::from_static(
            br#"{"model":"gpt-5.4","tools":[{"type":"function","function":{"name":"z_fn","parameters":{"type":"object","properties":{"z":{"type":"number"},"a":{"type":"string"}}}}},{"type":"function","function":{"name":"a_fn","parameters":{"properties":{"y":{"type":"string"},"x":{"type":"string"}},"type":"object"}}}]}"#,
        );
        let chat_b = Bytes::from_static(
            br#"{"model":"gpt-5.4","tools":[{"function":{"parameters":{"type":"object","properties":{"x":{"type":"string"},"y":{"type":"string"}}},"name":"a_fn"},"type":"function"},{"function":{"name":"z_fn","parameters":{"properties":{"a":{"type":"string"},"z":{"type":"number"}},"type":"object"}},"type":"function"}]}"#,
        );
        let out_chat_a = canonicalize_tools_body(ToolRoute::OpenAiChatCompletions, chat_a);
        let out_chat_b = canonicalize_tools_body(ToolRoute::OpenAiChatCompletions, chat_b);
        assert!(out_chat_a.changed);
        assert!(out_chat_b.changed);
        assert_eq!(out_chat_a.body, out_chat_b.body);

        // OpenAI Responses: mix of named function tool and built-in typed tools.
        let resp_a = Bytes::from_static(
            br#"{"model":"gpt-5.4","tools":[{"type":"web_search_preview"},{"type":"function","name":"calc","parameters":{"z":1,"a":2}},{"type":"file_search"}]}"#,
        );
        let resp_b = Bytes::from_static(
            br#"{"model":"gpt-5.4","tools":[{"type":"file_search"},{"type":"web_search_preview"},{"name":"calc","parameters":{"a":2,"z":1},"type":"function"}]}"#,
        );
        let out_resp_a = canonicalize_tools_body(ToolRoute::OpenAiResponses, resp_a);
        let out_resp_b = canonicalize_tools_body(ToolRoute::OpenAiResponses, resp_b);
        assert!(out_resp_a.changed);
        assert!(out_resp_b.changed);
        assert_eq!(out_resp_a.body, out_resp_b.body);

        let parsed: Value = serde_json::from_slice(&out_resp_a.body).unwrap();
        assert_eq!(parsed["tools"][0]["name"], "calc");
        assert_eq!(parsed["tools"][1]["type"], "file_search");
        assert_eq!(parsed["tools"][2]["type"], "web_search_preview");
    }

    #[test]
    fn fails_open_on_malformed_json_non_object_missing_or_empty_tools_and_oversized_body() {
        for raw in [
            Bytes::from_static(b""),
            Bytes::from_static(b"{not valid json"),
            Bytes::from_static(b"[1, 2, 3]"),
            Bytes::from_static(br#"{"model":"claude-sonnet-4-6","messages":[]}"#),
            Bytes::from_static(br#"{"model":"claude-sonnet-4-6","tools":[]}"#),
            Bytes::from_static(br#"{"model":"claude-sonnet-4-6","tools":"bad"}"#),
        ] {
            let out = canonicalize_tools_body(ToolRoute::AnthropicMessages, raw.clone());
            assert!(!out.changed, "must not change {raw:?}");
            assert_eq!(out.body, raw);
        }

        // Oversized (> 8 MiB) body fails open without parsing.
        let huge = Bytes::from(vec![b' '; MAX_CANONICALIZE_BODY_BYTES + 1]);
        let out = canonicalize_tools_body(ToolRoute::OpenAiChatCompletions, huge.clone());
        assert!(!out.changed);
        assert_eq!(out.body.len(), huge.len());
    }
}
