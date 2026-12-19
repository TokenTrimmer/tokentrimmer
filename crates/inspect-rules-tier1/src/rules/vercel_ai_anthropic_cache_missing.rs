//! Rule: `vercel-ai-anthropic-cache-missing`
//!
//! Detects Vercel AI SDK `generateText(...)` / `streamText(...)` calls using
//! `@ai-sdk/anthropic` (`anthropic("claude-...")`) that pass a large inline
//! static `system` string (`>= 4,096` characters) or an inline `tools` object
//! without `providerOptions.anthropic.cacheControl` or
//! `experimental_providerMetadata`.
//!
//! Without Anthropic prompt-caching metadata, large static system instructions
//! and tool schemas are billed at full input token rates on every request.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, is_nullish_literal, is_test_fixture,
    js_imports_module, non_comment_named_children, pair_key_name, plain_string_literal_value,
    unwrap_wrappers, ArgMatch,
};

/// Minimum static inline `system` prompt character length to require Anthropic
/// prompt caching on Vercel AI SDK calls.
pub const MIN_VERCEL_ANTHROPIC_CACHE_SYSTEM_CHARS: usize = 4_096;

/// Fires on Vercel AI SDK `generateText` / `streamText` calls using
/// `@ai-sdk/anthropic` with a large inline static `system` string (`>= 4,096`
/// chars) or inline `tools` object lacking Anthropic cache-control metadata.
pub struct VercelAiAnthropicCacheMissingRule;

impl VercelAiAnthropicCacheMissingRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for VercelAiAnthropicCacheMissingRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_vercel_ai_text_callee(callee: &str, _call_text: &str) -> bool {
    callee == "generateText"
        || callee.ends_with(".generateText")
        || callee == "streamText"
        || callee.ends_with(".streamText")
}

/// Extract static non-interpolated string text from a JS/TS literal or `+`
/// concatenation of static literals.
fn static_js_string_text(node: Node<'_>, source: &str, language: Language) -> Option<String> {
    let node = unwrap_wrappers(node);
    if let Some(s) = plain_string_literal_value(node, source, language) {
        return Some(s.to_string());
    }
    if node.kind() == "binary_expression" {
        let op = node
            .child_by_field_name("operator")?
            .utf8_text(source.as_bytes())
            .ok()?
            .trim();
        if op != "+" {
            return None;
        }
        let left = static_js_string_text(node.child_by_field_name("left")?, source, language)?;
        let right = static_js_string_text(node.child_by_field_name("right")?, source, language)?;
        return Some(format!("{left}{right}"));
    }
    None
}

/// Returns `true` when `model_node` is a call like `anthropic("claude-...")`
/// (or custom `@ai-sdk/anthropic` factory call targeting a `"claude-..."` model).
fn is_anthropic_claude_model_expr<'a>(
    model_node: Node<'a>,
    source: &'a str,
    language: Language,
) -> Option<&'a str> {
    let inner = unwrap_wrappers(model_node);
    if inner.kind() != "call_expression" {
        return None;
    }
    let callee = inner
        .child_by_field_name("function")?
        .utf8_text(source.as_bytes())
        .ok()?
        .trim();
    let lower_callee = callee.to_ascii_lowercase();
    for other_provider in [
        "openai",
        "google",
        "vertex",
        "bedrock",
        "mistral",
        "xai",
        "openrouter",
        "cohere",
        "groq",
        "deepseek",
        "perplexity",
    ] {
        if lower_callee == other_provider || lower_callee.starts_with(&format!("{other_provider}."))
        {
            return None;
        }
    }

    let args = inner.child_by_field_name("arguments")?;
    let first_arg = non_comment_named_children(args).into_iter().next()?;
    let model_id = plain_string_literal_value(first_arg, source, language)?;
    if model_id.trim().to_ascii_lowercase().starts_with("claude-") {
        Some(model_id)
    } else {
        None
    }
}

/// Returns `true` when `root` already contains a non-nullish `cacheControl` /
/// `cache_control` or `experimental_providerMetadata` property anywhere inside
/// the call's options object (top-level, message-level, or tool-level).
fn has_anthropic_cache_metadata(root: Node<'_>, source: &str, language: Language) -> bool {
    let bytes = source.as_bytes();
    let mut stack = vec![root];

    while let Some(node) = stack.pop() {
        match node.kind() {
            "pair" => {
                if let Some(key) = pair_key_name(node, source) {
                    if matches!(
                        key,
                        "cacheControl" | "cache_control" | "experimental_providerMetadata"
                    ) {
                        let non_null = node
                            .child_by_field_name("value")
                            .is_none_or(|v| !is_nullish_literal(v, source, language));
                        if non_null {
                            return true;
                        }
                    }
                }
            }
            "shorthand_property_identifier" => {
                if let Ok(ident) = node.utf8_text(bytes) {
                    if matches!(
                        ident.trim(),
                        "cacheControl" | "cache_control" | "experimental_providerMetadata"
                    ) {
                        return true;
                    }
                }
            }
            _ => {}
        }

        for child in non_comment_named_children(node) {
            stack.push(child);
        }
    }

    false
}

