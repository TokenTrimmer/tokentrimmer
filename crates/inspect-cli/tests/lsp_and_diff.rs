//! Integration tests for:
//! - Real-time IDE LSP server (`tt-inspect lsp`) over stdio JSON-RPC 2.0
//! - Incremental git-diff scoping (`--changed-only`, `--changed-files-only`, `--staged`)
//! - Composition with `--fix`, `--fix-dry-run`, and output formats
//! - `Engine::scan_source` in-memory analysis with Tier-1 rules

use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use tt_inspect_cli::fix::default_engine;
use tt_inspect_cli::git_diff::{parse_touched_files, parse_unified_diff_ranges};
use tt_inspect_cli::lsp::{
    byte_offset_to_lsp_pos, detect_language_from_uri, lsp_pos_to_byte_offset, read_message,
    write_message, LspPosition, LspRange,
};
use tt_inspect_core::Language;

fn tt_inspect_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tt-inspect")
}

fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    if raw.starts_with('/') {
        format!("file://{raw}")
    } else {
        format!("file:///{raw}")
    }
}

/// Apply LSP `TextEdit[]` (UTF-16 ranges against `original`) in reverse byte order.
fn apply_lsp_edits(original: &str, edits: &[Value]) -> String {
    let mut byte_edits: Vec<(usize, usize, String)> = edits
        .iter()
        .map(|edit| {
            let range: LspRange =
                serde_json::from_value(edit["range"].clone()).expect("valid LSP range");
            let new_text = edit["newText"]
                .as_str()
                .expect("edit newText string")
                .to_string();
            let start = lsp_pos_to_byte_offset(original, range.start);
            let end = lsp_pos_to_byte_offset(original, range.end);
            assert!(start <= end, "inverted edit range: {start}..{end}");
            (start, end, new_text)
        })
        .collect();

    byte_edits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut out = original.to_string();
    for (start, end, replacement) in byte_edits.into_iter().rev() {
        out.replace_range(start..end, &replacement);
    }
    out
}

fn run_git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_temp_git_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    run_git(dir.path(), &["init"]);
    run_git(
        dir.path(),
        &["config", "user.email", "test@tokentrimmer.dev"],
    );
    run_git(dir.path(), &["config", "user.name", "TokenTrimmer Test"]);
    run_git(dir.path(), &["config", "commit.gpgsign", "false"]);
    // Include AGENTS.md so repo-wide `config-no-agents-md` stays silent.
    std::fs::write(dir.path().join("AGENTS.md"), "# Agent guide\n").unwrap();
    dir
}

#[test]
fn lsp_full_stdio_session_openai_quickfix_and_fix_all_to_zero_diagnostics() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("pyproject.toml"),
        "[project]\nname = \"demo\"\n",
    )
    .unwrap();
    std::fs::write(ws.path().join("AGENTS.md"), "# Agent rules\n").unwrap();
    let file_path = ws.path().join("triage.py");
    std::fs::write(&file_path, "").unwrap();
    let uri = path_to_file_uri(&file_path);

    let mut child = Command::new(tt_inspect_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tt-inspect lsp");

    let mut writer = BufWriter::new(child.stdin.take().unwrap());
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    // 1. initialize -> verify capabilities.
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "processId": null,
                "rootUri": path_to_file_uri(ws.path()),
                "capabilities": {}
            }
        }),
    )
    .unwrap();

    let init_resp = read_message(&mut reader).unwrap().expect("init response");
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["capabilities"]["textDocumentSync"], 1);
    let kinds = init_resp["result"]["capabilities"]["codeActionProvider"]["codeActionKinds"]
        .as_array()
        .expect("codeActionKinds array");
    assert!(kinds.contains(&json!("quickfix")));
    assert!(kinds.contains(&json!("source.fixAll.tokentrimmer")));

    // 2. initialized notification.
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "initialized",
            "params": {}
        }),
    )
    .unwrap();

    // 3. didOpen with broken OpenAI code + Unicode characters.
    let broken_py = r#"# 🚀 café triage client
