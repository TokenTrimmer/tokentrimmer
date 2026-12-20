//! Rule: `agent-sdk-unbounded-turns-or-budget`
//!
//! Detects unbounded or excessively high turn/iteration/budget configurations
//! across major agent SDKs (gated strictly by SDK import/symbol presence):
//! 1. Claude Agent SDK: `ClaudeAgentOptions(...)` or `query({ options: {...} })`
//!    missing both `max_turns`/`maxTurns` and `max_budget_usd`/`maxBudgetUsd`,
//!    OR setting literal `max_turns`/`maxTurns > 50`.
//! 2. OpenAI Agents SDK: `Runner.run` / `Runner.run_sync` / `Runner.run_streamed`
//!    / `run(...)` missing `max_turns`/`maxTurns`, OR literal `> 50`.
//! 3. CrewAI: `Agent(...)` missing `max_iter`, OR literal `> 25`.
//!
//! Skips calls that pass opaque `*args`/`**kwargs`/`...spread` or dynamic
//! options variables so valid shared configurations never false-positive.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_or_new_nodes, find_pair_in_map, find_top_level_arg,
    has_opaque_spread_or_splat, is_nullish_literal, is_test_fixture, js_imports_module_prefix,
    non_comment_named_children, parse_unsigned_int_literal, py_imports_module_prefix,
    unwrap_wrappers, ArgMatch,
};

/// Maximum literal `max_turns` / `maxTurns` allowed for Claude Agent SDK and
/// OpenAI Agents SDK before flagging.
pub const MAX_SAFE_AGENT_SDK_TURNS: u64 = 50;

/// Maximum literal `max_iter` allowed for CrewAI `Agent(...)` before flagging.
pub const MAX_SAFE_CREWAI_ITERATIONS: u64 = 25;

/// Fires on Claude Agent SDK, OpenAI Agents SDK, and CrewAI calls with missing
/// or excessive turn/iteration/budget ceilings.
pub struct AgentSdkUnboundedTurnsOrBudgetRule;

