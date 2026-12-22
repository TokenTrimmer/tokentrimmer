//! Integration tests for Wave 15A-2:
//! - `tt proxy run -- <cmd...>` ephemeral `127.0.0.1:0` session wrapper
//!   (env scoping, zero stdout pollution, exit-code propagation, session JSONL,
//!   `--enforce-budget` HTTP 402 cutoff, `--canonicalize-tools` stabilization)
//! - `tt inspect` `.tokentrimmer/inspect.toml` config + `--format github`/`compact`

use std::net::{IpAddr, Ipv4Addr};
use std::process::Command;

use httpmock::prelude::*;
use tt_cli::proxy::{
    canonicalize::{canonicalize_tools_body, ToolRoute, CANONICALIZED_TOOLS_HEADER},
    config::{Config, Mode},
    listener::spawn_bound,
    run::{run_with_config, run_with_config_and_summary},
    session::{ProxyStatusSnapshot, RunSummaryJson},
};

fn tt_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tt")
}

#[test]
#[cfg(unix)]
fn tt_proxy_run_scopes_env_propagates_exit_code_and_keeps_stdout_clean() {
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new(tt_bin())
        .args([
            "proxy",
            "run",
            "--mode",
            "bypass",
            "--session-log",
            tmp.path().to_str().unwrap(),
            "--",
            "/bin/sh",
            "-c",
            "printf 'ANTHROPIC=%s\\nOPENAI=%s\\nGEMINI=%s\\nPORT=%s\\nSTATUS=%s\\n' \
             \"$ANTHROPIC_BASE_URL\" \"$OPENAI_BASE_URL\" \"$GOOGLE_GEMINI_BASE_URL\" \
             \"$TT_PROXY_PORT\" \"$TT_PROXY_STATUS_URL\"; exit 42",
        ])
        .env_remove("TT_API_KEY")
        .env_remove("ANTHROPIC_BASE_URL")
        .env_remove("OPENAI_BASE_URL")
        .env_remove("GOOGLE_GEMINI_BASE_URL")
        .env_remove("TT_PROXY_PORT")
        .env_remove("TT_PROXY_STATUS_URL")
        .output()
        .expect("spawn tt proxy run");

    assert_eq!(
        out.status.code(),
        Some(42),
        "child exit code must propagate verbatim; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    // Stdout must contain ONLY the child's 5 printed lines (zero tracing JSON, zero summary box).
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 5, "unexpected stdout pollution:\n{stdout}");
    assert!(!stdout.contains("tokentrimmer session summary"));
    assert!(!stdout.contains("tracing initialized"));

    let port: u16 = lines[3]
        .strip_prefix("PORT=")
        .expect("PORT line")
        .parse()
        .expect("numeric ephemeral port");
    assert!(port > 0, "ephemeral port must be non-zero");

    assert_eq!(lines[0], format!("ANTHROPIC=http://127.0.0.1:{port}"));
    assert_eq!(lines[1], format!("OPENAI=http://127.0.0.1:{port}/v1"));
    assert_eq!(lines[2], format!("GEMINI=http://127.0.0.1:{port}"));
    assert_eq!(
        lines[4],
        format!("STATUS=http://127.0.0.1:{port}/__tt/status")
    );

    // End-of-session summary must be printed to stderr.
    assert!(
        stderr.contains("tokentrimmer session summary"),
        "expected summary on stderr, got:\n{stderr}"
    );

    // Parent process env must remain untouched.
    assert!(std::env::var_os("TT_PROXY_PORT").is_none());
}