from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4-0613",
    max_completion_tokens=256,
    n=4,
    tools=list(tool_registry.values()),
    messages=[{"role": "user", "content": "triage"}],
)
"#;
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "python",
                    "version": 1,
                    "text": broken_py
                }
            }
        }),
    )
    .unwrap();

    let pub_diag = read_message(&mut reader)
        .unwrap()
        .expect("publishDiagnostics after didOpen");
    assert_eq!(pub_diag["method"], "textDocument/publishDiagnostics");
    assert_eq!(pub_diag["params"]["uri"], uri);
    let diags = pub_diag["params"]["diagnostics"].as_array().unwrap();
    let codes: Vec<&str> = diags.iter().filter_map(|d| d["code"].as_str()).collect();
    assert!(
        codes.contains(&"model-deprecated"),
        "expected model-deprecated in {codes:?}"
    );
    assert!(
        codes.contains(&"output-n-greater-than-one"),
        "expected output-n-greater-than-one in {codes:?}"
    );
    assert!(
        codes.contains(&"cache-openai-prompt-cache-key-missing"),
        "expected cache-openai-prompt-cache-key-missing in {codes:?}"
    );
    for d in diags {
        assert_eq!(d["source"], "tt-inspect");
        assert!(d["severity"].as_u64().is_some_and(|s| (1..=3).contains(&s)));
    }

    // 4. codeAction -> verify per-finding Quick Fix + aggregate source.fixAll.tokentrimmer.
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": uri },
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 12, "character": 0 }
                },
                "context": { "diagnostics": diags }
            }
        }),
    )
    .unwrap();

    let action_resp = read_message(&mut reader)
        .unwrap()
        .expect("codeAction response");
    assert_eq!(action_resp["id"], 2);
    let actions = action_resp["result"].as_array().unwrap();

    let quickfixes: Vec<&Value> = actions.iter().filter(|a| a["kind"] == "quickfix").collect();
    assert!(
        quickfixes.len() >= 3,
        "expected >= 3 quickfix actions, got {}",
        quickfixes.len()
    );
    for qf in &quickfixes {
        assert_eq!(qf["isPreferred"], true);
        let edits = qf["edit"]["changes"][&uri].as_array().unwrap();
        assert!(!edits.is_empty());
    }

    let fix_all = actions
        .iter()
        .find(|a| a["kind"] == "source.fixAll.tokentrimmer")
        .expect("expected aggregate source.fixAll.tokentrimmer action");
    let fix_all_edits = fix_all["edit"]["changes"][&uri].as_array().unwrap();
    assert!(
        fix_all_edits.len() >= 3,
        "expected >= 3 edits in fixAll, got {fix_all_edits:?}"
    );

    // Apply LSP UTF-16 edits to original text.
    let fixed_py = apply_lsp_edits(broken_py, fix_all_edits);
    assert!(
        fixed_py.contains("prompt_cache_key=\"triage-v1\""),
        "{fixed_py}"
    );
    assert!(fixed_py.contains("n=1,"), "{fixed_py}");
    assert!(
        fixed_py.contains("sorted(tool_registry.values()"),
        "{fixed_py}"
    );
    assert!(!fixed_py.contains("gpt-4-0613"), "{fixed_py}");
    assert!(fixed_py.contains("# 🚀 café triage client"), "{fixed_py}");

    // 5. didChange with fixed source -> expect 0 diagnostics!
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri, "version": 2 },
                "contentChanges": [{ "text": fixed_py }]
            }
        }),
    )
    .unwrap();

    let clean_diag = read_message(&mut reader)
        .unwrap()
        .expect("publishDiagnostics after didChange");
    assert_eq!(clean_diag["method"], "textDocument/publishDiagnostics");
    assert_eq!(
        clean_diag["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "expected 0 diagnostics after fixAll, got: {}",
        clean_diag["params"]["diagnostics"]
    );

    // 6. didSave & didClose publish cleanly.
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didSave",
            "params": { "textDocument": { "uri": uri } }
        }),
    )
    .unwrap();
    let save_diag = read_message(&mut reader).unwrap().expect("save diag");
    assert_eq!(
        save_diag["params"]["diagnostics"].as_array().unwrap().len(),
        0
    );

    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": { "textDocument": { "uri": uri } }
        }),
    )
    .unwrap();
    let close_diag = read_message(&mut reader).unwrap().expect("close diag");
    assert_eq!(
        close_diag["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // 7. shutdown + exit -> clean zero exit status.
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "shutdown",
            "params": null
        }),
    )
    .unwrap();
    let shutdown_resp = read_message(&mut reader)
        .unwrap()
        .expect("shutdown response");
    assert_eq!(shutdown_resp["id"], 3);
    assert!(shutdown_resp["result"].is_null());

    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "exit",
            "params": null
        }),
    )
    .unwrap();
    drop(writer);

    let status = child.wait().expect("wait for tt-inspect lsp");
    assert!(status.success(), "LSP process exited with {status}");
}

