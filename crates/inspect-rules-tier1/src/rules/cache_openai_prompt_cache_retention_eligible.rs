//! Rule: `cache-openai-prompt-cache-retention-eligible`
//!
//! Uses `tt-tokenize` to detect OpenAI `chat.completions.create` /
//! `responses.create` (and `.stream`) calls targeting models that support
//! extended prompt-cache retention (`gpt-4.1*`, `gpt-5*`, `gpt-6*`) with large
//! inline static system/developer/instructions prompts (`>= 4,096` tokens)
//! where `prompt_cache_retention` is not set.
//!
//! OpenAI's default in-memory prompt cache typically evicts idle prefixes after
//! 5–10 minutes of inactivity. Setting `prompt_cache_retention="24h"` keeps
//! large static prefixes warm for up to 24 hours with zero extra write fee.

use tt_inspect_core::ast::call_sites;
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};
use tt_tokenize::estimate_tokens_for_model;

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, find_top_level_arg, has_opaque_spread_or_splat,
    is_nullish_literal, is_test_fixture, looks_like_openai_sdk, non_comment_named_children,
    plain_string_literal_value, static_plain_string_text, unwrap_wrappers, ArgMatch,
};

/// Minimum static inline system/instructions token count to recommend extended
/// 24-hour prompt cache retention.
pub const MIN_PROMPT_CACHE_RETENTION_TOKENS: u32 = 4_096;

/// Fires when a large inline static system/instructions prompt (`>= 4,096`
/// tokens via `tt-tokenize`) targets an eligible OpenAI model (`gpt-4.1*`,
/// `gpt-5*`, `gpt-6*`) without setting `prompt_cache_retention`.
pub struct CacheOpenaiPromptCacheRetentionEligibleRule;

impl CacheOpenaiPromptCacheRetentionEligibleRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for CacheOpenaiPromptCacheRetentionEligibleRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_openai_target_callee(callee: &str, _call_text: &str) -> bool {
    callee.ends_with("chat.completions.create")
        || callee.ends_with("responses.create")
        || callee.ends_with("chat.completions.stream")
        || callee.ends_with("responses.stream")
}

/// Returns `true` when `model` is an OpenAI model eligible for extended
/// `prompt_cache_retention` (`gpt-4.1*`, `gpt-5*`, `gpt-6*`).
pub fn is_retention_eligible_openai_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let m = lower.strip_prefix("openai/").unwrap_or(&lower);
    m == "gpt-4.1"
        || m.starts_with("gpt-4.1-")
        || m == "gpt-5"
        || m.starts_with("gpt-5.")
        || m.starts_with("gpt-5-")
        || m == "gpt-6"
        || m.starts_with("gpt-6.")
        || m.starts_with("gpt-6-")
}

/// Map `gpt-6*` to `gpt-5` for `tt-tokenize` so all modern OpenAI families use
/// `o200k_base` consistently.
fn tokenizer_model_hint(model: &str) -> &str {
    let lower = model.trim().to_ascii_lowercase();
    if lower.starts_with("gpt-6") || lower.starts_with("openai/gpt-6") {
        "gpt-5"
    } else {
        model
    }
}

fn has_prompt_cache_retention_set(call: Node<'_>, source: &str, language: Language) -> bool {
    match find_top_level_arg(call, source, language, &["prompt_cache_retention"]) {
        Some(ArgMatch::JsShorthand) => return true,
        Some(ArgMatch::Value(v)) if !is_nullish_literal(v, source, language) => return true,
        _ => {}
    }

    // Also allow configuring `prompt_cache_retention` inside `extra_body`.
    if let Some(ArgMatch::Value(extra)) =
        find_top_level_arg(call, source, language, &["extra_body"])
    {
        let inner = unwrap_wrappers(extra);
        let is_map = match language {
            Language::Python => inner.kind() == "dictionary",
            Language::Typescript | Language::Javascript => inner.kind() == "object",
            Language::Markdown => false,
        };
        if is_map {
            match find_pair_in_map(inner, source, &["prompt_cache_retention"]) {
                Some(ArgMatch::JsShorthand) => return true,
                Some(ArgMatch::Value(v)) if !is_nullish_literal(v, source, language) => {
                    return true
                }
                _ => {}
            }
        }
    }

    false
}

fn is_map_node(node: Node<'_>, language: Language) -> bool {
    match language {
        Language::Python => node.kind() == "dictionary",
        Language::Typescript | Language::Javascript => node.kind() == "object",
        Language::Markdown => false,
    }
}

fn is_seq_node(node: Node<'_>, language: Language) -> bool {
    match language {
        Language::Python => matches!(node.kind(), "list" | "tuple"),
        Language::Typescript | Language::Javascript => node.kind() == "array",
        Language::Markdown => false,
    }
}