/// Returns `true` when `providerOptions` or `providerOptions.anthropic` is a
/// dynamic expression/variable or contains a spread element (so caching may be
/// injected dynamically).
fn provider_options_is_opaque(opts: Node<'_>, source: &str, language: Language) -> bool {
    let Some(po_match) = find_pair_in_map(opts, source, &["providerOptions"]) else {
        return false;
    };
    let ArgMatch::Value(po_val) = po_match else {
        return true;
    };
    if is_nullish_literal(po_val, source, language) {
        return false;
    }
    let po_inner = unwrap_wrappers(po_val);
    if po_inner.kind() != "object" {
        return true;
    }
    if non_comment_named_children(po_inner)
        .iter()
        .any(|c| c.kind() == "spread_element")
    {
        return true;
    }

    if let Some(anth_match) = find_pair_in_map(po_inner, source, &["anthropic"]) {
        let ArgMatch::Value(anth_val) = anth_match else {
            return true;
        };
        if is_nullish_literal(anth_val, source, language) {
            return false;
        }
        let anth_inner = unwrap_wrappers(anth_val);
        if anth_inner.kind() != "object" {
            return true;
        }
        if non_comment_named_children(anth_inner)
            .iter()
            .any(|c| c.kind() == "spread_element")
        {
            return true;
        }
    }

    false
}

enum CacheMissingReason {
    LargeStaticSystem(usize),
    InlineTools,
    LargeSystemAndTools(usize),
}

fn inspect_vercel_anthropic_call<'a>(
    call: Node<'a>,
    source: &'a str,
    language: Language,
) -> Option<(&'a str, CacheMissingReason)> {
    let args = call.child_by_field_name("arguments")?;
    let first_arg = non_comment_named_children(args).into_iter().next()?;
    let opts = unwrap_wrappers(first_arg);
    if opts.kind() != "object" {
        return None;
    }

    // Skip options objects containing spreads (`...opts`).
    if non_comment_named_children(opts)
        .iter()
        .any(|p| p.kind() == "spread_element")
    {
        return None;
    }

    // Must explicitly target an `@ai-sdk/anthropic` `"claude-..."` model.
    let Some(ArgMatch::Value(model_val)) = find_pair_in_map(opts, source, &["model"]) else {
        return None;
    };
    let model_id = is_anthropic_claude_model_expr(model_val, source, language)?;

    // Skip if caching is already configured or providerOptions is dynamic/spread.
    if has_anthropic_cache_metadata(opts, source, language)
        || provider_options_is_opaque(opts, source, language)
    {
        return None;
    }

    let large_system_chars = match find_pair_in_map(opts, source, &["system"]) {
        Some(ArgMatch::Value(sys_val)) => static_js_string_text(sys_val, source, language)
            .map(|s| s.chars().count())
            .filter(|&len| len >= MIN_VERCEL_ANTHROPIC_CACHE_SYSTEM_CHARS),
        _ => None,
    };

    let has_inline_tools = match find_pair_in_map(opts, source, &["tools"]) {
        Some(ArgMatch::Value(tools_val)) => {
            let inner = unwrap_wrappers(tools_val);
            if inner.kind() == "object" {
                let children = non_comment_named_children(inner);
                !children.is_empty() && !children.iter().any(|c| c.kind() == "spread_element")
            } else {
                false
            }
        }
        _ => false,
    };

    match (large_system_chars, has_inline_tools) {
        (Some(len), true) => Some((model_id, CacheMissingReason::LargeSystemAndTools(len))),
        (Some(len), false) => Some((model_id, CacheMissingReason::LargeStaticSystem(len))),
        (None, true) => Some((model_id, CacheMissingReason::InlineTools)),
        (None, false) => None,
    }
}

