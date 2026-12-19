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
    run::run_with_config,
    session::ProxyStatusSnapshot,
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
