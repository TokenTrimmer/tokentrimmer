//! Rule: `mcp-unfiltered-list-tools-passthrough`
//!
//! Detects LLM generation/create calls (`messages.create`,
//! `chat.completions.create`, `responses.create`, `generateText`, `streamText`,
//! etc.) passing `tools` directly from `*.list_tools()` / `*.listTools()`
//! (including `(await session.list_tools()).tools` or a local variable assigned
//! directly from `list_tools()`/`listTools()` with no `.filter`,
//! comprehension, slice, or helper transform).
//!
//! Forwarding an entire MCP server's tool catalog unfiltered into every LLM
//! call bloats prompt input tokens and degrades tool-selection accuracy.

use std::collections::HashMap;

use tt_inspect_core::ast::is_llm_create_callee;
use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_top_level_arg, is_test_fixture, non_comment_named_children,
    plain_string_literal_value, unwrap_wrappers, ArgMatch,
};

/// Fires on LLM create/stream calls passing `tools` directly from
/// `*.list_tools()` / `*.listTools()` without filtering or transformation.
pub struct McpUnfilteredListToolsPassthroughRule;

impl McpUnfilteredListToolsPassthroughRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for McpUnfilteredListToolsPassthroughRule {
    fn default() -> Self {
        Self::new()
    }
}

fn is_target_llm_callee(callee: &str, _call_text: &str) -> bool {
    is_llm_create_callee(callee)
        || callee.ends_with("messages.stream")
        || callee.ends_with("responses.stream")
        || callee.ends_with("chat.completions.stream")
        || callee.ends_with("generate_content_stream")
        || callee.ends_with("generateContentStream")
        || callee == "generateText"
        || callee.ends_with(".generateText")
        || callee == "streamText"
        || callee.ends_with(".streamText")
}

/// Unwrap transparent expression wrappers AND `await` / `await_expression` +
/// Python `parenthesized_expression` to inspect the core expression.
fn unwrap_expr<'a>(mut node: Node<'a>) -> Node<'a> {
    loop {
        node = unwrap_wrappers(node);
        match node.kind() {
            "await" | "await_expression" => {
                let children = non_comment_named_children(node);
                let Some(first) = children.first().copied() else {
                    return node;
                };
                node = first;
            }
            _ => return node,
        }
    }
}

/// Return `true` when `node` is a direct `*.list_tools(...)` or `*.listTools(...)`
/// method call (after unwrapping `await`/parens/TS casts).
fn is_direct_list_tools_call(node: Node<'_>, source: &str) -> bool {
    let node = unwrap_expr(node);
    if !matches!(node.kind(), "call" | "call_expression") {
        return false;
    }
    let Some(func) = node.child_by_field_name("function") else {
        return false;
    };
    let callee = func.utf8_text(source.as_bytes()).unwrap_or("").trim();
    callee.ends_with(".list_tools") || callee.ends_with(".listTools")
}

/// If `node` accesses `.tools` or `["tools"]` on an object, return that base
/// object node.
fn extract_tools_property_base<'a>(
    node: Node<'a>,
    source: &'a str,
    language: Language,
) -> Option<Node<'a>> {
    let node = unwrap_expr(node);
    let bytes = source.as_bytes();
    match node.kind() {
        "attribute" if language == Language::Python => {
            let attr = node.child_by_field_name("attribute")?;
            if attr.utf8_text(bytes).ok().map(str::trim) == Some("tools") {
                node.child_by_field_name("object")
            } else {
                None
            }
        }
        "member_expression" if language != Language::Python => {
            let prop = node.child_by_field_name("property")?;
            if prop.utf8_text(bytes).ok().map(str::trim) == Some("tools") {
                node.child_by_field_name("object")
            } else {
                None
            }
        }
        "subscript" if language == Language::Python => {
            // Reject slices like `resp.tools[:5]` — only match `resp["tools"]`.
            let sub = node.child_by_field_name("subscript")?;
            if sub.kind() == "slice" {
                return None;
            }
            if plain_string_literal_value(sub, source, language) == Some("tools") {
                node.child_by_field_name("value")
            } else {
                None
            }
        }
        "subscript_expression" if language != Language::Python => {
            let idx = node.child_by_field_name("index")?;
            if plain_string_literal_value(idx, source, language) == Some("tools") {
                node.child_by_field_name("object")
            } else {
                None
            }
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VarTaint {
    /// Bound directly to `*.list_tools()` / `*.listTools()` result object.
    RawResult,
    /// Bound directly to the unfiltered `.tools` list from `list_tools`/`listTools`.
    ToolsList,
    /// Explicitly shadowed by a parameter or reassigned to a filtered/transformed expression.
    Safe,
}

fn classify_expr_taint(
    expr: Node<'_>,
    source: &str,
    language: Language,
    env: &HashMap<String, VarTaint>,
) -> VarTaint {
    let inner = unwrap_expr(expr);

    if is_direct_list_tools_call(inner, source) {
        return VarTaint::RawResult;
    }

    if let Some(base) = extract_tools_property_base(inner, source, language) {
        let base_taint = classify_expr_taint(base, source, language, env);
        if matches!(base_taint, VarTaint::RawResult) {
            return VarTaint::ToolsList;
        }
        return VarTaint::Safe;
    }

    if inner.kind() == "identifier" {
        if let Ok(name) = inner.utf8_text(source.as_bytes()) {
            if let Some(&taint) = env.get(name.trim()) {
                return taint;
            }
        }
    }

    VarTaint::Safe
}

fn is_function_scope_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function_definition"
            | "function_declaration"
            | "function_expression"
            | "arrow_function"
            | "method_definition"
    )
}

