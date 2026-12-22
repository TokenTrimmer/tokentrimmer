//! Rule: `cache-anthropic-ttl-order-invalid`
//!
//! Detects Anthropic `messages.create(...)` / `messages.stream(...)` /
//! `beta.messages.create(...)` calls containing >= 2 `cache_control` blocks
//! where a shorter TTL (`"5m"` or omitted `ttl`, which Anthropic defaults to
//! 5 minutes) appears BEFORE a `"1h"` `cache_control` block in Anthropic's
//! prefix evaluation order (`tools` -> `system` -> `messages`, then source
//! order within each section).
//!
//! Anthropic requires cache breakpoints to have monotonically non-increasing
//! TTLs along the evaluated prefix (`1h` before `5m`); violating this order is
//! rejected with HTTP 400.

use tt_inspect_core::ast::call_sites;
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, is_test_fixture, non_comment_named_children,
    pair_key_name, plain_string_literal_value, unwrap_wrappers, ArgMatch,
};

/// Fires when an Anthropic call orders a shorter cache TTL (`5m` or default
/// 5m) before a `1h` cache breakpoint in prefix evaluation order.
pub struct CacheAnthropicTtlOrderInvalidRule;

impl CacheAnthropicTtlOrderInvalidRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for CacheAnthropicTtlOrderInvalidRule {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BreakpointTtl {
    /// Explicit `"1h"` TTL (60 minutes).
    OneHour,
    /// Explicit `"5m"` TTL.
    FiveMinExplicit,
    /// Omitted `ttl` field (Anthropic defaults to 5 minutes).
    FiveMinDefault,
}

impl BreakpointTtl {
    fn is_shorter_than_1h(self) -> bool {
        matches!(self, Self::FiveMinExplicit | Self::FiveMinDefault)
    }

