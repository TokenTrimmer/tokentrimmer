//! Rule: `openai-web-search-high-context-size`
//!
//! Detects OpenAI web search tool configurations (`type: "web_search"` or
//! `type: "web_search_preview*"`) or Chat Completions `web_search_options`
//! setting literal `search_context_size` to `"high"`.
//!
//! `search_context_size: "high"` pulls significantly more web-search context
//! tokens and carries higher per-call search surcharges than `"medium"` (the
//! default) or `"low"`.

use std::collections::HashSet;

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    find_pair_in_map, is_test_fixture, non_comment_named_children, pair_key_name,
    plain_string_literal_value, unwrap_wrappers, ArgMatch,
};

/// Fires when an OpenAI `web_search` / `web_search_preview*` tool object or
/// `web_search_options` sets literal `search_context_size` to `"high"`.
pub struct OpenaiWebSearchHighContextSizeRule;

impl OpenaiWebSearchHighContextSizeRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for OpenaiWebSearchHighContextSizeRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_web_search_tool_type(tool_type: &str) -> bool {
    tool_type == "web_search" || tool_type.starts_with("web_search_preview")
}

fn find_high_context_size_in_map<'a>(
    map: Node<'a>,
    source: &'a str,
    language: Language,
) -> Option<Node<'a>> {
    let Some(ArgMatch::Value(val)) = find_pair_in_map(map, source, &["search_context_size"]) else {
        return None;
    };
    let inner = unwrap_wrappers(val);
    let text = plain_string_literal_value(inner, source, language)?;
    text.eq_ignore_ascii_case("high").then_some(inner)
}

