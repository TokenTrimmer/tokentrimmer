//! End-to-end CLI integration tests for `tt-inspect --fix` and `--fix-dry-run`.

use std::path::Path;
use std::process::{Command, Stdio};

fn run_tt_inspect(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_tt-inspect"))
        .args(args)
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