#[test]
fn lsp_anthropic_typescript_utf16_inline_emoji_quickfix() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("package.json"), "{\"name\":\"demo\"}\n").unwrap();
    std::fs::write(ws.path().join("AGENTS.md"), "# Agent rules\n").unwrap();
    let file_path = ws.path().join("claude.ts");
    std::fs::write(&file_path, "").unwrap();
    let uri = path_to_file_uri(&file_path);

    // Put a 4-byte emoji (2 UTF-16 code units) BEFORE the deprecated model
    // string on the exact same line so any byte-vs-UTF-16 bug would corrupt the edit!
    let long_system = "You are a concise engineering assistant. ".repeat(280);
    let broken_ts = format!(
        "import Anthropic from \"@anthropic-ai/sdk\";\n\
         \n\
         const client = new Anthropic();\n\
         const prefix = \"🚀 café\"; const resp = await client.messages.create({{ model: \"claude-3-5-sonnet-20240620\", max_tokens: 512, system: [{{ type: \"text\", text: \"{long_system}\", cache_control: {{ type: \"ephemeral\" }} }}], messages: [{{ role: \"user\", content: prefix }}] }});\n"
    );

    let mut child = Command::new(tt_inspect_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tt-inspect lsp");

    let mut writer = BufWriter::new(child.stdin.take().unwrap());
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    write_message(
        &mut writer,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    )
    .unwrap();
    let _ = read_message(&mut reader).unwrap().unwrap();

    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "typescript",
                    "version": 1,
                    "text": broken_ts
                }
            }
        }),
    )
    .unwrap();

    let diag_msg = read_message(&mut reader).unwrap().unwrap();
    let diags = diag_msg["params"]["diagnostics"].as_array().unwrap();
    assert!(
        diags.iter().any(|d| d["code"] == "model-deprecated"),
        "expected model-deprecated diagnostic, got {diags:?}"
    );

    // Request Quick Fix specifically on line 3 (0-based).
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": uri },
                "range": {
                    "start": { "line": 3, "character": 0 },
                    "end": { "line": 3, "character": 200 }
                },
                "context": { "only": ["quickfix"] }
            }
        }),
    )
    .unwrap();

    let action_resp = read_message(&mut reader).unwrap().unwrap();
    let actions = action_resp["result"].as_array().unwrap();
    // Filtering by `only: ["quickfix"]` must omit `source.fixAll.tokentrimmer`.
    assert!(actions.iter().all(|a| a["kind"] == "quickfix"));
    let dep_fix = actions
        .iter()
        .find(|a| {
            a["title"]
                .as_str()
                .is_some_and(|t| t.contains("model-deprecated"))
        })
        .expect("expected model-deprecated quickfix");
    let edits = dep_fix["edit"]["changes"][&uri].as_array().unwrap();

    // Verify UTF-16 column accounts for the surrogate pair '🚀' (2 UTF-16 units vs 4 UTF-8 bytes)
    // and 'é' (1 UTF-16 unit vs 2 UTF-8 bytes) -> total UTF-8-to-UTF-16 delta is 3 on line 3!
    let edit_start_char = edits[0]["range"]["start"]["character"].as_u64().unwrap();
    let line3 = broken_ts.lines().nth(3).unwrap();
    let byte_col = line3.find("\"claude-3-5-sonnet-20240620\"").unwrap();
    let expected_utf16_col: usize = line3[..byte_col].chars().map(char::len_utf16).sum();
    assert_eq!(edit_start_char as usize, expected_utf16_col);
    assert_ne!(
        byte_col, expected_utf16_col,
        "test must exercise byte != UTF-16"
    );

    let fixed_ts = apply_lsp_edits(&broken_ts, edits);
    assert!(
        fixed_ts.contains("const prefix = \"🚀 café\";"),
        "{fixed_ts}"
    );
    assert!(
        !fixed_ts.contains("claude-3-5-sonnet-20240620"),
        "{fixed_ts}"
    );

    // Send fixed document -> 0 diagnostics.
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri, "version": 2 },
                "contentChanges": [{ "text": fixed_ts }]
            }
        }),
    )
    .unwrap();
    let after = read_message(&mut reader).unwrap().unwrap();
    assert_eq!(
        after["params"]["diagnostics"].as_array().unwrap().len(),
        0,
        "expected 0 diagnostics after fix, got: {}",
        after["params"]["diagnostics"]
    );

    write_message(
        &mut writer,
        &json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": null}),
    )
    .unwrap();
    let _ = read_message(&mut reader).unwrap().unwrap();
    write_message(
        &mut writer,
        &json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    )
    .unwrap();
    drop(writer);
    assert!(child.wait().unwrap().success());
}

