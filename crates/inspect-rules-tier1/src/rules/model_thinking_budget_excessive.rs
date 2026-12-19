//! Rule: `model-thinking-budget-excessive`
//!
//! Detects excessive extended-thinking token budgets (`>= 16,000` tokens) in:
//! - Anthropic `messages.create` / `messages.stream` calls configuring
//!   `thinking={"type": "enabled", "budget_tokens": >= 16000}` (or
//!   `thinking: { type: "enabled", budget_tokens: >= 16000 }`)
//! - Google Gemini SDK calls configuring `thinking_config` / `thinkingConfig`
//!   with `thinking_budget` / `thinkingBudget >= 16000`
//!
//! Large thinking budgets are billed at full output-token rates and often waste
//! thousands of reasoning tokens per request on tasks well served by `<= 8,192`.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, find_top_level_arg, is_test_fixture,
    looks_like_anthropic_sdk, looks_like_gemini_sdk, non_comment_named_children, pair_key_name,
    parse_unsigned_int_literal, plain_string_literal_value, unwrap_wrappers, ArgMatch,
};

/// Minimum thinking budget (in tokens) considered excessive by default.
pub const EXCESSIVE_THINKING_BUDGET_TOKENS: u64 = 16_000;

/// Fires when an Anthropic or Gemini call configures an excessive extended
/// thinking token budget (`>= 16,000` tokens).
pub struct ModelThinkingBudgetExcessiveRule;

impl ModelThinkingBudgetExcessiveRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for ModelThinkingBudgetExcessiveRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_anthropic_callee(callee: &str) -> bool {
    callee.ends_with("messages.create") || callee.ends_with("messages.stream")
}

fn is_gemini_outer_callee(callee: &str) -> bool {
    callee == "generate_content"
        || callee.ends_with(".generate_content")
        || callee == "generateContent"
        || callee.ends_with(".generateContent")
        || callee == "generate_content_stream"
        || callee.ends_with(".generate_content_stream")
        || callee == "generateContentStream"
        || callee.ends_with(".generateContentStream")
        || callee.ends_with("chats.create")
        || callee == "start_chat"
        || callee.ends_with(".start_chat")
        || callee == "startChat"
        || callee.ends_with(".startChat")
        || callee == "GenerativeModel"
        || callee.ends_with(".GenerativeModel")
        || callee == "getGenerativeModel"
        || callee.ends_with(".getGenerativeModel")
}

fn is_gemini_config_callee(callee: &str) -> bool {
    callee == "GenerateContentConfig"
        || callee.ends_with(".GenerateContentConfig")
        || callee == "ThinkingConfig"
        || callee.ends_with(".ThinkingConfig")
}

#[derive(Debug, Clone, Copy)]
struct ExcessiveBudget {
    provider: &'static str,
    param_name: &'static str,
    budget: u64,
}

fn inspect_anthropic_thinking_value(
    val: Node<'_>,
    source: &str,
    language: Language,
) -> Option<ExcessiveBudget> {
    let inner = unwrap_wrappers(val);
    let (type_arg, budget_arg) = match language {
        Language::Python => match inner.kind() {
            "dictionary" => (
                find_pair_in_map(inner, source, &["type"]),
                find_pair_in_map(inner, source, &["budget_tokens"]),
            ),
            "call" => (
                find_top_level_arg(inner, source, language, &["type"]),
                find_top_level_arg(inner, source, language, &["budget_tokens"]),
            ),
            _ => return None,
        },
        Language::Typescript | Language::Javascript => {
            if inner.kind() != "object" {
                return None;
            }
            (
                find_pair_in_map(inner, source, &["type"]),
                find_pair_in_map(inner, source, &["budget_tokens"]),
            )
        }
        Language::Markdown => return None,
    };

    // Anthropic extended thinking budget requires `type: "enabled"`.
    let Some(ArgMatch::Value(type_val)) = type_arg else {
        return None;
    };
    let type_str = plain_string_literal_value(type_val, source, language)?;
    if !type_str.eq_ignore_ascii_case("enabled") {
        return None;
    }

    let Some(ArgMatch::Value(budget_val)) = budget_arg else {
        return None;
    };
    let budget = parse_unsigned_int_literal(budget_val, source, language)?;
    if budget >= EXCESSIVE_THINKING_BUDGET_TOKENS {
        Some(ExcessiveBudget {
            provider: "Anthropic",
            param_name: "budget_tokens",
            budget,
        })
    } else {
        None
    }
}