#[tokio::test]
async fn spawn_bound_ephemeral_proxy_canonicalizes_tools_writes_jsonl_and_enforces_402_budget() {
    let upstream = MockServer::start_async().await;
    let raw_body = br#"{"model":"claude-sonnet-4-6","tools":[{"name":"zeta","input_schema":{"type":"object","properties":{"z":{"type":"string"},"a":{"type":"number"}}}},{"name":"alpha","input_schema":{"properties":{"b":{"type":"boolean"},"a":{"type":"string"}},"type":"object"},"cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":"hi"}]}"#;
    let expected = canonicalize_tools_body(
        ToolRoute::AnthropicMessages,
        axum::body::Bytes::from_static(raw_body),
    );
    assert!(expected.changed);
    let expected_str = String::from_utf8(expected.body.to_vec()).unwrap();

    let mock = upstream
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/messages")
                .body(expected_str.as_str());
            then.status(200)
                .header("content-type", "application/json")
                .header("x-tokentrimmer-cost-usd", "0.10")
                .body(r#"{"id":"msg_1","type":"message","content":[]}"#);
        })
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = Config::build(
        0,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        Mode::Bypass,
        None,
        true,
        true,
        Some(tmp.path().to_path_buf()),
    )
    .with_session_budget_usd(Some(0.05))
    .with_enforce_session_budget(true)
    .with_canonicalize_tools(true);
    cfg.upstream_anthropic = upstream.base_url();

    let bound = spawn_bound(cfg).await.expect("bind ephemeral 127.0.0.1:0");
    let addr = bound.addr();
    assert_ne!(addr.port(), 0);

    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. First request succeeds, canonicalizes tools[], stamps response header, and writes session JSONL.
    let resp1 = client
        .post(format!("http://{addr}/v1/messages"))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .body(raw_body.as_slice())
        .send()
        .await
        .unwrap();
    assert_eq!(resp1.status(), 200);
    assert_eq!(
        resp1
            .headers()
            .get(CANONICALIZED_TOOLS_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    let _ = resp1.bytes().await.unwrap();
    mock.assert_calls(1);

    // 2. Second request is blocked locally with HTTP 402 before hitting upstream.
    let resp2 = client
        .post(format!("http://{addr}/v1/messages"))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .body(raw_body.as_slice())
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), 402);
    assert_eq!(
        resp2
            .headers()
            .get("x-tt-proxy-session-budget-exceeded")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    let body2: serde_json::Value = resp2.json().await.unwrap();
    assert_eq!(body2["error"]["type"], "session_budget_exceeded");
    mock.assert_calls(1);

    // 3. `/__tt/status` reflects live spend, canonicalized count, and budget rejection.
    let status_resp = client
        .get(format!("http://{addr}/__tt/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(status_resp.status(), 200);
    let snap: ProxyStatusSnapshot = status_resp.json().await.unwrap();
    assert!(snap.running);
    assert_eq!(snap.requests, 1);
    assert_eq!(snap.canonicalized_requests, 1);
    assert_eq!(snap.budget_rejections, 1);
    assert!((snap.total_cost_usd - 0.10).abs() < 1e-12);

    let log_path = bound.log().path().to_path_buf();
    bound.shutdown().await.expect("clean shutdown");

    let jsonl = std::fs::read_to_string(&log_path).expect("session JSONL written");
    assert_eq!(jsonl.lines().count(), 1);
    assert!(jsonl.contains("POST /v1/messages"));
}

#[tokio::test]
#[cfg(unix)]
async fn run_with_config_wrapped_subprocess_hits_ephemeral_proxy_and_triggers_402_cutoff() {
    let upstream = MockServer::start_async().await;
    let mock = upstream
        .mock_async(|when, then| {
            when.method(POST).path("/v1/messages");
            then.status(200)
                .header("content-type", "application/json")
                .header("x-tokentrimmer-cost-usd", "0.25")
                .body(r#"{"id":"msg_1","type":"message","content":[]}"#);
        })
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = Config::build(
        0,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        Mode::Bypass,
        None,
        true,
        true,
        Some(tmp.path().to_path_buf()),
    )
    .with_session_budget_usd(Some(0.20))
    .with_enforce_session_budget(true)
    .with_canonicalize_tools(true);
    cfg.upstream_anthropic = upstream.base_url();

    // Wrapped subprocess sends two HTTP POSTs to $ANTHROPIC_BASE_URL/v1/messages
    // using system curl, asserting 200 on the first and 402 on the second.
    let script = r#"
        set -e
        code1=$(curl -sS --noproxy '*' -o /dev/null -w '%{http_code}' \
            -H 'content-type: application/json' \
            -d '{"model":"claude-sonnet-4-6","tools":[{"name":"b"},{"name":"a","cache_control":{"type":"ephemeral"}}],"messages":[]}' \
            "$ANTHROPIC_BASE_URL/v1/messages")
        code2=$(curl -sS --noproxy '*' -o /dev/null -w '%{http_code}' \
            -H 'content-type: application/json' \
            -d '{"model":"claude-sonnet-4-6","messages":[]}' \
            "$ANTHROPIC_BASE_URL/v1/messages")
        test "$code1" = "200"
        test "$code2" = "402"
    "#;
    let command = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];

    let outcome = run_with_config(cfg, &command, false)
        .await
        .expect("run_with_config succeeds");
    assert_eq!(outcome.exit_code, 0);
    assert_ne!(outcome.listen_addr.port(), 0);
    assert_eq!(outcome.rollup.requests, 1);
    assert_eq!(outcome.rollup.canonicalized_requests, 1);
    assert_eq!(outcome.rollup.budget_rejections, 1);
    assert!((outcome.rollup.total_cost_usd - 0.25).abs() < 1e-12);
    mock.assert_calls(1);

    let jsonl = std::fs::read_to_string(&outcome.session_log_path).unwrap();
    assert_eq!(jsonl.lines().count(), 1);
}

#[test]
fn tt_inspect_cli_honors_inspect_toml_and_emits_clean_github_and_compact_stdout() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".tokentrimmer")).unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::create_dir_all(tmp.path().join("ignored")).unwrap();
    std::fs::write(
        tmp.path().join("pyproject.toml"),
        "[project]\nname = \"demo\"\n",
    )
    .unwrap();
    std::fs::write(tmp.path().join("AGENTS.md"), "# guide\n").unwrap();

    let py_src = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4-0613",
    n=2,
    max_completion_tokens=256,
    messages=[{"role": "user", "content": "hi"}],
)
"#;
    std::fs::write(tmp.path().join("src/app.py"), py_src).unwrap();
    std::fs::write(tmp.path().join("ignored/skip.py"), py_src).unwrap();
    std::fs::write(
        tmp.path().join(".tokentrimmer/inspect.toml"),
        r#"
experimental = true
exclude = ["model-deprecated"]
ignore_paths = ["ignored/**"]
fail_on = "none"
"#,
    )
    .unwrap();

    // 1. `tt inspect <dir> --format github` honors discovered config and emits zero tracing on stdout.
    let gh = Command::new(tt_bin())
        .args([
            "inspect",
            tmp.path().to_str().unwrap(),
            "--format",
            "github",
        ])
        .output()
        .expect("run tt inspect --format github");
    assert!(
        gh.status.success(),
        "fail_on = none must exit 0; stderr={}",
        String::from_utf8_lossy(&gh.stderr)
    );
    let gh_stdout = String::from_utf8_lossy(&gh.stdout);
    let gh_lines: Vec<&str> = gh_stdout.lines().collect();
    assert_eq!(gh_lines.len(), 1, "gh_stdout = {gh_stdout}");
    assert!(gh_lines[0].starts_with("::warning file="));
    assert!(gh_lines[0].contains("title=output-n-greater-than-one"));
    assert!(!gh_stdout.contains("skip.py"));
    assert!(!gh_stdout.contains("model-deprecated"));

    // 2. `tt inspect <dir> --format compact` emits one clean grep line on stdout.
    let compact = Command::new(tt_bin())
        .args([
            "inspect",
            tmp.path().to_str().unwrap(),
            "--format",
            "compact",
        ])
        .output()
        .expect("run tt inspect --format compact");
    assert!(compact.status.success());
    let compact_stdout = String::from_utf8_lossy(&compact.stdout);
    let compact_lines: Vec<&str> = compact_stdout.lines().collect();
    assert_eq!(compact_lines.len(), 1, "compact_stdout = {compact_stdout}");
    assert!(compact_lines[0].contains("[medium] output-n-greater-than-one:"));

    // 3. Explicit `--fail-on medium` overrides config `fail_on = "none"`.
    let fail = Command::new(tt_bin())
        .args([
            "inspect",
            tmp.path().to_str().unwrap(),
            "--format",
            "compact",
            "--fail-on",
            "medium",
        ])
        .output()
        .expect("run tt inspect --fail-on medium");
    assert!(!fail.status.success());

    // 4. `--no-config` ignores `.tokentrimmer/inspect.toml`.
    let nocfg = Command::new(tt_bin())
        .args([
            "inspect",
            tmp.path().to_str().unwrap(),
            "--no-config",
            "--format",
            "compact",
            "--fail-on",
            "none",
        ])
        .output()
        .expect("run tt inspect --no-config");
    assert!(nocfg.status.success());
    let nocfg_stdout = String::from_utf8_lossy(&nocfg.stdout);
    assert!(nocfg_stdout.contains("skip.py"));
    assert!(nocfg_stdout.contains("model-deprecated"));
}