#[test]
fn lsp_utf16_offsets_and_uri_language_extensions() {
    // 1-byte ASCII, 2-byte 'é', 3-byte '中', 4-byte '𝄞' (surrogate pair = 2 UTF-16 units).
    let sample = "aé中𝄞z\r\nsecond";
    let pos_z = byte_offset_to_lsp_pos(sample, sample.find('z').unwrap());
    // 1 + 1 + 1 + 2 = 5 UTF-16 code units (vs 1 + 2 + 3 + 4 = 10 UTF-8 bytes).
    assert_eq!(
        pos_z,
        LspPosition {
            line: 0,
            character: 5
        }
    );
    assert_eq!(
        lsp_pos_to_byte_offset(sample, pos_z),
        sample.find('z').unwrap()
    );

    let pos_second = byte_offset_to_lsp_pos(sample, sample.find("second").unwrap());
    assert_eq!(
        pos_second,
        LspPosition {
            line: 1,
            character: 0
        }
    );

    for (ext, expected) in [
        ("py", Some(Language::Python)),
        ("ts", Some(Language::Typescript)),
        ("tsx", Some(Language::Typescript)),
        ("js", Some(Language::Javascript)),
        ("jsx", Some(Language::Javascript)),
        ("mjs", Some(Language::Javascript)),
        ("cjs", Some(Language::Javascript)),
        ("md", Some(Language::Markdown)),
        ("toml", Some(Language::Markdown)),
        ("yaml", Some(Language::Markdown)),
        ("yml", Some(Language::Markdown)),
        ("json", Some(Language::Markdown)),
        ("rs", None),
    ] {
        assert_eq!(
            detect_language_from_uri(&format!("file:///repo/file.{ext}"), None),
            expected,
            "extension .{ext}"
        );
    }
}

