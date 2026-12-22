//! Rule: `prompt-dynamic-prefix-breaks-cache`
//!
//! Prompt caches match from the first character, so a value that changes on
//! every request stops everything after it from being reused. This rule reports
//! a clock reading or random value inside a system prompt when the file shows
//! what it costs:
//!
//! - Anthropic: the value sits before a `cache_control` marker. The prefix never
//!   matches again, and each call also pays the cache-write surcharge.
//! - OpenAI: at least 1,024 tokens of fixed system text follow the value.
//!   Caching is automatic from that length, and none of that text can be reused.
//!   From GPT-5.6 on, OpenAI only matches up to the end of a whole message, so
//!   there the value spoils the system prompt wherever it sits, unless the code
//!   sets its own breakpoints.
//!
//! <https://developers.openai.com/api/docs/guides/prompt-caching>, read 2026-12-22.
//!
//! A date without a time changes once a day and is not reported. Neither is a
//! prompt built once and reused, at module level or before a loop.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};
use tt_tokenize::estimate_tokens_for_model;

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, is_nullish_literal, is_test_fixture,
    looks_like_anthropic_sdk, looks_like_openai_sdk, non_comment_named_children,
    plain_string_literal_value, unwrap_wrappers, ArgMatch,
};
use super::resolve::{
    arg_node, is_request_callee, recomputed_per_call, volatility, DynamicPart, FileCtx, PromptPart,
};

/// OpenAI caches prompts from this length.
const OPENAI_MIN_CACHE_TOKENS: u32 = 1_024;

/// Fix for OpenAI models that match partway through a message. The autofixer
/// moves the value only when the finding carries this hint.
pub const HINT_MOVE_TO_END: &str =
    "Move the changing value to the end of the prompt or into the user message.";

/// Whether an OpenAI model caches whole messages (GPT-5.6 and later) or partway
/// through one (earlier models). `None` when the model is not known.
fn caches_whole_messages(model: Option<&str>) -> Option<bool> {
    let m = model?.strip_prefix("openai/").unwrap_or(model?);
    if m.starts_with("gpt-6") {
        return Some(true);
    }
    if let Some(minor) = m.strip_prefix("gpt-5.") {
        let digits: String = minor.chars().take_while(char::is_ascii_digit).collect();
        return digits.parse::<u32>().ok().map(|n| n >= 6);
    }
    (m.starts_with("gpt-5") || m.starts_with("gpt-4") || m.starts_with('o')).then_some(false)
}

/// Fires when a per-request value in a system prompt defeats prompt caching.
pub struct PromptDynamicPrefixBreaksCacheRule;

impl PromptDynamicPrefixBreaksCacheRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for PromptDynamicPrefixBreaksCacheRule {
    fn default() -> Self {
        Self::new()
    }
}

struct Hit<'a> {
    value: DynamicPart<'a>,
    what: &'static str,
    cost: String,
    fix: &'static str,
}

/// The first value in `parts` that is new on every request, with its position.
fn first_volatile<'a>(
    ctx: &FileCtx<'a>,
    parts: &[PromptPart<'a>],
    call: Node<'a>,
) -> Option<(usize, DynamicPart<'a>, &'static str)> {
    parts.iter().enumerate().find_map(|(i, part)| {
        let PromptPart::Dynamic(value) = part else {
            return None;
        };
        // `{now}` where `now = datetime.now()`: judge the value it holds.
        let resolved = DynamicPart {
            expr: ctx.resolve(value.expr),
            ..*value
        };
        let kind = volatility(ctx, &resolved)?;
        recomputed_per_call(ctx, resolved.expr, call).then(|| (i, *value, kind.describe()))
    })
}

fn has_marker(ctx: &FileCtx<'_>, map: Node<'_>) -> bool {
    match find_pair_in_map(map, ctx.source, &["cache_control"]) {
        Some(ArgMatch::Value(v)) => !is_nullish_literal(v, ctx.source, ctx.language),
        Some(ArgMatch::JsShorthand) => true,
        None => false,
    }
}

