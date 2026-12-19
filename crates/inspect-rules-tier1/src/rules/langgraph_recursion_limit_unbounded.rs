//! Rule: `langgraph-recursion-limit-unbounded`
//!
//! Detects two high-risk unbounded agent-loop patterns in LangGraph and
//! LangChain codebases:
//! 1. LangGraph `.invoke(...)` / `.ainvoke(...)` / `.stream(...)` /
//!    `.astream(...)` calls setting an excessive literal integer
//!    `recursion_limit` / `recursionLimit` (`> 50`).
//! 2. LangChain `AgentExecutor(...)` / `new AgentExecutor({...})` /
//!    `AgentExecutor.from_agent_and_tools(...)` /
//!    `AgentExecutor.fromAgentAndTools({...})` calls missing `max_iterations` /
//!    `maxIterations`.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_or_new_nodes, find_top_level_arg, has_opaque_spread_or_splat,
    is_nullish_literal, is_test_fixture, non_comment_named_children, pair_key_name,
    parse_unsigned_int_literal, ArgMatch,
};

/// Maximum literal `recursion_limit` / `recursionLimit` allowed before flagging.
pub const MAX_SAFE_LANGGRAPH_RECURSION_LIMIT: u64 = 50;

/// Fires on LangGraph `.invoke`/`.ainvoke`/`.stream`/`.astream` calls with
/// literal `recursion_limit` / `recursionLimit` `> 50`, and on LangChain
/// `AgentExecutor(...)` calls missing `max_iterations` / `maxIterations`.
pub struct LanggraphRecursionLimitUnboundedRule;

impl LanggraphRecursionLimitUnboundedRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for LanggraphRecursionLimitUnboundedRule {
    fn default() -> Self {
        Self::new()
    }
}

fn looks_like_langgraph(source: &str) -> bool {
    source.contains("langgraph")
        || source.contains("langchain")
        || source.contains("StateGraph")
        || source.contains("MessageGraph")
        || source.contains("create_react_agent")
        || source.contains("createReactAgent")
}

fn looks_like_langchain(source: &str) -> bool {
    source.contains("langchain") || source.contains("langgraph")
}

fn is_langgraph_exec_callee(callee: &str) -> bool {
    callee.ends_with(".invoke")
        || callee.ends_with(".ainvoke")
        || callee.ends_with(".stream")
        || callee.ends_with(".astream")
}

fn is_agent_executor_callee(callee: &str) -> bool {
    callee == "AgentExecutor"
        || callee.ends_with(".AgentExecutor")
        || callee.ends_with("AgentExecutor.from_agent_and_tools")
        || callee.ends_with("AgentExecutor.fromAgentAndTools")
}

fn call_args_have_top_level_splat_or_spread(call: Node<'_>, language: Language) -> bool {
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let children = non_comment_named_children(args);
    match language {
        Language::Python => children
            .iter()
            .any(|c| matches!(c.kind(), "list_splat" | "dictionary_splat")),
        Language::Typescript | Language::Javascript => children.iter().any(|c| {
            c.kind() == "spread_element"
                || (c.kind() == "object"
                    && non_comment_named_children(*c)
                        .iter()
                        .any(|p| p.kind() == "spread_element"))
        }),
        Language::Markdown => false,
    }
}