#[test]
fn git_diff_hunk_parsing_handles_multi_single_deletion_quoted_and_renames() {
    let diff = "\
diff --git a/src/multi.py b/src/multi.py
index 1111111..2222222 100644
--- a/src/multi.py
+++ b/src/multi.py
@@ -2,0 +3,2 @@ def alpha():
+    a = 1
+    b = 2
@@ -20 +22 @@ def beta():
+    c = 3
@@ -30,4 +31,0 @@ def gamma():
-    old1 = 1
-    old2 = 2
-    old3 = 3
-    old4 = 4
diff --git a/src/del_only.py b/src/del_only.py
index 1111111..2222222 100644
--- a/src/del_only.py
+++ b/src/del_only.py
@@ -1,3 +0,0 @@
-x = 1
-y = 2
-z = 3
diff --git \"a/src/my agent.py\" \"b/src/my agent.py\"
new file mode 100644
--- /dev/null
+++ \"b/src/my agent.py\"
@@ -0,0 +1,5 @@
+line1
diff --git a/src/old_name.py b/src/new_name.py
similarity index 100%
rename from src/old_name.py
rename to src/new_name.py
diff --git a/src/removed.py b/src/removed.py
deleted file mode 100644
--- a/src/removed.py
+++ /dev/null
@@ -1,2 +0,0 @@
-gone1
-gone2
";

    let ranges = parse_unified_diff_ranges(diff);
    assert_eq!(
        ranges.get(&PathBuf::from("src/multi.py")),
        Some(&vec![(3, 4), (22, 22)])
    );
    assert!(
        !ranges.contains_key(&PathBuf::from("src/del_only.py")),
        "zero-count deletion hunk must not create a changed-line entry"
    );
    assert_eq!(
        ranges.get(&PathBuf::from("src/my agent.py")),
        Some(&vec![(1, 5)])
    );
    assert!(!ranges.contains_key(&PathBuf::from("src/removed.py")));

    let touched = parse_touched_files(diff);
    assert!(touched.contains(&PathBuf::from("src/multi.py")));
    assert!(touched.contains(&PathBuf::from("src/del_only.py")));
    assert!(touched.contains(&PathBuf::from("src/my agent.py")));
    assert!(touched.contains(&PathBuf::from("src/new_name.py")));
    assert!(!touched.contains(&PathBuf::from("src/removed.py")));
}

#[test]
fn cli_changed_only_changed_files_only_staged_and_fix_dry_run_in_real_git_repo() {
    let repo = init_temp_git_repo();
    let src = repo.path().join("src");
    std::fs::create_dir_all(&src).unwrap();

    let legacy_src = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4-0613",
    prompt_cache_key="legacy-v1",
    max_completion_tokens=256,
    messages=[{"role": "user", "content": "hi"}],
)
"#;
    let mixed_base = r#"from openai import OpenAI

client = OpenAI()
old_resp = client.chat.completions.create(
    model="gpt-4-0613",
    prompt_cache_key="mixed-old-v1",
    max_completion_tokens=256,
    messages=[{"role": "user", "content": "legacy"}],
)


def helper():
    return 42
