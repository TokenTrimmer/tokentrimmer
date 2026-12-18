//! Lossless deterministic tool-schema canonicalization (opt-in cache stabilizer).
//!
//! Provider prompt caches (Anthropic `cache_control`, OpenAI automatic prefix
//! caching) hash the serialized request prefix byte-for-byte. Dynamic tool
//! registries and hash-map-backed JSON builders frequently emit tool
//! definitions and nested JSON Schema properties in non-deterministic order
//! across requests or deploys, causing silent prefix-cache misses even when the
//! tools are semantically identical.
//!
//! This module provides pure, lossless canonicalization helpers:
//! 1. Recursively sort every JSON object's keys lexicographically (`BTreeMap`)
//!    inside tool schemas (`tools[].function.parameters` /
//!    `tools[].input_schema`) without altering any values, array ordering, or
//!    non-schema fields.
//! 2. Stably sort the `tools` slice by tool name, preserving relative order for
//!    any duplicate names.
//! 3. Preserve any trailing Anthropic `cache_control` breakpoint on the last
//!    tool slot so sorting never shifts a trailing tool-list breakpoint into
//!    the middle of the array.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::messages::{ChatCompletionRequest, Tool};

/// `tt_extras` key under which Anthropic `/v1/messages` ingress preserves
/// caller-supplied `cache_control` breakpoints across the canonical request.
const ANTHROPIC_CACHE_CONTROL_EXTRA_KEY: &str = "anthropic_cache_control";

/// Recursively canonicalize all JSON object keys in `value` into deterministic
/// lexicographical order (`BTreeMap`) without modifying any scalar values or
/// array element ordering.
#[must_use]
pub fn canonicalize_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let mut out = Map::with_capacity(map.len());
            for (k, v) in sorted {
                out.insert(k.clone(), canonicalize_json_value(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json_value).collect()),
        other => other.clone(),
    }
}

/// Losslessly canonicalize an OpenAI-format tool slice in place:
/// - recursively sorts every JSON object key in `tool.function.parameters`;
/// - stably sorts `tools` by `tool.function.name`.
pub fn canonicalize_tools(tools: &mut [Tool]) {
    for tool in tools.iter_mut() {
        tool.function.parameters = canonicalize_json_value(&tool.function.parameters);
    }
    tools.sort_by(|a, b| a.function.name.cmp(&b.function.name));
}

/// Generic lossless tool canonicalizer that also preserves a trailing cache
/// breakpoint marker (such as Anthropic's `cache_control`) on the last tool
/// slot across sorting.
///
/// If the original trailing tool carried a marker (`take_marker` returns
/// `Some`), it is removed before sorting and re-applied to the new trailing
/// tool slot after stably sorting by tool name. Markers on non-trailing tools
/// travel with their respective tool definitions.
pub fn canonicalize_tools_with_trailing_marker<T, M, NameFn, SchemaFn, TakeFn, SetFn>(
    tools: &mut [T],
    name_of: NameFn,
    mut schema_mut: SchemaFn,
    mut take_marker: TakeFn,
    mut set_marker: SetFn,
) where
    NameFn: Fn(&T) -> &str,
    SchemaFn: FnMut(&mut T) -> &mut Value,
    TakeFn: FnMut(&mut T) -> Option<M>,
    SetFn: FnMut(&mut T, M),
{
    if tools.is_empty() {
        return;
    }

    for tool in tools.iter_mut() {
        let schema = schema_mut(tool);
        *schema = canonicalize_json_value(schema);
    }

    let trailing_marker = tools.last_mut().and_then(&mut take_marker);
    tools.sort_by(|a, b| name_of(a).cmp(name_of(b)));
    if let (Some(marker), Some(last)) = (trailing_marker, tools.last_mut()) {
        set_marker(last, marker);
    }
}