/// Extract total static inline text tokens from a `system`/`developer` message
/// array (`messages` or `input`).
fn static_system_messages_tokens(
    seq_node: Node<'_>,
    source: &str,
    language: Language,
    tok_model: &str,
) -> u32 {
    let seq_node = unwrap_wrappers(seq_node);
    if !is_seq_node(seq_node, language) {
        return 0;
    }

    let mut total = 0u32;
    for elem in non_comment_named_children(seq_node) {
        let msg = unwrap_wrappers(elem);
        if !is_map_node(msg, language) {
            continue;
        }
        let Some(ArgMatch::Value(role_val)) = find_pair_in_map(msg, source, &["role"]) else {
            continue;
        };
        let Some(role) = plain_string_literal_value(role_val, source, language) else {
            continue;
        };
        if !role.eq_ignore_ascii_case("system") && !role.eq_ignore_ascii_case("developer") {
            continue;
        }
        let Some(ArgMatch::Value(content_val)) = find_pair_in_map(msg, source, &["content"]) else {
            continue;
        };
        if let Some(text) = static_plain_string_text(content_val, source, language) {
            total = total.saturating_add(estimate_tokens_for_model("openai", tok_model, &text));
        } else {
            let content_seq = unwrap_wrappers(content_val);
            if is_seq_node(content_seq, language) {
                for part in non_comment_named_children(content_seq) {
                    let part = unwrap_wrappers(part);
                    if !is_map_node(part, language) {
                        continue;
                    }
                    if let Some(ArgMatch::Value(text_val)) =
                        find_pair_in_map(part, source, &["text"])
                    {
                        if let Some(text) = static_plain_string_text(text_val, source, language) {
                            total = total.saturating_add(estimate_tokens_for_model(
                                "openai", tok_model, &text,
                            ));
                        }
                    }
                }
            }
        }
    }

    total
}

/// Count inline static system/developer/instructions tokens for an OpenAI call.
fn static_system_or_instructions_tokens(
    call: Node<'_>,
    source: &str,
    language: Language,
    model: &str,
) -> u32 {
    let tok_model = tokenizer_model_hint(model);
    let mut total = 0u32;

    if let Some(ArgMatch::Value(inst_val)) =
        find_top_level_arg(call, source, language, &["instructions"])
    {
        if let Some(text) = static_plain_string_text(inst_val, source, language) {
            total = total.saturating_add(estimate_tokens_for_model("openai", tok_model, &text));
        }
    }

    if let Some(ArgMatch::Value(msgs_val)) =
        find_top_level_arg(call, source, language, &["messages"])
    {
        total = total.saturating_add(static_system_messages_tokens(
            msgs_val, source, language, tok_model,
        ));
    }

    if let Some(ArgMatch::Value(input_val)) = find_top_level_arg(call, source, language, &["input"])
    {
        total = total.saturating_add(static_system_messages_tokens(
            input_val, source, language, tok_model,
        ));
    }

    total
}