"#;
    let del_only_base = "x = 1\ny = 2\nz = 3\n";

    std::fs::write(src.join("legacy.py"), legacy_src).unwrap();
    std::fs::write(src.join("mixed.py"), mixed_base).unwrap();
    std::fs::write(src.join("del_only.py"), del_only_base).unwrap();

    run_git(repo.path(), &["add", "."]);
    run_git(repo.path(), &["commit", "-m", "baseline commit"]);

    // Commit 2: leave legacy.py untouched, append a new broken call in mixed.py,
    // and perform a deletion-only edit in del_only.py.
    let mixed_updated = format!(
        "{mixed_base}\n\
new_resp = client.chat.completions.create(\n\
\x20\x20\x20\x20model=\"gpt-4-0613\",\n\
\x20\x20\x20\x20prompt_cache_key=\"mixed-new-v1\",\n\
\x20\x20\x20\x20max_completion_tokens=256,\n\
\x20\x20\x20\x20n=3,\n\
\x20\x20\x20\x20messages=[{{\"role\": \"user\", \"content\": \"new\"}}],\n\
)\n"
    );
    std::fs::write(src.join("mixed.py"), &mixed_updated).unwrap();
    std::fs::write(src.join("del_only.py"), "x = 1\n").unwrap();

    run_git(repo.path(), &["add", "."]);
    run_git(repo.path(), &["commit", "-m", "PR change"]);

    // 1. `--changed-only HEAD~1` reports ONLY the newly added lines in src/mixed.py.
    let out_changed = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([
            ".",
            "--changed-only",
            "HEAD~1",
            "--format",
            "json",
            "--fail-on",
            "critical",
        ])
        .output()
        .expect("run --changed-only");
    assert!(
        out_changed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_changed.stderr)
    );
    let changed_findings: Vec<Value> =
        serde_json::from_slice(&out_changed.stdout).expect("valid json findings");
    assert!(
        !changed_findings.is_empty(),
        "expected findings on added PR lines"
    );
    assert!(
        changed_findings
            .iter()
            .all(|f| f["file"].as_str().unwrap().ends_with("mixed.py")),
        "only mixed.py should appear: {changed_findings:?}"
    );
    assert!(
        changed_findings
            .iter()
            .all(|f| f["line"].as_u64().unwrap() >= 14),
        "pre-existing line 5 finding must be filtered out: {changed_findings:?}"
    );
    assert!(changed_findings
        .iter()
        .any(|f| f["rule_id"] == "output-n-greater-than-one"));

    // 2. `--changed-files-only HEAD~1` includes line 5 AND new lines in mixed.py,
    //    while still excluding untouched legacy.py.
    let out_files = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([
            ".",
            "--changed-files-only",
            "HEAD~1",
            "--format",
            "json",
            "--fail-on",
            "critical",
        ])
        .output()
        .expect("run --changed-files-only");
    assert!(out_files.status.success());
    let file_findings: Vec<Value> = serde_json::from_slice(&out_files.stdout).unwrap();
    assert!(
        file_findings
            .iter()
            .all(|f| !f["file"].as_str().unwrap().ends_with("legacy.py")),
        "untouched legacy.py must not appear: {file_findings:?}"
    );
    assert!(
        file_findings
            .iter()
            .any(|f| f["line"].as_u64().unwrap() <= 6 && f["rule_id"] == "model-deprecated"),
        "changed-files-only must keep pre-existing findings in touched mixed.py: {file_findings:?}"
    );

    // 3. `--changed-only HEAD~1 --fix-dry-run` patches ONLY the new call, leaving
    //    line 5 and legacy.py untouched.
    let out_dry = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([".", "--changed-only", "HEAD~1", "--fix-dry-run"])
        .output()
        .expect("run --changed-only --fix-dry-run");
    assert!(
        out_dry.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_dry.stderr)
    );
    let diff_preview = String::from_utf8_lossy(&out_dry.stdout);
    assert!(diff_preview.contains("mixed.py"), "{diff_preview}");
    assert!(!diff_preview.contains("legacy.py"), "{diff_preview}");
    assert!(diff_preview.contains("-    n=3,"), "{diff_preview}");
    assert!(diff_preview.contains("+    n=1,"), "{diff_preview}");
    // Original file on disk must be untouched by dry-run.
    assert_eq!(
        std::fs::read_to_string(src.join("mixed.py")).unwrap(),
        mixed_updated
    );

    // 4. `--changed-only HEAD~1 --fix` mutates ONLY the changed lines in mixed.py.
    let out_fix = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([".", "--changed-only", "HEAD~1", "--fix", "--fail-on", "low"])
        .output()
        .expect("run --changed-only --fix");
    assert!(
        out_fix.status.success(),
        "expected 0 remaining findings on changed lines; stderr: {}",
        String::from_utf8_lossy(&out_fix.stderr)
    );
    // legacy.py stays untouched; line 5 of mixed.py keeps legacy model; new call is fixed!
    assert_eq!(
        std::fs::read_to_string(src.join("legacy.py")).unwrap(),
        legacy_src
    );
    let fixed_mixed = std::fs::read_to_string(src.join("mixed.py")).unwrap();
    let lines: Vec<&str> = fixed_mixed.lines().collect();
    assert!(
        lines[4].contains("gpt-4-0613"),
        "untouched legacy line 5 must remain untouched:\n{fixed_mixed}"
    );
    assert!(fixed_mixed.contains("n=1,"), "{fixed_mixed}");

    // 5. `--staged` scans ONLY staged changes and composes with json/html/badge formats.
    let staged_py = r#"from openai import OpenAI