fn collect_param_names(func_node: Node<'_>, source: &str, env: &mut HashMap<String, VarTaint>) {
    let bytes = source.as_bytes();
    let Some(params) = func_node
        .child_by_field_name("parameters")
        .or_else(|| func_node.child_by_field_name("parameter"))
    else {
        return;
    };

    let mut stack = vec![params];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "identifier" => {
                // Skip type annotations and default values when collecting parameter names.
                let is_param_name = node.parent().is_some_and(|p| {
                    matches!(
                        p.kind(),
                        "parameters"
                            | "formal_parameters"
                            | "default_parameter"
                            | "typed_parameter"
                            | "typed_default_parameter"
                            | "required_parameter"
                            | "optional_parameter"
                            | "rest_pattern"
                            | "list_splat_pattern"
                            | "dictionary_splat_pattern"
                            | "arrow_function"
                    ) && p
                        .child_by_field_name("type")
                        .is_none_or(|t| t.id() != node.id())
                        && p.child_by_field_name("value")
                            .is_none_or(|v| v.id() != node.id())
                });
                if is_param_name {
                    if let Ok(ident) = node.utf8_text(bytes) {
                        env.insert(ident.trim().to_string(), VarTaint::Safe);
                    }
                }
            }
            "shorthand_property_identifier_pattern" => {
                if let Ok(ident) = node.utf8_text(bytes) {
                    env.insert(ident.trim().to_string(), VarTaint::Safe);
                }
            }
            _ => {
                for child in non_comment_named_children(node) {
                    stack.push(child);
                }
            }
        }
    }
}