impl AgentSdkUnboundedTurnsOrBudgetRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for AgentSdkUnboundedTurnsOrBudgetRule {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundIssue {
    ClaudeMissingTurnsAndBudget,
    ClaudeExcessiveTurns(u64),
    OpenaiMissingMaxTurns,
    OpenaiExcessiveMaxTurns(u64),
    CrewaiMissingMaxIter,
    CrewaiExcessiveMaxIter(u64),
}

fn map_has_spread_or_splat(map: Node<'_>) -> bool {
    non_comment_named_children(map)
        .iter()
        .any(|c| matches!(c.kind(), "spread_element" | "dictionary_splat"))
}

fn check_claude_turns_and_budget_in_map(
    map: Node<'_>,
    source: &str,
    language: Language,
) -> Option<BoundIssue> {
    if map_has_spread_or_splat(map) {
        return None;
    }

    let has_safe_turns = match find_pair_in_map(map, source, &["max_turns", "maxTurns"]) {
        Some(ArgMatch::JsShorthand) => true,
        Some(ArgMatch::Value(val)) if !is_nullish_literal(val, source, language) => {
            if let Some(n) = parse_unsigned_int_literal(val, source, language) {
                if n > MAX_SAFE_AGENT_SDK_TURNS {
                    return Some(BoundIssue::ClaudeExcessiveTurns(n));
                }
            }
            true
        }
        _ => false,
    };

    if has_safe_turns {
        return None;
    }

    let has_budget = match find_pair_in_map(map, source, &["max_budget_usd", "maxBudgetUsd"]) {
        Some(ArgMatch::JsShorthand) => true,
        Some(ArgMatch::Value(val)) => !is_nullish_literal(val, source, language),
        None => false,
    };

    if has_budget {
        None
    } else {
        Some(BoundIssue::ClaudeMissingTurnsAndBudget)
    }
}

fn inspect_claude_agent_options_call(
    call: Node<'_>,
    source: &str,
    language: Language,
) -> Option<BoundIssue> {
    let args = call.child_by_field_name("arguments")?;
    let children = non_comment_named_children(args);
    if children.is_empty() {
        return Some(BoundIssue::ClaudeMissingTurnsAndBudget);
    }
    if has_opaque_spread_or_splat(call, language) {
        return None;
    }

    let has_safe_turns =
        match find_top_level_arg(call, source, language, &["max_turns", "maxTurns"]) {
            Some(ArgMatch::JsShorthand) => true,
            Some(ArgMatch::Value(val)) if !is_nullish_literal(val, source, language) => {
                if let Some(n) = parse_unsigned_int_literal(val, source, language) {
                    if n > MAX_SAFE_AGENT_SDK_TURNS {
                        return Some(BoundIssue::ClaudeExcessiveTurns(n));
                    }
                }
                true
            }
            _ => false,
        };

    if has_safe_turns {
        return None;
    }

    let has_budget =
        match find_top_level_arg(call, source, language, &["max_budget_usd", "maxBudgetUsd"]) {
            Some(ArgMatch::JsShorthand) => true,
            Some(ArgMatch::Value(val)) => !is_nullish_literal(val, source, language),
            None => false,
        };

    if has_budget {
        None
    } else {
        Some(BoundIssue::ClaudeMissingTurnsAndBudget)
    }
}

fn inspect_claude_query_call(
    call: Node<'_>,
    source: &str,
    language: Language,
) -> Option<BoundIssue> {
    if has_opaque_spread_or_splat(call, language) {
        return None;
    }

    match language {
        Language::Typescript | Language::Javascript => {
            let args = call.child_by_field_name("arguments")?;
            let first = unwrap_wrappers(non_comment_named_children(args).into_iter().next()?);
            if first.kind() != "object" || map_has_spread_or_splat(first) {
                return None;
            }
            match find_pair_in_map(first, source, &["options"]) {
                // Dynamic shorthand `{ prompt, options }` -> skip.
                Some(ArgMatch::JsShorthand) => None,
                Some(ArgMatch::Value(val)) => {
                    let inner = unwrap_wrappers(val);
                    if is_nullish_literal(inner, source, language) {
                        return Some(BoundIssue::ClaudeMissingTurnsAndBudget);
                    }
                    if inner.kind() == "object" {
                        check_claude_turns_and_budget_in_map(inner, source, language)
                    } else {
                        // Dynamic options variable or helper call -> skip.
                        None
                    }
                }
                None => {
                    // Only flag `query({ prompt: ... })` without `options` when `prompt` is present
                    // and no top-level bounds exist.
                    find_pair_in_map(first, source, &["prompt"])?;
                    check_claude_turns_and_budget_in_map(first, source, language)
                }
            }
        }
        Language::Python => {
            // In Python, `query(prompt=..., options=ClaudeAgentOptions(...))` is already
            // checked via `ClaudeAgentOptions(...)`. Only inspect an inline dict `options={...}`.
            let Some(ArgMatch::Value(val)) =
                find_top_level_arg(call, source, language, &["options"])
            else {
                return None;
            };
            let inner = unwrap_wrappers(val);
            if inner.kind() == "dictionary" {
                check_claude_turns_and_budget_in_map(inner, source, language)
            } else {
                None
            }
        }
        Language::Markdown => None,
    }
}

fn inspect_openai_agents_run_call(
    call: Node<'_>,
    source: &str,
    language: Language,
) -> Option<BoundIssue> {
    let args = call.child_by_field_name("arguments")?;
    let children = non_comment_named_children(args);
    if children.is_empty() {
        return None;
    }

    match language {
        Language::Python => {
            if has_opaque_spread_or_splat(call, language) {
                return None;
            }
            match find_top_level_arg(call, source, language, &["max_turns", "maxTurns"]) {
                None => Some(BoundIssue::OpenaiMissingMaxTurns),
                Some(ArgMatch::JsShorthand) => None,
                Some(ArgMatch::Value(val)) => {
                    if is_nullish_literal(val, source, language) {
                        return Some(BoundIssue::OpenaiMissingMaxTurns);
                    }
                    if let Some(n) = parse_unsigned_int_literal(val, source, language) {
                        if n > MAX_SAFE_AGENT_SDK_TURNS {
                            return Some(BoundIssue::OpenaiExcessiveMaxTurns(n));
                        }
                    }
                    None
                }
            }
        }
        Language::Typescript | Language::Javascript => {
            if children.iter().any(|c| c.kind() == "spread_element") {
                return None;
            }
            // `@openai/agents`: `run(agent, input, options?)` or `Runner.run(agent, input, options?)`.
            if children.len() == 2 {
                return Some(BoundIssue::OpenaiMissingMaxTurns);
            }
            let opts_arg = if children.len() >= 3 {
                unwrap_wrappers(children[2])
            } else {
                // Single-arg call: only inspect if an inline object literal.
                let first = unwrap_wrappers(children[0]);
                if first.kind() != "object" {
                    return None;
                }
                first
            };

            if is_nullish_literal(opts_arg, source, language) {
                return Some(BoundIssue::OpenaiMissingMaxTurns);
            }
            if opts_arg.kind() != "object" || map_has_spread_or_splat(opts_arg) {
                // Dynamic options variable or spread -> skip.
                return None;
            }

            match find_pair_in_map(opts_arg, source, &["maxTurns", "max_turns"]) {
                None => Some(BoundIssue::OpenaiMissingMaxTurns),
                Some(ArgMatch::JsShorthand) => None,
                Some(ArgMatch::Value(val)) => {
                    if is_nullish_literal(val, source, language) {
                        return Some(BoundIssue::OpenaiMissingMaxTurns);
                    }
                    if let Some(n) = parse_unsigned_int_literal(val, source, language) {
                        if n > MAX_SAFE_AGENT_SDK_TURNS {
                            return Some(BoundIssue::OpenaiExcessiveMaxTurns(n));
                        }
                    }
                    None
                }
            }
        }
        Language::Markdown => None,
    }
}

fn inspect_crewai_agent_call(
    call: Node<'_>,
    source: &str,
    language: Language,
    also_has_openai_agents: bool,
) -> Option<BoundIssue> {
    let args = call.child_by_field_name("arguments")?;
    let children = non_comment_named_children(args);
    if children.is_empty() || has_opaque_spread_or_splat(call, language) {
        return None;
    }

    // If a file imports both `crewai` and OpenAI `agents`, skip OpenAI `Agent(name=..., instructions=...)`
    // calls that carry `instructions` without CrewAI fields (`role`/`goal`/`backstory`).
    if also_has_openai_agents
        && find_top_level_arg(call, source, language, &["instructions"]).is_some()
        && find_top_level_arg(call, source, language, &["role", "goal", "backstory"]).is_none()
    {
        return None;
    }

    match find_top_level_arg(call, source, language, &["max_iter"]) {
        None => Some(BoundIssue::CrewaiMissingMaxIter),
        Some(ArgMatch::JsShorthand) => None,
        Some(ArgMatch::Value(val)) => {
            if is_nullish_literal(val, source, language) {
                return Some(BoundIssue::CrewaiMissingMaxIter);
            }
            if let Some(n) = parse_unsigned_int_literal(val, source, language) {
                if n > MAX_SAFE_CREWAI_ITERATIONS {
                    return Some(BoundIssue::CrewaiExcessiveMaxIter(n));
                }
            }
            None
        }
    }
}

fn is_claude_options_callee(callee: &str) -> bool {
    callee == "ClaudeAgentOptions" || callee.ends_with(".ClaudeAgentOptions")
}

fn is_claude_query_callee(callee: &str) -> bool {
    callee == "query"
        || callee == "claude_agent_sdk.query"
        || callee == "claude_code_sdk.query"
        || callee == "claudeAgentSdk.query"
}

fn is_openai_agents_run_callee(callee: &str, allow_bare_run: bool) -> bool {
    callee == "Runner.run"
        || callee.ends_with(".Runner.run")
        || callee == "Runner.run_sync"
        || callee.ends_with(".Runner.run_sync")
        || callee == "Runner.run_streamed"
        || callee.ends_with(".Runner.run_streamed")
        || (allow_bare_run && (callee == "run" || callee == "agents.run"))
}

fn is_crewai_agent_callee(callee: &str) -> bool {
    callee == "Agent" || callee == "crewai.Agent" || callee.ends_with(".Agent")
}

impl Rule for AgentSdkUnboundedTurnsOrBudgetRule {
    fn id(&self) -> &'static str {
        "agent-sdk-unbounded-turns-or-budget"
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