/// Losslessly canonicalize `req.tools` in place, including preserving any
/// Anthropic `/v1/messages` caller-placed `cache_control` breakpoints stored in
/// `req.tt_extras["anthropic_cache_control"]["tools"]`.
///
/// When the caller placed a `cache_control` marker on the trailing tool slot
/// (`len - 1`), that marker stays anchored on the trailing slot after sorting
/// so the prompt-cache breakpoint continues to cover the full tool array.
pub fn canonicalize_chat_request_tools(req: &mut ChatCompletionRequest) {
    if req.tools.is_empty() {
        return;
    }

    for tool in &mut req.tools {
        tool.function.parameters = canonicalize_json_value(&tool.function.parameters);
    }

    let preserved_tool_markers: Option<BTreeMap<usize, Value>> = req
        .tt_extras
        .get(ANTHROPIC_CACHE_CONTROL_EXTRA_KEY)
        .and_then(|v| v.get("tools"))
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| k.parse::<usize>().ok().map(|idx| (idx, v.clone())))
                .collect()
        });

    let Some(mut marker_map) = preserved_tool_markers.filter(|m| !m.is_empty()) else {
        req.tools
            .sort_by(|a, b| a.function.name.cmp(&b.function.name));
        return;
    };

    let last_idx = req.tools.len() - 1;
    let trailing_marker = marker_map.remove(&last_idx);

    let mut paired: Vec<(Tool, Option<Value>)> = req
        .tools
        .drain(..)
        .enumerate()
        .map(|(idx, tool)| (tool, marker_map.remove(&idx)))
        .collect();

    // `slice::sort_by` is guaranteed stable: duplicate tool names preserve order.
    paired.sort_by(|(a, _), (b, _)| a.function.name.cmp(&b.function.name));

    let mut new_tools_map = Map::new();
    for (new_idx, (tool, marker)) in paired.into_iter().enumerate() {
        req.tools.push(tool);
        if let Some(m) = marker {
            new_tools_map.insert(new_idx.to_string(), m);
        }
    }

    if let Some(trailing) = trailing_marker {
        new_tools_map.insert(last_idx.to_string(), trailing);
    }

    if let Some(Value::Object(cc_obj)) = req.tt_extras.get_mut(ANTHROPIC_CACHE_CONTROL_EXTRA_KEY) {
        cc_obj.insert("tools".to_string(), Value::Object(new_tools_map));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{Message, MessageContent, ToolFunction};
    use serde_json::json;

    #[test]
    fn canonicalize_json_value_sorts_nested_keys_and_preserves_array_order() {
        let raw_a = r#"{
            "type": "object",
            "required": ["z", "a", "m"],
            "properties": {
                "zeta": { "type": "string", "description": "last" },
                "alpha": { "enum": ["second", "first"], "type": "string" }
            }
        }"#;
        let raw_b = r#"{
            "properties": {
                "alpha": { "type": "string", "enum": ["second", "first"] },
                "zeta": { "description": "last", "type": "string" }
            },
            "required": ["z", "a", "m"],
            "type": "object"
        }"#;

        let val_a: Value = serde_json::from_str(raw_a).unwrap();
        let val_b: Value = serde_json::from_str(raw_b).unwrap();

        let canon_a = canonicalize_json_value(&val_a);
        let canon_b = canonicalize_json_value(&val_b);

        let bytes_a = serde_json::to_string(&canon_a).unwrap();
        let bytes_b = serde_json::to_string(&canon_b).unwrap();
        assert_eq!(bytes_a, bytes_b, "serialized JSON must be byte-identical");

        // Array ordering must NEVER be altered.
        assert_eq!(canon_a["required"], json!(["z", "a", "m"]));
        assert_eq!(
            canon_a["properties"]["alpha"]["enum"],
            json!(["second", "first"])
        );

        // Top-level and nested object keys must be in sorted order.
        let top_keys: Vec<&str> = canon_a
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(top_keys, vec!["properties", "required", "type"]);
        let prop_keys: Vec<&str> = canon_a["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(prop_keys, vec!["alpha", "zeta"]);
    }

    #[test]
    fn canonicalize_tools_stably_sorts_by_name_and_preserves_ties() {
        let mut tools = vec![
            Tool {
                r#type: "function".into(),
                function: ToolFunction {
                    name: "zeta".into(),
                    description: Some("first zeta".into()),
                    parameters: serde_json::from_str(r#"{"z":1,"a":2}"#).unwrap(),
                },
            },
            Tool {
                r#type: "function".into(),
                function: ToolFunction {
                    name: "alpha".into(),
                    description: Some("only alpha".into()),
                    parameters: serde_json::from_str(r#"{"b":1,"a":2}"#).unwrap(),
                },
            },
            Tool {
                r#type: "function".into(),
                function: ToolFunction {
                    name: "zeta".into(),
                    description: Some("second zeta".into()),
                    parameters: serde_json::from_str(r#"{"y":1,"x":2}"#).unwrap(),
                },
            },
        ];

        canonicalize_tools(&mut tools);

        let names: Vec<&str> = tools.iter().map(|t| t.function.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "zeta", "zeta"]);
        assert_eq!(tools[1].function.description.as_deref(), Some("first zeta"));
        assert_eq!(
            tools[2].function.description.as_deref(),
            Some("second zeta")
        );
        assert_eq!(
            serde_json::to_string(&tools[0].function.parameters).unwrap(),
            r#"{"a":2,"b":1}"#
        );
    }

    #[test]
    fn canonicalize_chat_request_tools_preserves_trailing_anthropic_cache_control() {
        let mut req = ChatCompletionRequest {
            model: "claude-sonnet-4-6".into(),
            messages: vec![Message::User {
                content: MessageContent::Text("hi".into()),
                name: None,
            }],
            tools: vec![
                Tool {
                    r#type: "function".into(),
                    function: ToolFunction {
                        name: "zebra".into(),
                        description: None,
                        parameters: serde_json::from_str(r#"{"z":1,"a":2}"#).unwrap(),
                    },
                },
                Tool {
                    r#type: "function".into(),
                    function: ToolFunction {
                        name: "alpha".into(),
                        description: None,
                        parameters: serde_json::from_str(r#"{"b":1,"a":2}"#).unwrap(),
                    },
                },
            ],
            ..Default::default()
        };
        req.tt_extras.insert(
            ANTHROPIC_CACHE_CONTROL_EXTRA_KEY.into(),
            json!({
                "tools": {
                    "1": { "type": "ephemeral", "ttl": "1h" }
                }
            }),
        );

        canonicalize_chat_request_tools(&mut req);

        // Tools sorted alphabetically: alpha, zebra.
        assert_eq!(req.tools[0].function.name, "alpha");
        assert_eq!(req.tools[1].function.name, "zebra");

        // Trailing cache_control marker stays on index 1 (the last tool slot), NOT index 0!
        let cc_tools = req.tt_extras[ANTHROPIC_CACHE_CONTROL_EXTRA_KEY]["tools"]
            .as_object()
            .unwrap();
        assert!(cc_tools.get("0").is_none());
        assert_eq!(
            cc_tools.get("1"),
            Some(&json!({ "type": "ephemeral", "ttl": "1h" }))
        );

        // Parameter schema keys sorted deterministically.
        assert_eq!(
            serde_json::to_string(&req.tools[1].function.parameters).unwrap(),
            r#"{"a":2,"z":1}"#
        );
    }

    #[test]
    fn canonicalize_tools_with_trailing_marker_keeps_breakpoint_at_end() {
        #[derive(Debug)]
        struct FakeAnthropicTool {
            name: String,
            input_schema: Value,
            cache_control: Option<String>,
        }

        let mut tools = vec![
            FakeAnthropicTool {
                name: "write_file".into(),
                input_schema: serde_json::from_str(r#"{"z":1,"a":2}"#).unwrap(),
                cache_control: None,
            },
            FakeAnthropicTool {
                name: "read_file".into(),
                input_schema: serde_json::from_str(r#"{"y":1,"b":2}"#).unwrap(),
                cache_control: Some("ephemeral-1h".into()),
            },
        ];

        canonicalize_tools_with_trailing_marker(
            &mut tools,
            |t| &t.name,
            |t| &mut t.input_schema,
            |t| t.cache_control.take(),
            |t, m| t.cache_control = Some(m),
        );

        assert_eq!(tools[0].name, "read_file");
        assert_eq!(tools[0].cache_control, None);
        assert_eq!(tools[1].name, "write_file");
        assert_eq!(tools[1].cache_control.as_deref(), Some("ephemeral-1h"));
        assert_eq!(
            serde_json::to_string(&tools[0].input_schema).unwrap(),
            r#"{"b":2,"y":1}"#
        );
        assert_eq!(
            serde_json::to_string(&tools[1].input_schema).unwrap(),
            r#"{"a":2,"z":1}"#
        );
    }
}