fn inspect_gemini_thinking_config_value(
    val: Node<'_>,
    source: &str,
    language: Language,
) -> Option<ExcessiveBudget> {
    let inner = unwrap_wrappers(val);
    let (param_name, budget_arg) = match language {
        Language::Python => match inner.kind() {
            "dictionary" => {
                if let Some(found) = find_pair_in_map(inner, source, &["thinking_budget"]) {
                    ("thinking_budget", found)
                } else if let Some(found) = find_pair_in_map(inner, source, &["thinkingBudget"]) {
                    ("thinkingBudget", found)
                } else {
                    return None;
                }
            }
            "call" => {
                if let Some(found) =
                    find_top_level_arg(inner, source, language, &["thinking_budget"])
                {
                    ("thinking_budget", found)
                } else if let Some(found) =
                    find_top_level_arg(inner, source, language, &["thinkingBudget"])
                {
                    ("thinkingBudget", found)
                } else {
                    return None;
                }
            }
            _ => return None,
        },
        Language::Typescript | Language::Javascript => {
            if inner.kind() != "object" {
                return None;
            }
            if let Some(found) = find_pair_in_map(inner, source, &["thinkingBudget"]) {
                ("thinkingBudget", found)
            } else if let Some(found) = find_pair_in_map(inner, source, &["thinking_budget"]) {
                ("thinking_budget", found)
            } else {
                return None;
            }
        }
        Language::Markdown => return None,
    };

    let ArgMatch::Value(budget_val) = budget_arg else {
        return None;
    };
    let budget = parse_unsigned_int_literal(budget_val, source, language)?;
    if budget >= EXCESSIVE_THINKING_BUDGET_TOKENS {
        Some(ExcessiveBudget {
            provider: "Gemini",
            param_name,
            budget,
        })
    } else {
        None
    }
}

/// Recursively scan a Gemini call's argument subtree for `thinking_config` /
/// `thinkingConfig` carrying an excessive `thinking_budget` / `thinkingBudget`.
fn find_gemini_thinking_budget_in_args(
    args: Node<'_>,
    source: &str,
    language: Language,
) -> Option<ExcessiveBudget> {
    let bytes = source.as_bytes();
    let mut stack = vec![args];

    while let Some(node) = stack.pop() {
        match node.kind() {
            "keyword_argument" if language == Language::Python => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .map(str::trim)
                {
                    if matches!(name, "thinking_config" | "thinkingConfig") {
                        if let Some(val) = node.child_by_field_name("value") {
                            if let Some(hit) =
                                inspect_gemini_thinking_config_value(val, source, language)
                            {
                                return Some(hit);
                            }
                        }
                        continue;
                    }
                }
            }
            "pair" => {
                if let Some(key) = pair_key_name(node, source) {
                    if matches!(key, "thinking_config" | "thinkingConfig") {
                        if let Some(val) = node.child_by_field_name("value") {
                            if let Some(hit) =
                                inspect_gemini_thinking_config_value(val, source, language)
                            {
                                return Some(hit);
                            }
                        }
                        continue;
                    }
                }
            }
            _ => {}
        }

        let children = non_comment_named_children(node);
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }

    None
}

impl Rule for ModelThinkingBudgetExcessiveRule {
    fn id(&self) -> &'static str {
        "model-thinking-budget-excessive"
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

        let has_anthropic_hint = source.contains("budget_tokens")
            && (looks_like_anthropic_sdk(source) || source.contains("claude-"));
        let has_gemini_hint = (source.contains("thinking_budget")
            || source.contains("thinkingBudget"))
            && looks_like_gemini_sdk(source);

