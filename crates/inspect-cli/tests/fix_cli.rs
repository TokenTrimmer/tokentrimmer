//! End-to-end CLI integration tests for `tt-inspect --fix` and `--fix-dry-run`.

use std::path::Path;
use std::process::{Command, Stdio};

/// Runs the scanner with every rule on, because these tests cover the
/// experimental rules' autofixers too.
fn run_tt_inspect(args: &[&str]) -> (bool, String, String) {
    let every_rule = (args[0] != "init").then_some("--experimental");
    let out = Command::new(env!("CARGO_BIN_EXE_tt-inspect"))
        .args(args)
        .args(every_rule)
        .stdin(Stdio::null())
        .output()
        .expect("spawn tt-inspect binary");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

#[test]
fn cli_fix_dry_run_and_apply_across_python_ts_and_js() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");

    let py_file = src.join("triage.py");
    let py_original = r#"from openai import OpenAI

client = OpenAI()

def triage(user_text: str):
    return client.chat.completions.create(
        model="gpt-5.4",
        max_tokens=512,
        n=3,
        tools=list(tool_registry.values()),
        messages=[{"role": "user", "content": user_text}],
    )
"#;

    let ts_file = src.join("claude_agent.ts");
    let ts_original = r#"import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();

export async function runAgent() {
  return client.messages.create({
    model: "claude-sonnet-4-6",
    max_tokens: 1024,
    tools: Object.values(toolMap),
    system: [
      { type: "text", text: "S1", cache_control: { type: "ephemeral" } },
      { type: "text", text: "S2", cache_control: { type: "ephemeral" } },
      { type: "text", text: "S3", cache_control: { type: "ephemeral" } },
    ],
    messages: [
      { role: "user", content: [{ type: "text", text: "M1", cache_control: { type: "ephemeral" } }] },
      { role: "user", content: [{ type: "text", text: "M2", cache_control: { type: "ephemeral" } }] },
    ],
  });
}
"#;

    let js_file = src.join("openai_helper.js");
    let js_original = r#"const OpenAI = require("openai");
const client = new OpenAI();

async function ask(tools, messages) {
  return client.chat.completions.create({
    model: "gpt-5.4",
    max_tokens: 512,
    n: 2,
    tools: [...new Set(tools)],
    messages,
  });
}
"#;

    write_file(&py_file, py_original);
    write_file(&ts_file, ts_original);
    write_file(&js_file, js_original);

    // 1. Baseline scan fails on default --fail-on high (Anthropic breakpoint overflow is High).
    let (ok_before, _stdout_before, _stderr_before) =
        run_tt_inspect(&[src.to_str().unwrap(), "--fail-on", "high"]);
    assert!(
        !ok_before,
        "expected baseline scan to fail on High breakpoint overflow"
    );

    // 2. `--fix-dry-run` previews unified diffs without modifying any file on disk.
    let (ok_dry, stdout_dry, stderr_dry) =
        run_tt_inspect(&[src.to_str().unwrap(), "--fix-dry-run"]);
    assert!(ok_dry, "dry-run should exit 0; stderr:\n{stderr_dry}");
    assert!(
        stdout_dry.contains("--- a/"),
        "missing diff header:\n{stdout_dry}"
    );
    assert!(
        stdout_dry.contains("+++ b/"),
        "missing diff header:\n{stdout_dry}"
    );
    assert!(
        stdout_dry.contains("cache-openai-prompt-cache-key-missing"),
        "diff missing openai cache key rule:\n{stdout_dry}"
    );
    assert!(
        stdout_dry.contains("cache-non-deterministic-tools"),
        "diff missing non-deterministic tools rule:\n{stdout_dry}"
    );
    assert!(
        stdout_dry.contains("cache-anthropic-breakpoint-overflow"),
        "diff missing breakpoint overflow rule:\n{stdout_dry}"
    );
    assert!(
        stdout_dry.contains("output-n-greater-than-one"),
        "diff missing output-n rule:\n{stdout_dry}"
    );
    assert!(
        stderr_dry.contains("No files were modified"),
        "expected dry-run notice in stderr:\n{stderr_dry}"
    );
    // Verify disk is untouched.
    assert_eq!(std::fs::read_to_string(&py_file).unwrap(), py_original);
    assert_eq!(std::fs::read_to_string(&ts_file).unwrap(), ts_original);
    assert_eq!(std::fs::read_to_string(&js_file).unwrap(), js_original);

    // 3. Passing both `--fix` and `--fix-dry-run` safely stays in dry-run mode.
    let (ok_both, _stdout_both, _stderr_both) =
        run_tt_inspect(&[src.to_str().unwrap(), "--fix", "--fix-dry-run"]);
    assert!(ok_both);
    assert_eq!(std::fs::read_to_string(&py_file).unwrap(), py_original);

    // 4. `--fix` applies all deterministic patches and re-scans clean (exits 0).
    let (ok_fix, stdout_fix, stderr_fix) = run_tt_inspect(&[
        src.to_str().unwrap(),
        "--fix",
        "--fail-on",
        "low",
        "--format",
        "json",
    ]);
    assert!(
        ok_fix,
        "expected --fix to resolve all findings and exit 0; stdout:\n{stdout_fix}\nstderr:\n{stderr_fix}"
    );
    assert!(
        stderr_fix.contains("Applied"),
        "expected applied summary in stderr:\n{stderr_fix}"
    );
    let remaining: serde_json::Value = serde_json::from_str(&stdout_fix)
        .expect("stdout must remain valid JSON under --format json");
    assert_eq!(
        remaining.as_array().unwrap().len(),
        0,
        "expected 0 remaining findings after --fix: {remaining}"
    );

    let py_fixed = std::fs::read_to_string(&py_file).unwrap();
    let ts_fixed = std::fs::read_to_string(&ts_file).unwrap();
    let js_fixed = std::fs::read_to_string(&js_file).unwrap();

    assert!(py_fixed.contains(r#"prompt_cache_key="triage-v1""#));
    assert!(py_fixed.contains("n=1,"));
    assert!(py_fixed.contains("sorted(tool_registry.values()"));

    assert_eq!(ts_fixed.matches("cache_control").count(), 4);
    assert!(ts_fixed.contains("Object.values(toolMap).toSorted("));

    assert!(js_fixed.contains(r#"prompt_cache_key: "openai-helper-v1""#));
    assert!(js_fixed.contains("n: 1,"));
    assert!(js_fixed.contains("[...new Set(tools)].toSorted("));

    // 5. Re-running `--fix` is completely idempotent (0 edits, unchanged disk contents).
    let (ok_again, _stdout_again, stderr_again) =
        run_tt_inspect(&[src.to_str().unwrap(), "--fix", "--fail-on", "low"]);
    assert!(
        ok_again,
        "second --fix must succeed; stderr:\n{stderr_again}"
    );
    assert!(
        stderr_again.contains("Applied 0 deterministic fix(es)"),
        "expected 0 edits on second pass; stderr:\n{stderr_again}"
    );
    assert_eq!(std::fs::read_to_string(&py_file).unwrap(), py_fixed);
    assert_eq!(std::fs::read_to_string(&ts_file).unwrap(), ts_fixed);
    assert_eq!(std::fs::read_to_string(&js_file).unwrap(), js_fixed);
}

#[test]
fn cli_fix_exits_nonzero_when_unfixable_high_finding_remains() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let py_file = src.join("mixed.py");
    let original = r#"from openai import OpenAI

client = OpenAI()

def loop_agent():
    while True:
        resp = client.chat.completions.create(
            model="gpt-5.4",
            n=3,
            messages=[{"role": "user", "content": "tick"}],
        )
        execute_tool(resp)
"#;
    write_file(&py_file, original);

    // Fixable `output-n-greater-than-one` is fixed, while unfixable High/Critical
    // `while True` loop finding remains and causes non-zero exit under `--fail-on high`.
    let (ok, _stdout, stderr) =
        run_tt_inspect(&[src.to_str().unwrap(), "--fix", "--fail-on", "high"]);
    assert!(
        !ok,
        "expected non-zero exit when unfixable High/Critical finding remains; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("Applied 1 deterministic fix(es)"),
        "expected fixable finding to still be applied; stderr:\n{stderr}"
    );
    let updated = std::fs::read_to_string(&py_file).unwrap();
    assert!(
        updated.contains("n=1,"),
        "expected n=3 to be patched to n=1"
    );
}

#[test]
fn cli_fix_resolves_wave3c_autofixers_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let long_sys = "You are a principal security architect reviewing backend services. ".repeat(70);

    let anthropic_py = src.join("anthropic_agent.py");
    let anthropic_py_src = format!(
        r#"import anthropic

client = anthropic.Anthropic()

def review_tools(q: str):
    return client.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=1024,
        tools=[
            {{"name": "search", "description": "Search docs", "input_schema": {{"type": "object"}}}},
        ],
        system="{long_sys}",
        messages=[{{"role": "user", "content": q}}],
    )

def review_ttl(q: str):
    return client.beta.messages.create(
        model="claude-sonnet-4-6",
        max_tokens=1024,
        tools=[{{"name": "t1", "input_schema": {{}}, "cache_control": {{"type": "ephemeral", "ttl": "5m"}}}}],
        system=[{{"type": "text", "text": "Static policy", "cache_control": {{"type": "ephemeral", "ttl": "1h"}}}}],
        messages=[{{"role": "user", "content": q}}],
    )
"#
    );

    let openai_ts = src.join("responses_agent.ts");
    let openai_ts_src = r#"import OpenAI from "openai";

const client = new OpenAI();

export async function analyzeDiff(diff: string) {
  return client.responses.create({
    model: "gpt-5.4",
    max_output_tokens: 1024,
    reasoning: { effort: "high" },
    input: diff,
  });
}
"#;

    write_file(&anthropic_py, &anthropic_py_src);
    write_file(&openai_ts, openai_ts_src);

    let (ok_fix, stdout_fix, stderr_fix) = run_tt_inspect(&[
        src.to_str().unwrap(),
        "--fix",
        "--fail-on",
        "high",
        "--format",
        "json",
    ]);
    assert!(
        ok_fix,
        "expected --fix to resolve Critical/High findings; stdout:\n{stdout_fix}\nstderr:\n{stderr_fix}"
    );
    let remaining: serde_json::Value = serde_json::from_str(&stdout_fix).unwrap();
    let remaining_ids: Vec<&str> = remaining
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["rule_id"].as_str())
        .collect();
    for fixed_rule in [
        "cache-anthropic-ttl-order-invalid",
        "cache-anthropic-tools-not-cached",
        "cache-anthropic-prompt-cache-missing",
        "openai-responses-store-default-true",
        "model-reasoning-effort-default-high",
    ] {
        assert!(
            !remaining_ids.contains(&fixed_rule),
            "expected 0 remaining findings for {fixed_rule}, got {remaining_ids:?}"
        );
    }

    let fixed_py = std::fs::read_to_string(&anthropic_py).unwrap();
    let fixed_ts = std::fs::read_to_string(&openai_ts).unwrap();
    assert!(fixed_py.contains(r#""cache_control": {"type": "ephemeral"}"#));
    assert!(fixed_py.contains(r#""ttl": "1h""#));
    assert!(!fixed_py.contains(r#""ttl": "5m""#));
    assert!(fixed_ts.contains(r#"reasoning: { effort: "medium" }"#));
    assert!(fixed_ts.contains("store: false"));

    // Second pass must be idempotent (0 edits).
    let (ok_again, _stdout_again, stderr_again) =
        run_tt_inspect(&[src.to_str().unwrap(), "--fix", "--fail-on", "high"]);
    assert!(ok_again, "second --fix failed; stderr:\n{stderr_again}");
    assert!(
        stderr_again.contains("Applied 0 deterministic fix(es)"),
        "expected 0 edits on second pass; stderr:\n{stderr_again}"
    );
}

#[test]
fn cli_wave5_autofixers_reports_badges_sarif_fixes_and_pre_commit_init() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");

    let py_file = src.join("legacy_claude.py");
    write_file(
        &py_file,
        r#"import anthropic
from datetime import datetime

client = anthropic.Anthropic()

def review(diff: str):
    return client.messages.create(
        model="claude-3-opus-20240229",
        system=f"You are a principal Rust reviewer.\nCurrent time: {datetime.now()}",
        messages=[{"role": "user", "content": diff}],
    )
"#,
    );

    let ts_file = src.join("legacy_openai.ts");
    write_file(
        &ts_file,
        r#"import OpenAI from "openai";

const client = new OpenAI();

export async function classify(text: string) {
  return client.chat.completions.create({
    model: 'gpt-4-turbo-preview',
    messages: [{ role: 'user', content: text }],
  });
}
"#,
    );

    // 1. HTML, Badge JSON, and SVG formats work cleanly on multi-file positional args.
    let (ok_html, stdout_html, _) = run_tt_inspect(&[
        py_file.to_str().unwrap(),
        ts_file.to_str().unwrap(),
        "--format",
        "html",
        "--fail-on",
        "critical",
    ]);
    assert!(ok_html);
    assert!(stdout_html.starts_with("<!DOCTYPE html>"));
    assert!(stdout_html.contains("model-deprecated"));
    assert!(stdout_html.contains("prompt-volatile-in-system-prompt"));
    assert!(stdout_html.contains("tt-inspect . --fix-dry-run"));

    let (ok_badge, stdout_badge, _) = run_tt_inspect(&[
        py_file.to_str().unwrap(),
        "--format",
        "badge",
        "--fail-on",
        "critical",
    ]);
    assert!(ok_badge);
    let badge_val: serde_json::Value = serde_json::from_str(&stdout_badge).unwrap();
    assert_eq!(badge_val["schemaVersion"], 1);
    assert_eq!(badge_val["label"], "tt-inspect");
    assert_eq!(badge_val["color"], "red");

    let (ok_svg, stdout_svg, _) = run_tt_inspect(&[
        py_file.to_str().unwrap(),
        "--format",
        "svg",
        "--fail-on",
        "critical",
    ]);
    assert!(ok_svg);
    assert!(stdout_svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""));
    assert!(stdout_svg.contains("findings"));

    // 2. `--fix-dry-run --format sarif` attaches SARIF 2.1.0 `result.fixes` with `artifactChanges`.
    let (ok_sarif, stdout_sarif, stderr_sarif) = run_tt_inspect(&[
        py_file.to_str().unwrap(),
        ts_file.to_str().unwrap(),
        "--fix-dry-run",
        "--format",
        "sarif",
        "--default-max-tokens",
        "1024",
    ]);
    assert!(ok_sarif, "sarif dry-run failed: {stderr_sarif}");
    let sarif_val: serde_json::Value = serde_json::from_str(&stdout_sarif).unwrap();
    let results = sarif_val["runs"][0]["results"].as_array().unwrap();
    assert!(
        results
            .iter()
            .any(|r| r["ruleId"] == "model-deprecated" && r["fixes"].is_array()),
        "expected SARIF fixes on model-deprecated:\n{stdout_sarif}"
    );
    assert!(
        results
            .iter()
            .any(|r| r["ruleId"] == "output-no-max-tokens" && r["fixes"].is_array()),
        "expected opt-in SARIF fixes on output-no-max-tokens:\n{stdout_sarif}"
    );

    // 3. Apply `--fix --default-max-tokens 1024` across multiple explicit file paths.
    let (ok_fix, stdout_fix, stderr_fix) = run_tt_inspect(&[
        py_file.to_str().unwrap(),
        ts_file.to_str().unwrap(),
        "--fix",
        "--default-max-tokens",
        "1024",
        "--fail-on",
        "high",
        "--format",
        "json",
    ]);
    assert!(
        ok_fix,
        "expected --fix --default-max-tokens 1024 to clear all High+ findings; stdout:\n{stdout_fix}\nstderr:\n{stderr_fix}"
    );
    let fixed_py = std::fs::read_to_string(&py_file).unwrap();
    let fixed_ts = std::fs::read_to_string(&ts_file).unwrap();
    assert!(fixed_py.contains(r#"model="claude-opus-4-8""#));
    assert!(fixed_py.contains("max_tokens=1024"));
    assert!(fixed_py.contains(r#""cache_control": {"type": "ephemeral"}"#));
    assert!(fixed_py.contains(r#"f"Current time: {datetime.now()}""#));
    assert!(fixed_ts.contains("model: 'gpt-5.6-sol'"));
    assert!(fixed_ts.contains("max_completion_tokens: 1024"));

    // 4. `tt-inspect init --pre-commit` scaffolds budgets, workflow, and `.pre-commit-config.yaml`.
    let (ok_init, stdout_init, stderr_init) = run_tt_inspect(&[
        "init",
        "--path",
        dir.path().to_str().unwrap(),
        "--pre-commit",
    ]);
    assert!(
        ok_init,
        "init --pre-commit failed; stdout:\n{stdout_init}\nstderr:\n{stderr_init}"
    );
    let pc = std::fs::read_to_string(dir.path().join(".pre-commit-config.yaml")).unwrap();
    assert!(pc.contains("id: tt-inspect"));
    assert!(pc.contains(tt_inspect_cli::init::DEFAULT_RELEASE_TAG));
}

#[test]
fn cli_wave8_autofixers_json_sarif_and_idempotent_apply() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let big = "Evaluate every API endpoint against security, idempotency, latency, and schema invariants carefully. "
        .repeat(340);

    let py_file = src.join("wave8_openai.py");
    write_file(
        &py_file,
        &format!(
            r#"from openai import OpenAI

client = OpenAI()

def stream_review(query: str):
    return client.chat.completions.create(
        model="gpt-5.4",
        max_completion_tokens=1024,
        stream=True,
        messages=[
            {{"role": "system", "content": "{big}"}},
            {{"role": "user", "content": query}},
        ],
    )
"#
        ),
    );

    let ts_file = src.join("wave8_thinking.ts");
    write_file(
        &ts_file,
        r#"import Anthropic from "@anthropic-ai/sdk";
import { GoogleGenAI } from "@google/genai";

const claude = new Anthropic();
const ai = new GoogleGenAI({});

export async function deepThink(prompt: string) {
  await claude.messages.create({
    model: "claude-sonnet-4-6",
    max_tokens: 32000,
    thinking: { type: "enabled", budget_tokens: 24000 },
    messages: [{ role: "user", content: prompt }],
  });
  return ai.models.generateContent({
    model: "gemini-2.5-pro",
    contents: prompt,
    config: {
      thinkingConfig: {
        thinkingBudget: 20000,
      },
    },
  });
}
"#,
    );

    // 1. `--format json` flags all 3 new autofixers as `autofixable: true`.
    let (ok_json, stdout_json, stderr_json) = run_tt_inspect(&[
        src.to_str().unwrap(),
        "--format",
        "json",
        "--fail-on",
        "critical",
    ]);
    assert!(ok_json, "json scan failed: {stderr_json}");
    let findings_val: serde_json::Value = serde_json::from_str(&stdout_json).unwrap();
    let findings_arr = findings_val.as_array().unwrap();
    for rule_id in [
        "openai-stream-missing-include-usage",
        "model-thinking-budget-excessive",
        "cache-openai-prompt-cache-retention-eligible",
    ] {
        assert!(
            findings_arr
                .iter()
                .any(|f| f["rule_id"] == rule_id && f["autofixable"] == true),
            "expected JSON finding with autofixable=true for {rule_id}:\n{stdout_json}"
        );
    }

    // 2. `--fix-dry-run --format sarif` emits `result.fixes[].artifactChanges[]` for all 3.
    let (ok_sarif, stdout_sarif, stderr_sarif) =
        run_tt_inspect(&[src.to_str().unwrap(), "--fix-dry-run", "--format", "sarif"]);
    assert!(ok_sarif, "sarif dry-run failed: {stderr_sarif}");
    let sarif_val: serde_json::Value = serde_json::from_str(&stdout_sarif).unwrap();
    let results = sarif_val["runs"][0]["results"].as_array().unwrap();
    for rule_id in [
        "openai-stream-missing-include-usage",
        "model-thinking-budget-excessive",
        "cache-openai-prompt-cache-retention-eligible",
    ] {
        assert!(
            results.iter().any(|r| {
                r["ruleId"] == rule_id
                    && r["fixes"]
                        .as_array()
                        .is_some_and(|fs| !fs.is_empty() && fs[0]["artifactChanges"].is_array())
            }),
            "expected SARIF fixes[].artifactChanges[] for {rule_id}:\n{stdout_sarif}"
        );
    }

    // 3. `--fix` applies all fixes cleanly and resolves all 3 new rules.
    let (ok_fix, stdout_fix, stderr_fix) = run_tt_inspect(&[
        src.to_str().unwrap(),
        "--fix",
        "--format",
        "json",
        "--fail-on",
        "critical",
    ]);
    assert!(
        ok_fix,
        "fix failed:\nstdout:\n{stdout_fix}\nstderr:\n{stderr_fix}"
    );
    let remaining: serde_json::Value = serde_json::from_str(&stdout_fix).unwrap();
    let remaining_ids: Vec<&str> = remaining
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["rule_id"].as_str())
        .collect();
    for rule_id in [
        "openai-stream-missing-include-usage",
        "model-thinking-budget-excessive",
        "cache-openai-prompt-cache-retention-eligible",
    ] {
        assert!(
            !remaining_ids.contains(&rule_id),
            "expected 0 remaining findings for {rule_id}, got {remaining_ids:?}"
        );
    }

    let fixed_py = std::fs::read_to_string(&py_file).unwrap();
    let fixed_ts = std::fs::read_to_string(&ts_file).unwrap();
    assert!(fixed_py.contains(r#"stream_options={"include_usage": True}"#));
    assert!(fixed_py.contains(r#"prompt_cache_retention="24h""#));
    assert!(fixed_ts.contains("budget_tokens: 8192"));
    assert!(fixed_ts.contains("thinkingBudget: 8192"));

    // 4. Second `--fix` pass is idempotent (0 edits).
    let (ok_again, _stdout_again, stderr_again) =
        run_tt_inspect(&[src.to_str().unwrap(), "--fix", "--fail-on", "critical"]);
    assert!(ok_again, "second --fix failed: {stderr_again}");
    assert!(
        stderr_again.contains("Applied 0 deterministic fix(es)"),
        "expected 0 edits on second pass; stderr:\n{stderr_again}"
    );
}

#[test]
fn cli_wave10_five_new_framework_autofixers_round_trip_and_twenty_five_total() {
    assert_eq!(tt_inspect_core::output::AUTOFIXABLE_RULE_IDS.len(), 25);
    assert_eq!(tt_inspect_cli::fix::SUPPORTED_AUTOFIX_RULES.len(), 25);

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    // Give the temp project a root marker + AGENTS.md so clean post-fix scans
    // at `--fail-on low` produce 0 findings (no `config-no-agents-md`).
    write_file(&dir.path().join("package.json"), "{}\n");
    write_file(
        &dir.path().join("AGENTS.md"),
        "# Agent Rules\n\nKeep prompts concise.\n",
    );
    let big_sys =
        "Follow every API security, latency, audit, and schema invariant carefully. ".repeat(65);
    assert!(big_sys.len() >= 4096);

    let py_openai = src.join("reasoning_chat.py");
    write_file(
        &py_openai,
        r#"from openai import OpenAI

client = OpenAI()

def solve(prompt: str):
    return client.chat.completions.create(
        model="o3-mini",
        max_tokens=1024,
        reasoning_effort="medium",
        messages=[{"role": "user", "content": prompt}],
    )
"#,
    );

    let ts_vercel = src.join("vercel_agent.ts");
    write_file(
        &ts_vercel,
        &format!(
            r#"import {{ generateText, streamText, tool }} from "ai";
import {{ anthropic }} from "@ai-sdk/anthropic";
import {{ openai }} from "@ai-sdk/openai";

export async function runAnthropicAgent(prompt: string) {{
  return generateText({{
    model: anthropic("claude-sonnet-4-6"),
    system: `{big_sys}`,
    tools: {{
      searchDocs: tool({{ description: "Search docs" }}),
    }},
    prompt,
  }});
}}

export async function runBoundedStream(prompt: string, tools: Record<string, unknown>) {{
  return streamText({{
    model: openai("gpt-5.4"),
    tools,
    maxSteps: 40,
    prompt,
  }});
}}
"#
        ),
    );

    let py_langgraph = src.join("langgraph_agent.py");
    write_file(
        &py_langgraph,
        r#"from langgraph.graph import StateGraph
from langchain.agents import AgentExecutor

graph = StateGraph(dict).compile()

def run_graph(query: str):
    return graph.invoke(
        {"messages": [("user", query)]},
        config={"recursion_limit": 200},
    )

def make_executor(agent, tools):
    return AgentExecutor(
        agent=agent,
        tools=tools,
    )
"#,
    );

    let ts_langgraph = src.join("langchain_exec.ts");
    write_file(
        &ts_langgraph,
        r#"import { AgentExecutor } from "langchain/agents";

export function buildExecutor(agent: unknown, tools: unknown[]) {
  return new AgentExecutor({
    agent,
    tools,
  });
}
"#,
    );

    let py_gemini = src.join("gemini_cache.py");
    write_file(
        &py_gemini,
        r#"from google import genai
from google.genai import types

client = genai.Client()

def warm_cache(doc: str):
    return client.caches.create(
        model="gemini-2.5-pro",
        config=types.CreateCachedContentConfig(
            contents=[doc],
            ttl="86400s",
        ),
    )
"#,
    );

    let ts_gemini = src.join("gemini_cache.ts");
    write_file(
        &ts_gemini,
        r#"import { GoogleGenAI } from "@google/genai";

const ai = new GoogleGenAI({});

export async function warmCache(doc: string) {
  return ai.caches.create({
    model: "gemini-2.5-pro",
    config: {
      contents: [doc],
    },
  });
}
"#,
    );

    let wave10_rules = [
        "openai-reasoning-deprecated-max-tokens",
        "vercel-ai-unbounded-tool-steps",
        "vercel-ai-anthropic-cache-missing",
        "langgraph-recursion-limit-unbounded",
        "gemini-cached-content-excessive-ttl",
    ];

    // 1. JSON scan reports all 5 new rules with `autofixable: true`.
    let (ok_json, stdout_json, stderr_json) = run_tt_inspect(&[
        src.to_str().unwrap(),
        "--format",
        "json",
        "--fail-on",
        "critical",
    ]);
    assert!(ok_json, "json scan failed: {stderr_json}");
    let findings_val: serde_json::Value = serde_json::from_str(&stdout_json).unwrap();
    let findings_arr = findings_val.as_array().unwrap();
    for rule_id in wave10_rules {
        assert!(
            findings_arr
                .iter()
                .any(|f| f["rule_id"] == rule_id && f["autofixable"] == true),
            "expected JSON finding with autofixable=true for {rule_id}:\n{stdout_json}"
        );
    }

    // 2. `--fix-dry-run --format sarif` attaches SARIF `result.fixes` for all 5 rules.
    let (ok_sarif, stdout_sarif, stderr_sarif) =
        run_tt_inspect(&[src.to_str().unwrap(), "--fix-dry-run", "--format", "sarif"]);
    assert!(ok_sarif, "sarif dry-run failed: {stderr_sarif}");
    let sarif_val: serde_json::Value = serde_json::from_str(&stdout_sarif).unwrap();
    let results = sarif_val["runs"][0]["results"].as_array().unwrap();
    for rule_id in wave10_rules {
        assert!(
            results.iter().any(|r| {
                r["ruleId"] == rule_id
                    && r["fixes"]
                        .as_array()
                        .is_some_and(|fs| !fs.is_empty() && fs[0]["artifactChanges"].is_array())
            }),
            "expected SARIF fixes[].artifactChanges[] for {rule_id}:\n{stdout_sarif}"
        );
    }

    // 3. `--fix` applies all 5 autofixers cleanly and resolves all 5 rules with 0 remaining findings.
    let (ok_fix, stdout_fix, stderr_fix) = run_tt_inspect(&[
        src.to_str().unwrap(),
        "--fix",
        "--format",
        "json",
        "--fail-on",
        "low",
    ]);
    assert!(
        ok_fix,
        "expected --fix to resolve all findings cleanly; stdout:\n{stdout_fix}\nstderr:\n{stderr_fix}"
    );
    let remaining: serde_json::Value = serde_json::from_str(&stdout_fix).unwrap();
    assert_eq!(
        remaining.as_array().unwrap().len(),
        0,
        "expected 0 remaining findings after Wave 10 --fix: {remaining}"
    );

    let fixed_py_openai = std::fs::read_to_string(&py_openai).unwrap();
    let fixed_ts_vercel = std::fs::read_to_string(&ts_vercel).unwrap();
    let fixed_py_lg = std::fs::read_to_string(&py_langgraph).unwrap();
    let fixed_ts_lg = std::fs::read_to_string(&ts_langgraph).unwrap();
    let fixed_py_gem = std::fs::read_to_string(&py_gemini).unwrap();
    let fixed_ts_gem = std::fs::read_to_string(&ts_gemini).unwrap();

    assert!(fixed_py_openai.contains("max_completion_tokens=1024,"));
    assert!(!fixed_py_openai.contains("max_tokens="));
    assert_eq!(fixed_ts_vercel.matches("maxSteps: 10").count(), 2);
    assert!(fixed_ts_vercel
        .contains(r#"providerOptions: { anthropic: { cacheControl: { type: "ephemeral" } } }"#));
    assert!(fixed_py_lg.contains(r#""recursion_limit": 25"#));
    assert!(fixed_py_lg.contains("max_iterations=15"));
    assert!(fixed_ts_lg.contains("maxIterations: 15"));
    assert!(fixed_py_gem.contains(r#"ttl="3600s""#));
    assert!(fixed_ts_gem.contains(r#"ttl: "3600s""#));

    // 4. Second `--fix` pass is strictly idempotent (0 edits).
    let (ok_again, _stdout_again, stderr_again) =
        run_tt_inspect(&[src.to_str().unwrap(), "--fix", "--fail-on", "low"]);
    assert!(ok_again, "second --fix failed: {stderr_again}");
    assert!(
        stderr_again.contains("Applied 0 deterministic fix(es)"),
        "expected 0 edits on second pass; stderr:\n{stderr_again}"
    );

    // 5. HTML and badge reports are clean.
    let (ok_html, stdout_html, stderr_html) = run_tt_inspect(&[
        src.to_str().unwrap(),
        "--format",
        "html",
        "--fail-on",
        "low",
    ]);
    assert!(
        ok_html,
        "expected clean HTML scan to exit 0; stderr:\n{stderr_html}\nstdout tail:\n{}",
        &stdout_html[stdout_html.len().saturating_sub(1800)..]
    );
    assert!(stdout_html.contains("No findings."));

    let (ok_badge, stdout_badge, stderr_badge) = run_tt_inspect(&[
        src.to_str().unwrap(),
        "--format",
        "badge",
        "--fail-on",
        "low",
    ]);
    assert!(
        ok_badge,
        "expected clean badge scan to exit 0; stderr:\n{stderr_badge}\nstdout:\n{stdout_badge}"
    );
    let badge_val: serde_json::Value = serde_json::from_str(&stdout_badge).unwrap();
    assert_eq!(badge_val["message"], "passing");
}

#[test]
fn cli_wave16_five_new_autofixers_round_trip_sarif_and_safety_guards() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    write_file(&dir.path().join("package.json"), "{}\n");
    write_file(
        &dir.path().join("AGENTS.md"),
        "# Agent Rules\n\nKeep prompts concise.\n",
    );

    let py_openai = src.join("responses_search.py");
    write_file(
        &py_openai,
        r#"import uuid
from openai import OpenAI

client = OpenAI()

def research(query: str):
    return client.responses.create(
        model="gpt-5.4",
        store=False,
        max_output_tokens=1024,
        prompt_cache_key=f"research-{uuid.uuid4()}",
        tools=[{"type": "web_search_preview", "search_context_size": "high"}],
        input=query,
    )
"#,
    );

    let ts_claude = src.join("claude_effort.ts");
    write_file(
        &ts_claude,
        r#"import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic();

export async function review(prompt: string) {
  return client.messages.create({
    model: "claude-opus-4-7",
    max_tokens: 4096,
    system: [{ type: "text", text: "Review PR.", cache_control: { type: "ephemeral" } }],
    output_config: { effort: 'max' },
    messages: [{ role: "user", content: prompt }],
  });
}
"#,
    );

    let ts_prompt = src.join("dynamic_prefix.ts");
    let rules = "Cite the policy section that supports each answer. ".repeat(150);
    let rules = rules.trim_end();
    write_file(
        &ts_prompt,
        &format!(
            r#"import OpenAI from "openai";

const client = new OpenAI();

export async function ask(input: string) {{
  const systemPrompt = `${{Date.now()}} {rules}`;
  return client.responses.create({{
    model: "gpt-5.4",
    store: false,
    max_output_tokens: 1024,
    prompt_cache_key: "billing-v1",
    instructions: systemPrompt,
    input,
  }});
}}
"#
        ),
    );

    let wave16_autofix_rules = [
        "openai-responses-unbounded-tool-calls",
        "openai-web-search-high-context-size",
        "anthropic-effort-max-or-high",
        "cache-openai-volatile-prompt-cache-key",
        "prompt-dynamic-prefix-breaks-cache",
    ];

    // 1. JSON scan marks all 5 rules `autofixable: true`.
    let (ok_json, stdout_json, stderr_json) = run_tt_inspect(&[
        src.to_str().unwrap(),
        "--format",
        "json",
        "--fail-on",
        "critical",
    ]);
    assert!(ok_json, "json scan failed: {stderr_json}");
    let findings_val: serde_json::Value = serde_json::from_str(&stdout_json).unwrap();
    let findings_arr = findings_val.as_array().unwrap();
    for rule_id in wave16_autofix_rules {
        assert!(
            findings_arr
                .iter()
                .any(|f| f["rule_id"] == rule_id && f["autofixable"] == true),
            "expected JSON finding with autofixable=true for {rule_id}:\n{stdout_json}"
        );
    }

    // 2. `--fix-dry-run --format sarif` attaches deterministic SARIF `fixes` for all 5.
    let (ok_sarif, stdout_sarif, stderr_sarif) =
        run_tt_inspect(&[src.to_str().unwrap(), "--fix-dry-run", "--format", "sarif"]);
    assert!(ok_sarif, "sarif dry-run failed: {stderr_sarif}");
    let sarif_val: serde_json::Value = serde_json::from_str(&stdout_sarif).unwrap();
    let results = sarif_val["runs"][0]["results"].as_array().unwrap();
    for rule_id in wave16_autofix_rules {
        assert!(
            results.iter().any(|r| {
                r["ruleId"] == rule_id
                    && r["fixes"]
                        .as_array()
                        .is_some_and(|fs| !fs.is_empty() && fs[0]["artifactChanges"].is_array())
            }),
            "expected SARIF fixes[].artifactChanges[] for {rule_id}:\n{stdout_sarif}"
        );
    }

    // 3. `--fix` applies all 5 autofixers cleanly and resolves all 5 rules.
    let (ok_fix, stdout_fix, stderr_fix) = run_tt_inspect(&[
        src.to_str().unwrap(),
        "--fix",
        "--format",
        "json",
        "--fail-on",
        "high",
    ]);
    assert!(
        ok_fix,
        "expected Wave 16 --fix to resolve all High+ findings; stdout:\n{stdout_fix}\nstderr:\n{stderr_fix}"
    );
    let remaining: serde_json::Value = serde_json::from_str(&stdout_fix).unwrap();
    let remaining_ids: Vec<&str> = remaining
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["rule_id"].as_str())
        .collect();
    for rule_id in wave16_autofix_rules {
        assert!(
            !remaining_ids.contains(&rule_id),
            "expected 0 remaining findings for {rule_id}, got {remaining_ids:?}"
        );
    }

    let fixed_py = std::fs::read_to_string(&py_openai).unwrap();
    let fixed_ts = std::fs::read_to_string(&ts_claude).unwrap();
    let fixed_prompt = std::fs::read_to_string(&ts_prompt).unwrap();

    assert!(fixed_py.contains(r#"prompt_cache_key="research-v1""#));
    assert!(fixed_py.contains(r#""search_context_size": "medium""#));
    assert!(fixed_py.contains("max_tool_calls=10"));
    assert!(fixed_ts.contains("output_config: { effort: 'medium' }"));
    assert!(fixed_prompt.contains("each answer. ${Date.now()}`;"));

    // 4. Second `--fix` pass is strictly idempotent (0 edits).
    let (ok_again, _stdout_again, stderr_again) =
        run_tt_inspect(&[src.to_str().unwrap(), "--fix", "--fail-on", "high"]);
    assert!(ok_again, "second --fix failed: {stderr_again}");
    assert!(
        stderr_again.contains("Applied 0 deterministic fix(es)"),
        "expected 0 edits on second pass; stderr:\n{stderr_again}"
    );
}