fn inspect_anthropic<'a>(ctx: &FileCtx<'a>, call: Node<'a>) -> Option<Hit<'a>> {
    let system = ctx.resolve(arg_node(ctx, call, &["system"])?);
    let later_marker = arg_node(ctx, call, &["cache_control"])
        .is_some_and(|v| !is_nullish_literal(v, ctx.source, ctx.language))
        || arg_node(ctx, call, &["messages"])
            .is_some_and(|m| ctx.text(ctx.resolve(m)).contains("cache_control"));

    // (value, whether a marker in its own block or a later one covers it)
    let mut found: Option<(DynamicPart<'a>, &'static str)> = None;
    let mut covered = later_marker;
    if matches!(system.kind(), "list" | "array") {
        for block in non_comment_named_children(system) {
            let block = ctx.resolve(block);
            if !matches!(block.kind(), "dictionary" | "object") {
                continue;
            }
            if found.is_none() {
                if let Some(ArgMatch::Value(text)) = find_pair_in_map(block, ctx.source, &["text"])
                {
                    found = first_volatile(ctx, &ctx.prompt_parts(text), call)
                        .map(|(_, value, what)| (value, what));
                }
            }
            if found.is_some() && has_marker(ctx, block) {
                covered = true;
            }
        }
    } else {
        found = first_volatile(ctx, &ctx.prompt_parts(system), call)
            .map(|(_, value, what)| (value, what));
    }

    let (value, what) = found.filter(|_| covered)?;
    Some(Hit {
        value,
        what,
        cost: "it sits before a `cache_control` marker. The cached prefix never matches, so \
               every call pays the 25% cache-write charge and reads nothing back"
            .to_string(),
        fix: "Put the changing value in a separate system block after the marked one, or in the \
              user message.",
    })
}

fn inspect_openai<'a>(ctx: &FileCtx<'a>, call: Node<'a>) -> Option<Hit<'a>> {
    let prompt = openai_system_prompt(ctx, call)?;
    let parts = ctx.prompt_parts(prompt);
    let (at, value, what) = first_volatile(ctx, &parts, call)?;
    let model = arg_node(ctx, call, &["model"]).and_then(|m| ctx.literal_string(m));
    let whole_messages = caches_whole_messages(model);
    if whole_messages != Some(false)
        && (ctx.source.contains("prompt_cache_breakpoint")
            || ctx.source.contains("prompt_cache_options"))
    {
        return None;
    }
    let lost = if whole_messages == Some(true) {
        &parts[..]
    } else {
        &parts[at + 1..]
    };
    let fixed_text: String = lost
        .iter()
        .filter_map(|p| match p {
            PromptPart::Static(s) => Some(s.as_str()),
            PromptPart::Dynamic(_) => None,
        })
        .collect();
    let tokens = estimate_tokens_for_model("openai", "gpt-5.4", &fixed_text);
    if tokens < OPENAI_MIN_CACHE_TOKENS {
        return None;
    }
    Some(Hit {
        value,
        what,
        cost: format!(
            "that keeps about {tokens} tokens of fixed instructions from being read from \
             OpenAI's cache at the lower price"
        ),
        fix: if whole_messages == Some(false) {
            HINT_MOVE_TO_END
        } else {
            "Move the changing value into the user message."
        },
    })
}

/// The system prompt expression of an OpenAI Chat Completions or Responses call.
fn openai_system_prompt<'a>(ctx: &FileCtx<'a>, call: Node<'a>) -> Option<Node<'a>> {
    if let Some(node) = arg_node(ctx, call, &["instructions"]) {
        return Some(node);
    }
    let messages = ctx.resolve(arg_node(ctx, call, &["messages", "input"])?);
    if !matches!(messages.kind(), "list" | "array") {
        return None;
    }
    let first = ctx.resolve(*non_comment_named_children(messages).first()?);
    if !matches!(first.kind(), "dictionary" | "object") {
        return None;
    }
    let Some(ArgMatch::Value(role)) = find_pair_in_map(first, ctx.source, &["role"]) else {
        return None;
    };
    if !matches!(
        plain_string_literal_value(role, ctx.source, ctx.language),
        Some("system" | "developer")
    ) {
        return None;
    }
    match find_pair_in_map(first, ctx.source, &["content"])? {
        ArgMatch::Value(content) => Some(unwrap_wrappers(content)),
        ArgMatch::JsShorthand => None,
    }
}