    fn label(self) -> &'static str {
        match self {
            Self::OneHour => "\"1h\"",
            Self::FiveMinExplicit => "\"5m\"",
            Self::FiveMinDefault => "default \"5m\" (omitted `ttl`)",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BreakpointEntry {
    section_rank: u8,
    start_byte: usize,
    ttl: BreakpointTtl,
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

fn looks_like_anthropic(source: &str) -> bool {
    source.contains("import anthropic")
        || source.contains("from anthropic")
        || source.contains("@anthropic-ai/sdk")
        || source.contains("Anthropic(")
        || source.contains("new Anthropic")
        || source.contains("AsyncAnthropic")
        || source.contains("/v1/messages")
}

fn section_rank_for_key(key: &str) -> Option<u8> {
    match key {
        "tools" => Some(0),
        "system" => Some(1),
        "messages" => Some(2),
        _ => None,
    }
}

fn parse_cache_control_ttl(
    val_node: Node<'_>,
    source: &str,
    language: Language,
) -> Option<BreakpointTtl> {
    let inner = unwrap_wrappers(val_node);
    let is_map = match language {
        Language::Python => inner.kind() == "dictionary",
        Language::Typescript | Language::Javascript => inner.kind() == "object",
        Language::Markdown => false,
    };
    if !is_map {
        return None;
    }

    match find_pair_in_map(inner, source, &["ttl"]) {
        None => Some(BreakpointTtl::FiveMinDefault),
        Some(ArgMatch::JsShorthand) => None,
        Some(ArgMatch::Value(ttl_val)) => {
            let text = plain_string_literal_value(ttl_val, source, language)?;
            if text.eq_ignore_ascii_case("1h") {
                Some(BreakpointTtl::OneHour)
            } else if text.eq_ignore_ascii_case("5m") {
                Some(BreakpointTtl::FiveMinExplicit)
            } else {
                None
            }
        }
    }
}

/// Recursively collect `cache_control` breakpoint entries within `node`,
/// propagating the Anthropic prefix section rank (`tools`=0, `system`=1,
/// `messages`=2, other=3).
fn collect_breakpoints(
    root: Node<'_>,
    source: &str,
    language: Language,
    initial_section: u8,
    out: &mut Vec<BreakpointEntry>,
) {
    let bytes = source.as_bytes();
    let mut stack = vec![(root, initial_section)];

    while let Some((node, section)) = stack.pop() {
        let mut next_section = section;
        let mut matched_cc = false;

        match node.kind() {
            "pair" => {
                if let Some(key) = pair_key_name(node, source) {
                    if key == "cache_control" {
                        if let Some(val) = node.child_by_field_name("value") {
                            if let Some(ttl) = parse_cache_control_ttl(val, source, language) {
                                out.push(BreakpointEntry {
                                    section_rank: section,
                                    start_byte: node.start_byte(),
                                    ttl,
                                });
                            }
                        }
                        matched_cc = true;
                    } else if section == 3 {
                        if let Some(rank) = section_rank_for_key(key) {
                            next_section = rank;
                        }
                    }
                }
            }
            "keyword_argument" if language == Language::Python => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .map(str::trim)
                {
                    if name == "cache_control" {
                        if let Some(val) = node.child_by_field_name("value") {
                            if let Some(ttl) = parse_cache_control_ttl(val, source, language) {
                                out.push(BreakpointEntry {
                                    section_rank: section,
                                    start_byte: node.start_byte(),
                                    ttl,
                                });
                            }
                        }
                        matched_cc = true;
                    } else if section == 3 {
                        if let Some(rank) = section_rank_for_key(name) {
                            next_section = rank;
                        }
                    }
                }
            }
            _ => {}
        }

        if !matched_cc {
            let children = non_comment_named_children(node);
            for child in children.into_iter().rev() {
                stack.push((child, next_section));
            }
        }
    }
}

/// Inspect a call's breakpoints in Anthropic prefix evaluation order and return
/// `(earlier_shorter, later_1h)` if TTL monotonicity is violated.
fn find_ttl_order_violation(
    call: Node<'_>,
    source: &str,
    language: Language,
) -> Option<(BreakpointTtl, usize)> {
    let args = call.child_by_field_name("arguments")?;
    let mut entries = Vec::new();
    collect_breakpoints(args, source, language, 3, &mut entries);

    if entries.len() < 2 {
        return None;
    }

    entries.sort_by_key(|e| (e.section_rank, e.start_byte));

    let mut seen_shorter: Option<BreakpointTtl> = None;
    for entry in &entries {
        if entry.ttl.is_shorter_than_1h() {
            if seen_shorter.is_none() {
                seen_shorter = Some(entry.ttl);
            }
        } else if entry.ttl == BreakpointTtl::OneHour {
            if let Some(earlier) = seen_shorter {
                return Some((earlier, entries.len()));
            }
        }
    }

    None
}

impl Rule for CacheAnthropicTtlOrderInvalidRule {
    fn id(&self) -> &'static str {
        "cache-anthropic-ttl-order-invalid"
    }

    fn severity(&self) -> Severity {
        Severity::Critical
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Python, Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        if is_test_fixture(path) {
            return vec![];
        }
        if !looks_like_anthropic(source)
            || !source.contains("cache_control")
            || !source.to_ascii_lowercase().contains("1h")
        {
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
            let Some((earlier_ttl, total_blocks)) =
                find_ttl_order_violation(call.node, source, language)
            else {
                continue;
            };

            let callee = call.callee;
            let earlier_label = earlier_ttl.label();
            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "Anthropic {callee}() orders a shorter cache TTL ({earlier_label}) before a \
                     \"1h\" `cache_control` breakpoint across {total_blocks} breakpoints in \
                     prefix evaluation order (`tools` -> `system` -> `messages`). Anthropic \
                     requires monotonically non-increasing cache TTLs (`1h` before `5m`) and \
                     rejects out-of-order TTLs with HTTP 400."
                ),
                confidence: 0.95,
                fix_hint: Some(
                    "Promote earlier `cache_control` breakpoints to `\"ttl\": \"1h\"` (so TTLs are \
                     monotonically non-increasing along `tools` -> `system` -> `messages`), or use \
                     `\"5m\"` consistently across all breakpoints."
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
    fn python_fires_when_5m_or_default_precedes_1h() {
        let rule = CacheAnthropicTtlOrderInvalidRule::new();

        // Explicit 5m in tools before 1h in system.
        let py_explicit = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[{"name": "search", "input_schema": {}, "cache_control": {"type": "ephemeral", "ttl": "5m"}}],
    system=[{"type": "text", "text": "Static policy", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        let f1 = rule.check(py_explicit, Language::Python, "/src/agent.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "cache-anthropic-ttl-order-invalid");
        assert_eq!(f1[0].severity, Severity::Critical);

        // Omitted ttl (default 5m) in system before 1h in messages on beta.messages.create.
        let py_default = r#"
import anthropic
client = anthropic.Anthropic()
client.beta.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system=[{"type": "text", "text": "Policy", "cache_control": {"type": "ephemeral"}}],
    messages=[{"role": "user", "content": [{"type": "text", "text": "doc", "cache_control": {"type": "ephemeral", "ttl": "1h"}}]}],
)
"#;
        let f2 = rule.check(py_default, Language::Python, "/src/agent.py");
        assert_eq!(f2.len(), 1);

        // Evaluation order: tools evaluated before system even if system is written first in source!
        let py_reordered_kwargs = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    system=[{"type": "text", "text": "Policy", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
    tools=[{"name": "t1", "input_schema": {}, "cache_control": {"type": "ephemeral"}}],
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        let f3 = rule.check(py_reordered_kwargs, Language::Python, "/src/agent.py");
        assert_eq!(f3.len(), 1);
    }

    #[test]
    fn typescript_and_js_fire_on_invalid_ttl_order() {
        let rule = CacheAnthropicTtlOrderInvalidRule::new();

        let ts_stream = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
client.messages.stream({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: [
    { type: "text", text: "Part 1", cache_control: { type: "ephemeral", ttl: "5m" } },
    { type: "text", text: "Part 2", cache_control: { type: "ephemeral", ttl: "1h" } },
  ],
  messages: [{ role: "user", content: "hi" }],
});
"#;
        assert_eq!(
            rule.check(ts_stream, Language::Typescript, "/src/agent.ts")
                .len(),
            1
        );

        let js = r#"
const Anthropic = require("@anthropic-ai/sdk");
const client = new Anthropic();
client.beta.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  tools: [{ name: "lookup", input_schema: {}, cache_control: { type: "ephemeral" } }],
  messages: [{ role: "user", content: [{ type: "text", text: "hi", cache_control: { type: "ephemeral", ttl: "1h" } }] }],
});
"#;
        assert_eq!(
            rule.check(js, Language::Javascript, "/src/agent.js").len(),
            1
        );
    }

    #[test]
    fn negative_valid_monotone_order_single_block_and_comments() {
        let rule = CacheAnthropicTtlOrderInvalidRule::new();

        // Valid: 1h before 5m (and 1h before omitted default 5m).
        let valid_py = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[{"name": "t1", "input_schema": {}, "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
    system=[{"type": "text", "text": "Policy", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
    messages=[{"role": "user", "content": [{"type": "text", "text": "u", "cache_control": {"type": "ephemeral", "ttl": "5m"}}]}],
)
"#;
        assert!(rule
            .check(valid_py, Language::Python, "/src/agent.py")
            .is_empty());

        // Valid: system (5m) written above tools (1h), because tools evaluates BEFORE system!
        let valid_eval_order = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();
client.messages.create({
  model: "claude-sonnet-4-6",
  max_tokens: 1024,
  system: [{ type: "text", text: "Policy", cache_control: { type: "ephemeral", ttl: "5m" } }],
  tools: [{ name: "t1", input_schema: {}, cache_control: { type: "ephemeral", ttl: "1h" } }],
  messages: [{ role: "user", content: "hi" }],
});
"#;
        assert!(rule
            .check(valid_eval_order, Language::Typescript, "/src/agent.ts")
            .is_empty());

        // Valid: single 1h block.
        let single_1h = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=512,
    system=[{"type": "text", "text": "Policy", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
    messages=[{"role": "user", "content": "hi"}],
)
"#;
        assert!(rule
            .check(single_1h, Language::Python, "/src/agent.py")
            .is_empty());

        // Test fixture paths skipped.
        let fixture = r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    tools=[{"name": "t", "cache_control": {"type": "ephemeral"}}],
    system=[{"type": "text", "text": "s", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
)
"#;
        assert!(rule
            .check(
                fixture,
                Language::Python,
                "rules/x/should-detect/test_ttl.py"
            )
            .is_empty());
    }
}
