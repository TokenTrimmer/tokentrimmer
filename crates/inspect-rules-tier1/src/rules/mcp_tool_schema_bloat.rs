//! Rule: `mcp-tool-schema-bloat`
//!
//! Detects LLM create/stream calls whose inline `tools` array literal contains
//! `>= 12` inline tool definitions OR whose inline `tools` argument text
//! exceeds `8,000` characters without caching/filtering signals (`cache_control`
//! on Anthropic tools or compact dynamic tool selection).
//!
//! Passing bloated MCP/tool schemas inline on every turn inflates prompt input
//! tokens and slows down time-to-first-token.

use tt_inspect_core::ast::{call_sites, is_llm_create_callee};
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, find_top_level_arg, is_test_fixture,
    non_comment_named_children, pair_key_name, unwrap_wrappers, ArgMatch,
};

/// Inline tool-definition count threshold at which tool schemas become bloated.
const MAX_INLINE_TOOL_DEFS: usize = 12;

/// Inline `tools` argument text length threshold (characters).
const MAX_INLINE_TOOLS_CHARS: usize = 8_000;

/// Fires on LLM calls passing `>= 12` inline tool definitions or `> 8,000`
/// characters of inline `tools` schema without caching or dynamic filtering.
pub struct McpToolSchemaBloatRule;

impl McpToolSchemaBloatRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for McpToolSchemaBloatRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_target_llm_callee(callee: &str, _call_text: &str) -> bool {
    is_llm_create_callee(callee)
        || callee.ends_with("messages.stream")
        || callee.ends_with("responses.stream")
}

fn is_anthropic_callee(callee: &str) -> bool {
    callee.ends_with("messages.create") || callee.ends_with("messages.stream")
}

/// Returns `true` if `root` contains a `cache_control` property or keyword
/// argument (indicating Anthropic tool-prefix caching is already enabled).
fn contains_cache_control(root: Node<'_>, source: &str, language: Language) -> bool {
    let bytes = source.as_bytes();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "pair" if pair_key_name(node, source) == Some("cache_control") => return true,
            "keyword_argument" if language == Language::Python => {
                if node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .map(str::trim)
                    == Some("cache_control")
                {
                    return true;
                }
            }
            "shorthand_property_identifier"
                if language != Language::Python
                    && node.utf8_text(bytes).ok().map(str::trim) == Some("cache_control") =>
            {
                return true;
            }
            _ => {}
        }
        for child in non_comment_named_children(node) {
            stack.push(child);
        }
    }
    false
}

/// Count inline tool definitions inside a `tools` array/list literal.
/// Handles standard OpenAI/Anthropic flat tool lists (`[{...}, {...}]`) as
/// well as Gemini's `[{"function_declarations": [{...}, ...]}]` wrapper.
fn count_inline_tool_defs(array_node: Node<'_>, source: &str, language: Language) -> usize {
    let elem_map_kind = match language {
        Language::Python => "dictionary",
        Language::Typescript | Language::Javascript => "object",
        Language::Markdown => return 0,
    };
    let list_kind = match language {
        Language::Python => "list",
        Language::Typescript | Language::Javascript => "array",
        Language::Markdown => return 0,
    };

    let mut count = 0usize;
    for elem in non_comment_named_children(array_node) {
        let inner = unwrap_wrappers(elem);
        if inner.kind() == elem_map_kind {
            // Check for Gemini `function_declarations` / `functionDeclarations` container.
            if let Some(ArgMatch::Value(decls)) = find_pair_in_map(
                inner,
                source,
                &["function_declarations", "functionDeclarations"],
            ) {
                let decls = unwrap_wrappers(decls);
                if decls.kind() == list_kind {
                    count += non_comment_named_children(decls)
                        .into_iter()
                        .filter(|d| unwrap_wrappers(*d).kind() == elem_map_kind)
                        .count();
                    continue;
                }
            }
            count += 1;
        }
    }
    count
}