impl Rule for PromptDynamicPrefixBreaksCacheRule {
    fn id(&self) -> &'static str {
        "prompt-dynamic-prefix-breaks-cache"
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
        let anthropic = looks_like_anthropic_sdk(source) && source.contains("cache_control");
        let openai = looks_like_openai_sdk(source);
        if !anthropic && !openai {
            return vec![];
        }
        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };
        let ctx = FileCtx::new(&tree, source, language);

        let mut findings = Vec::new();
        for call in
            collect_matching_call_nodes(&tree, source, |callee, _| is_request_callee(callee))
        {
            let hit = if call.callee.contains("messages.") {
                anthropic.then(|| inspect_anthropic(&ctx, call.node))
            } else {
                openai.then(|| inspect_openai(&ctx, call.node))
            };
            let Some(hit) = hit.flatten() else {
                continue;
            };
            // Point at the string literal, which is where the edit goes.
            let line = hit
                .value
                .literal
                .unwrap_or(hit.value.expr)
                .start_position()
                .row as u32
                + 1;
            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line,
                message: format!(
                    "The system prompt contains {} (`{}`), and {}.",
                    hit.what,
                    snippet(ctx.text(hit.value.expr)),
                    hit.cost
                ),
                confidence: 0.9,
                fix_hint: Some(hit.fix.to_string()),
            });
        }
        findings.dedup_by(|a, b| a.line == b.line && a.message == b.message);
        findings
    }
}