/// Search `call`'s argument subtree for an excessive literal integer
/// `recursion_limit` or `recursionLimit` (`> 50`). Skips maps containing
/// spreads/splats and dynamic variables.
fn find_excessive_recursion_limit(
    call: Node<'_>,
    source: &str,
    language: Language,
) -> Option<(&'static str, u64)> {
    if call_args_have_top_level_splat_or_spread(call, language) {
        return None;
    }

    let args = call.child_by_field_name("arguments")?;
    let bytes = source.as_bytes();
    let mut stack = vec![args];

    while let Some(node) = stack.pop() {
        // Do not descend into nested LangGraph execution calls (they are
        // evaluated independently on their own outer loop iteration).
        if matches!(node.kind(), "call" | "call_expression") {
            if let Some(func) = node.child_by_field_name("function") {
                if let Ok(callee) = func.utf8_text(bytes) {
                    if is_langgraph_exec_callee(callee.trim()) {
                        continue;
                    }
                }
            }
        }

        // Skip dictionaries/objects that include spreads/splats.
        if matches!(node.kind(), "dictionary" | "object")
            && non_comment_named_children(node)
                .iter()
                .any(|c| matches!(c.kind(), "dictionary_splat" | "spread_element"))
        {
            continue;
        }

        match node.kind() {
            "keyword_argument" if language == Language::Python => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .map(str::trim)
                {
                    if let Some(key) = match name {
                        "recursion_limit" => Some("recursion_limit"),
                        "recursionLimit" => Some("recursionLimit"),
                        _ => None,
                    } {
                        if let Some(val) = node.child_by_field_name("value") {
                            if let Some(limit) = parse_unsigned_int_literal(val, source, language) {
                                if limit > MAX_SAFE_LANGGRAPH_RECURSION_LIMIT {
                                    return Some((key, limit));
                                }
                            }
                        }
                        continue;
                    }
                }
            }
            "pair" => {
                if let Some(key) = pair_key_name(node, source) {
                    if let Some(matched_key) = match key {
                        "recursion_limit" => Some("recursion_limit"),
                        "recursionLimit" => Some("recursionLimit"),
                        _ => None,
                    } {
                        if let Some(val) = node.child_by_field_name("value") {
                            if let Some(limit) = parse_unsigned_int_literal(val, source, language) {
                                if limit > MAX_SAFE_LANGGRAPH_RECURSION_LIMIT {
                                    return Some((matched_key, limit));
                                }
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

fn agent_executor_missing_max_iterations(call: Node<'_>, source: &str, language: Language) -> bool {
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    if non_comment_named_children(args).is_empty() {
        return false;
    }
    if has_opaque_spread_or_splat(call, language) {
        return false;
    }

    match find_top_level_arg(call, source, language, &["max_iterations", "maxIterations"]) {
        Some(ArgMatch::JsShorthand) => false,
        Some(ArgMatch::Value(val)) => is_nullish_literal(val, source, language),
        None => true,
    }
}

impl Rule for LanggraphRecursionLimitUnboundedRule {
    fn id(&self) -> &'static str {
        "langgraph-recursion-limit-unbounded"
    }

    fn severity(&self) -> Severity {
        Severity::High
    }

    fn supported_languages(&self) -> &'static [Language] {
        &[Language::Python, Language::Typescript, Language::Javascript]
    }

    fn check(&self, source: &str, language: Language, path: &str) -> Vec<Finding> {
        if is_test_fixture(path) {
            return vec![];
        }
        let has_recursion_key =
            source.contains("recursion_limit") || source.contains("recursionLimit");
        let has_agent_executor = source.contains("AgentExecutor");
        if !has_recursion_key && !has_agent_executor {
            return vec![];
        }

        let can_check_langgraph = has_recursion_key && looks_like_langgraph(source);
        let can_check_executor = has_agent_executor && looks_like_langchain(source);
        if !can_check_langgraph && !can_check_executor {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let mut findings = Vec::new();
        for call in collect_matching_call_or_new_nodes(&tree, source, |callee, _| {
            (can_check_langgraph && is_langgraph_exec_callee(callee))
                || (can_check_executor && is_agent_executor_callee(callee))
        }) {
            if can_check_langgraph
                && call.node.kind() != "new_expression"
                && is_langgraph_exec_callee(call.callee)
            {
                if let Some((param, limit)) =
                    find_excessive_recursion_limit(call.node, source, language)
                {
                    let callee = call.callee;
                    findings.push(Finding {
                        rule_id: self.id().to_string(),
                        severity: self.severity(),
                        file: path.to_string(),
                        line: call.line,
                        message: format!(
                            "LangGraph {callee}() sets `{param}` to {limit}, exceeding the \
                             recommended ceiling of {MAX_SAFE_LANGGRAPH_RECURSION_LIMIT}. \
                             Excessive recursion limits allow cyclic agent graphs to burn \
                             large token budgets before terminating."
                        ),
                        confidence: 0.93,
                        fix_hint: Some(format!(
                            "Lower `{param}` to 25 (LangGraph's safe default) or <= {MAX_SAFE_LANGGRAPH_RECURSION_LIMIT}."
                        )),
                    });
                }
                continue;
            }

            if can_check_executor
                && is_agent_executor_callee(call.callee)
                && agent_executor_missing_max_iterations(call.node, source, language)
            {
                let callee = call.callee;
                let (param, suggestion) = match language {
                    Language::Python => ("max_iterations", "max_iterations=15"),
                    _ => ("maxIterations", "maxIterations: 15"),
                };
                findings.push(Finding {
                    rule_id: self.id().to_string(),
                    severity: self.severity(),
                    file: path.to_string(),
                    line: call.line,
                    message: format!(
                        "LangChain {callee}() omits `{param}`. Explicitly cap agent tool-loop \
                         iterations to guard against runaway LLM loops and unbounded spend."
                    ),
                    confidence: 0.91,
                    fix_hint: Some(format!("Pass `{suggestion}` to `{callee}(...)`.")),
                });
            }
        }

        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_excessive_langgraph_recursion_limit_and_missing_max_iterations() {
        let rule = LanggraphRecursionLimitUnboundedRule::new();

        let py_lg = r#"
from langgraph.graph import StateGraph

app = StateGraph(State).compile()
result = app.invoke(
    {"messages": [("user", "research")]},
    config={"recursion_limit": 200},
)
"#;
        let f1 = rule.check(py_lg, Language::Python, "/src/graph.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "langgraph-recursion-limit-unbounded");
        assert_eq!(f1[0].severity, Severity::High);

        let ts_lg = r#"
import { StateGraph } from "@langchain/langgraph";

const app = new StateGraph(Annotation).compile();
const stream = await app.stream(input, { recursionLimit: 100 });
"#;
        assert_eq!(
            rule.check(ts_lg, Language::Typescript, "/src/graph.ts")
                .len(),
            1
        );

        let py_exec = r#"
from langchain.agents import AgentExecutor

executor = AgentExecutor(agent=agent, tools=tools, verbose=True)
"#;
        assert_eq!(
            rule.check(py_exec, Language::Python, "/src/agent.py").len(),
            1
        );

        let ts_exec = r#"
import { AgentExecutor } from "langchain/agents";

const executor = new AgentExecutor({ agent, tools });
"#;
        assert_eq!(
            rule.check(ts_exec, Language::Typescript, "/src/agent.ts")
                .len(),
            1
        );
    }

    #[test]
    fn negative_cases_have_zero_false_positives() {
        let rule = LanggraphRecursionLimitUnboundedRule::new();

        // Boundary recursion_limit == 50.
        let py_ok = r#"
from langgraph.graph import StateGraph
app = StateGraph(State).compile()
app.invoke(state, config={"recursion_limit": 50})
"#;
        assert!(rule
            .check(py_ok, Language::Python, "/src/graph.py")
            .is_empty());

        // Omitted recursion_limit uses LangGraph's safe default of 25.
        let ts_default = r#"
import { StateGraph } from "@langchain/langgraph";
const app = new StateGraph(Annotation).compile();
await app.invoke(state);
"#;
        assert!(rule
            .check(ts_default, Language::Typescript, "/src/graph.ts")
            .is_empty());

        // Dynamic variable for recursionLimit.
        let ts_var = r#"
import { StateGraph } from "@langchain/langgraph";
await app.invoke(state, { recursionLimit: configuredLimit });
"#;
        assert!(rule
            .check(ts_var, Language::Typescript, "/src/graph.ts")
            .is_empty());

        // AgentExecutor with max_iterations set.
        let py_exec_ok = r#"
from langchain.agents import AgentExecutor
executor = AgentExecutor(agent=agent, tools=tools, max_iterations=15)
"#;
        assert!(rule
            .check(py_exec_ok, Language::Python, "/src/agent.py")
            .is_empty());

        // AgentExecutor with **kwargs / ...spread skipped.
        let py_kwargs = r#"
from langchain.agents import AgentExecutor
executor = AgentExecutor(agent=agent, **executor_kwargs)
"#;
        assert!(rule
            .check(py_kwargs, Language::Python, "/src/agent.py")
            .is_empty());

        let ts_spread = r#"
import { AgentExecutor } from "langchain/agents";
const executor = new AgentExecutor({ ...defaults, agent, tools });
"#;
        assert!(rule
            .check(ts_spread, Language::Typescript, "/src/agent.ts")
            .is_empty());
    }
}
