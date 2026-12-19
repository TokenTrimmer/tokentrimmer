//! Rule: `vercel-ai-unbounded-tool-steps`
//!
//! Detects Vercel AI SDK `generateText(...)` and `streamText(...)` calls (only
//! when `"ai"` is imported in the file) that either:
//! 1. Pass `tools` without setting `maxSteps` or `stopWhen`, OR
//! 2. Set an excessive literal integer `maxSteps > 25`.
//!
//! Unbounded or excessively high multi-step tool loops can silently burn tens
//! of thousands of tokens on retries and tool-call ping-pong in production.

use tt_inspect_core::parse::parse_cached;
use tt_inspect_core::tree_sitter::Node;
use tt_inspect_core::{Finding, Language, Rule, Severity};

use super::ast_util::{
    collect_matching_call_nodes, find_pair_in_map, is_nullish_literal, is_test_fixture,
    js_imports_module, non_comment_named_children, parse_unsigned_int_literal, unwrap_wrappers,
    ArgMatch,
};

/// Maximum literal `maxSteps` allowed before flagging as excessive.
pub const MAX_SAFE_VERCEL_TOOL_STEPS: u64 = 25;

/// Fires on Vercel AI SDK `generateText(...)` / `streamText(...)` calls passing
/// `tools` without `maxSteps`/`stopWhen`, or passing a literal `maxSteps > 25`.
pub struct VercelAiUnboundedToolStepsRule;

impl VercelAiUnboundedToolStepsRule {
    /// Create a new instance of this rule.
    pub fn new() -> Self {
        Self
    }
}

impl Default for VercelAiUnboundedToolStepsRule {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VercelStepsIssue {
    MissingStepBound,
    ExcessiveMaxSteps(u64),
}

fn inspect_vercel_call(
    call: Node<'_>,
    source: &str,
    language: Language,
) -> Option<VercelStepsIssue> {
    let args = call.child_by_field_name("arguments")?;
    let first_arg = non_comment_named_children(args).into_iter().next()?;
    let opts = unwrap_wrappers(first_arg);
    if opts.kind() != "object" {
        return None;
    }

    // Skip options objects containing spread elements (`...opts`) — zero false positives.
    let props = non_comment_named_children(opts);
    if props.iter().any(|p| p.kind() == "spread_element") {
        return None;
    }

    // 1. Inspect explicit `maxSteps` first.
    match find_pair_in_map(opts, source, &["maxSteps"]) {
        Some(ArgMatch::JsShorthand) => return None,
        Some(ArgMatch::Value(val)) if !is_nullish_literal(val, source, language) => {
            if let Some(steps) = parse_unsigned_int_literal(val, source, language) {
                if steps > MAX_SAFE_VERCEL_TOOL_STEPS {
                    return Some(VercelStepsIssue::ExcessiveMaxSteps(steps));
                }
            }
            // Either safely bounded (<= 25) or dynamic expression — do not false-positive.
            return None;
        }
        Some(ArgMatch::Value(_)) | None => {}
    }

    // 2. Skip when `stopWhen` is configured (non-nullish or shorthand).
    match find_pair_in_map(opts, source, &["stopWhen"]) {
        Some(ArgMatch::JsShorthand) => return None,
        Some(ArgMatch::Value(val)) if !is_nullish_literal(val, source, language) => return None,
        _ => {}
    }

    // 3. Flag only when non-empty `tools` is supplied.
    match find_pair_in_map(opts, source, &["tools"]) {
        None => None,
        Some(ArgMatch::JsShorthand) => Some(VercelStepsIssue::MissingStepBound),
        Some(ArgMatch::Value(val)) => {
            if is_nullish_literal(val, source, language) {
                return None;
            }
            let inner = unwrap_wrappers(val);
            if inner.kind() == "object" && non_comment_named_children(inner).is_empty() {
                return None;
            }
            Some(VercelStepsIssue::MissingStepBound)
        }
    }
}

impl Rule for VercelAiUnboundedToolStepsRule {
    fn id(&self) -> &'static str {
        "vercel-ai-unbounded-tool-steps"
    }

