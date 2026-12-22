//! Rule: `cache-anthropic-below-min-tokens`
//!
//! Uses `tt-tokenize` to detect Anthropic `messages.create` / `messages.stream`
//! calls with inline static strings/system blocks explicitly marked with
//! `cache_control` whose cumulative tokenized prefix length is below
//! Anthropic's minimum cacheable length for the model.
//!
//! Minimums are from
//! <https://platform.claude.com/docs/en/build-with-claude/prompt-caching>, read
//! 2026-12-22; see [`anthropic_min_cache_tokens`]. Token counts here are
//! estimates, so a prefix is only reported when it is clearly short.
//!
//! Anthropic silently skips caching breakpoints whose cumulative prefix
//! (`tools` -> `system` -> `messages`) falls below the model's minimum token
//! floor. To guarantee zero false positives, any dynamic variable,
//! interpolation, concatenated `+`/`*` expression, spread/splat, or preceding
//! dynamic `tools`/block immediately suppresses detection.

use tt_inspect_core::ast::call_sites;
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};
use tt_tokenize::estimate_tokens_for_model;

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, find_top_level_arg, has_opaque_spread_or_splat,
    is_nullish_literal, is_test_fixture, looks_like_anthropic_sdk, non_comment_named_children,
    plain_string_literal_value, static_plain_string_text, unwrap_wrappers, ArgMatch,
};

/// Conservative buffer added when static inline `tools` are present to account
/// for Anthropic's built-in tool-use system prompt wrapper.
const ANTHROPIC_STATIC_TOOLS_WRAPPER_BUFFER_TOKENS: u32 = 350;

/// Fires when an inline static Anthropic block marked with `cache_control` has
/// a cumulative tokenized prefix below the model's minimum cacheable floor.
pub struct CacheAnthropicBelowMinTokensRule;

impl CacheAnthropicBelowMinTokensRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for CacheAnthropicBelowMinTokensRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_http_post_callee(callee: &str) -> bool {
    callee == "fetch"
        || callee.ends_with(".fetch")
        || callee == "post"
        || callee.ends_with(".post")
        || callee.ends_with(".request")
}

fn is_anthropic_messages_call(callee: &str, call_text: &str) -> bool {
    callee.ends_with("messages.create")
        || callee.ends_with("messages.stream")
        || (is_http_post_callee(callee) && call_text.contains("/v1/messages"))
}

/// Anthropic's minimum cacheable prompt length for `model`, or `None` when the
/// model is not one this table knows.
pub(crate) fn known_anthropic_min_cache_tokens(model: &str) -> Option<u32> {
    let lower = model.trim().to_ascii_lowercase().replace('.', "-");
    let m = lower.strip_prefix("anthropic/").unwrap_or(&lower);
    // First match wins, so longer prefixes come before the ones they contain.
    const FLOORS: &[(&str, u32)] = &[
        ("claude-mythos-preview", 2_048),
        ("claude-mythos-5", 512),
        ("claude-fable-5", 512),
        ("claude-opus-5", 512),
        ("claude-sonnet-5-5", 512),
        ("claude-sonnet-5-6", 512),
        ("claude-sonnet-5", 1_024),
        ("claude-haiku-5", 512),
        ("claude-opus-4-8", 1_024),
        ("claude-opus-4-7", 2_048),
        ("claude-opus-4-6", 4_096),
        ("claude-opus-4-5", 4_096),
        ("claude-haiku-4-5", 4_096),
        ("claude-sonnet-4-6", 1_024),
        ("claude-opus-4", 1_024),
        ("claude-sonnet-4", 1_024),
        ("claude-3-5-haiku", 2_048),
        ("claude-3-haiku", 2_048),
        ("claude-3-", 1_024),
    ];
    FLOORS
        .iter()
        .find(|(prefix, _)| m.starts_with(prefix))
        .map(|(_, floor)| *floor)
}

