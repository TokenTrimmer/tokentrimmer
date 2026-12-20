//! Rule: `anthropic-effort-max-or-high`
//!
//! Detects Anthropic `messages.create`, `messages.stream`, and
//! `beta.messages.create` calls setting inline
//! `output_config={"effort": "high" | "max"}` (Python) or
//! `output_config: { effort: "high" | "max" }` (TS/JS).
//!
//! Claude's `"high"` and `"max"` effort levels spend substantially more billed
//! thinking and output tokens per request; `"medium"` or `"low"` handles most
//! production workloads at lower cost and latency.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, find_top_level_arg, is_test_fixture,
    looks_like_anthropic_sdk, non_comment_named_children, plain_string_literal_value,
    unwrap_wrappers, ArgMatch,
};

/// Fires on Anthropic `messages.create` / `messages.stream` / `beta.messages.create`
/// calls setting inline `output_config.effort` to `"high"` or `"max"`.
pub struct AnthropicEffortMaxOrHighRule;

impl AnthropicEffortMaxOrHighRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for AnthropicEffortMaxOrHighRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_anthropic_messages_callee(callee: &str, _call_text: &str) -> bool {
    callee.ends_with("messages.create") || callee.ends_with("messages.stream")
}

fn find_high_or_max_effort<'a>(
    call: Node<'a>,
    source: &'a str,
    language: Language,
) -> Option<&'a str> {
    let Some(ArgMatch::Value(cfg_val)) =
        find_top_level_arg(call, source, language, &["output_config"])
    else {
        return None;
    };
    let inner = unwrap_wrappers(cfg_val);
    let bytes = source.as_bytes();

    match language {
        Language::Python => {
            if inner.kind() == "dictionary" {
                if non_comment_named_children(inner)
                    .iter()
                    .any(|c| c.kind() == "dictionary_splat")
                {
                    return None;
                }
                let Some(ArgMatch::Value(eff_val)) = find_pair_in_map(inner, source, &["effort"])
                else {
                    return None;
                };
                let text = plain_string_literal_value(eff_val, source, language)?;
                (text.eq_ignore_ascii_case("high") || text.eq_ignore_ascii_case("max"))
                    .then_some(text)
            } else if inner.kind() == "call" {
                let func = inner.child_by_field_name("function")?;
                if func.utf8_text(bytes).ok().map(str::trim) != Some("dict") {
                    return None;
                }
                let args = inner.child_by_field_name("arguments")?;
                let children = non_comment_named_children(args);
                if children
                    .iter()
                    .any(|c| matches!(c.kind(), "dictionary_splat" | "list_splat"))
                {
                    return None;
                }
                for child in children {
                    if child.kind() == "keyword_argument"
                        && child
                            .child_by_field_name("name")
                            .and_then(|n| n.utf8_text(bytes).ok())
                            .map(str::trim)
                            == Some("effort")
                    {
                        let eff_val = child.child_by_field_name("value")?;
                        let text = plain_string_literal_value(eff_val, source, language)?;
                        if text.eq_ignore_ascii_case("high") || text.eq_ignore_ascii_case("max") {
                            return Some(text);
                        }
                    }
                }
                None
            } else {
                None
            }
        }
        Language::Typescript | Language::Javascript => {
            if inner.kind() != "object" {
                return None;
            }
            if non_comment_named_children(inner)
                .iter()
                .any(|c| c.kind() == "spread_element")
            {
                return None;
            }
            let Some(ArgMatch::Value(eff_val)) = find_pair_in_map(inner, source, &["effort"])
            else {
                return None;
            };
            let text = plain_string_literal_value(eff_val, source, language)?;
            (text.eq_ignore_ascii_case("high") || text.eq_ignore_ascii_case("max")).then_some(text)
        }
        Language::Markdown => None,
    }
}

impl Rule for AnthropicEffortMaxOrHighRule {
    fn id(&self) -> &'static str {
        "anthropic-effort-max-or-high"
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
        if !looks_like_anthropic_sdk(source)
            || !source.contains("output_config")
            || !source.contains("effort")
        {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, is_anthropic_messages_callee) {
            let Some(effort) = find_high_or_max_effort(call.node, source, language) else {
                continue;
            };
            let callee = call.callee;
            let fix_hint = match language {
                Language::Python => {
                    "Set `output_config={\"effort\": \"medium\"}` (or `\"low\"`) unless benchmarks show this task needs high/max effort."
                        .to_string()
                }
                _ => "Set `output_config: { effort: \"medium\" }` (or `\"low\"`) unless benchmarks show this task needs high/max effort."
                    .to_string(),
            };

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "Anthropic {callee}() sets `output_config.effort` to \"{effort}\". High and max \
                     effort levels generate substantially more billed reasoning/output tokens; most \
                     workloads perform well at \"medium\" or \"low\"."
                ),
                confidence: 0.93,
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
    fn detects_high_and_max_effort_in_py_ts_js() {
        let rule = AnthropicEffortMaxOrHighRule::new();

        let py_high = r#"
import anthropic
client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-opus-4-7",
    max_tokens=4096,
    output_config={"effort": "high"},
    messages=[{"role": "user", "content": "Review."}],
)
"#;
        let f1 = rule.check(py_high, Language::Python, "/src/claude.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "anthropic-effort-max-or-high");
        assert_eq!(f1[0].severity, Severity::Medium);

        let py_beta_max = r#"
from anthropic import AsyncAnthropic
client = AsyncAnthropic()
resp = await client.beta.messages.create(
    model="claude-opus-4-7",
    max_tokens=8192,
    output_config={"effort": "max"},
    messages=[{"role": "user", "content": "Prove it."}],
)
"#;
        let f2 = rule.check(py_beta_max, Language::Python, "/src/claude.py");
        assert_eq!(f2.len(), 1);
        assert!(f2[0].message.contains("\"max\""));

        let ts_stream = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
const stream = client.messages.stream({
  model: "claude-opus-4-7",
  max_tokens: 4096,
  output_config: { effort: 'max' },
  messages: [{ role: "user", content: "Plan migration." }],
});
"#;
        assert_eq!(
            rule.check(ts_stream, Language::Typescript, "/src/claude.ts")
                .len(),
            1
        );

        let js_beta = r#"
const Anthropic = require("@anthropic-ai/sdk");
const client = new Anthropic();
client.beta.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 2048,
  output_config: { effort: "high" },
  messages: [{ role: "user", content: "Summarize." }],
});
"#;
        assert_eq!(
            rule.check(js_beta, Language::Javascript, "/src/claude.js")
                .len(),
            1
        );
    }

    #[test]
    fn negative_cases_have_zero_false_positives() {
        let rule = AnthropicEffortMaxOrHighRule::new();

        // Medium and low effort are safe.
        let py_med = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-opus-4-7",
    max_tokens=4096,
    output_config={"effort": "medium"},
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        assert!(rule
            .check(py_med, Language::Python, "/src/claude.py")
            .is_empty());

        // Dynamic variable is safe.
        let ts_var = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
client.messages.create({
  model: "claude-opus-4-7",
  max_tokens: 4096,
  output_config: { effort: selectedEffort },
  messages: [],
});
"#;
        assert!(rule
            .check(ts_var, Language::Typescript, "/src/claude.ts")
            .is_empty());

        // Non-Anthropic SDK helper -> skipped.
        let non_anthropic = r#"
messages.create(output_config={"effort": "max"})
"#;
        assert!(rule
            .check(non_anthropic, Language::Python, "/src/custom.py")
            .is_empty());
    }
}