impl Rule for McpToolSchemaBloatRule {
    fn id(&self) -> &'static str {
        "mcp-tool-schema-bloat"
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
        if !source.contains("tools") {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let calls = call_sites(&tree, source);
        if !calls
            .iter()
            .any(|c| is_target_llm_callee(&c.callee, &c.text))
        {
            return vec![];
        }

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, is_target_llm_callee) {
            let Some(ArgMatch::Value(tools_node)) =
                find_top_level_arg(call.node, source, language, &["tools"])
            else {
                continue;
            };

            let tools_val = unwrap_wrappers(tools_node);
            let is_inline_array = match language {
                Language::Python => matches!(tools_val.kind(), "list" | "tuple"),
                Language::Typescript | Language::Javascript => tools_val.kind() == "array",
                Language::Markdown => false,
            };
            // Dynamic tool selection (function call, slice, filter, variable) is
            // not an inline array literal and is treated as compact/filtered.
            if !is_inline_array {
                continue;
            }

            // On Anthropic calls, a `cache_control` breakpoint on the tools
            // prefix suppresses the bloat warning.
            if is_anthropic_callee(call.callee)
                && contains_cache_control(tools_val, source, language)
            {
                continue;
            }

            let Ok(tools_text) = tools_val.utf8_text(source.as_bytes()) else {
                continue;
            };
            let tool_count = count_inline_tool_defs(tools_val, source, language);
            let char_len = tools_text.chars().count();

            if tool_count < MAX_INLINE_TOOL_DEFS && char_len <= MAX_INLINE_TOOLS_CHARS {
                continue;
            }

            let callee = call.callee;
            let trigger_detail = if tool_count >= MAX_INLINE_TOOL_DEFS
                && char_len > MAX_INLINE_TOOLS_CHARS
            {
                format!(
                    "{tool_count} inline tool definitions ({char_len} chars, thresholds: \
                     >={MAX_INLINE_TOOL_DEFS} tools or >{MAX_INLINE_TOOLS_CHARS} chars)"
                )
            } else if tool_count >= MAX_INLINE_TOOL_DEFS {
                format!(
                    "{tool_count} inline tool definitions (threshold: >={MAX_INLINE_TOOL_DEFS})"
                )
            } else {
                format!(
                    "{char_len} chars of inline tool schema (threshold: >{MAX_INLINE_TOOLS_CHARS} chars)"
                )
            };

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "LLM call {callee}() passes bloated inline MCP/tool schemas with \
                     {trigger_detail}. Sending large uncached tool lists on every turn inflates \
                     prompt input tokens."
                ),
                confidence: 0.85,
                fix_hint: Some(
                    "Filter active tools dynamically per step (or route via a compact tool \
                     selector), and on Anthropic add a `cache_control: {\"type\": \"ephemeral\"}` \
                     breakpoint on `tools[last]`."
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

    fn make_py_tools(n: usize, desc_pad: usize) -> String {
        let pad = "x".repeat(desc_pad);
        let items: Vec<String> = (0..n)
            .map(|i| {
                format!(
                    r#"        {{"name": "tool_{i}", "description": "Tool {i} {pad}", "input_schema": {{"type": "object"}}}}"#
                )
            })
            .collect();
        items.join(",\n")
    }

    fn make_ts_tools(n: usize, desc_pad: usize) -> String {
        let pad = "x".repeat(desc_pad);
        let items: Vec<String> = (0..n)
            .map(|i| {
                format!(
                    r#"    {{ type: "function", function: {{ name: "mcp_tool_{i}", description: "Tool {i} {pad}", parameters: {{ type: "object" }} }} }}"#
                )
            })
            .collect();
        items.join(",\n")
    }

    #[test]
    fn python_fires_on_12_inline_tools_and_on_8000_char_schema() {
        let rule = McpToolSchemaBloatRule::new();

        // 12 compact inline tools -> fires.
        let tools_12 = make_py_tools(12, 10);
        let py_12 = format!(
            r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[
{tools_12}
    ],
    messages=[{{"role": "user", "content": "hi"}}],
)
"#
        );
        let f1 = rule.check(&py_12, Language::Python, "/src/agent.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "mcp-tool-schema-bloat");
        assert_eq!(f1[0].severity, Severity::Medium);

        // 3 huge tools exceeding 8,000 chars -> fires.
        let tools_huge = make_py_tools(3, 3000);
        let py_huge = format!(
            r#"
from openai import OpenAI
client = OpenAI()
client.responses.create(
    model="gpt-5.4",
    store=False,
    tools=[
{tools_huge}
    ],
    input="hi",
)
"#
        );
        assert_eq!(
            rule.check(&py_huge, Language::Python, "/src/agent.py")
                .len(),
            1
        );
    }

    #[test]
    fn typescript_and_js_fire_on_bloated_inline_tools() {
        let rule = McpToolSchemaBloatRule::new();
        let tools_14 = make_ts_tools(14, 10);
        let ts = format!(
            r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({{
  model: "gpt-5.4",
  tools: [
{tools_14}
  ],
  messages: [{{ role: "user", content: "run" }}],
}});
"#
        );
        assert_eq!(
            rule.check(&ts, Language::Typescript, "/src/agent.ts").len(),
            1
        );

        let tools_huge = make_ts_tools(2, 4200);
        let js = format!(
            r#"
const OpenAI = require("openai");
const client = new OpenAI();
await client.responses.create({{
  model: "gpt-5.4",
  store: false,
  tools: [
{tools_huge}
  ],
  input: "run",
}});
"#
        );
        assert_eq!(
            rule.check(&js, Language::Javascript, "/src/agent.js").len(),
            1
        );
    }

    #[test]
    fn negative_cached_anthropic_tools_small_list_and_dynamic_selector() {
        let rule = McpToolSchemaBloatRule::new();

        // 11 compact tools -> below threshold.
        let tools_11 = make_py_tools(11, 10);
        let py_11 = format!(
            r#"
from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-5.4",
    tools=[
{tools_11}
    ],
    messages=[{{"role": "user", "content": "hi"}}],
)
"#
        );
        assert!(rule
            .check(&py_11, Language::Python, "/src/agent.py")
            .is_empty());

        // 14 Anthropic tools WITH cache_control on last tool -> suppressed!
        let tools_13 = make_py_tools(13, 10);
        let py_cached = format!(
            r#"
import anthropic
client = anthropic.Anthropic()
client.messages.create(
    model="claude-sonnet-4-6",
    max_tokens=1024,
    tools=[
{tools_13},
        {{"name": "tool_last", "description": "Last tool", "input_schema": {{"type": "object"}}, "cache_control": {{"type": "ephemeral"}}}}
    ],
    messages=[{{"role": "user", "content": "hi"}}],
)
"#
        );
        assert!(rule
            .check(&py_cached, Language::Python, "/src/agent.py")
            .is_empty());

        // Compact dynamic tool selection -> not an inline array literal.
        let ts_dynamic = r#"
import OpenAI from "openai";
const client = new OpenAI();
await client.chat.completions.create({
  model: "gpt-5.4",
  tools: selectToolsForStep(currentStep),
  messages,
});
"#;
        assert!(rule
            .check(ts_dynamic, Language::Typescript, "/src/agent.ts")
            .is_empty());
    }
}
