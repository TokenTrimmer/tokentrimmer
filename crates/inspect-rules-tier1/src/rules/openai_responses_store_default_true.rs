//! Rule: `openai-responses-store-default-true`
//!
//! Detects OpenAI `responses.create(...)` calls that either omit `store`
//! (defaulting to `store=true`, which persists prompts and responses
//! server-side on OpenAI) or explicitly set `store=True` / `store: true`,
//! unless the call also specifies `previous_response_id` (indicating
//! intentional stateful thread resumption).

use tt_inspect_core::ast::call_sites;
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_top_level_arg, is_nullish_literal, is_test_fixture,
    non_comment_named_children, unwrap_wrappers, ArgMatch,
};

/// Fires on OpenAI `responses.create(...)` calls that persist responses
/// server-side by default or explicitly (`store=True` / `store: true`) without
/// using `previous_response_id`.
pub struct OpenaiResponsesStoreDefaultTrueRule;

impl OpenaiResponsesStoreDefaultTrueRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for OpenaiResponsesStoreDefaultTrueRule {
    fn default() -> Self {
        Self::new()
    }
}

fn looks_like_openai_sdk(source: &str) -> bool {
    source.contains("from openai")
        || source.contains("import openai")
        || source.contains("\"openai\"")
        || source.contains("'openai'")
        || source.contains("OpenAI(")
        || source.contains("new OpenAI")
        || source.contains("AsyncOpenAI")
        || source.contains("AzureOpenAI")
}

fn is_responses_create_callee(callee: &str, _call_text: &str) -> bool {
    callee.ends_with("responses.create")
}

fn is_boolean_true(node: Node<'_>, source: &str, language: Language) -> bool {
    let node = unwrap_wrappers(node);
    let raw = node.utf8_text(source.as_bytes()).unwrap_or("").trim();
    match language {
        Language::Python => node.kind() == "true" || raw == "True",
        Language::Typescript | Language::Javascript => node.kind() == "true" || raw == "true",
        Language::Markdown => false,
    }
}

/// Returns `true` when the call's argument container has inline named arguments
/// and no opaque splat/spread that could already be setting `store=False` or
/// `previous_response_id`.
fn has_inline_args_without_opaque_spread(call: Node<'_>, language: Language) -> bool {
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let children = non_comment_named_children(args);
    if children.is_empty() {
        return false;
    }

    match language {
        Language::Python => {
            let mut has_inline = false;
            for child in children {
                match child.kind() {
                    "keyword_argument" => has_inline = true,
                    "dictionary_splat" => {
                        let inner = non_comment_named_children(child);
                        let Some(first) = inner.first().copied() else {
                            return false;
                        };
                        if first.kind() == "dictionary" {
                            // Reject inline dict that itself contains `**other`.
                            if non_comment_named_children(first)
                                .iter()
                                .any(|c| c.kind() == "dictionary_splat")
                            {
                                return false;
                            }
                            has_inline = true;
                        } else {
                            // Opaque `**kwargs` variable splat.
                            return false;
                        }
                    }
                    "list_splat" => return false,
                    _ => {}
                }
            }
            has_inline
        }
        Language::Typescript | Language::Javascript => {
            let Some(first_arg) = children.first().copied() else {
                return false;
            };
            let first_arg = unwrap_wrappers(first_arg);
            if first_arg.kind() != "object" {
                return false;
            }
            let props = non_comment_named_children(first_arg);
            if props.is_empty() {
                return false;
            }
            !props.iter().any(|p| p.kind() == "spread_element")
        }
        Language::Markdown => false,
    }
}

enum StoreIssue {
    ExplicitTrue,
    OmittedDefaultTrue,
}

fn inspect_responses_call(call: Node<'_>, source: &str, language: Language) -> Option<StoreIssue> {
    // Skip intentional stateful thread resumption via `previous_response_id`.
    match find_top_level_arg(call, source, language, &["previous_response_id"]) {
        Some(ArgMatch::JsShorthand) => return None,
        Some(ArgMatch::Value(val)) if !is_nullish_literal(val, source, language) => return None,
        _ => {}
    }

    match find_top_level_arg(call, source, language, &["store"]) {
        Some(ArgMatch::Value(val)) => {
            if is_boolean_true(val, source, language) {
                Some(StoreIssue::ExplicitTrue)
            } else {
                None
            }
        }
        Some(ArgMatch::JsShorthand) => None,
        None => {
            if has_inline_args_without_opaque_spread(call, language) {
                Some(StoreIssue::OmittedDefaultTrue)
            } else {
                None
            }
        }
    }
}