        if !has_anthropic_hint && !has_gemini_hint {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let mut findings = Vec::new();
        let mut matched_spans: Vec<(usize, usize)> = Vec::new();

        let calls = collect_matching_call_nodes(&tree, source, |callee, _| {
            (has_anthropic_hint && is_anthropic_callee(callee))
                || (has_gemini_hint
                    && (is_gemini_outer_callee(callee) || is_gemini_config_callee(callee)))
        });

        for call in calls {
            let start = call.node.start_byte();
            let end = call.node.end_byte();
            // Skip nested config calls (e.g. `types.ThinkingConfig(...)`) already
            // covered by an enclosing outer Gemini generate/chat call.
            if matched_spans
                .iter()
                .any(|&(outer_s, outer_e)| start >= outer_s && end <= outer_e)
            {
                continue;
            }

            let hit = if has_anthropic_hint && is_anthropic_callee(call.callee) {
                find_top_level_arg(call.node, source, language, &["thinking"]).and_then(|arg| {
                    match arg {
                        ArgMatch::Value(val) => {
                            inspect_anthropic_thinking_value(val, source, language)
                        }
                        ArgMatch::JsShorthand => None,
                    }
                })
            } else if has_gemini_hint && is_gemini_outer_callee(call.callee) {
                call.node
                    .child_by_field_name("arguments")
                    .and_then(|args| find_gemini_thinking_budget_in_args(args, source, language))
            } else if has_gemini_hint && is_gemini_config_callee(call.callee) {
                if call.callee == "ThinkingConfig" || call.callee.ends_with(".ThinkingConfig") {
                    inspect_gemini_thinking_config_value(call.node, source, language)
                } else {
                    call.node.child_by_field_name("arguments").and_then(|args| {
                        find_gemini_thinking_budget_in_args(args, source, language)
                    })
                }
            } else {
                None
            };

            let Some(excess) = hit else {
                continue;
            };

            matched_spans.push((start, end));
            let callee = call.callee;
            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "{} {callee}() configures an excessive thinking budget (`{}` = {}, \
                     threshold >= {}). Thinking tokens are billed at full output-token rates; \
                     clamp to <= 8192 unless benchmarks prove deeper thinking is required.",
                    excess.provider,
                    excess.param_name,
                    excess.budget,
                    EXCESSIVE_THINKING_BUDGET_TOKENS
                ),
                confidence: 0.90,
                fix_hint: Some(format!(
                    "Lower `{}` from {} to 8192 (or a task-benchmarked budget) to cap \
                     thinking-token spend.",
                    excess.param_name, excess.budget
                )),
            });
        }

        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_detects_excessive_budget_tokens_python_and_ts() {
        let rule = ModelThinkingBudgetExcessiveRule::new();

        let py = r#"
import anthropic
client = anthropic.Anthropic()
resp = client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=32000,
    thinking={"type": "enabled", "budget_tokens": 24000},
    messages=[{"role": "user", "content": "Solve this."}],
)
"#;
        let f1 = rule.check(py, Language::Python, "/src/reasoner.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "model-thinking-budget-excessive");
        assert_eq!(f1[0].severity, Severity::Medium);
        assert!(f1[0].message.contains("24000"));

        let ts = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.stream({
  model: "claude-opus-4-7",
  max_tokens: 32000,
  thinking: { type: "enabled", budget_tokens: 16_000 },
  messages: [{ role: "user", content: "Prove it." }],
});
"#;
        let f2 = rule.check(ts, Language::Typescript, "/src/reasoner.ts");
        assert_eq!(f2.len(), 1);
        assert!(f2[0].message.contains("16000"));
    }

    #[test]
    fn gemini_detects_excessive_thinking_budget_python_ts_and_js() {
        let rule = ModelThinkingBudgetExcessiveRule::new();

        let py = r#"
from google import genai
from google.genai import types
client = genai.Client()
resp = client.models.generate_content(
    model="gemini-2.5-pro",
    contents="Analyze the trace.",
    config=types.GenerateContentConfig(
        thinking_config=types.ThinkingConfig(thinking_budget=24576),
    ),
)
"#;
        let f1 = rule.check(py, Language::Python, "/src/gemini_agent.py");
        assert_eq!(f1.len(), 1);
        assert!(f1[0].message.contains("thinking_budget"));
        assert!(f1[0].message.contains("24576"));

        let ts = r#"
import { GoogleGenAI } from "@google/genai";
const ai = new GoogleGenAI({});
await ai.models.generateContent({
  model: "gemini-2.5-pro",
  contents: "Analyze logs.",
  config: {
    thinkingConfig: {
      thinkingBudget: 20000,
    },
  },
});
"#;
        let f2 = rule.check(ts, Language::Typescript, "/src/gemini_agent.ts");
        assert_eq!(f2.len(), 1);
        assert!(f2[0].message.contains("thinkingBudget"));

        // Standalone GenerateContentConfig helper also caught once.
        let py_standalone = r#"
from google import genai
from google.genai import types
cfg = types.GenerateContentConfig(
    thinking_config=types.ThinkingConfig(thinking_budget=16384),
)
"#;
        assert_eq!(
            rule.check(py_standalone, Language::Python, "/src/cfg.py")
                .len(),
            1
        );
    }

    #[test]
    fn negative_below_threshold_disabled_dynamic_and_non_llm() {
        let rule = ModelThinkingBudgetExcessiveRule::new();

        let py_ok = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=16000,
    thinking={"type": "enabled", "budget_tokens": 8192},
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        assert!(rule
            .check(py_ok, Language::Python, "/src/reasoner.py")
            .is_empty());

        let py_boundary = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=20000,
    thinking={"type": "enabled", "budget_tokens": 15999},
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        assert!(rule
            .check(py_boundary, Language::Python, "/src/reasoner.py")
            .is_empty());

        let py_disabled = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    thinking={"type": "disabled", "budget_tokens": 32000},
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        assert!(rule
            .check(py_disabled, Language::Python, "/src/reasoner.py")
            .is_empty());

        let ts_gemini_dynamic = r#"
import { GoogleGenAI } from "@google/genai";
const ai = new GoogleGenAI({});
await ai.models.generateContent({
  model: "gemini-2.5-pro",
  contents: "hi",
  config: {
    thinkingConfig: {
      thinkingBudget: -1,
    },
  },
});
"#;
        assert!(rule
            .check(ts_gemini_dynamic, Language::Typescript, "/src/g.ts")
            .is_empty());

        let ts_var_budget = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.create({
  model: "claude-opus-4-7",
  max_tokens: 32000,
  thinking: { type: "enabled", budget_tokens: config.budget },
  messages: [{ role: "user", content: "hi" }],
});
"#;
        assert!(rule
            .check(ts_var_budget, Language::Typescript, "/src/a.ts")
            .is_empty());
    }
}
