//! Rule: `openai-reasoning-deprecated-max-tokens`
//!
//! Detects OpenAI `chat.completions.create` calls targeting reasoning or
//! GPT-5/6 models (`o1*`, `o3*`, `o4-mini*`, `gpt-5*`, `gpt-6*`) that pass the
//! deprecated `max_tokens` parameter instead of `max_completion_tokens`.
//!
//! OpenAI's API reference: "`max_tokens` is deprecated. O-series models and some
//! other reasoning models reject it." `max_completion_tokens` replaces it and
//! limits reasoning and visible output together.

use tt_inspect_core::ast::call_sites;
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_top_level_arg, is_nullish_literal, is_test_fixture,
    looks_like_openai_sdk, ArgMatch,
};
use super::resolve::{uses_non_vendor_endpoint, FileCtx};

/// Fires on OpenAI `chat.completions.create` calls targeting reasoning/GPT-5/6
/// models that pass deprecated `max_tokens` without `max_completion_tokens`.
pub struct OpenaiReasoningDeprecatedMaxTokensRule;

impl OpenaiReasoningDeprecatedMaxTokensRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for OpenaiReasoningDeprecatedMaxTokensRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_chat_completions_create_callee(callee: &str, _call_text: &str) -> bool {
    callee.ends_with("chat.completions.create")
}

/// Returns `true` when `model` is an OpenAI reasoning or GPT-5/6 model that
/// requires `max_completion_tokens` instead of deprecated `max_tokens`
/// (`o1*`, `o3*`, `o4-mini*`, `gpt-5*`, `gpt-6*`).
pub fn is_reasoning_or_gpt56_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let m = lower.strip_prefix("openai/").unwrap_or(&lower);
    // The `-chat` variants do not reason and still accept `max_tokens`.
    if m.contains("-chat") {
        return false;
    }
    m == "o1"
        || m.starts_with("o1-")
        || m == "o3"
        || m.starts_with("o3-")
        || m == "o4-mini"
        || m.starts_with("o4-mini-")
        || m == "gpt-5"
        || m.starts_with("gpt-5.")
        || m.starts_with("gpt-5-")
        || m == "gpt-6"
        || m.starts_with("gpt-6.")
        || m.starts_with("gpt-6-")
}

impl Rule for OpenaiReasoningDeprecatedMaxTokensRule {
    fn id(&self) -> &'static str {
        "openai-reasoning-deprecated-max-tokens"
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
            || !source.contains("chat.completions.create")
            || !source.contains("max_tokens")
            || uses_non_vendor_endpoint(source)
        {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let ctx = FileCtx::new(&tree, source, language);
        let calls = call_sites(&tree, source);
        if !calls
            .iter()
            .any(|c| is_chat_completions_create_callee(&c.callee, &c.text))
        {
            return vec![];
        }

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, is_chat_completions_create_callee) {
            let Some(ArgMatch::Value(model_node)) =
                find_top_level_arg(call.node, source, language, &["model"])
            else {
                continue;
            };
            let Some(model) = ctx.literal_string(model_node) else {
                continue;
            };
            if !is_reasoning_or_gpt56_model(model) {
                continue;
            }

            // Skip when `max_completion_tokens` is already provided (non-nullish).
            match find_top_level_arg(call.node, source, language, &["max_completion_tokens"]) {
                Some(ArgMatch::JsShorthand) => continue,
                Some(ArgMatch::Value(v)) if !is_nullish_literal(v, source, language) => continue,
                _ => {}
            }

            // Flag when deprecated `max_tokens` is passed (non-nullish or shorthand).
            let has_deprecated_max_tokens =
                match find_top_level_arg(call.node, source, language, &["max_tokens"]) {
                    Some(ArgMatch::JsShorthand) => true,
                    Some(ArgMatch::Value(v)) => !is_nullish_literal(v, source, language),
                    None => false,
                };
            if !has_deprecated_max_tokens {
                continue;
            }

            let callee = call.callee;
            let fix_hint = match language {
                Language::Python => {
                    "Rename `max_tokens=...` to `max_completion_tokens=...` on OpenAI reasoning \
                     and GPT-5/6 `chat.completions.create(...)` calls."
                        .to_string()
                }
                _ => "Rename `max_tokens: ...` to `max_completion_tokens: ...` on OpenAI \
                     reasoning and GPT-5/6 `chat.completions.create({...})` calls."
                    .to_string(),
            };

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "{callee}() passes `max_tokens` to `{model}`. OpenAI has deprecated that \
                     parameter, and its reasoning models reject the request."
                ),
                confidence: 0.95,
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
    fn detects_deprecated_max_tokens_on_reasoning_and_gpt56_models() {
        let rule = OpenaiReasoningDeprecatedMaxTokensRule::new();

        let py_o3 = r#"
from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="o3-mini",
    max_tokens=1024,
    messages=[{"role": "user", "content": "Prove it."}],
)
"#;
        let f1 = rule.check(py_o3, Language::Python, "/src/reason.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "openai-reasoning-deprecated-max-tokens");
        assert_eq!(f1[0].severity, Severity::High);

        let ts_gpt5 = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  max_tokens: 512,
  messages: [{ role: "user", content: "Summarize." }],
});
"#;
        assert_eq!(
            rule.check(ts_gpt5, Language::Typescript, "/src/chat.ts")
                .len(),
            1
        );

        let js_gpt6 = r#"
const OpenAI = require("openai");
const client = new OpenAI();
client.chat.completions.create({
  model: 'gpt-6-mini',
  max_tokens: 2048,
  messages: [{ role: 'user', content: 'Hi' }],
});
"#;
        assert_eq!(
            rule.check(js_gpt6, Language::Javascript, "/src/chat.js")
                .len(),
            1
        );
    }

    #[test]
    fn negative_cases_have_zero_false_positives() {
        let rule = OpenaiReasoningDeprecatedMaxTokensRule::new();

        // Already uses max_completion_tokens.
        let py_ok = r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="o3",
    max_completion_tokens=1024,
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        assert!(rule
            .check(py_ok, Language::Python, "/src/reason.py")
            .is_empty());

        // Non-reasoning gpt-4o model.
        let ts_gpt4o = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-4o",
  max_tokens: 512,
  messages: [{ role: "user", content: "hi" }],
});
"#;
        assert!(rule
            .check(ts_gpt4o, Language::Typescript, "/src/chat.ts")
            .is_empty());

        // Dynamic model variable.
        let py_dyn = r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model=selected_model,
    max_tokens=512,
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        assert!(rule
            .check(py_dyn, Language::Python, "/src/chat.py")
            .is_empty());

        // Non-OpenAI Claude call.
        let ts_claude = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  messages: [{ role: "user", content: "hi" }],
});
"#;
        assert!(rule
            .check(ts_claude, Language::Typescript, "/src/claude.ts")
            .is_empty());
    }
}