#[tokio::test]
#[cfg(unix)]
async fn proxy_run_trace_out_summary_json_and_proxy_analyze_end_to_end() {
    let upstream = MockServer::start_async().await;
    let body_turn1 = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "model": "claude-sonnet-4-6",
        "usage": {
            "input_tokens": 500,
            "output_tokens": 100,
            "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 4000
        }
    })
    .to_string();
    let body_turn2 = serde_json::json!({
        "id": "msg_2",
        "type": "message",
        "model": "claude-sonnet-4-6",
        "usage": {
            "input_tokens": 500,
            "output_tokens": 100,
            "cache_read_input_tokens": 200,
            "cache_creation_input_tokens": 4100
        }
    })
    .to_string();

    let _m1 = upstream
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/messages")
                .body_includes("2026-12-20T01:00:00Z");
            then.status(200)
                .header("content-type", "application/json")
                .body(&body_turn1);
        })
        .await;
    let _m2 = upstream
        .mock_async(|when, then| {
            when.method(POST)
                .path("/v1/messages")
                .body_includes("2026-12-20T01:01:00Z");
            then.status(200)
                .header("content-type", "application/json")
                .body(&body_turn2);
        })
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let trace_path = tmp.path().join("artifacts/trace.jsonl");
    let summary_path = tmp.path().join("artifacts/summary.json");

    let mut cfg = Config::build(
        0,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        Mode::Bypass,
        None,
        true,
        true,
        Some(tmp.path().join("sessions")),
    )
    .with_canonicalize_tools(true)
    .with_trace_out(Some(trace_path.clone()));
    cfg.upstream_anthropic = upstream.base_url();

    let script = r#"
        set -e
        curl -sS --noproxy '*' -o /dev/null \
            -H 'content-type: application/json' \
            -d '{"model":"claude-sonnet-4-6","system":"SECRET_PROMPT_NEVER_DISK\nTime: 2026-12-20T01:00:00Z","tools":[{"name":"z"},{"name":"a","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":"hi"}]}' \
            "$ANTHROPIC_BASE_URL/v1/messages"
        curl -sS --noproxy '*' -o /dev/null \
            -H 'content-type: application/json' \
            -d '{"model":"claude-sonnet-4-6","system":"SECRET_PROMPT_NEVER_DISK\nTime: 2026-12-20T01:01:00Z","tools":[{"name":"z"},{"name":"a","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"ok"},{"role":"user","content":"next"}]}' \
            "$ANTHROPIC_BASE_URL/v1/messages"
        exit 7
    "#;
    let command = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];

    let outcome = run_with_config_and_summary(cfg, &command, false, Some(&summary_path))
        .await
        .expect("run_with_config_and_summary succeeds");
    assert_eq!(outcome.exit_code, 7);
    assert_eq!(outcome.rollup.requests, 2);
    assert_eq!(outcome.rollup.canonicalized_requests, 2);
    assert_eq!(outcome.rollup.provider_cache_thrash_events, 1);

    // Trace JSONL exists, has 2 lines, and NEVER contains prompt bodies.
    let trace_body = std::fs::read_to_string(&trace_path).expect("trace file written");
    assert_eq!(trace_body.lines().count(), 2);
    assert!(!trace_body.contains("SECRET_PROMPT_NEVER_DISK"));
    assert!(trace_body.contains("\"canonicalized_tools\":true"));
    assert!(trace_body.contains("\"cache_miss_cause\":\"system_volatile_line\""));

    // Summary JSON was written BEFORE exit-code propagation and parses cleanly.
    let summary_body = std::fs::read_to_string(&summary_path).expect("summary json written");
    assert!(!summary_body.contains("SECRET_PROMPT_NEVER_DISK"));
    let summary: RunSummaryJson = serde_json::from_str(&summary_body).unwrap();
    assert_eq!(summary.exit_code, 7);
    assert_eq!(summary.requests, 2);
    assert_eq!(summary.canonicalized_requests, 2);
    assert_eq!(summary.thrash_events, 1);
    assert_eq!(
        summary.top_miss_cause.as_deref(),
        Some("system_volatile_line")
    );
    assert_eq!(
        summary.trace_path.as_deref(),
        Some(trace_path.to_str().unwrap())
    );

    // `tt proxy analyze <trace> --format json` succeeds with clean JSON stdout (no tracing).
    let analyze_ok = Command::new(tt_bin())
        .args([
            "proxy",
            "analyze",
            trace_path.to_str().unwrap(),
            "--format",
            "json",
            "--max-cost-usd",
            "10.0",
        ])
        .output()
        .expect("run tt proxy analyze");
    assert!(
        analyze_ok.status.success(),
        "stderr = {}",
        String::from_utf8_lossy(&analyze_ok.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&analyze_ok.stdout).expect("stdout must be clean JSON");
    assert_eq!(parsed["total_requests"], 2);
    assert_eq!(parsed["thrash_events"], 1);
    assert_eq!(parsed["canonicalized_requests"], 2);
    assert_eq!(
        parsed["cache_miss_causes"][0]["cause"],
        "system_volatile_line"
    );

    // `--fail-on-thrash` exits non-zero with clear stderr message.
    let analyze_thrash_fail = Command::new(tt_bin())
        .args([
            "proxy",
            "analyze",
            trace_path.to_str().unwrap(),
            "--format",
            "markdown",
            "--fail-on-thrash",
        ])
        .output()
        .expect("run tt proxy analyze --fail-on-thrash");
    assert!(!analyze_thrash_fail.status.success());
    let fail_stderr = String::from_utf8_lossy(&analyze_thrash_fail.stderr);
    assert!(
        fail_stderr.contains("--fail-on-thrash"),
        "stderr = {fail_stderr}"
    );
    let fail_stdout = String::from_utf8_lossy(&analyze_thrash_fail.stdout);
    assert!(fail_stdout.contains("Changing text inside the system prompt"));

    // `--max-cost-usd 0.0001` exits non-zero with clear stderr message.
    let analyze_cost_fail = Command::new(tt_bin())
        .args([
            "proxy",
            "analyze",
            trace_path.to_str().unwrap(),
            "--max-cost-usd",
            "0.0001",
        ])
        .output()
        .expect("run tt proxy analyze --max-cost-usd");
    assert!(!analyze_cost_fail.status.success());
    let cost_stderr = String::from_utf8_lossy(&analyze_cost_fail.stderr);
    assert!(
        cost_stderr.contains("--max-cost-usd"),
        "stderr = {cost_stderr}"
    );
}

