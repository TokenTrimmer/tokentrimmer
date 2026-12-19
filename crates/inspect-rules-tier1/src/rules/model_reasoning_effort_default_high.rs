//! Rule: `model-reasoning-effort-default-high`
//!
//! AST-backed detection of reasoning-model calls (`o1`, `o3`, `o4-mini`,
//! `gpt-5*`, `gpt-6*`) that either explicitly configure `"high"` reasoning
//! effort — via Chat Completions `reasoning_effort="high"` or Responses API
//! `reasoning={"effort": "high"}` / `reasoning: { effort: "high" }` — or omit
//! reasoning effort on models that default high (`o1`, `o3`, `o4-mini`).
//!
//! High reasoning effort spends many billed reasoning tokens; most tasks are
//! well served by `"low"` or `"medium"` at a fraction of the cost.

use tt_inspect_core::ast::{call_sites, is_llm_create_callee};
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, find_top_level_arg, is_test_fixture,
    plain_string_literal_value, unwrap_wrappers, ArgMatch,
};

/// Fires on a reasoning-model call with high (or defaulted-high) reasoning effort.
pub struct ModelReasoningEffortDefaultHighRule;

impl ModelReasoningEffortDefaultHighRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for ModelReasoningEffortDefaultHighRule {
    fn default() -> Self {
        Self::new()
    }
}

/// Models that default to high reasoning effort when no effort is specified.
fn is_default_high_reasoning_model(model: &str) -> bool {
    model == "o1"
        || model.starts_with("o1-")
        || model == "o3"
        || model.starts_with("o3-")
        || model == "o4-mini"
        || model.starts_with("o4-mini-")
}

