//! Rule: `openai-stream-missing-include-usage`
//!
//! Detects OpenAI `chat.completions.create(..., stream=True)` (Python) and
//! `chat.completions.create({ ..., stream: true })` (TypeScript/JavaScript)
//! calls that omit `stream_options` with `include_usage: true`.
//!
//! By default, OpenAI streaming Chat Completions omit the `usage` object from
//! streamed chunks, blinding cost-attribution, token-accounting, and prompt
//! cache-hit observability unless `stream_options={"include_usage": True}` /
//! `stream_options: { include_usage: true }` is set.

use tt_inspect_core::ast::call_sites;
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, find_top_level_arg, has_opaque_spread_or_splat,
    is_boolean_false, is_boolean_true, is_nullish_literal, is_test_fixture, looks_like_openai_sdk,
    non_comment_named_children, unwrap_wrappers, ArgMatch,
};
use super::resolve::uses_non_vendor_endpoint;

/// Fires on streaming OpenAI `chat.completions.create` calls missing
/// `stream_options` with `include_usage: true`.
pub struct OpenaiStreamMissingIncludeUsageRule;

impl OpenaiStreamMissingIncludeUsageRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for OpenaiStreamMissingIncludeUsageRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_chat_completions_create_callee(callee: &str, _call_text: &str) -> bool {
    callee.ends_with("chat.completions.create")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamOptionsIssue {
    MissingStreamOptions,
    NullishStreamOptions,
    MissingIncludeUsage,
    IncludeUsageFalse,
}

fn inspect_stream_options_map(
    map_node: Node<'_>,
    source: &str,
    language: Language,
) -> Option<StreamOptionsIssue> {
    let has_map_spread = non_comment_named_children(map_node)
        .iter()
        .any(|c| matches!(c.kind(), "dictionary_splat" | "spread_element"));

    match find_pair_in_map(map_node, source, &["include_usage"]) {
        Some(ArgMatch::JsShorthand) => None,
        Some(ArgMatch::Value(val)) => {
            if is_boolean_true(val, source, language) {
                None
            } else if is_boolean_false(val, source, language)
                || is_nullish_literal(val, source, language)
            {
                Some(StreamOptionsIssue::IncludeUsageFalse)
            } else {
                // Dynamic boolean expression — do not false-positive.
                None
            }
        }
        None => {
            if has_map_spread {
                None
            } else {
                Some(StreamOptionsIssue::MissingIncludeUsage)
            }
        }
    }
}

fn inspect_python_dict_call(call_node: Node<'_>, source: &str) -> Option<StreamOptionsIssue> {
    let callee = call_node
        .child_by_field_name("function")?
        .utf8_text(source.as_bytes())
        .ok()?
        .trim();
    if callee != "dict" {
        return None;
    }

    match find_top_level_arg(call_node, source, Language::Python, &["include_usage"]) {
        Some(ArgMatch::Value(val)) => {
            if is_boolean_true(val, source, Language::Python) {
                None
            } else if is_boolean_false(val, source, Language::Python)
                || is_nullish_literal(val, source, Language::Python)
            {
                Some(StreamOptionsIssue::IncludeUsageFalse)
            } else {
                None
            }
        }
        Some(ArgMatch::JsShorthand) => None,
        None => {
            if has_opaque_spread_or_splat(call_node, Language::Python) {
                None
            } else {
                Some(StreamOptionsIssue::MissingIncludeUsage)
            }
        }
    }
}

fn inspect_streaming_call(
    call: Node<'_>,
    source: &str,
    language: Language,
) -> Option<StreamOptionsIssue> {
    // Only flag calls where `stream` is explicitly literal True / true.
    let Some(ArgMatch::Value(stream_val)) = find_top_level_arg(call, source, language, &["stream"])
    else {
        return None;
    };
    if !is_boolean_true(stream_val, source, language) {
        return None;
    }

    match find_top_level_arg(call, source, language, &["stream_options"]) {
        None => {
            if has_opaque_spread_or_splat(call, language) {
                None
            } else {
                Some(StreamOptionsIssue::MissingStreamOptions)
            }
        }
        Some(ArgMatch::JsShorthand) => None,
        Some(ArgMatch::Value(val)) => {
            if is_nullish_literal(val, source, language) {
                return Some(StreamOptionsIssue::NullishStreamOptions);
            }
            let inner = unwrap_wrappers(val);
            match language {
                Language::Python => match inner.kind() {
                    "dictionary" => inspect_stream_options_map(inner, source, language),
                    "call" => inspect_python_dict_call(inner, source),
                    // Dynamic variable/attribute/expression — zero false positives.
                    _ => None,
                },
                Language::Typescript | Language::Javascript => {
                    if inner.kind() == "object" {
                        inspect_stream_options_map(inner, source, language)
                    } else {
                        None
                    }
                }
                Language::Markdown => None,
            }
        }
    }
}

impl Rule for OpenaiStreamMissingIncludeUsageRule {
    fn id(&self) -> &'static str {
        "openai-stream-missing-include-usage"
    }