impl Rule for VercelAiAnthropicCacheMissingRule {
    fn id(&self) -> &'static str {
        "vercel-ai-anthropic-cache-missing"
    }

    fn severity(&self) -> Severity {
        Severity::Medium
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        if is_test_fixture(path) || !matches!(language, Language::Typescript | Language::Javascript)
        {
            return vec![];
        }
        if (!source.contains("generateText") && !source.contains("streamText"))
            || !source.contains("@ai-sdk/anthropic")
            || (!source.contains("\"ai\"") && !source.contains("'ai'"))
        {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        if !js_imports_module(&tree, source, language, "ai")
            || !js_imports_module(&tree, source, language, "@ai-sdk/anthropic")
        {
            return vec![];
        }

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, is_vercel_ai_text_callee) {
            let Some((model_id, reason)) =
                inspect_vercel_anthropic_call(call.node, source, language)
            else {
                continue;
            };

            let callee = call.callee;
            let detail = match reason {
                CacheMissingReason::LargeStaticSystem(chars) => {
                    format!("passes a large inline static `system` prompt ({chars} chars)")
                }
                CacheMissingReason::InlineTools => "passes inline `tools` definitions".to_string(),
                CacheMissingReason::LargeSystemAndTools(chars) => {
                    format!(
                        "passes a large inline static `system` prompt ({chars} chars) and inline `tools`"
                    )
                }
            };

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "Vercel AI SDK {callee}() using `{model_id}` {detail} without \
                     `providerOptions.anthropic.cacheControl` or `experimental_providerMetadata`. \
                     Repeated static prefixes will be billed at full input token rates."
                ),
                confidence: 0.90,
                fix_hint: Some(
                    "Add `providerOptions: { anthropic: { cacheControl: { type: \"ephemeral\" } } }` \
                     to enable Anthropic prompt caching (up to 90% cheaper cache reads)."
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

    #[test]
    fn detects_large_static_system_and_inline_tools_without_cache_control() {
        let rule = VercelAiAnthropicCacheMissingRule::new();
        let big = "Follow every security, privacy, and API contract rule strictly. ".repeat(70);
        assert!(big.len() >= MIN_VERCEL_ANTHROPIC_CACHE_SYSTEM_CHARS);

        let ts_sys = format!(
            r#"
import {{ generateText }} from "ai";
import {{ anthropic }} from "@ai-sdk/anthropic";

export async function review(diff: string) {{
  return generateText({{
    model: anthropic("claude-sonnet-4-6"),
    system: `{big}`,
    prompt: diff,
  }});
}}
"#
        );
        let f1 = rule.check(&ts_sys, Language::Typescript, "/src/review.ts");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "vercel-ai-anthropic-cache-missing");
        assert_eq!(f1[0].severity, Severity::Medium);

        let js_tools = r#"
const { streamText, tool } = require("ai");
const { anthropic } = require("@ai-sdk/anthropic");

async function ask(prompt) {
  return streamText({
    model: anthropic("claude-opus-4-7"),
    tools: {
      lookupOrder: tool({ description: "Lookup order by ID" }),
    },
    maxSteps: 5,
    prompt,
  });
}
"#;
        assert_eq!(
            rule.check(js_tools, Language::Javascript, "/src/ask.js")
                .len(),
            1
        );
    }

    #[test]
    fn negative_cases_have_zero_false_positives() {
        let rule = VercelAiAnthropicCacheMissingRule::new();
        let big = "Follow every security, privacy, and API contract rule strictly. ".repeat(70);

        // Already sets providerOptions.anthropic.cacheControl.
        let ts_cached = format!(
            r#"
import {{ generateText }} from "ai";
import {{ anthropic }} from "@ai-sdk/anthropic";

await generateText({{
  model: anthropic("claude-sonnet-4-6"),
  system: `{big}`,
  providerOptions: {{ anthropic: {{ cacheControl: {{ type: "ephemeral" }} }} }},
  prompt: "hi",
}});
"#
        );
        assert!(rule
            .check(&ts_cached, Language::Typescript, "/src/review.ts")
            .is_empty());

        // Already sets experimental_providerMetadata.
        let ts_exp = format!(
            r#"
import {{ generateText }} from "ai";
import {{ anthropic }} from "@ai-sdk/anthropic";

await generateText({{
  model: anthropic("claude-sonnet-4-6"),
  system: `{big}`,
  experimental_providerMetadata: {{ anthropic: {{ cacheControl: {{ type: "ephemeral" }} }} }},
  prompt: "hi",
}});
"#
        );
        assert!(rule
            .check(&ts_exp, Language::Typescript, "/src/review.ts")
            .is_empty());

        // Short system prompt without tools.
        let ts_short = r#"
import { generateText } from "ai";
import { anthropic } from "@ai-sdk/anthropic";
await generateText({
  model: anthropic("claude-sonnet-4-6"),
  system: "Be concise.",
  prompt: "hi",
});
"#;
        assert!(rule
            .check(ts_short, Language::Typescript, "/src/review.ts")
            .is_empty());

        // Dynamic system / tools variables skipped.
        let ts_dyn = r#"
import { generateText } from "ai";
import { anthropic } from "@ai-sdk/anthropic";
await generateText({
  model: anthropic("claude-sonnet-4-6"),
  system: dynamicSystemPrompt,
  tools: sharedTools,
  prompt: "hi",
});
"#;
        assert!(rule
            .check(ts_dyn, Language::Typescript, "/src/review.ts")
            .is_empty());

        // Non-Anthropic provider in same file skipped.
        let ts_openai = format!(
            r#"
import {{ generateText }} from "ai";
import {{ anthropic }} from "@ai-sdk/anthropic";
import {{ openai }} from "@ai-sdk/openai";

await generateText({{
  model: openai("gpt-5.4"),
  system: `{big}`,
  prompt: "hi",
}});
"#
        );
        assert!(rule
            .check(&ts_openai, Language::Typescript, "/src/review.ts")
            .is_empty());
    }
}
