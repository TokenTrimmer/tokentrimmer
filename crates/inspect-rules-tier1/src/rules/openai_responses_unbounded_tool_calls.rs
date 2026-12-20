//! Rule: `openai-responses-unbounded-tool-calls`
//!
//! Detects OpenAI `responses.create(...)` calls that pass a non-empty `tools`
//! argument without an explicit `max_tool_calls` cap (or with `max_tool_calls`
//! set to nullish or a literal integer `> 25`).
//!
//! Built-in and function tool loops inside the OpenAI Responses API can chain
//! many sequential tool invocations per request, multiplying billed input and
//! tool-execution costs when left uncapped.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_top_level_arg, has_opaque_spread_or_splat,
    is_nullish_literal, is_test_fixture, looks_like_openai_sdk, non_comment_named_children,
    parse_unsigned_int_literal, unwrap_wrappers, ArgMatch,
};

/// Maximum literal `max_tool_calls` allowed before flagging as excessive.
pub const MAX_SAFE_OPENAI_TOOL_CALLS: u64 = 25;

/// Fires on OpenAI `responses.create(...)` calls passing non-empty `tools`
/// when `max_tool_calls` is omitted, nullish, or literal `> 25`.
pub struct OpenaiResponsesUnboundedToolCallsRule;

impl OpenaiResponsesUnboundedToolCallsRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for OpenaiResponsesUnboundedToolCallsRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_responses_create_callee(callee: &str, _call_text: &str) -> bool {
    callee.ends_with("responses.create")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolCallsIssue {
    Omitted,
    Nullish,
    Excessive(u64),
}

fn has_non_empty_tools(call: Node<'_>, source: &str, language: Language) -> bool {
    match find_top_level_arg(call, source, language, &["tools"]) {
        None => false,
        Some(ArgMatch::JsShorthand) => true,
        Some(ArgMatch::Value(val)) => {
            if is_nullish_literal(val, source, language) {
                return false;
            }
            let inner = unwrap_wrappers(val);
            let is_empty_seq = match language {
                Language::Python => {
                    matches!(inner.kind(), "list" | "tuple" | "set")
                        && non_comment_named_children(inner).is_empty()
                }
                Language::Typescript | Language::Javascript => {
                    inner.kind() == "array" && non_comment_named_children(inner).is_empty()
                }
                Language::Markdown => true,
            };
            !is_empty_seq
        }
    }
}

fn inspect_responses_tool_calls(
    call: Node<'_>,
    source: &str,
    language: Language,
) -> Option<ToolCallsIssue> {
    if has_opaque_spread_or_splat(call, language) {
        return None;
    }
    if !has_non_empty_tools(call, source, language) {
        return None;
    }

    match find_top_level_arg(call, source, language, &["max_tool_calls"]) {
        None => Some(ToolCallsIssue::Omitted),
        Some(ArgMatch::JsShorthand) => None,
        Some(ArgMatch::Value(val)) => {
            if is_nullish_literal(val, source, language) {
                return Some(ToolCallsIssue::Nullish);
            }
            if let Some(limit) = parse_unsigned_int_literal(val, source, language) {
                if limit > MAX_SAFE_OPENAI_TOOL_CALLS {
                    return Some(ToolCallsIssue::Excessive(limit));
                }
            }
            None
        }
    }
}

impl Rule for OpenaiResponsesUnboundedToolCallsRule {
    fn id(&self) -> &'static str {
        "openai-responses-unbounded-tool-calls"
    }