        // Fast pre-check before tree-sitter parse.
        let maybe_claude = source.contains("ClaudeAgentOptions")
            || source.contains("claude_agent_sdk")
            || source.contains("claude_code_sdk")
            || source.contains("@anthropic-ai/claude-agent-sdk")
            || source.contains("@anthropic-ai/claude-code");
        let maybe_openai_agents = source.contains("Runner.run")
            || source.contains("@openai/agents")
            || source.contains("from agents")
            || source.contains("import agents")
            || source.contains("openai_agents");
        let maybe_crewai = source.contains("crewai");

        if !maybe_claude && !maybe_openai_agents && !maybe_crewai {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        let has_claude_import = match language {
            Language::Python => {
                py_imports_module_prefix(&tree, source, language, "claude_agent_sdk")
                    || py_imports_module_prefix(&tree, source, language, "claude_code_sdk")
            }
            Language::Typescript | Language::Javascript => {
                js_imports_module_prefix(&tree, source, language, "@anthropic-ai/claude-agent-sdk")
                    || js_imports_module_prefix(
                        &tree,
                        source,
                        language,
                        "@anthropic-ai/claude-code",
                    )
            }
            Language::Markdown => false,
        };
        let has_claude_options_symbol = source.contains("ClaudeAgentOptions");
        let can_check_claude = has_claude_import || has_claude_options_symbol;

        let has_openai_agents_import = match language {
            Language::Python => {
                py_imports_module_prefix(&tree, source, language, "agents")
                    || py_imports_module_prefix(&tree, source, language, "openai_agents")
            }
            Language::Typescript | Language::Javascript => {
                js_imports_module_prefix(&tree, source, language, "@openai/agents")
                    || js_imports_module_prefix(&tree, source, language, "@openai/agents-core")
            }
            Language::Markdown => false,
        };
        let has_openai_runner_symbol =
            source.contains("Runner.run_sync") || source.contains("Runner.run_streamed");
        let can_check_openai_agents = has_openai_agents_import || has_openai_runner_symbol;

        let can_check_crewai = match language {
            Language::Python => py_imports_module_prefix(&tree, source, language, "crewai"),
            Language::Typescript | Language::Javascript => {
                js_imports_module_prefix(&tree, source, language, "crewai")
            }
            Language::Markdown => false,
        };

        if !can_check_claude && !can_check_openai_agents && !can_check_crewai {
            return vec![];
        }

        let mut findings = Vec::new();
        for call in collect_matching_call_or_new_nodes(&tree, source, |callee, _| {
            (can_check_claude && is_claude_options_callee(callee))
                || (has_claude_import && is_claude_query_callee(callee))
                || (can_check_openai_agents
                    && is_openai_agents_run_callee(callee, has_openai_agents_import))
                || (can_check_crewai && is_crewai_agent_callee(callee))
        }) {
            let issue = if can_check_claude && is_claude_options_callee(call.callee) {
                inspect_claude_agent_options_call(call.node, source, language)
            } else if has_claude_import
                && call.node.kind() != "new_expression"
                && is_claude_query_callee(call.callee)
            {
                inspect_claude_query_call(call.node, source, language)
            } else if can_check_openai_agents
                && call.node.kind() != "new_expression"
                && is_openai_agents_run_callee(call.callee, has_openai_agents_import)
            {
                inspect_openai_agents_run_call(call.node, source, language)
            } else if can_check_crewai && is_crewai_agent_callee(call.callee) {
                inspect_crewai_agent_call(call.node, source, language, can_check_openai_agents)
            } else {
                None
            };

            let Some(issue) = issue else {
                continue;
            };

            let callee = call.callee;
            let (message, fix_hint) = match issue {
                BoundIssue::ClaudeMissingTurnsAndBudget => (
                    format!(
                        "Claude Agent SDK {callee}() omits both turn (`max_turns`/`maxTurns`) and \
                         spend (`max_budget_usd`/`maxBudgetUsd`) caps. An unconstrained agent loop \
                         can spin indefinitely and burn large token budgets."
                    ),
                    match language {
                        Language::Python => {
                            "Pass `max_turns=25` and/or `max_budget_usd=2.0` to `ClaudeAgentOptions(...)`."
                                .to_string()
                        }
                        _ => "Pass `maxTurns: 25` and/or `maxBudgetUsd: 2.0` inside `options`."
                            .to_string(),
                    },
                ),
                BoundIssue::ClaudeExcessiveTurns(n) => (
                    format!(
                        "Claude Agent SDK {callee}() sets turn cap to {n}, exceeding the \
                         recommended ceiling of {MAX_SAFE_AGENT_SDK_TURNS}. Excessive turn limits \
                         allow stalled loops to multiply session spend."
                    ),
                    match language {
                        Language::Python => {
                            "Lower `max_turns` to <= 50 (e.g. `max_turns=25`) and add `max_budget_usd`."
                                .to_string()
                        }
                        _ => "Lower `maxTurns` to <= 50 (e.g. `maxTurns: 25`) and add `maxBudgetUsd`."
                            .to_string(),
                    },
                ),
                BoundIssue::OpenaiMissingMaxTurns => (
                    format!(
                        "OpenAI Agents SDK {callee}() omits `max_turns` / `maxTurns`. Explicitly \
                         bound agent turns to prevent runaway handoffs and tool loops."
                    ),
                    match language {
                        Language::Python => {
                            "Pass `max_turns=20` (or `<= 50`) to `Runner.run(...)`.".to_string()
                        }
                        _ => "Pass `{ maxTurns: 20 }` (or `<= 50`) as the options argument to `run(...)`."
                            .to_string(),
                    },
                ),
                BoundIssue::OpenaiExcessiveMaxTurns(n) => (
                    format!(
                        "OpenAI Agents SDK {callee}() sets turn cap to {n}, exceeding the \
                         recommended ceiling of {MAX_SAFE_AGENT_SDK_TURNS}. Excessive turn ceilings \
                         let stuck agents burn unbounded tokens."
                    ),
                    match language {
                        Language::Python => {
                            "Lower `max_turns` to <= 50 (e.g. `max_turns=20`).".to_string()
                        }
                        _ => "Lower `maxTurns` to <= 50 (e.g. `maxTurns: 20`).".to_string(),
                    },
                ),
                BoundIssue::CrewaiMissingMaxIter => (
                    format!(
                        "CrewAI {callee}() omits `max_iter`. Explicitly bound per-agent reasoning \
                         and tool iterations to guard against runaway agent loops."
                    ),
                    "Set `max_iter=15` (or `<= 25`) on CrewAI `Agent(...)`.".to_string(),
                ),
                BoundIssue::CrewaiExcessiveMaxIter(n) => (
                    format!(
                        "CrewAI {callee}() sets `max_iter={n}`, exceeding the recommended ceiling \
                         of {MAX_SAFE_CREWAI_ITERATIONS}. Excessive iteration caps amplify context \
                         growth and token spend on stalled tasks."
                    ),
                    "Lower `max_iter` to <= 25 (e.g. `max_iter=15`) on CrewAI `Agent(...)`."
                        .to_string(),
                ),
            };

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message,
                confidence: 0.91,
                fix_hint: Some(fix_hint),
            });
        }

        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_unbounded_and_excessive_claude_openai_and_crewai_agents() {
        let rule = AgentSdkUnboundedTurnsOrBudgetRule::new();

        let py_claude = r#"
from claude_agent_sdk import ClaudeAgentOptions, query

opts = ClaudeAgentOptions(
    allowed_tools=["Read", "Edit", "Bash"],
)
"#;
        let f1 = rule.check(py_claude, Language::Python, "/src/claude_agent.py");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "agent-sdk-unbounded-turns-or-budget");
        assert_eq!(f1[0].severity, Severity::High);