/// Models where an explicit `"high"` reasoning effort setting should be flagged
/// (`o1`, `o3`, `o4-mini`, `gpt-5*`, and `gpt-6*`).
fn is_effort_configurable_model(model: &str) -> bool {
    is_default_high_reasoning_model(model)
        || model == "gpt-5"
        || model.starts_with("gpt-5.")
        || model.starts_with("gpt-5-")
        || model == "gpt-6"
        || model.starts_with("gpt-6.")
        || model.starts_with("gpt-6-")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EffortState {
    /// Explicit `"high"` via `reasoning_effort` or `reasoning.effort`.
    ExplicitHigh { is_responses_nested: bool },
    /// Explicit non-high effort (e.g. `"low"`, `"medium"`, or dynamic var).
    ExplicitOther,
    /// Neither `reasoning_effort` nor `reasoning.effort` specified.
    Omitted,
}

fn inspect_effort_state(call: Node<'_>, source: &str, language: Language) -> EffortState {
    // 1. Chat Completions style: `reasoning_effort=...` / `reasoning_effort: ...`
    if let Some(arg) = find_top_level_arg(call, source, language, &["reasoning_effort"]) {
        return match arg {
            ArgMatch::JsShorthand => EffortState::ExplicitOther,
            ArgMatch::Value(val) => {
                if plain_string_literal_value(val, source, language)
                    .is_some_and(|s| s.eq_ignore_ascii_case("high"))
                {
                    EffortState::ExplicitHigh {
                        is_responses_nested: false,
                    }
                } else {
                    EffortState::ExplicitOther
                }
            }
        };
    }

    // 2. OpenAI Responses API style: `reasoning={"effort": ...}` / `reasoning: { effort: ... }`
    if let Some(arg) = find_top_level_arg(call, source, language, &["reasoning"]) {
        return match arg {
            ArgMatch::JsShorthand => EffortState::ExplicitOther,
            ArgMatch::Value(val) => {
                let inner = unwrap_wrappers(val);
                let is_map = match language {
                    Language::Python => inner.kind() == "dictionary",
                    Language::Typescript | Language::Javascript => inner.kind() == "object",
                    Language::Markdown => false,
                };
                if !is_map {
                    // Dynamic `reasoning=cfg` — assume caller controls effort.
                    return EffortState::ExplicitOther;
                }
                match find_pair_in_map(inner, source, &["effort"]) {
                    Some(ArgMatch::JsShorthand) => EffortState::ExplicitOther,
                    Some(ArgMatch::Value(eff_val)) => {
                        if plain_string_literal_value(eff_val, source, language)
                            .is_some_and(|s| s.eq_ignore_ascii_case("high"))
                        {
                            EffortState::ExplicitHigh {
                                is_responses_nested: true,
                            }
                        } else {
                            EffortState::ExplicitOther
                        }
                    }
                    None => EffortState::Omitted,
                }
            }
        };
    }

    EffortState::Omitted
}

impl Rule for ModelReasoningEffortDefaultHighRule {
    fn id(&self) -> &'static str {
        "model-reasoning-effort-default-high"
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

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let calls = call_sites(&tree, source);
        if !calls.iter().any(|c| is_llm_create_callee(&c.callee)) {
            return vec![];
        }

        let mut findings = Vec::new();
        for call in
            collect_matching_call_nodes(&tree, source, |callee, _| is_llm_create_callee(callee))
        {
            let Some(ArgMatch::Value(model_node)) =
                find_top_level_arg(call.node, source, language, &["model"])
            else {
                continue;
            };
            let Some(model) = plain_string_literal_value(model_node, source, language) else {
                continue;
            };

            if !is_effort_configurable_model(model) {
                continue;
            }

            let state = inspect_effort_state(call.node, source, language);
            let reason = match state {
                EffortState::ExplicitHigh {
                    is_responses_nested: true,
                } => "sets reasoning.effort=\"high\"",
                EffortState::ExplicitHigh {
                    is_responses_nested: false,
                } => "sets reasoning_effort=\"high\"",
                EffortState::Omitted if is_default_high_reasoning_model(model) => {
                    "omits reasoning_effort, which defaults to a high effort level"
                }
                EffortState::ExplicitOther | EffortState::Omitted => continue,
            };

            let fix_hint = if call.callee.ends_with("responses.create") {
                match language {
                    Language::Python => {
                        "Set reasoning={\"effort\": \"medium\"} (or \"low\") explicitly and raise \
                         it only for tasks that measurably need deeper reasoning."
                            .to_string()
                    }
                    _ => "Set reasoning: { effort: \"medium\" } (or \"low\") explicitly and raise \
                         it only for tasks that measurably need deeper reasoning."
                        .to_string(),
                }
            } else {
                "Set reasoning_effort=\"low\" (or \"medium\") explicitly and raise it only \
                 for tasks that measurably need deeper reasoning."
                    .to_string()
            };

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "Reasoning-model call ({model}) {reason}. High reasoning effort spends many \
                     billed reasoning tokens; most tasks do well at \"low\" or \"medium\"."
                ),
                confidence: 0.85,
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
    fn responses_api_explicit_high_fires_and_low_does_not() {
        let rule = ModelReasoningEffortDefaultHighRule::new();

        let ts_high_gpt5 = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  reasoning: { effort: "high" },
  input: "Summarize the diff.",
});
"#;
        let f1 = rule.check(ts_high_gpt5, Language::Typescript, "/src/agent.ts");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "model-reasoning-effort-default-high");
        assert!(f1[0].message.contains("reasoning.effort=\"high\""));

        let ts_low_gpt5 = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  reasoning: { effort: "low" },
  input: "Summarize the diff.",
});
"#;
        assert!(rule
            .check(ts_low_gpt5, Language::Typescript, "/src/agent.ts")
            .is_empty());

        let py_high_responses = r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    reasoning={"effort": "high"},
    input="Analyze logs.",
)
"#;
        assert_eq!(
            rule.check(py_high_responses, Language::Python, "/src/agent.py")
                .len(),
            1
        );

        let py_low_responses = r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="o3",
    reasoning={"effort": "low"},
    input="Analyze logs.",
)
"#;
        assert!(rule
            .check(py_low_responses, Language::Python, "/src/agent.py")
            .is_empty());
    }

    #[test]
    fn responses_api_omitted_fires_on_o3_but_not_gpt5() {
        let rule = ModelReasoningEffortDefaultHighRule::new();

        let ts_o3_omitted = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "o3",
  input: "Prove the lemma.",
});
"#;
        assert_eq!(
            rule.check(ts_o3_omitted, Language::Typescript, "/src/math.ts")
                .len(),
            1
        );

        let ts_gpt5_omitted = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-5.4",
  input: "Draft a release note.",
});
"#;
        assert!(rule
            .check(ts_gpt5_omitted, Language::Typescript, "/src/math.ts")
            .is_empty());
    }

    #[test]
    fn gpt6_explicit_high_fires_and_omitted_or_medium_does_not() {
        let rule = ModelReasoningEffortDefaultHighRule::new();

        let py_chat_gpt6 = r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-6",
    reasoning_effort="high",
    messages=[{"role": "user", "content": "Summarize."}],
)
"#;
        assert_eq!(
            rule.check(py_chat_gpt6, Language::Python, "/src/agent.py")
                .len(),
            1
        );

        let ts_resp_gpt6 = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-6.1-mini",
  reasoning: { effort: "high" },
  input: "Triage ticket.",
});
"#;
        assert_eq!(
            rule.check(ts_resp_gpt6, Language::Typescript, "/src/agent.ts")
                .len(),
            1
        );

        let ts_gpt6_medium = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({
  model: "gpt-6.1",
  reasoning: { effort: "medium" },
  input: "Triage ticket.",
});
"#;
        assert!(rule
            .check(ts_gpt6_medium, Language::Typescript, "/src/agent.ts")
            .is_empty());

        let py_gpt6_omitted = r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-6",
    input="Draft summary.",
)
"#;
        assert!(rule
            .check(py_gpt6_omitted, Language::Python, "/src/agent.py")
            .is_empty());
    }

    #[test]
    fn ast_ignores_o3_in_comments_and_prompt_strings() {
        let rule = ModelReasoningEffortDefaultHighRule::new();

        let py = r#"
from openai import OpenAI
client = OpenAI()
# Previously used "o3" with reasoning_effort="high"
client.chat.completions.create(
    model="gpt-4o",
    messages=[{"role": "user", "content": 'Compare "o3" vs "gpt-4o" latency.'}],
)
"#;
        assert!(rule.check(py, Language::Python, "/src/app.py").is_empty());
    }
}