    fn severity(&self) -> Severity {
        Severity::High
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
            || (!source.contains("\"ai\"") && !source.contains("'ai'"))
        {
            return vec![];
        }

        let Ok(tree) = parse_cached(source, language) else {
            return vec![];
        };

        // Strict AST import check for `"ai"` guarantees zero false positives on
        // unrelated `generateText`/`streamText` helpers.
        if !js_imports_module(&tree, source, language, "ai") {
            return vec![];
        }

        let mut findings = Vec::new();
        for call in collect_matching_call_nodes(&tree, source, is_vercel_ai_text_callee) {
            let Some(issue) = inspect_vercel_call(call.node, source, language) else {
                continue;
            };

            let callee = call.callee;
            let (message, fix_hint) = match issue {
                VercelStepsIssue::MissingStepBound => (
                    format!(
                        "Vercel AI SDK {callee}() passes `tools` without `maxSteps` or \
                         `stopWhen`. Explicitly bound multi-step tool execution to prevent \
                         runaway agent loops and unexpected token spend."
                    ),
                    "Add `maxSteps: 10` (or `stopWhen: stepCountIs(10)`) to cap tool-calling \
                     iterations."
                        .to_string(),
                ),
                VercelStepsIssue::ExcessiveMaxSteps(steps) => (
                    format!(
                        "Vercel AI SDK {callee}() sets `maxSteps: {steps}`, exceeding the \
                         recommended ceiling of {MAX_SAFE_VERCEL_TOOL_STEPS}. High step limits \
                         amplify context growth and runaway tool-loop costs."
                    ),
                    "Clamp `maxSteps` to a tighter ceiling (e.g. `maxSteps: 10`) or use an \
                     explicit `stopWhen` predicate."
                        .to_string(),
                ),
            };

            findings.push(Finding {
                rule_id: self.id().to_string(),
                severity: self.severity(),
                file: path.to_string(),
                line: call.line,
                message,
                confidence: 0.92,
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
    fn detects_missing_step_bound_and_excessive_max_steps() {
        let rule = VercelAiUnboundedToolStepsRule::new();

        let ts_missing = r#"
import { generateText, tool } from "ai";
import { openai } from "@ai-sdk/openai";

export async function run(prompt: string) {
  return generateText({
    model: openai("gpt-5.4"),
    tools: { search: tool({ description: "Search docs" }) },
    prompt,
  });
}
"#;
        let f1 = rule.check(ts_missing, Language::Typescript, "/src/agent.ts");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].rule_id, "vercel-ai-unbounded-tool-steps");
        assert_eq!(f1[0].severity, Severity::High);

        let js_excessive = r#"
const { streamText } = require("ai");
const { openai } = require("@ai-sdk/openai");

async function run(prompt, tools) {
  return streamText({
    model: openai("gpt-5.4"),
    tools,
    maxSteps: 50,
    prompt,
  });
}
"#;
        let f2 = rule.check(js_excessive, Language::Javascript, "/src/agent.js");
        assert_eq!(f2.len(), 1);
        assert!(f2[0].message.contains("maxSteps: 50"));
    }

    #[test]
    fn negative_cases_have_zero_false_positives() {
        let rule = VercelAiUnboundedToolStepsRule::new();

        // Missing `"ai"` import — unrelated custom generateText helper.
        let no_import = r#"
import { generateText } from "./local-ai";
generateText({ tools: { a: 1 }, prompt: "hi" });
"#;
        assert!(rule
            .check(no_import, Language::Typescript, "/src/helper.ts")
            .is_empty());

        // Bounded with maxSteps <= 25 (boundary 25).
        let boundary = r#"
import { generateText } from "ai";
generateText({ model, tools: myTools, maxSteps: 25, prompt: "hi" });
"#;
        assert!(rule
            .check(boundary, Language::Typescript, "/src/agent.ts")
            .is_empty());

        // Bounded with stopWhen.
        let stop_when = r#"
import { streamText, stepCountIs } from "ai";
streamText({ model, tools: myTools, stopWhen: stepCountIs(8), prompt: "hi" });
"#;
        assert!(rule
            .check(stop_when, Language::Typescript, "/src/agent.ts")
            .is_empty());

        // Spread options skipped.
        let spread = r#"
import { generateText } from "ai";
generateText({ ...defaultOpts, tools: myTools, prompt: "hi" });
"#;
        assert!(rule
            .check(spread, Language::Typescript, "/src/agent.ts")
            .is_empty());

        // Dynamic maxSteps variable skipped.
        let dyn_steps = r#"
import { generateText } from "ai";
generateText({ model, tools: myTools, maxSteps: configuredSteps, prompt: "hi" });
"#;
        assert!(rule
            .check(dyn_steps, Language::Typescript, "/src/agent.ts")
            .is_empty());
    }
}