/// A short single-line form of an expression for the message.
fn snippet(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= 60 {
        return one_line;
    }
    let cut: String = one_line.chars().take(57).collect();
    format!("{cut}...")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn py(source: &str) -> Vec<Finding> {
        PromptDynamicPrefixBreaksCacheRule::new().check(source, Language::Python, "/src/app.py")
    }

    fn ts(source: &str) -> Vec<Finding> {
        PromptDynamicPrefixBreaksCacheRule::new().check(source, Language::Typescript, "/src/app.ts")
    }

    fn rules_text() -> String {
        "Answer from the handbook, cite the section you used, and say so when you are unsure. "
            .repeat(90)
    }

    fn anthropic_py(value: &str) -> String {
        format!(
            "import anthropic\ndef ask(q):\n    return client.messages.create(\n        model=\"claude-opus-5-5\",\n        system=[{{\"type\": \"text\", \"text\": f\"Now: {{{value}}}. Follow the rules.\", \"cache_control\": {{\"type\": \"ephemeral\"}}}}],\n        messages=q,\n    )\n"
        )
    }

    #[test]
    fn anthropic_marker_after_a_per_request_value() {
        for value in [
            "datetime.now()",
            "datetime.datetime.utcnow().isoformat()",
            "uuid.uuid4()",
            "time.time()",
        ] {
            let f = py(&anthropic_py(value));
            assert_eq!(f.len(), 1, "{value}");
            assert!(f[0].message.contains("cache_control"), "{}", f[0].message);
        }
    }

    #[test]
    fn daily_and_uncertain_values_are_not_reported() {
        for value in [
            "datetime.now():%Y-%m-%d",
            "datetime.now().strftime('%A, %d %B %Y')",
            "datetime.now().strftime(FMT)",
            "datetime.now().date()",
            "date.today()",
            "format_when(datetime.now())",
            "run.time_manager()",
            "user_name",
        ] {
            assert!(py(&anthropic_py(value)).is_empty(), "fired for {value}");
        }
        assert_eq!(py(&anthropic_py("datetime.now():%Y-%m-%d %H:%M")).len(), 1);
    }

    #[test]
    fn a_value_after_the_marker_is_fine() {
        let src = "import anthropic\ndef ask(q):\n    return client.messages.create(\n        system=[\n            {\"type\": \"text\", \"text\": RULES, \"cache_control\": {\"type\": \"ephemeral\"}},\n            {\"type\": \"text\", \"text\": f\"Now: {datetime.now()}\"},\n        ],\n        messages=q,\n    )\n";
        assert!(py(src).is_empty());
    }

    #[test]
    fn openai_needs_enough_fixed_text_after_the_value() {
        let call = |body: &str| {
            format!(
                "from openai import OpenAI\ndef ask(q):\n    now = datetime.now()\n    prompt = f\"\"\"Time: {{now}}\n{body}\"\"\"\n    return client.chat.completions.create(model=\"gpt-5.4\", messages=[{{\"role\": \"system\", \"content\": prompt}}, *q])\n"
            )
        };
        let f = py(&call(&rules_text()));
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].line, 4, "points at the prompt literal");
        assert_eq!(f[0].fix_hint.as_deref(), Some(HINT_MOVE_TO_END));
        assert!(py(&call("Be brief.")).is_empty());

        let tail = format!(
            "from openai import OpenAI\ndef ask(q):\n    return client.responses.create(model=\"gpt-5.4\", instructions=f\"{}{{datetime.now()}}\", input=q)\n",
            rules_text()
        );
        assert!(
            py(&tail).is_empty(),
            "a value at the end leaves the prefix alone"
        );

        // From GPT-5.6 on, the whole message has to match.
        let newer = tail.replace("gpt-5.4", "gpt-5.6-sol");
        let f = py(&newer);
        assert_eq!(f.len(), 1);
        assert_ne!(f[0].fix_hint.as_deref(), Some(HINT_MOVE_TO_END));
        assert!(py(&newer.replace("input=q", "input=q, prompt_cache_options=OPTIONS")).is_empty());
    }

    #[test]
    fn a_prompt_built_once_and_reused_is_fine() {
        let module_level = format!(
            "from openai import OpenAI\nPROMPT = f\"{{datetime.now()}} {}\"\ndef ask(q):\n    return client.responses.create(instructions=PROMPT, input=q)\n",
            rules_text()
        );
        assert!(py(&module_level).is_empty());
        let before_loop = format!(
            "from openai import OpenAI\ndef chat(q):\n    prompt = f\"{{datetime.now()}} {}\"\n    while q:\n        client.responses.create(instructions=prompt, input=q)\n",
            rules_text()
        );
        assert!(py(&before_loop).is_empty());
        let two_calls = format!(
            "from openai import OpenAI\ndef ask(q):\n    prompt = f\"{{datetime.now()}} {}\"\n    a = client.responses.create(instructions=prompt, input=q)\n    return client.responses.create(instructions=prompt, input=a)\n",
            rules_text()
        );
        assert!(py(&two_calls).is_empty());
    }

    #[test]
    fn typescript_templates_and_date_shortcuts() {
        let call = |value: &str| {
            format!(
                "import OpenAI from \"openai\";\nasync function ask(q) {{\n  return client.chat.completions.create({{ model: \"gpt-5.4\", messages: [{{ role: \"system\", content: `${{{value}}} {}` }}, ...q] }});\n}}\n",
                rules_text()
            )
        };
        assert_eq!(ts(&call("new Date().toISOString()")).len(), 1);
        assert_eq!(ts(&call("crypto.randomUUID()")).len(), 1);
        for daily in [
            "new Date().toISOString().split('T')[0]",
            "new Date().toISOString().slice(0, 10)",
            "new Date().toLocaleDateString()",
            "new Date().toDateString()",
        ] {
            assert!(ts(&call(daily)).is_empty(), "fired for {daily}");
        }
    }
}