        let ts_claude = r#"
import { query } from "@anthropic-ai/claude-agent-sdk";

for await (const msg of query({
  prompt: "Fix failing tests",
  options: { allowedTools: ["Read", "Edit"], maxTurns: 100 },
})) {
  console.log(msg);
}
"#;
        let f2 = rule.check(ts_claude, Language::Typescript, "/src/claude_agent.ts");
        assert_eq!(f2.len(), 1);
        assert!(f2[0].message.contains("100"));

        let py_openai = r#"
from agents import Agent, Runner

agent = Agent(name="Triage", instructions="Route tickets.")
result = Runner.run_sync(agent, "Help me reset my password")
"#;
        assert_eq!(
            rule.check(py_openai, Language::Python, "/src/oai_agent.py")
                .len(),
            1
        );

        let ts_openai = r#"
import { Agent, run } from "@openai/agents";

const agent = new Agent({ name: "Support", instructions: "Help." });
const result = await run(agent, "Refund order #123");
"#;
        assert_eq!(
            rule.check(ts_openai, Language::Typescript, "/src/oai_agent.ts")
                .len(),
            1
        );

        let py_crew = r#"
from crewai import Agent

researcher = Agent(
    role="Researcher",
    goal="Summarize filings",
    backstory="Senior equity analyst.",
)
"#;
        assert_eq!(
            rule.check(py_crew, Language::Python, "/src/crew.py").len(),
            1
        );