fn apply_js_pattern_binding(
    pattern: Node<'_>,
    rhs_taint: VarTaint,
    source: &str,
    env: &mut HashMap<String, VarTaint>,
) {
    let bytes = source.as_bytes();
    match pattern.kind() {
        "identifier" => {
            if let Ok(name) = pattern.utf8_text(bytes) {
                env.insert(name.trim().to_string(), rhs_taint);
            }
        }
        "object_pattern" => {
            for child in non_comment_named_children(pattern) {
                match child.kind() {
                    "shorthand_property_identifier_pattern" => {
                        if let Ok(name) = child.utf8_text(bytes) {
                            let name = name.trim();
                            let t = if name == "tools" && rhs_taint == VarTaint::RawResult {
                                VarTaint::ToolsList
                            } else {
                                VarTaint::Safe
                            };
                            env.insert(name.to_string(), t);
                        }
                    }
                    "pair_pattern" => {
                        let key = child
                            .child_by_field_name("key")
                            .and_then(|k| k.utf8_text(bytes).ok())
                            .map(str::trim);
                        if let Some(val_pat) = child.child_by_field_name("value") {
                            let sub_taint =
                                if key == Some("tools") && rhs_taint == VarTaint::RawResult {
                                    VarTaint::ToolsList
                                } else {
                                    VarTaint::Safe
                                };
                            apply_js_pattern_binding(val_pat, sub_taint, source, env);
                        }
                    }
                    "object_assignment_pattern" => {
                        if let Some(left) = child.child_by_field_name("left") {
                            if let Ok(name) = left.utf8_text(bytes) {
                                let name = name.trim();
                                let t = if name == "tools" && rhs_taint == VarTaint::RawResult {
                                    VarTaint::ToolsList
                                } else {
                                    VarTaint::Safe
                                };
                                env.insert(name.to_string(), t);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn process_scope_assignments_before(
    scope: Node<'_>,
    limit_byte: usize,
    source: &str,
    language: Language,
    env: &mut HashMap<String, VarTaint>,
) {
    let bytes = source.as_bytes();
    let mut stack = vec![scope];

    while let Some(node) = stack.pop() {
        if node.start_byte() >= limit_byte {
            continue;
        }
        // Do not enter nested function scopes that do not contain the target call.
        if node.id() != scope.id() && is_function_scope_kind(node.kind()) {
            if !(node.start_byte() <= limit_byte && limit_byte <= node.end_byte()) {
                continue;
            }
            // Entering an ancestor function containing the call: apply its parameters first.
            collect_param_names(node, source, env);
        }

        match node.kind() {
            "assignment" if language == Language::Python && node.end_byte() <= limit_byte => {
                if let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) {
                    if left.kind() == "identifier" {
                        if let Ok(name) = left.utf8_text(bytes) {
                            let taint = classify_expr_taint(right, source, language, env);
                            env.insert(name.trim().to_string(), taint);
                        }
                    }
                }
                continue;
            }
            "variable_declarator"
                if language != Language::Python && node.end_byte() <= limit_byte =>
            {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let taint = node
                        .child_by_field_name("value")
                        .map_or(VarTaint::Safe, |v| {
                            classify_expr_taint(v, source, language, env)
                        });
                    apply_js_pattern_binding(name_node, taint, source, env);
                }
                continue;
            }
            "assignment_expression"
                if language != Language::Python && node.end_byte() <= limit_byte =>
            {
                if let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) {
                    let taint = classify_expr_taint(right, source, language, env);
                    apply_js_pattern_binding(left, taint, source, env);
                }
                continue;
            }
            _ => {}
        }

        // Push children in reverse so earlier statements execute first.
        let children = non_comment_named_children(node);
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
}

fn build_env_at_call(
    root: Node<'_>,
    call: Node<'_>,
    source: &str,
    language: Language,
) -> HashMap<String, VarTaint> {
    let mut env = HashMap::new();
    process_scope_assignments_before(root, call.start_byte(), source, language, &mut env);
    env
}

impl Rule for McpUnfilteredListToolsPassthroughRule {
    fn id(&self) -> &'static str {
        "mcp-unfiltered-list-tools-passthrough"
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
        if !source.contains("list_tools") && !source.contains("listTools") {
            return vec![];
        }
        if !source.contains("tools") {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let root = tree.root_node();
        let mut findings = Vec::new();

        for call in collect_matching_call_nodes(&tree, source, is_target_llm_callee) {
            let Some(tools_arg) = find_top_level_arg(call.node, source, language, &["tools"])
            else {
                continue;
            };

            let env = build_env_at_call(root, call.node, source, language);
            let is_unfiltered = match tools_arg {
                ArgMatch::JsShorthand => {
                    matches!(
                        env.get("tools"),
                        Some(VarTaint::ToolsList | VarTaint::RawResult)
                    )
                }
                ArgMatch::Value(val) => {
                    matches!(
                        classify_expr_taint(val, source, language, &env),
                        VarTaint::ToolsList | VarTaint::RawResult
                    )
                }
            };

            if !is_unfiltered {
                continue;
            }

            let callee = call.callee;
            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message: format!(
                    "LLM call {callee}() forwards the entire MCP `list_tools()` / `listTools()` \
                     catalog directly into `tools` without filtering. Passing unfiltered MCP \
                     schemas bloats prompt input tokens and hurts cache efficiency and tool accuracy."
                ),
                confidence: 0.90,
                fix_hint: Some(
                    "Filter MCP tools by allowlist or task intent (e.g. `.filter(...)`, list \
                     comprehension, or a compact tool selector helper) before passing `tools` to \
                     the LLM."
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
    fn detects_direct_and_local_var_unfiltered_mcp_list_tools_passthrough() {
        let rule = McpUnfilteredListToolsPassthroughRule::new();

        let py_inline = r#"
import anthropic
client = anthropic.Anthropic()

async def run(session, prompt):
    return client.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=1024,
        tools=(await session.list_tools()).tools,
        messages=[{"role": "user", "content": prompt}],
    )
"#;
        let f1 = rule.check(py_inline, Language::Python, "/src/mcp_agent.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "mcp-unfiltered-list-tools-passthrough");
        assert_eq!(f1[0].severity, Severity::Medium);

        let py_local = r#"
from openai import OpenAI
client = OpenAI()

async def run(session, prompt):
    resp = await session.list_tools()
    mcp_tools = resp.tools
    return client.responses.create(
        model="gpt-5.4",
        tools=mcp_tools,
        input=prompt,
    )
"#;
        assert_eq!(
            rule.check(py_local, Language::Python, "/src/mcp_agent.py")
                .len(),
            1
        );

        let ts_destructured = r#"
import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();

export async function run(mcpClient: any, prompt: string) {
  const { tools } = await mcpClient.listTools();
  return client.messages.create({
    model: "claude-sonnet-4-6",
    max_tokens: 1024,
    tools,
    messages: [{ role: "user", content: prompt }],
  });
}
"#;
        assert_eq!(
            rule.check(ts_destructured, Language::Typescript, "/src/mcp_agent.ts")
                .len(),
            1
        );

        let ts_vercel = r#"
import { generateText } from "ai";
import { openai } from "@ai-sdk/openai";

export async function run(mcpClient: any, prompt: string) {
  return generateText({
    model: openai("gpt-5.4"),
    tools: (await mcpClient.listTools()).tools,
    maxSteps: 5,
    prompt,
  });
}
"#;
        assert_eq!(
            rule.check(ts_vercel, Language::Typescript, "/src/mcp_vercel.ts")
                .len(),
            1
        );
    }

    #[test]
    fn negative_filtered_sliced_comprehension_and_helper_transforms_never_fire() {
        let rule = McpUnfilteredListToolsPassthroughRule::new();

        // Python list comprehension filtering.
        let py_comp = r#"
import anthropic
client = anthropic.Anthropic()

async def run(session, prompt):
    resp = await session.list_tools()
    tools = [t for t in resp.tools if t.name in ALLOWED_TOOLS]
    return client.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=1024,
        tools=tools,
        messages=[{"role": "user", "content": prompt}],
    )
"#;
        assert!(rule
            .check(py_comp, Language::Python, "/src/mcp.py")
            .is_empty());

        // Python slice and helper transform.
        let py_slice_and_helper = r#"
from openai import OpenAI
client = OpenAI()

async def run(session, prompt):
    resp = await session.list_tools()
    client.responses.create(model="gpt-5.4", tools=resp.tools[:5], input=prompt)
    client.chat.completions.create(
        model="gpt-5.4",
        tools=select_relevant_tools(resp.tools),
        messages=[{"role": "user", "content": prompt}],
    )
"#;
        assert!(rule
            .check(py_slice_and_helper, Language::Python, "/src/mcp.py")
            .is_empty());

        // TS `.filter(...)` and reassignment to filtered array.
        let ts_filtered = r#"
import OpenAI from "openai";
const client = new OpenAI();

export async function run(mcpClient: any, prompt: string) {
  let { tools } = await mcpClient.listTools();
  tools = tools.filter((t: any) => t.name.startsWith("read_"));
  return client.chat.completions.create({
    model: "gpt-5.4",
    tools,
    messages: [{ role: "user", content: prompt }],
  });
}
"#;
        assert!(rule
            .check(ts_filtered, Language::Typescript, "/src/mcp.ts")
            .is_empty());

        // Separate function with parameter named `tools` must NOT inherit taint from another function!
        let py_cross_fn = r#"
import anthropic
client = anthropic.Anthropic()

async def inspect_catalog(session):
    tools = (await session.list_tools()).tools
    return len(tools)

def call_llm(tools, prompt):
    return client.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=1024,
        tools=tools,
        messages=[{"role": "user", "content": prompt}],
    )
"#;
        assert!(rule
            .check(py_cross_fn, Language::Python, "/src/mcp.py")
            .is_empty());
    }
}
