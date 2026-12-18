//! Rule: `model-deprecated`
//!
//! Detects use of deprecated or legacy model identifiers from major providers
//! (OpenAI, Anthropic, Google) that are either sunset or no longer recommended.
//! Deprecated models may be more expensive or have degraded performance.

use tt_inspect_core::ast::{call_sites, is_llm_create_callee};
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::{Finding, Language, Rule, Severity};

/// Fires when a deprecated model identifier is found in an LLM API call.
pub struct ModelDeprecatedRule;

impl ModelDeprecatedRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for ModelDeprecatedRule {
    fn default() -> Self {
        Self::new()
    }
}

/// Deprecated OpenAI model identifiers.
const DEPRECATED_OPENAI_MODELS: &[&str] = &[
    "gpt-4-0314",
    "gpt-4-0613",
    "gpt-4-32k-0314",
    "gpt-4-32k-0613",
    "gpt-4-turbo-preview",
    "gpt-4-1106-preview",
    "gpt-4-0125-preview",
    "gpt-4-vision-preview",
    "gpt-3.5-turbo-0301",
    "gpt-3.5-turbo-0613",
    "text-davinci-003",
    "text-davinci-002",
    "text-curie-001",
    "text-babbage-001",
    "text-ada-001",
];

/// Deprecated Anthropic model identifiers.
const DEPRECATED_ANTHROPIC_MODELS: &[&str] = &[
    "claude-1",
    "claude-1-100k",
    "claude-2",
    "claude-2.0",
    "claude-2.1",
    "claude-instant-1",
    "claude-instant-1-100k",
    "claude-3-opus-20240229",
    "claude-3-sonnet-20240229",
    "claude-3-haiku-20240307",
    "claude-3-5-sonnet-20240620",
];

/// Deprecated Google model identifiers.
const DEPRECATED_GOOGLE_MODELS: &[&str] = &[
    "text-bison-001",
    "text-bison@001",
    "gemini-1.0-pro",
    "gemini-1.5-pro-001",
    "gemini-1.5-flash-001",
];

/// Return `true` when the file path indicates a test fixture.
fn is_test_fixture(path: &str) -> bool {
    path.contains("/tests/")
        || path.contains("/should-detect/")
        || path.contains("/should-not-detect/")
}

fn is_model_call_callee(callee: &str) -> bool {
    is_llm_create_callee(callee)
        || callee.ends_with("messages.stream")
        || callee.ends_with("responses.stream")
        || callee.ends_with("GenerativeModel")
        || callee.ends_with("getGenerativeModel")
}

impl Rule for ModelDeprecatedRule {
    fn id(&self) -> &'static str {
        "model-deprecated"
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

        // AST-backed: only flag a deprecated model id that appears as a quoted
        // argument inside a real LLM call, so a deprecated id mentioned in a
        // comment or unrelated string no longer false-positives.
        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let all_deprecated = [
            DEPRECATED_OPENAI_MODELS,
            DEPRECATED_ANTHROPIC_MODELS,
            DEPRECATED_GOOGLE_MODELS,
        ]
        .concat();

        let mut findings = Vec::new();
        for call in call_sites(&tree, source) {
            if !is_model_call_callee(&call.callee) {
                continue;
            }
            for deprecated_model in &all_deprecated {
                let quoted_double = format!("\"{deprecated_model}\"");
                let quoted_single = format!("'{deprecated_model}'");
                if !(call.arg_contains(&quoted_double) || call.arg_contains(&quoted_single)) {
                    continue;
                }
                let (provider_label, recommended) =
                    if DEPRECATED_OPENAI_MODELS.contains(deprecated_model) {
                        ("OpenAI", "gpt-5.4 or gpt-5.4-mini")
                    } else if DEPRECATED_ANTHROPIC_MODELS.contains(deprecated_model) {
                        ("Anthropic", "claude-sonnet-4-6 or claude-haiku-4-5")
                    } else {
                        ("Google", "gemini-3.5-flash or gemini-3.1-pro")
                    };
                findings.push(Finding {
                    rule_id: self.id().to_string(),
                    severity: self.severity(),
                    file: path.to_string(),
                    line: call.line,
                    message: format!(
                        "Model '{deprecated_model}' is deprecated. Older models may be sunset or have degraded performance."
                    ),
                    confidence: 0.95,
                    fix_hint: Some(format!(
                        "Migrate to a current {provider_label} model such as {recommended}."
                    )),
                });
                break; // Only report once per call.
            }
        }

        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_2025_2026_sunset_models_and_recommends_current_catalog() {
        let rule = ModelDeprecatedRule::new();

        for oai_model in [
            "gpt-4-turbo-preview",
            "gpt-4-1106-preview",
            "gpt-4-0125-preview",
            "gpt-4-vision-preview",
        ] {
            let py = format!(
                "from openai import OpenAI\nclient = OpenAI()\nclient.chat.completions.create(model=\"{oai_model}\", messages=[])\n"
            );
            let f = rule.check(&py, Language::Python, "/src/app.py");
            assert_eq!(f.len(), 1, "expected finding for {oai_model}");
            let hint = f[0].fix_hint.as_deref().unwrap();
            assert!(hint.contains("gpt-5.4"), "unexpected hint: {hint}");
            assert!(hint.contains("gpt-5.4-mini"), "unexpected hint: {hint}");
        }

        for anth_model in [
            "claude-2.1",
            "claude-3-opus-20240229",
            "claude-3-sonnet-20240229",
            "claude-3-haiku-20240307",
            "claude-3-5-sonnet-20240620",
        ] {
            let ts = format!(
                "import Anthropic from '@anthropic-ai/sdk';\nconst c = new Anthropic();\nc.messages.create({{ model: '{anth_model}', max_tokens: 128, messages: [] }});\n"
            );
            let f = rule.check(&ts, Language::Typescript, "/src/app.ts");
            assert_eq!(f.len(), 1, "expected finding for {anth_model}");
            let hint = f[0].fix_hint.as_deref().unwrap();
            assert!(
                hint.contains("claude-sonnet-4-6"),
                "unexpected hint: {hint}"
            );
            assert!(hint.contains("claude-haiku-4-5"), "unexpected hint: {hint}");
        }

        for google_model in [
            "gemini-1.0-pro",
            "gemini-1.5-pro-001",
            "gemini-1.5-flash-001",
        ] {
            let py = format!(
                "from google import genai\nclient = genai.Client()\nclient.models.generate_content(model=\"{google_model}\", contents=\"hi\")\n"
            );
            let f = rule.check(&py, Language::Python, "/src/app.py");
            assert_eq!(f.len(), 1, "expected finding for {google_model}");
            let hint = f[0].fix_hint.as_deref().unwrap();
            assert!(hint.contains("gemini-3.5-flash"), "unexpected hint: {hint}");
            assert!(hint.contains("gemini-3.1-pro"), "unexpected hint: {hint}");
        }
    }

    #[test]
    fn current_models_do_not_fire() {
        let rule = ModelDeprecatedRule::new();
        let py = r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(model="gpt-5.4", messages=[])
"#;
        assert!(rule.check(py, Language::Python, "/src/app.py").is_empty());

        let ts = r#"
import Anthropic from "@anthropic-ai/sdk";
const c = new Anthropic();
c.messages.create({ model: "claude-sonnet-4-6", max_tokens: 256, messages: [] });
"#;
        assert!(rule
            .check(ts, Language::Typescript, "/src/app.ts")
            .is_empty());
    }
}