/// The smallest prefix that could be cached for `model`. An unknown model gets
/// the lowest minimum of any model, so a finding holds whichever model runs.
pub fn anthropic_min_cache_tokens(model: Option<&str>) -> u32 {
    model
        .and_then(known_anthropic_min_cache_tokens)
        .unwrap_or(512)
}

/// `true` when an estimated length is short of `min_tokens` by more than the
/// estimate could be wrong (20%).
fn clearly_below(estimated: u32, min_tokens: u32) -> bool {
    u64::from(estimated) * 10 < u64::from(min_tokens) * 8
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

fn map_has_spread_or_splat(map_node: Node<'_>) -> bool {
    non_comment_named_children(map_node)
        .iter()
        .any(|c| matches!(c.kind(), "dictionary_splat" | "spread_element"))
}

fn map_has_active_cache_control(map_node: Node<'_>, source: &str, language: Language) -> bool {
    match find_pair_in_map(map_node, source, &["cache_control"]) {
        Some(ArgMatch::JsShorthand) => true,
        Some(ArgMatch::Value(v)) => !is_nullish_literal(v, source, language),
        None => false,
    }
}

/// Returns `true` iff `node` is composed exclusively of static JSON-like
/// literals (dicts/objects, lists/arrays, plain non-interpolated strings,
/// numbers, booleans, nullish literals). Any identifier, variable, call,
/// binary op, interpolation, or spread returns `false`.
fn is_pure_static_literal_tree(node: Node<'_>, source: &str, language: Language) -> bool {
    let node = unwrap_wrappers(node);
    match node.kind() {
        "string" | "template_string" | "concatenated_string" => {
            static_plain_string_text(node, source, language).is_some()
        }
        "integer" | "float" | "number" | "true" | "false" | "none" | "null" | "undefined" => true,
        "dictionary" | "object" => {
            let children = non_comment_named_children(node);
            children.into_iter().all(|child| {
                if child.kind() != "pair" {
                    return false;
                }
                let Some(val) = child.child_by_field_name("value") else {
                    return false;
                };
                is_pure_static_literal_tree(val, source, language)
            })
        }
        "list" | "tuple" | "array" => non_comment_named_children(node)
            .into_iter()
            .all(|child| is_pure_static_literal_tree(child, source, language)),
        _ => false,
    }
}

#[derive(Debug, Clone, Copy)]
struct BelowMinHit {
    section: &'static str,
    estimated_tokens: u32,
    min_tokens: u32,
}

/// Estimate static `tools` prefix tokens, returning `None` if `tools` is
/// dynamic/non-static (so caller aborts safely with zero false positives).
fn static_tools_prefix_tokens(
    call: Node<'_>,
    source: &str,
    language: Language,
    model_for_tok: &str,
) -> Option<u32> {
    match find_top_level_arg(call, source, language, &["tools"]) {
        None => Some(0),
        Some(ArgMatch::JsShorthand) => None,
        Some(ArgMatch::Value(val)) => {
            if is_nullish_literal(val, source, language) {
                return Some(0);
            }
            let inner = unwrap_wrappers(val);
            if !is_seq_node(inner, language) {
                return None;
            }
            let elems = non_comment_named_children(inner);
            if elems.is_empty() {
                return Some(0);
            }
            if !is_pure_static_literal_tree(inner, source, language) {
                return None;
            }
            let text = inner.utf8_text(source.as_bytes()).ok()?;
            let raw_tokens = estimate_tokens_for_model("anthropic", model_for_tok, text);
            Some(raw_tokens.saturating_add(ANTHROPIC_STATIC_TOOLS_WRAPPER_BUFFER_TOKENS))
        }
    }
}

/// Inspect an inline Anthropic content block (`{"type": "text", "text": "..."}`).
/// Returns `Some((tokens, has_cache_control))` when the block is a pure static
/// text block, or `None` when it is dynamic/non-text (abort prefix scan!).
fn inspect_static_text_block(
    block: Node<'_>,
    source: &str,
    language: Language,
    model_for_tok: &str,
) -> Option<(u32, bool)> {
    let block = unwrap_wrappers(block);
    if !is_map_node(block, language) || map_has_spread_or_splat(block) {
        return None;
    }

    // Non-text blocks (image, document, tool_use, tool_result, etc.) have
    // non-string token budgets; bail out safely.
    if let Some(type_arg) = find_pair_in_map(block, source, &["type"]) {
        match type_arg {
            ArgMatch::Value(tv) => {
                let kind = plain_string_literal_value(tv, source, language)?;
                if !kind.eq_ignore_ascii_case("text") {
                    return None;
                }
            }
            ArgMatch::JsShorthand => return None,
        }
    }

    let Some(ArgMatch::Value(text_val)) = find_pair_in_map(block, source, &["text"]) else {
        return None;
    };
    let text = static_plain_string_text(text_val, source, language)?;
    let tokens = estimate_tokens_for_model("anthropic", model_for_tok, &text);
    let has_cc = map_has_active_cache_control(block, source, language);
    Some((tokens, has_cc))
}

fn inspect_anthropic_call(
    call: Node<'_>,
    source: &str,
    language: Language,
) -> Option<(Option<String>, BelowMinHit)> {
    if has_opaque_spread_or_splat(call, language) {
        return None;
    }

    let model_opt =
        find_top_level_arg(call, source, language, &["model"]).and_then(|arg| match arg {
            ArgMatch::Value(v) => {
                plain_string_literal_value(v, source, language).map(str::to_string)
            }
            ArgMatch::JsShorthand => None,
        });
    let min_tokens = anthropic_min_cache_tokens(model_opt.as_deref());
    let model_for_tok = model_opt.as_deref().unwrap_or("claude-sonnet-4");

    let mut cumulative = static_tools_prefix_tokens(call, source, language, model_for_tok)?;

    // 1. Inspect `system` section.
    match find_top_level_arg(call, source, language, &["system"]) {
        None => {}
        Some(ArgMatch::JsShorthand) => return None,
        Some(ArgMatch::Value(sys_val)) if is_nullish_literal(sys_val, source, language) => {}
        Some(ArgMatch::Value(sys_val)) => {
            if let Some(sys_text) = static_plain_string_text(sys_val, source, language) {
                cumulative = cumulative.saturating_add(estimate_tokens_for_model(
                    "anthropic",
                    model_for_tok,
                    &sys_text,
                ));
            } else {
                let inner = unwrap_wrappers(sys_val);
                if !is_seq_node(inner, language) {
                    return None;
                }
                for elem in non_comment_named_children(inner) {
                    let (block_tokens, has_cc) =
                        inspect_static_text_block(elem, source, language, model_for_tok)?;
                    cumulative = cumulative.saturating_add(block_tokens);
                    if has_cc && clearly_below(cumulative, min_tokens) {
                        return Some((
                            model_opt,
                            BelowMinHit {
                                section: "system",
                                estimated_tokens: cumulative,
                                min_tokens,
                            },
                        ));
                    }
                }
            }
        }
    }

    // 2. Inspect `messages` section (only reachable when `tools` and `system`
    //    were completely static or absent).
    if let Some(ArgMatch::Value(msgs_val)) =
        find_top_level_arg(call, source, language, &["messages"])
    {
        let msgs_inner = unwrap_wrappers(msgs_val);
        if is_seq_node(msgs_inner, language) {
            for msg in non_comment_named_children(msgs_inner) {
                let msg = unwrap_wrappers(msg);
                if !is_map_node(msg, language) || map_has_spread_or_splat(msg) {
                    return None;
                }
                let Some(ArgMatch::Value(content_val)) =
                    find_pair_in_map(msg, source, &["content"])
                else {
                    return None;
                };
                if let Some(content_text) = static_plain_string_text(content_val, source, language)
                {
                    cumulative = cumulative.saturating_add(estimate_tokens_for_model(
                        "anthropic",
                        model_for_tok,
                        &content_text,
                    ));
                    if map_has_active_cache_control(msg, source, language)
                        && clearly_below(cumulative, min_tokens)
                    {
                        return Some((
                            model_opt,
                            BelowMinHit {
                                section: "messages",
                                estimated_tokens: cumulative,
                                min_tokens,
                            },
                        ));
                    }
                } else {
                    let content_inner = unwrap_wrappers(content_val);
                    if !is_seq_node(content_inner, language) {
                        return None;
                    }
                    for block in non_comment_named_children(content_inner) {
                        let (block_tokens, has_cc) =
                            inspect_static_text_block(block, source, language, model_for_tok)?;
                        cumulative = cumulative.saturating_add(block_tokens);
                        if has_cc && clearly_below(cumulative, min_tokens) {
                            return Some((
                                model_opt,
                                BelowMinHit {
                                    section: "messages",
                                    estimated_tokens: cumulative,
                                    min_tokens,
                                },
                            ));
                        }
                    }
                }
            }
        }
    }

    None
}

impl Rule for CacheAnthropicBelowMinTokensRule {
    fn id(&self) -> &'static str {
        "cache-anthropic-below-min-tokens"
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
        if !looks_like_anthropic_sdk(source) || !source.contains("cache_control") {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let calls = call_sites(&tree, source);
        if !calls
            .iter()
            .any(|c| is_anthropic_messages_call(&c.callee, &c.text))
        {
            return vec![];
        }

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, is_anthropic_messages_call) {
            let Some((model_opt, hit)) = inspect_anthropic_call(call.node, source, language) else {
                continue;
            };

            let callee = call.callee;
            let model_label = model_opt.as_deref().unwrap_or("any Claude model");
            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "{callee}() marks a `{}` block with `cache_control`, but everything up to that \
                     block is only about {} tokens. The minimum for {model_label} is {}, so \
                     Anthropic ignores the marker and nothing is cached.",
                    hit.section, hit.estimated_tokens, hit.min_tokens
                ),
                confidence: 0.90,
                fix_hint: Some(format!(
                    "Remove the marker, or move it after at least {} tokens of text that stays \
                     the same between calls (tools, instructions, reference documents).",
                    hit.min_tokens
                )),
            });
        }

        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repeat_sentence(times: usize) -> String {
        "Review pull requests carefully for concurrency, memory safety, and cache locality. "
            .repeat(times)
    }

    #[test]
    fn model_floors_match_anthropics_published_minimums() {
        for (model, floor) in [
            ("claude-opus-5-6", 512),
            ("claude-opus-5-5", 512),
            ("claude-opus-5", 512),
            ("claude-sonnet-5-6", 512),
            ("claude-sonnet-5-5", 512),
            ("claude-haiku-5-5", 512),
            ("claude-fable-5-2", 512),
            ("claude-mythos-5", 512),
            ("claude-sonnet-5", 1_024),
            ("claude-sonnet-4-6", 1_024),
            ("anthropic/claude-sonnet-4.6", 1_024),
            ("claude-opus-4-8", 1_024),
            ("claude-opus-4-1", 1_024),
            ("claude-mythos-preview", 2_048),
            ("claude-opus-4-7", 2_048),
            ("claude-3-5-haiku-20241022", 2_048),
            ("claude-opus-4-6", 4_096),
            ("claude-opus-4-5", 4_096),
            ("claude-haiku-4-5", 4_096),
        ] {
            assert_eq!(anthropic_min_cache_tokens(Some(model)), floor, "{model}");
        }
        // An unknown model gets the lowest minimum, so a finding always holds.
        assert_eq!(anthropic_min_cache_tokens(None), 512);
        assert_eq!(anthropic_min_cache_tokens(Some("claude-next")), 512);
    }

    #[test]
    fn python_and_ts_detect_short_static_cached_blocks_across_model_floors() {
        let rule = CacheAnthropicBelowMinTokensRule::new();

        // Tiny system block on unspecified/dynamic model -> < 1024 floor fires.
        let py_tiny = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model=MODEL_NAME,
    max_tokens=1024,
    system=[
        {
            "type": "text",
            "text": "You are a concise assistant.",
            "cache_control": {"type": "ephemeral"},
        }
    ],
    messages=[{"role": "user", "content": user_q}],
)
"#;
        let f1 = rule.check(py_tiny, Language::Python, "/src/chat.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "cache-anthropic-below-min-tokens");
        assert!(f1[0].message.contains("512"), "{}", f1[0].message);

        // About 1,200 tokens: enough for Sonnet 4.6 (1,024), short of Opus 4.7 (2,048).
        let medium_prompt = repeat_sentence(80);
        let tok = estimate_tokens_for_model("anthropic", "claude-sonnet-4-6", &medium_prompt);
        assert!(tok > 1_024 && tok < 1_600, "got {tok} tokens");
        let ts_call = |model: &str| {
            format!(
                r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.create({{
  model: {model},
  max_tokens: 1024,
  system: [{{ type: "text", text: "{medium_prompt}", cache_control: {{ type: "ephemeral" }} }}],
  messages: [{{ role: "user", content: query }}],
}});
"#
            )
        };
        let f2 = rule.check(
            &ts_call("\"claude-opus-4-7\""),
            Language::Typescript,
            "/src/chat.ts",
        );
        assert_eq!(f2.len(), 1);
        assert!(f2[0].message.contains("2048"), "{}", f2[0].message);
        for enough in [
            "\"claude-sonnet-4-6\"",
            "\"claude-opus-5-5\"",
            "configuredModel",
        ] {
            assert!(
                rule.check(&ts_call(enough), Language::Typescript, "/src/chat.ts")
                    .is_empty(),
                "fired for {enough}"
            );
        }

        // Within 20% of the minimum the estimate cannot decide, so stay quiet.
        assert!(clearly_below(800, 1_024));
        assert!(!clearly_below(900, 1_024));
    }

    #[test]
    fn negative_variables_concatenations_dynamic_tools_and_above_floor_never_fire() {
        let rule = CacheAnthropicBelowMinTokensRule::new();

        // Variable text -> must NOT fire.
        let py_var = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-opus-4-7",
    max_tokens=1024,
    system=[{"type": "text", "text": SYSTEM_PROMPT, "cache_control": {"type": "ephemeral"}}],
    messages=[{"role": "user", "content": q}],
)
"#;
        assert!(rule
            .check(py_var, Language::Python, "/src/chat.py")
            .is_empty());

        // Concatenated binary expression -> must NOT fire.
        let py_concat = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-opus-4-7",
    max_tokens=1024,
    system=[{"type": "text", "text": "Header: " + DOCS, "cache_control": {"type": "ephemeral"}}],
    messages=[{"role": "user", "content": q}],
)
"#;
        assert!(rule
            .check(py_concat, Language::Python, "/src/chat.py")
            .is_empty());

        // Dynamic tools preceding short system block -> cumulative prefix unknown -> must NOT fire.
        let ts_dyn_tools = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
await client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  tools: Object.values(toolMap),
  system: [{ type: "text", text: "Short policy", cache_control: { type: "ephemeral" } }],
  messages: [{ role: "user", content: q }],
});
"#;
        assert!(rule
            .check(ts_dyn_tools, Language::Typescript, "/src/chat.ts")
            .is_empty());

        // Static block >= 4,096 tokens on claude-opus-4-7 -> must NOT fire.
        let huge_prompt = repeat_sentence(320);
        assert!(estimate_tokens_for_model("anthropic", "claude-opus-4-7", &huge_prompt) >= 4_096);
        let py_above_floor = format!(
            r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-opus-4-7",
    max_tokens=1024,
    system=[{{"type": "text", "text": "{huge_prompt}", "cache_control": {{"type": "ephemeral"}}}}],
    messages=[{{"role": "user", "content": q}}],
)
"#
        );
        assert!(rule
            .check(&py_above_floor, Language::Python, "/src/chat.py")
            .is_empty());
    }
}