    fn severity(&self) -> Severity {
        Severity::High
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Python, Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        if is_test_fixture(path) {
            return vec![];
        }
        if !looks_like_openai_sdk(source)
            || !source.contains("responses.create")
            || !source.contains("tools")
        {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, is_responses_create_callee) {
            let Some(issue) = inspect_responses_tool_calls(call.node, source, language) else {
                continue;
            };

            let callee = call.callee;
            let (detail, fix_hint) = match issue {
                ToolCallsIssue::Omitted => (
                    "passes `tools` without setting `max_tool_calls`".to_string(),
                    match language {
                        Language::Python => {
                            "Set `max_tool_calls=10` (or `<= 25`) in `responses.create(...)` to cap built-in and function tool iterations."
                                .to_string()
                        }
                        _ => "Set `max_tool_calls: 10` (or `<= 25`) in `responses.create({...})` to cap built-in and function tool iterations."
                            .to_string(),
                    },
                ),
                ToolCallsIssue::Nullish => (
                    "passes `tools` with a nullish `max_tool_calls` value".to_string(),
                    match language {
                        Language::Python => {
                            "Replace nullish `max_tool_calls` with an explicit ceiling such as `max_tool_calls=10`."
                                .to_string()
                        }
                        _ => "Replace nullish `max_tool_calls` with an explicit ceiling such as `max_tool_calls: 10`."
                            .to_string(),
                    },
                ),
                ToolCallsIssue::Excessive(n) => (
                    format!(
                        "sets `max_tool_calls` to {n}, exceeding the recommended ceiling of {MAX_SAFE_OPENAI_TOOL_CALLS}"
                    ),
                    match language {
                        Language::Python => {
                            "Lower `max_tool_calls` to a tighter ceiling (e.g. `max_tool_calls=10`)."
                                .to_string()
                        }
                        _ => "Lower `max_tool_calls` to a tighter ceiling (e.g. `max_tool_calls: 10`)."
                            .to_string(),
                    },
                ),
            };

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "OpenAI {callee}() {detail}. Unbounded or overly high Responses API tool-call \
                     loops can trigger dozens of repeated tool executions and compound input token spend."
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
    fn detects_missing_nullish_and_excessive_max_tool_calls() {
        let rule = OpenaiResponsesUnboundedToolCallsRule::new();

        let py_missing = r#"
from openai import OpenAI
client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    tools=[{"type": "web_search_preview"}],
    input="Find recent benchmarks.",
)
"#;
        let f1 = rule.check(py_missing, Language::Python, "/src/agent.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "openai-responses-unbounded-tool-calls");
        assert_eq!(f1[0].severity, Severity::High);

        let py_nullish = r#"
from openai import OpenAI
client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    tools=MY_TOOLS,
    max_tool_calls=None,
    input="Run tools.",
)
"#;
        assert_eq!(
            rule.check(py_nullish, Language::Python, "/src/agent.py")
                .len(),
            1
        );

        let ts_excessive = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  tools: [{ type: "web_search" }],
  max_tool_calls: 40,
  input: "Research competitors.",
});
"#;
        let f3 = rule.check(ts_excessive, Language::Typescript, "/src/agent.ts");
        assert_eq!(f3.len(), 1);
        assert!(f3[0].message.contains("40"));

        let js_null = r#"
const OpenAI = require("openai");
const client = new OpenAI();
client.responses.create({
  model: "gpt-5.4",
  tools,
  max_tool_calls: undefined,
  input: "Check status.",
});
"#;
        assert_eq!(
            rule.check(js_null, Language::Javascript, "/src/agent.js")
                .len(),
            1
        );
    }

    #[test]
    fn negative_cases_have_zero_false_positives() {
        let rule = OpenaiResponsesUnboundedToolCallsRule::new();

        // Boundary max_tool_calls == 25.
        let py_boundary = r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    tools=[{"type": "web_search"}],
    max_tool_calls=25,
    input="Search.",
)
"#;
        assert!(rule
            .check(py_boundary, Language::Python, "/src/agent.py")
            .is_empty());

        // Empty tools list -> skipped.
        let ts_empty_tools = r#"
import OpenAI from "openai";
const client = new OpenAI();
client.responses.create({
  model: "gpt-5.4",
  tools: [],
  input: "No tools.",
});
"#;
        assert!(rule
            .check(ts_empty_tools, Language::Typescript, "/src/agent.ts")
            .is_empty());

        // Opaque spread/splat -> skipped.
        let py_splat = r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    tools=MY_TOOLS,
    **extra_opts,
)
"#;
        assert!(rule
            .check(py_splat, Language::Python, "/src/agent.py")
            .is_empty());

        let ts_spread = r#"
import OpenAI from "openai";
const client = new OpenAI();
client.responses.create({
  ...defaults,
  model: "gpt-5.4",
  tools: myTools,
  input: "hi",
});
"#;
        assert!(rule
            .check(ts_spread, Language::Typescript, "/src/agent.ts")
            .is_empty());

        // Dynamic max_tool_calls variable -> skipped.
        let py_dyn = r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    tools=MY_TOOLS,
    max_tool_calls=configured_cap,
    input="hi",
)
"#;
        assert!(rule
            .check(py_dyn, Language::Python, "/src/agent.py")
            .is_empty());

        // Non-OpenAI helper -> skipped.
        let non_openai = r#"
responses.create(tools=["a"], input="x")
"#;
        assert!(rule
            .check(non_openai, Language::Python, "/src/web.py")
            .is_empty());
    }
}
