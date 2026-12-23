//! Rule: `cache-anthropic-prompt-cache-missing`
//!
//! Reports Anthropic calls whose system prompt is fixed text long enough for
//! Anthropic to cache, in a file that never sets `cache_control`.
//!
//! "Fixed" is checked, not guessed: the prompt must be a literal, a list of
//! literal text blocks, or a name the file binds once to literal text. "Long
//! enough" uses the model's own minimum plus a margin, because token counts
//! here are estimates; an unknown model gets the highest minimum of any model.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};
use tt_tokenize::estimate_tokens_for_model;

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, has_opaque_spread_or_splat, is_test_fixture,
    looks_like_anthropic_sdk, non_comment_named_children, ArgMatch,
};
use super::cache_anthropic_below_min_tokens::known_anthropic_min_cache_tokens;
use super::resolve::{arg_node, uses_non_vendor_endpoint, FileCtx};

/// The highest minimum of any Claude model, used when the model is unknown.
const HIGHEST_MIN_CACHE_TOKENS: u32 = 4_096;

/// Fires when a long, fixed Anthropic system prompt is never cached.
pub struct CacheAnthropicPromptCacheMissingRule;

impl CacheAnthropicPromptCacheMissingRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for CacheAnthropicPromptCacheMissingRule {
    fn default() -> Self {
        Self::new()
    }
}

/// The full system prompt text, when all of it is fixed.
fn static_system_text<'a>(ctx: &FileCtx<'a>, system: Node<'a>) -> Option<String> {
    let resolved = ctx.resolve(system);
    if !matches!(resolved.kind(), "list" | "array") {
        return ctx.static_text(resolved);
    }
    let mut text = String::new();
    for block in non_comment_named_children(resolved) {
        let block = ctx.resolve(block);
        if !matches!(block.kind(), "dictionary" | "object") {
            return None;
        }
        let Some(ArgMatch::Value(value)) = find_pair_in_map(block, ctx.source, &["text"]) else {
            return None;
        };
        text.push_str(&ctx.static_text(value)?);
    }
    Some(text)
}

impl Rule for CacheAnthropicPromptCacheMissingRule {
    fn id(&self) -> &'static str {
        "cache-anthropic-prompt-cache-missing"
    }

    fn severity(&self) -> Severity {
        Severity::Medium
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Python, Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        // `cache_control` anywhere in the file may reach this call through a
        // helper or a later breakpoint, which would cache the system prompt too.
        if is_test_fixture(path)
            || !looks_like_anthropic_sdk(source)
            || source.contains("cache_control")
            || source.contains("cacheControl")
            || uses_non_vendor_endpoint(source)
        {
            return vec![];
        }
        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };
        let ctx = FileCtx::new(&tree, source, language);

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, |callee, _| {
            callee.ends_with("messages.create") || callee.ends_with("messages.stream")
        }) {
            if has_opaque_spread_or_splat(call.node, language) {
                continue;
            }
            let Some(text) = arg_node(&ctx, call.node, &["system"])
                .and_then(|system| static_system_text(&ctx, system))
            else {
                continue;
            };
            let model = arg_node(&ctx, call.node, &["model"]).and_then(|m| ctx.literal_string(m));
            let min_tokens = model
                .and_then(known_anthropic_min_cache_tokens)
                .unwrap_or(HIGHEST_MIN_CACHE_TOKENS);
            let tokens =
                estimate_tokens_for_model("anthropic", model.unwrap_or("claude-sonnet-5"), &text);
            // Require a 20% margin over the minimum: `tokens` is an estimate.
            if u64::from(tokens) * 10 < u64::from(min_tokens) * 12 {
                continue;
            }

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "This call sends a fixed system prompt of about {tokens} tokens and never \
                     caches it, so every call pays full input price for the same text."
                ),
                confidence: 0.9,
                fix_hint: Some(
                    "If you make this call more than once every five minutes, add \
                     `cache_control: {\"type\": \"ephemeral\"}` to the system block. Cached reads \
                     cost 10% of the input price; writing the cache costs 25% extra, so it pays \
                     off from the second call. \
                     `https://platform.claude.com/docs/en/build-with-claude/prompt-caching`"
                        .to_string(),
                ),
            });
        }
        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long_text(sentences: usize) -> String {
        "Review pull requests carefully for concurrency, memory safety, and cache locality. "
            .repeat(sentences)
    }

    fn py(source: &str) -> usize {
        CacheAnthropicPromptCacheMissingRule::new()
            .check(source, Language::Python, "/src/app.py")
            .len()
    }

    #[test]
    fn follows_a_module_constant() {
        let src = format!(
            "import anthropic\nSYSTEM = \"\"\"{}\"\"\".strip()\ndef ask(q):\n    return client.messages.create(model=\"claude-sonnet-4-6\", system=SYSTEM, messages=q)\n",
            long_text(120)
        );
        assert_eq!(py(&src), 1);
        // The same prompt with a marker anywhere in the file is left alone.
        assert_eq!(py(&format!("{src}# cache_control\n")), 0);
    }

    #[test]
    fn uses_the_models_own_minimum() {
        let call = |model: &str, sentences: usize| {
            format!(
                "import anthropic\nclient.messages.create(model={model}, system=\"{}\", messages=q)\n",
                long_text(sentences)
            )
        };
        // About 900 tokens: enough for Opus 5.5 (512), not for Sonnet 4.6 (1,024).
        assert_eq!(py(&call("\"claude-opus-5-5\"", 60)), 1);
        assert_eq!(py(&call("\"claude-sonnet-4-6\"", 60)), 0);
        // An unknown model needs the highest minimum.
        assert_eq!(py(&call("MODEL", 200)), 0);
        assert_eq!(py(&call("MODEL", 400)), 1);
    }

    #[test]
    fn ignores_prompts_that_are_not_fixed() {
        let body = long_text(200);
        for system in [
            format!("f\"{body}{{user}}\""),
            format!("\"{body}\" + context"),
            "build_prompt()".to_string(),
        ] {
            let src = format!(
                "import anthropic\nclient.messages.create(model=\"claude-sonnet-4-6\", system={system}, messages=q)\n"
            );
            assert_eq!(py(&src), 0);
        }
    }
}