fn find_high_context_size_in_py_dict_call<'a>(call: Node<'a>, source: &'a str) -> Option<Node<'a>> {
    let bytes = source.as_bytes();
    let func = call.child_by_field_name("function")?;
    if func.utf8_text(bytes).ok().map(str::trim) != Some("dict") {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    for child in non_comment_named_children(args) {
        if child.kind() == "keyword_argument" {
            let name = child
                .child_by_field_name("name")
                .and_then(|n| n.utf8_text(bytes).ok())
                .map(str::trim);
            if name == Some("search_context_size") {
                let val = child.child_by_field_name("value")?;
                let text = plain_string_literal_value(val, source, Language::Python)?;
                if text.eq_ignore_ascii_case("high") {
                    return Some(val);
                }
            }
        }
    }
    None
}

fn check_py_dict_call_web_search<'a>(call: Node<'a>, source: &'a str) -> Option<Node<'a>> {
    let bytes = source.as_bytes();
    let func = call.child_by_field_name("function")?;
    if func.utf8_text(bytes).ok().map(str::trim) != Some("dict") {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    let mut is_web_search = false;
    let mut high_val = None;
    for child in non_comment_named_children(args) {
        if child.kind() != "keyword_argument" {
            continue;
        }
        let Some(name) = child
            .child_by_field_name("name")
            .and_then(|n| n.utf8_text(bytes).ok())
            .map(str::trim)
        else {
            continue;
        };
        let Some(val) = child.child_by_field_name("value") else {
            continue;
        };
        if name == "type" {
            if let Some(t) = plain_string_literal_value(val, source, Language::Python) {
                if is_web_search_tool_type(t) {
                    is_web_search = true;
                }
            }
        } else if name == "search_context_size" {
            if let Some(s) = plain_string_literal_value(val, source, Language::Python) {
                if s.eq_ignore_ascii_case("high") {
                    high_val = Some(val);
                }
            }
        }
    }
    if is_web_search {
        high_val
    } else {
        None
    }
}

fn is_map_kind(node: Node<'_>, language: Language) -> bool {
    match language {
        Language::Python => node.kind() == "dictionary",
        Language::Typescript | Language::Javascript => node.kind() == "object",
        Language::Markdown => false,
    }
}

impl Rule for OpenaiWebSearchHighContextSizeRule {
    fn id(&self) -> &'static str {
        "openai-web-search-high-context-size"
    }

    fn severity(&self) -> Severity {
        Severity::Medium
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Python, Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        if is_test_fixture(path) || !source.contains("search_context_size") {
            return vec![];
        }
        if !source.contains("web_search") {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let bytes = source.as_bytes();
        let mut seen_spans: HashSet<(usize, usize)> = HashSet::new();
        let mut hits: Vec<(u32, &'static str)> = Vec::new();
        let mut stack = vec![tree.root_node()];

        while let Some(node) = stack.pop() {
            // Pattern 1: `web_search` / `web_search_preview*` tool dict or object literal.
            if is_map_kind(node, language) {
                if let Some(ArgMatch::Value(type_val)) = find_pair_in_map(node, source, &["type"]) {
                    if plain_string_literal_value(type_val, source, language)
                        .is_some_and(is_web_search_tool_type)
                    {
                        if let Some(val_node) =
                            find_high_context_size_in_map(node, source, language)
                        {
                            if seen_spans.insert((val_node.start_byte(), val_node.end_byte())) {
                                hits.push((
                                    val_node.start_position().row as u32 + 1,
                                    "web_search tool",
                                ));
                            }
                        }
                    }
                }
            }

            // Pattern 1b: Python `dict(type="web_search_preview", search_context_size="high")`.
            if language == Language::Python && node.kind() == "call" {
                if let Some(val_node) = check_py_dict_call_web_search(node, source) {
                    if seen_spans.insert((val_node.start_byte(), val_node.end_byte())) {
                        hits.push((val_node.start_position().row as u32 + 1, "web_search tool"));
                    }
                }
            }

            // Pattern 2: `web_search_options={"search_context_size": "high"}` /
            // `web_search_options: { search_context_size: "high" }`.
            let web_search_opts_val = match node.kind() {
                "keyword_argument" if language == Language::Python => node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .filter(|n| n.trim() == "web_search_options")
                    .and_then(|_| node.child_by_field_name("value")),
                "pair" => pair_key_name(node, source)
                    .filter(|&k| k == "web_search_options")
                    .and_then(|_| node.child_by_field_name("value")),
                _ => None,
            };

            if let Some(opts_val) = web_search_opts_val {
                let inner = unwrap_wrappers(opts_val);
                let found = if is_map_kind(inner, language) {
                    find_high_context_size_in_map(inner, source, language)
                } else if language == Language::Python && inner.kind() == "call" {
                    find_high_context_size_in_py_dict_call(inner, source)
                } else {
                    None
                };
                if let Some(val_node) = found {
                    if seen_spans.insert((val_node.start_byte(), val_node.end_byte())) {
                        hits.push((
                            val_node.start_position().row as u32 + 1,
                            "web_search_options",
                        ));
                    }
                }
            }

            let children = non_comment_named_children(node);
            for child in children.into_iter().rev() {
                stack.push(child);
            }
        }

        hits.sort_by_key(|(line, _)| *line);
        hits.into_iter()
            .map(|(line, ctx)| Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line,
                message: format!(
                    "OpenAI {ctx} sets `search_context_size` to \"high\". High web-search context \
                     size injects larger search payloads and increases per-call web-search billing \
                     compared to \"medium\" or \"low\"."
                ),
                confidence: 0.94,
                fix_hint: Some(
                    "Lower `search_context_size` to \"medium\" (or \"low\" for quick lookups) \
                     unless deep multi-source synthesis requires \"high\"."
                        .to_string(),
                ),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_web_search_tool_and_web_search_options_high() {
        let rule = OpenaiWebSearchHighContextSizeRule::new();

        let py_responses = r#"
from openai import OpenAI
client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    tools=[{"type": "web_search_preview", "search_context_size": "high"}],
    max_tool_calls=5,
    input="Latest Rust release notes",
)
"#;
        let f1 = rule.check(py_responses, Language::Python, "/src/search.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "openai-web-search-high-context-size");
        assert_eq!(f1[0].severity, Severity::Medium);

        let py_chat = r#"
from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4o-search-preview",
    web_search_options={"search_context_size": "high"},
    messages=[{"role": "user", "content": "News today"}],
)
"#;
        assert_eq!(
            rule.check(py_chat, Language::Python, "/src/search.py")
                .len(),
            1
        );

        let ts_responses = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  tools: [{ type: "web_search", search_context_size: 'high' }],
  max_tool_calls: 5,
  input: "Latest docs",
});
"#;
        assert_eq!(
            rule.check(ts_responses, Language::Typescript, "/src/search.ts")
                .len(),
            1
        );

        let js_chat = r#"
const OpenAI = require("openai");
const client = new OpenAI();
client.chat.completions.create({
  model: "gpt-4o-search-preview",
  web_search_options: { search_context_size: "high" },
  messages: [{ role: "user", content: "hi" }],
});
"#;
        assert_eq!(
            rule.check(js_chat, Language::Javascript, "/src/search.js")
                .len(),
            1
        );
    }

    #[test]
    fn negative_cases_have_zero_false_positives() {
        let rule = OpenaiWebSearchHighContextSizeRule::new();

        // Medium or low is safe.
        let py_med = r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    tools=[{"type": "web_search_preview", "search_context_size": "medium"}],
    max_tool_calls=5,
    input="hi",
)
"#;
        assert!(rule
            .check(py_med, Language::Python, "/src/search.py")
            .is_empty());

        // Dynamic variable is safe.
        let ts_var = r#"
import OpenAI from "openai";
const client = new OpenAI();
client.chat.completions.create({
  model: "gpt-4o-search-preview",
  web_search_options: { search_context_size: contextSize },
  messages: [],
});
"#;
        assert!(rule
            .check(ts_var, Language::Typescript, "/src/search.ts")
            .is_empty());

        // Non-web_search tool type must not fire.
        let py_file_search = r#"
TOOL = {"type": "file_search", "search_context_size": "high"}
"#;
        assert!(rule
            .check(py_file_search, Language::Python, "/src/tools.py")
            .is_empty());

        // Commented code must not fire.
        let ts_comment = r#"
// tools: [{ type: "web_search_preview", search_context_size: "high" }]
const x = 1;
"#;
        assert!(rule
            .check(ts_comment, Language::Typescript, "/src/tools.ts")
            .is_empty());
    }
}