        let py_crew_excessive = r#"
from crewai import Agent

researcher = Agent(
    role="Researcher",
    goal="Summarize filings",
    backstory="Senior equity analyst.",
    max_iter=60,
)
"#;
        let f6 = rule.check(py_crew_excessive, Language::Python, "/src/crew.py");
        assert_eq!(f6.len(), 1);
        assert!(f6[0].message.contains("60"));
    }

    #[test]
    fn negative_cases_have_zero_false_positives() {
        let rule = AgentSdkUnboundedTurnsOrBudgetRule::new();

        // Generic helpers without SDK imports must never fire.
        let generic_ts = r#"
import { query } from "./db";
import { run } from "./scheduler";
query({ prompt: "SELECT 1", options: { timeout: 5000 } });
run(task, payload);
"#;
        assert!(rule
            .check(generic_ts, Language::Typescript, "/src/db.ts")
            .is_empty());

        // Claude Agent SDK with max_budget_usd only -> safe.
        let py_claude_budget = r#"
from claude_agent_sdk import ClaudeAgentOptions
opts = ClaudeAgentOptions(allowed_tools=["Read"], max_budget_usd=1.5)
"#;
        assert!(rule
            .check(py_claude_budget, Language::Python, "/src/claude.py")
            .is_empty());

        // Claude Agent SDK with dynamic options variable -> skipped.
        let ts_claude_dyn = r#"
import { query } from "@anthropic-ai/claude-agent-sdk";
query({ prompt: "Fix bug", options: sharedOptions });
"#;
        assert!(rule
            .check(ts_claude_dyn, Language::Typescript, "/src/claude.ts")
            .is_empty());

        // OpenAI Agents SDK with boundary max_turns=50 -> safe.
        let py_openai_ok = r#"
from agents import Agent, Runner
Runner.run_sync(agent, "Hi", max_turns=50)
"#;
        assert!(rule
            .check(py_openai_ok, Language::Python, "/src/oai.py")
            .is_empty());

        // OpenAI Agents SDK TS with dynamic options var or spread -> skipped.
        let ts_openai_dyn = r#"
import { run } from "@openai/agents";
await run(agent, "Hi", runConfig);
await run(agent, "Hi", { ...defaultRunOpts });
"#;
        assert!(rule
            .check(ts_openai_dyn, Language::Typescript, "/src/oai.ts")
            .is_empty());

        // CrewAI with boundary max_iter=25 or **kwargs -> safe.
        let py_crew_ok = r#"
from crewai import Agent
a1 = Agent(role="Analyst", goal="Check", backstory="Pro", max_iter=25)
a2 = Agent(role="Analyst", **agent_defaults)
"#;
        assert!(rule
            .check(py_crew_ok, Language::Python, "/src/crew.py")
            .is_empty());
    }
}