#[test]
#[cfg(unix)]
fn tt_proxy_run_cli_writes_summary_json_before_propagating_nonzero_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let trace_path = tmp.path().join("cli_trace.jsonl");
    let summary_path = tmp.path().join("cli_summary.json");

    let out = Command::new(tt_bin())
        .args([
            "proxy",
            "run",
            "--mode",
            "bypass",
            "--session-log",
            tmp.path().join("sessions").to_str().unwrap(),
            "--trace-out",
            trace_path.to_str().unwrap(),
            "--summary-json",
            summary_path.to_str().unwrap(),
            "--",
            "/bin/sh",
            "-c",
            "echo ok-out; exit 13",
        ])
        .env_remove("TT_API_KEY")
        .output()
        .expect("spawn tt proxy run");

    assert_eq!(out.status.code(), Some(13));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ok-out\n");
    assert!(trace_path.exists());
    let summary: RunSummaryJson =
        serde_json::from_str(&std::fs::read_to_string(&summary_path).unwrap()).unwrap();
    assert_eq!(summary.exit_code, 13);
    assert_eq!(summary.requests, 0);
    assert_eq!(
        summary.trace_path.as_deref(),
        Some(trace_path.to_str().unwrap())
    );
}

#[test]
fn tt_inspect_init_cli_scaffolds_configs_and_annotations_only_workflow() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".git")).unwrap();

    let out = Command::new(tt_bin())
        .args([
            "inspect",
            "init",
            "--path",
            tmp.path().to_str().unwrap(),
            "--provider",
            "anthropic",
            "--annotations-only",
        ])
        .output()
        .expect("run tt inspect init");

    assert!(
        out.status.success(),
        "stderr = {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("TokenTrimmer Inspect init"),
        "stdout = {stdout}"
    );
    assert!(
        stdout.contains(".tokentrimmer/inspect.toml"),
        "stdout = {stdout}"
    );
    assert!(
        stdout.contains(".tokentrimmer/budgets.toml"),
        "stdout = {stdout}"
    );
    assert!(!stdout.contains("tracing initialized"), "stdout = {stdout}");

    // Doctor's repo config check validates both scaffolded files cleanly.
    let report = tt_cli::doctor::inspect_repo_config(tmp.path());
    assert!(!report.has_errors(), "report = {report:?}");

    let wf = std::fs::read_to_string(
        tmp.path()
            .join(".github/workflows/tokentrimmer-inspect.yml"),
    )
    .unwrap();
    assert!(wf.contains("contents: read"));
    assert!(!wf.contains("security-events: write"));
    assert!(!wf.contains("TokenTrimmer/tokentrimmer/inspect-action"));
    assert!(wf.contains("tt-inspect . --format github --changed-only"));
}