    fn severity(&self) -> Severity {
        Severity::Medium
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Python, Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        if is_test_fixture(path) {
            return vec![];
        }
        if !looks_like_openai_sdk(source) || !source.contains("chat.completions.create") {
            return vec![];
        }
        // Not every OpenAI-compatible server accepts `stream_options`.
        if uses_non_vendor_endpoint(source) {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let calls = call_sites(&tree, source);
        if !calls
            .iter()
            .any(|c| is_chat_completions_create_callee(&c.callee, &c.text))
        {
            return vec![];
        }

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, is_chat_completions_create_callee) {
            let Some(issue) = inspect_streaming_call(call.node, source, language) else {
                continue;
            };

            let callee = call.callee;
            let detail = match issue {
                StreamOptionsIssue::MissingStreamOptions => "omits `stream_options`",
                StreamOptionsIssue::NullishStreamOptions => "sets `stream_options` to null/None",
                StreamOptionsIssue::MissingIncludeUsage => {
                    "passes `stream_options` without `include_usage: true`"
                }
                StreamOptionsIssue::IncludeUsageFalse => {
                    "sets `stream_options.include_usage` to false"
                }
            };
            let fix_hint = match language {
                Language::Python => {
                    "Pass `stream_options={\"include_usage\": True}` to `chat.completions.create(...)` \
                     so the final chunk includes token usage and prompt-cache metrics."
                        .to_string()
                }
                _ => "Pass `stream_options: { include_usage: true }` to `chat.completions.create({...})` \
                     so the final chunk includes token usage and prompt-cache metrics."
                    .to_string(),
            };

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "OpenAI {callee}() enables `stream` but {detail}. Without `include_usage`, \
                     streamed Chat Completions omit token usage and cached-token telemetry."
                ),
                confidence: 0.92,
                fix_hint: Some(fix_hint),
            });
        }

        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_fires_when_stream_true_missing_include_usage() {
        let rule = OpenaiStreamMissingIncludeUsageRule::new();

        let py_missing = r#"
from openai import OpenAI
client = OpenAI()
stream = client.chat.completions.create(
    model="gpt-5.4",
    messages=[{"role": "user", "content": "hi"}],
    stream=True,
)
"#;
        let f1 = rule.check(py_missing, Language::Python, "/src/chat.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "openai-stream-missing-include-usage");
        assert_eq!(f1[0].severity, Severity::Medium);
        assert!(f1[0]
            .fix_hint
            .as_deref()
            .unwrap()
            .contains(r#"stream_options={"include_usage": True}"#));

        let py_empty_opts = r#"
from openai import AsyncOpenAI
client = AsyncOpenAI()
stream = await client.chat.completions.create(
    model="gpt-5.4",
    messages=[{"role": "user", "content": "hi"}],
    stream=True,
    stream_options={},
)
"#;
        assert_eq!(
            rule.check(py_empty_opts, Language::Python, "/src/chat.py")
                .len(),
            1
        );

        let py_false_usage = r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    messages=[{"role": "user", "content": "hi"}],
    stream=True,
    stream_options={"include_usage": False},
)
"#;
        assert_eq!(
            rule.check(py_false_usage, Language::Python, "/src/chat.py")
                .len(),
            1
        );
    }

    #[test]
    fn ts_and_js_fire_when_stream_true_missing_include_usage() {
        let rule = OpenaiStreamMissingIncludeUsageRule::new();

        let ts_missing = r#"
import OpenAI from "openai";
const client = new OpenAI();
const stream = await client.chat.completions.create({
  model: "gpt-5.4",
  messages: [{ role: "user", content: "hi" }],
  stream: true,
});
"#;
        let f1 = rule.check(ts_missing, Language::Typescript, "/src/chat.ts");
        assert_eq!(f1.len(), 1);
        assert!(f1[0]
            .fix_hint
            .as_deref()
            .unwrap()
            .contains("stream_options: { include_usage: true }"));

        let js_false = r#"
const OpenAI = require("openai");
const client = new OpenAI();
client.chat.completions.create({
  model: "gpt-5.4",
  messages: [{ role: "user", content: "hi" }],
  stream: true,
  stream_options: { include_usage: false },
});
"#;
        assert_eq!(
            rule.check(js_false, Language::Javascript, "/src/chat.js")
                .len(),
            1
        );
    }

    #[test]
    fn negative_cases_have_zero_false_positives() {
        let rule = OpenaiStreamMissingIncludeUsageRule::new();

        // Properly configured Python.
        let py_ok = r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    messages=[{"role": "user", "content": "hi"}],
    stream=True,
    stream_options={"include_usage": True},
)
"#;
        assert!(rule
            .check(py_ok, Language::Python, "/src/chat.py")
            .is_empty());

        // Properly configured TypeScript.
        let ts_ok = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  messages: [{ role: "user", content: "hi" }],
  stream: true,
  stream_options: { include_usage: true },
});
"#;
        assert!(rule
            .check(ts_ok, Language::Typescript, "/src/chat.ts")
            .is_empty());

        // Non-streaming call.
        let py_non_stream = r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        assert!(rule
            .check(py_non_stream, Language::Python, "/src/chat.py")
            .is_empty());

        // Dynamic stream_options variable / spread.
        let ts_dynamic = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  messages: [{ role: "user", content: "hi" }],
  stream: true,
  stream_options: buildStreamOptions(),
});
"#;
        assert!(rule
            .check(ts_dynamic, Language::Typescript, "/src/chat.ts")
            .is_empty());

        let ts_spread = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  messages,
  stream: true,
  ...defaultStreamConfig,
});
"#;
        assert!(rule
            .check(ts_spread, Language::Typescript, "/src/chat.ts")
            .is_empty());

        // Responses API does not use stream_options.include_usage.
        let py_responses = r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(model="gpt-5.4", input="hi", stream=True)
"#;
        assert!(rule
            .check(py_responses, Language::Python, "/src/chat.py")
            .is_empty());
    }
}