impl Rule for CacheOpenaiPromptCacheRetentionEligibleRule {
    fn id(&self) -> &'static str {
        "cache-openai-prompt-cache-retention-eligible"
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
        // Mathematically impossible for an inline static prompt to reach >= 4,096
        // tokens when the entire source file is fewer than 4,096 bytes.
        if source.len() < MIN_PROMPT_CACHE_RETENTION_TOKENS as usize {
            return vec![];
        }
        if !looks_like_openai_sdk(source) {
            return vec![];
        }
        if !source.contains("chat.completions.create")
            && !source.contains("responses.create")
            && !source.contains("chat.completions.stream")
            && !source.contains("responses.stream")
        {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let calls = call_sites(&tree, source);
        if !calls
            .iter()
            .any(|c| is_openai_target_callee(&c.callee, &c.text))
        {
            return vec![];
        }

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, is_openai_target_callee) {
            if has_opaque_spread_or_splat(call.node, language) {
                continue;
            }
            if has_prompt_cache_retention_set(call.node, source, language) {
                continue;
            }

            let Some(ArgMatch::Value(model_node)) =
                find_top_level_arg(call.node, source, language, &["model"])
            else {
                continue;
            };
            let Some(model) = plain_string_literal_value(model_node, source, language) else {
                continue;
            };
            if !is_retention_eligible_openai_model(model) {
                continue;
            }

            let prompt_tokens =
                static_system_or_instructions_tokens(call.node, source, language, model);
            if prompt_tokens < MIN_PROMPT_CACHE_RETENTION_TOKENS {
                continue;
            }

            let callee = call.callee;
            let fix_hint = match language {
                Language::Python => {
                    "Add `prompt_cache_retention=\"24h\"` to keep this large static prefix warm \
                     in OpenAI's prompt cache for up to 24 hours."
                        .to_string()
                }
                _ => "Add `prompt_cache_retention: \"24h\"` to keep this large static prefix warm \
                     in OpenAI's prompt cache for up to 24 hours."
                    .to_string(),
            };

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "OpenAI {callee}() on `{model}` sends a large static system/instructions \
                     prompt ({prompt_tokens} tokens >= {MIN_PROMPT_CACHE_RETENTION_TOKENS}) \
                     without `prompt_cache_retention`. Setting `prompt_cache_retention` to \
                     \"24h\" prevents 5-10 minute idle cache evictions on eligible models."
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

    fn large_prompt_over_4096_tokens() -> String {
        // ~15 o200k tokens per repetition -> 340 reps ~= 5,100 tokens.
        "Evaluate every API endpoint against security, idempotency, latency, and schema invariants carefully. "
            .repeat(340)
    }

    #[test]
    fn eligible_model_matching_covers_gpt41_gpt5_and_gpt6() {
        assert!(is_retention_eligible_openai_model("gpt-4.1"));
        assert!(is_retention_eligible_openai_model("gpt-4.1-mini"));
        assert!(is_retention_eligible_openai_model("gpt-5"));
        assert!(is_retention_eligible_openai_model("gpt-5.4"));
        assert!(is_retention_eligible_openai_model("gpt-5-mini"));
        assert!(is_retention_eligible_openai_model("gpt-6"));
        assert!(is_retention_eligible_openai_model("gpt-6.1"));
        assert!(is_retention_eligible_openai_model("gpt-6-mini"));

        assert!(!is_retention_eligible_openai_model("gpt-4o"));
        assert!(!is_retention_eligible_openai_model("gpt-4o-mini"));
        assert!(!is_retention_eligible_openai_model("o3"));
        assert!(!is_retention_eligible_openai_model("o4-mini"));
        assert!(!is_retention_eligible_openai_model("claude-sonnet-4-6"));
    }

    #[test]
    fn python_and_ts_detect_large_static_prompts_missing_retention() {
        let rule = CacheOpenaiPromptCacheRetentionEligibleRule::new();
        let big = large_prompt_over_4096_tokens();
        assert!(estimate_tokens_for_model("openai", "gpt-5.4", &big) >= 4_096);

        let py_responses = format!(
            r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    instructions="{big}",
    input=user_query,
)
"#
        );
        let f1 = rule.check(&py_responses, Language::Python, "/src/agent.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(
            f1[0].rule_id,
            "cache-openai-prompt-cache-retention-eligible"
        );
        assert!(f1[0]
            .fix_hint
            .as_deref()
            .unwrap()
            .contains(r#"prompt_cache_retention="24h""#));

        let ts_chat = format!(
            r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({{
  model: "gpt-4.1",
  messages: [
    {{ role: "system", content: `{big}` }},
    {{ role: "user", content: query }},
  ],
}});
"#
        );
        let f2 = rule.check(&ts_chat, Language::Typescript, "/src/agent.ts");
        assert_eq!(f2.len(), 1);
        assert!(f2[0]
            .fix_hint
            .as_deref()
            .unwrap()
            .contains(r#"prompt_cache_retention: "24h""#));

        let py_gpt6 = format!(
            r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-6.1",
    input=[{{"role": "developer", "content": "{big}"}}],
)
"#
        );
        assert_eq!(
            rule.check(&py_gpt6, Language::Python, "/src/agent.py")
                .len(),
            1
        );
    }

    #[test]
    fn negative_with_retention_ineligible_model_small_or_dynamic_prompt() {
        let rule = CacheOpenaiPromptCacheRetentionEligibleRule::new();
        let big = large_prompt_over_4096_tokens();

        // Already sets prompt_cache_retention -> no finding.
        let py_with_ret = format!(
            r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    instructions="{big}",
    prompt_cache_retention="24h",
    input=user_query,
)
"#
        );
        assert!(rule
            .check(&py_with_ret, Language::Python, "/src/agent.py")
            .is_empty());

        // Ineligible model (gpt-4o) -> no finding.
        let py_gpt4o = format!(
            r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-4o",
    messages=[{{"role": "system", "content": "{big}"}}],
)
"#
        );
        assert!(rule
            .check(&py_gpt4o, Language::Python, "/src/agent.py")
            .is_empty());

        // Smaller static prompt (~1,000 tokens < 4,096) -> no finding.
        let medium = "Review the code carefully for bugs and regressions. ".repeat(80);
        assert!(estimate_tokens_for_model("openai", "gpt-5.4", &medium) < 4_096);
        let ts_small = format!(
            r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({{
  model: "gpt-5.4",
  instructions: "{medium}",
  input: q,
}});
"#
        );
        assert!(rule
            .check(&ts_small, Language::Typescript, "/src/agent.ts")
            .is_empty());

        // Dynamic template with interpolation -> no finding.
        let ts_interp = format!(
            r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.responses.create({{
  model: "gpt-5.4",
  instructions: `{big} ${{tenantName}}`,
  input: q,
}});
"#
        );
        assert!(rule
            .check(&ts_interp, Language::Typescript, "/src/agent.ts")
            .is_empty());
    }
}