client = OpenAI()
r = client.chat.completions.create(
    model="gpt-4-0613",
    prompt_cache_key="staged-v1",
    max_completion_tokens=128,
    messages=[{"role": "user", "content": "hi"}],
)
"#;
    std::fs::write(src.join("staged_new.py"), staged_py).unwrap();
    std::fs::write(src.join("unstaged_only.py"), staged_py).unwrap();
    run_git(repo.path(), &["add", "src/staged_new.py"]);

    let out_staged = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([".", "--staged", "--format", "json", "--fail-on", "critical"])
        .output()
        .expect("run --staged");
    assert!(out_staged.status.success());
    let staged_findings: Vec<Value> = serde_json::from_slice(&out_staged.stdout).unwrap();
    assert!(
        !staged_findings.is_empty(),
        "expected findings from staged_new.py"
    );
    assert!(
        staged_findings
            .iter()
            .all(|f| f["file"].as_str().unwrap().ends_with("staged_new.py")),
        "unstaged_only.py and legacy.py must not appear in --staged: {staged_findings:?}"
    );

    // Output format composition check (`--staged --format html` & `--format badge`).
    let out_html = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([".", "--staged", "--format", "html", "--fail-on", "critical"])
        .output()
        .expect("run --staged --format html");
    assert!(out_html.status.success());
    let html_str = String::from_utf8_lossy(&out_html.stdout);
    assert!(html_str.starts_with("<!DOCTYPE html>"));
    assert!(html_str.contains("staged_new.py"));

    let out_badge = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([
            ".",
            "--staged",
            "--format",
            "badge",
            "--fail-on",
            "critical",
        ])
        .output()
        .expect("run --staged --format badge");
    assert!(out_badge.status.success());
    let badge_json: Value = serde_json::from_slice(&out_badge.stdout).unwrap();
    assert_eq!(badge_json["schemaVersion"], 1);
    assert_eq!(badge_json["label"], "tt-inspect");
}

#[test]
fn engine_scan_source_runs_in_memory_and_honors_inline_ignore() {
    let engine = default_engine();
    let src = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4-0613",
    prompt_cache_key="mem-v1",
    max_completion_tokens=128,
    messages=[{"role": "user", "content": "hi"}],
)
"#;
    let findings = engine.scan_source(src, Language::Python, "src/virtual_mem.py");
    assert!(
        findings.iter().any(|f| f.rule_id == "model-deprecated"),
        "expected model-deprecated in {findings:?}"
    );

    let suppressed_src = src.replace(
        "resp = client.chat.completions.create(",
        "resp = client.chat.completions.create(  # tt-inspect-ignore: model-deprecated",
    );
    let after = engine.scan_source(&suppressed_src, Language::Python, "src/virtual_mem.py");
    assert!(
        !after.iter().any(|f| f.rule_id == "model-deprecated"),
        "inline ignore must suppress model-deprecated: {after:?}"
    );
}