impl Rule for OpenaiResponsesStoreDefaultTrueRule {
    fn id(&self) -> &'static str {
        "openai-responses-store-default-true"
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
        if !looks_like_openai_sdk(source) || !source.contains("responses.create") {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let calls = call_sites(&tree, source);
        if !calls
            .iter()
            .any(|c| is_responses_create_callee(&c.callee, &c.text))
        {
            return vec![];
        }

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, is_responses_create_callee) {
            let Some(issue) = inspect_responses_call(call.node, source, language) else {
                continue;
            };

            let callee = call.callee;
            let detail = match issue {
                StoreIssue::ExplicitTrue => "explicitly sets `store` to true without `previous_response_id`",
                StoreIssue::OmittedDefaultTrue => "omits `store` (OpenAI Responses API defaults to `store=true`) without `previous_response_id`",
            };
            let fix_hint = match language {
                Language::Python => {
                    "Set `store=False` in `responses.create(...)` unless server-side response \
                     storage or `previous_response_id` chaining is explicitly required."
                        .to_string()
                }
                _ => "Set `store: false` in `responses.create({...})` unless server-side response \
                     storage or `previous_response_id` chaining is explicitly required."
                    .to_string(),
            };

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "OpenAI {callee}() {detail}, persisting prompts and responses server-side by \
                     default. Set store to false for stateless calls to avoid unintended data \
                     retention."
                ),
                confidence: 0.90,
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
    fn python_detects_omitted_and_explicit_true_store() {
        let rule = OpenaiResponsesStoreDefaultTrueRule::new();

        let py_omitted = r#"
from openai import OpenAI
client = OpenAI()
resp = client.responses.create(
    model="gpt-5.4",
    input="Summarize this invoice.",
)
"#;
        let f1 = rule.check(py_omitted, Language::Python, "/src/billing.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "openai-responses-store-default-true");
        assert_eq!(f1[0].severity, Severity::Medium);
        assert!(f1[0].fix_hint.as_deref().unwrap().contains("store=False"));

        let py_explicit = r#"
from openai import AsyncOpenAI
client = AsyncOpenAI()
resp = await client.responses.create(
    model="gpt-5.4",
    input="Extract names.",
    store=True,
)
"#;
        let f2 = rule.check(py_explicit, Language::Python, "/src/billing.py");
        assert_eq!(f2.len(), 1);
    }

    #[test]
    fn typescript_and_js_detect_omitted_and_explicit_true_store() {
        let rule = OpenaiResponsesStoreDefaultTrueRule::new();

        let ts_omitted = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  input: "Classify ticket",
});
"#;
        let f1 = rule.check(ts_omitted, Language::Typescript, "/src/triage.ts");
        assert_eq!(f1.len(), 1);
        assert!(f1[0].fix_hint.as_deref().unwrap().contains("store: false"));

        let js_true = r#"
const OpenAI = require("openai");
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  input: "Hello",
  store: true,
});
"#;
        assert_eq!(
            rule.check(js_true, Language::Javascript, "/src/triage.js")
                .len(),
            1
        );
    }

    #[test]
    fn negative_store_false_previous_response_id_and_non_openai() {
        let rule = OpenaiResponsesStoreDefaultTrueRule::new();

        let py_false = r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(model="gpt-5.4", input="hi", store=False)
"#;
        assert!(rule
            .check(py_false, Language::Python, "/src/app.py")
            .is_empty());

        let ts_false = r#"
import OpenAI from "openai";
const client = new OpenAI();
client.responses.create({ model: "gpt-5.4", input: "hi", store: false });
"#;
        assert!(rule
            .check(ts_false, Language::Typescript, "/src/app.ts")
            .is_empty());

        let py_prev_id = r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    previous_response_id=prev_id,
    input="Follow up",
)
"#;
        assert!(rule
            .check(py_prev_id, Language::Python, "/src/app.py")
            .is_empty());

        let ts_prev_id_with_true = r#"
import OpenAI from "openai";
const client = new OpenAI();
client.responses.create({
  model: "gpt-5.4",
  previous_response_id: prevId,
  store: true,
  input: "Follow up",
});
"#;
        assert!(rule
            .check(ts_prev_id_with_true, Language::Typescript, "/src/app.ts")
            .is_empty());

        // Non-OpenAI helper with responses.create must not fire.
        let non_openai = r#"
from flask import responses
responses.create(status=200, body="ok")
"#;
        assert!(rule
            .check(non_openai, Language::Python, "/src/web.py")
            .is_empty());
    }
}
