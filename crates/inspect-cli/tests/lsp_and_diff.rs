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

fn turn_on_experimental_rules(root: &Path) {
    std::fs::create_dir_all(root.join(".tokentrimmer")).unwrap();
    std::fs::write(
        root.join(".tokentrimmer/inspect.toml"),
        "experimental = true\n",
    )
    .unwrap();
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
    turn_on_experimental_rules(ws.path());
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
    assert_eq!(init_resp["result"]["capabilities"]["hoverProvider"], true);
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
        let rule_code = d["code"].as_str().expect("diagnostic code string");
        assert_eq!(
            d["codeDescription"]["href"].as_str(),
            Some(format!("https://tokentrimmer.com/inspect/{rule_code}").as_str())
        );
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
    let preferred_quickfixes: Vec<&Value> = quickfixes
        .iter()
        .copied()
        .filter(|a| a["isPreferred"] == true)
        .collect();
    let suppress_quickfixes: Vec<&Value> = quickfixes
        .iter()
        .copied()
        .filter(|a| a["isPreferred"] == false)
        .collect();
    assert!(
        preferred_quickfixes.len() >= 3,
        "expected >= 3 preferred quickfix actions, got {}",
        preferred_quickfixes.len()
    );
    assert_eq!(
        suppress_quickfixes.len(),
        diags.len(),
        "every diagnostic must also emit a secondary tt-inspect-ignore suppress action"
    );
    for qf in &quickfixes {
        let edits = qf["edit"]["changes"][&uri].as_array().unwrap();
        assert!(!edits.is_empty());
    }
    for sqf in &suppress_quickfixes {
        assert!(sqf["title"]
            .as_str()
            .is_some_and(|t| t.contains("tt-inspect-ignore")));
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
    // The call passes tools, so moving to a current model is not a plain rename.
    assert!(fixed_py.contains("gpt-4-0613"), "{fixed_py}");
    let fixed_py = fixed_py.replace("gpt-4-0613", "gpt-5.6-sol");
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
    turn_on_experimental_rules(ws.path());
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
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "rootUri": path_to_file_uri(ws.path()) }
        }),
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
    turn_on_experimental_rules(repo.path());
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

#[test]
fn lsp_hover_and_inline_ignore_code_actions_work_end_to_end() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("package.json"), "{\"name\":\"demo\"}\n").unwrap();
    std::fs::write(
        ws.path().join("pyproject.toml"),
        "[project]\nname = \"demo\"\n",
    )
    .unwrap();
    std::fs::write(ws.path().join("AGENTS.md"), "# Agent rules\n").unwrap();
    turn_on_experimental_rules(ws.path());
    let py_path = ws.path().join("loop_agent.py");
    std::fs::write(&py_path, "").unwrap();
    let py_uri = path_to_file_uri(&py_path);

    let ts_path = ws.path().join("app.ts");
    std::fs::write(&ts_path, "").unwrap();
    let ts_uri = path_to_file_uri(&ts_path);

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
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "rootUri": path_to_file_uri(ws.path()) }
        }),
    )
    .unwrap();
    let init_resp = read_message(&mut reader).unwrap().unwrap();
    assert_eq!(init_resp["result"]["capabilities"]["hoverProvider"], true);

    // Python file with:
    // - Line 0: import anthropic
    // - Line 1: clean comment line with NO findings and NO catalog models -> hover returns null
    // - Line 2: clean constant with current catalog model `claude-sonnet-4-6` (0 findings!)
    // - Line 3: deprecated catalog model `gpt-4o` (deprecated in pricing catalog)
    // - Line 6: non-autofixable `while True:` with trailing comment -> forces insert-above ignore!
    let py_src = "\
import anthropic
# clean comment line with no findings or models
PRIMARY_MODEL = \"claude-sonnet-4-6\"
LEGACY_MODEL = \"gpt-4o\"
client = anthropic.Anthropic()

def agent_loop():
    while True:  # existing comment forces insert-above
        resp = client.messages.create(
            model=\"claude-sonnet-4-6\",
            max_tokens=512,
            messages=[{\"role\": \"user\", \"content\": \"tick\"}],
        )
        execute_tool(resp)
";

    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": py_uri,
                    "languageId": "python",
                    "version": 1,
                    "text": py_src
                }
            }
        }),
    )
    .unwrap();
    let pub_diag = read_message(&mut reader).unwrap().unwrap();
    let diags = pub_diag["params"]["diagnostics"].as_array().unwrap();
    let loop_diag = diags
        .iter()
        .find(|d| d["code"] == "agent-runaway-loop-tripwire")
        .expect("expected non-autofixable agent-runaway-loop-tripwire diagnostic");
    assert_eq!(
        loop_diag["codeDescription"]["href"],
        "https://tokentrimmer.com/inspect/agent-runaway-loop-tripwire"
    );
    let loop_line = loop_diag["range"]["start"]["line"].as_u64().unwrap();

    // 1. Hover on line 1 (no findings, no catalog models) -> null.
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": py_uri },
                "position": { "line": 1, "character": 2 }
            }
        }),
    )
    .unwrap();
    let empty_hover = read_message(&mut reader).unwrap().unwrap();
    assert_eq!(empty_hover["id"], 10);
    assert!(empty_hover["result"].is_null());

    // 2. Hover on clean line 2 (`PRIMARY_MODEL = "claude-sonnet-4-6"`, zero findings!) -> pricing card.
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": py_uri },
                "position": { "line": 2, "character": 20 }
            }
        }),
    )
    .unwrap();
    let model_hover = read_message(&mut reader).unwrap().unwrap();
    let model_md = model_hover["result"]["contents"]["value"].as_str().unwrap();
    assert_eq!(model_hover["result"]["contents"]["kind"], "markdown");
    assert!(model_md.contains("claude-sonnet-4-6"), "{model_md}");
    assert!(model_md.contains("$3.00/1M"), "{model_md}");
    assert!(model_md.contains("$0.30/1M"), "{model_md}");
    assert!(model_md.contains("$3.75/1M"), "{model_md}");
    assert!(model_md.contains("$15.00/1M"), "{model_md}");
    assert!(model_md.contains("2,048 tokens"), "{model_md}");
    assert!(model_md.contains("5m: 2 turns"), "{model_md}");
    assert!(model_md.contains("1h: 3 turns"), "{model_md}");
    assert!(model_md.contains("Verified:"), "{model_md}");

    // 3. Hover on deprecated catalog model line 3 (`gpt-4o`) -> shows Deprecated warning.
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": py_uri },
                "position": { "line": 3, "character": 18 }
            }
        }),
    )
    .unwrap();
    let dep_hover = read_message(&mut reader).unwrap().unwrap();
    let dep_md = dep_hover["result"]["contents"]["value"].as_str().unwrap();
    assert!(dep_md.contains("gpt-4o"), "{dep_md}");
    assert!(dep_md.contains("Deprecated"), "{dep_md}");

    // 4. Hover on finding line (`agent-runaway-loop-tripwire`) -> rule info + docs link.
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": py_uri },
                "position": { "line": loop_line, "character": 4 }
            }
        }),
    )
    .unwrap();
    let finding_hover = read_message(&mut reader).unwrap().unwrap();
    let finding_md = finding_hover["result"]["contents"]["value"]
        .as_str()
        .unwrap();
    assert!(
        finding_md.contains("agent-runaway-loop-tripwire"),
        "{finding_md}"
    );
    assert!(
        finding_md.contains(
            "[Rule docs ↗](https://tokentrimmer.com/inspect/agent-runaway-loop-tripwire)"
        ),
        "{finding_md}"
    );
    assert!(finding_md.contains("Auto-fix:"), "{finding_md}");

    // 5. CodeAction on non-autofixable finding line (with existing trailing `#` comment) ->
    //    emits non-preferred suppress quickfix that inserts `# tt-inspect-ignore` ABOVE matching indent!
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": py_uri },
                "range": {
                    "start": { "line": loop_line, "character": 0 },
                    "end": { "line": loop_line, "character": 20 }
                },
                "context": { "only": ["quickfix"] }
            }
        }),
    )
    .unwrap();
    let action_resp = read_message(&mut reader).unwrap().unwrap();
    let actions = action_resp["result"].as_array().unwrap();
    let suppress_action = actions
        .iter()
        .find(|a| {
            a["title"] == "TokenTrimmer: Suppress agent-runaway-loop-tripwire on this line (tt-inspect-ignore)"
        })
        .expect("expected suppress code action on non-autofixable finding");
    assert_eq!(suppress_action["kind"], "quickfix");
    assert_eq!(suppress_action["isPreferred"], false);

    let suppress_edits = suppress_action["edit"]["changes"][&py_uri]
        .as_array()
        .unwrap();
    let suppressed_py = apply_lsp_edits(py_src, suppress_edits);
    assert!(
        suppressed_py.contains("    # tt-inspect-ignore: agent-runaway-loop-tripwire\n    while True:  # existing comment"),
        "expected indented comment-only line inserted above:\n{suppressed_py}"
    );

    // Send didChange with suppressed Python source -> diagnostic disappears!
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": py_uri, "version": 2 },
                "contentChanges": [{ "text": suppressed_py }]
            }
        }),
    )
    .unwrap();
    let after_py = read_message(&mut reader).unwrap().unwrap();
    let remaining_codes: Vec<&str> = after_py["params"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert!(
        !remaining_codes.contains(&"agent-runaway-loop-tripwire"),
        "suppress edit must eliminate agent-runaway-loop-tripwire; remaining: {remaining_codes:?}"
    );

    // 6. TypeScript inline suppress quickfix (no trailing comment -> appends `  // tt-inspect-ignore: ...`).
    let ts_src = "import OpenAI from \"openai\";\nconst c = new OpenAI();\nconst r = await c.chat.completions.create({\n  model: \"gpt-4-0613\",\n  prompt_cache_key: \"ts-v1\",\n  max_completion_tokens: 128,\n  messages: [{ role: \"user\", content: \"hi\" }],\n});\n";
    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": ts_uri,
                    "languageId": "typescript",
                    "version": 1,
                    "text": ts_src
                }
            }
        }),
    )
    .unwrap();
    let ts_diag_msg = read_message(&mut reader).unwrap().unwrap();
    let ts_diags = ts_diag_msg["params"]["diagnostics"].as_array().unwrap();
    let ts_dep = ts_diags
        .iter()
        .find(|d| d["code"] == "model-deprecated")
        .expect("expected TS model-deprecated");
    let ts_line = ts_dep["range"]["start"]["line"].as_u64().unwrap();

    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": ts_uri },
                "range": {
                    "start": { "line": ts_line, "character": 0 },
                    "end": { "line": ts_line, "character": 30 }
                },
                "context": { "only": ["quickfix"] }
            }
        }),
    )
    .unwrap();
    let ts_actions_resp = read_message(&mut reader).unwrap().unwrap();
    let ts_suppress = ts_actions_resp["result"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| {
            a["isPreferred"] == false
                && a["title"]
                    .as_str()
                    .is_some_and(|t| t.contains("model-deprecated"))
        })
        .expect("expected TS suppress action");
    let ts_suppressed = apply_lsp_edits(
        ts_src,
        ts_suppress["edit"]["changes"][&ts_uri].as_array().unwrap(),
    );
    assert!(
        ts_suppressed.contains("  // tt-inspect-ignore: model-deprecated\n"),
        "expected inline TS comment:\n{ts_suppressed}"
    );

    write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": ts_uri, "version": 2 },
                "contentChanges": [{ "text": ts_suppressed }]
            }
        }),
    )
    .unwrap();
    let ts_after = read_message(&mut reader).unwrap().unwrap();
    assert_eq!(
        ts_after["params"]["diagnostics"].as_array().unwrap().len(),
        0,
        "TS inline suppress edit must eliminate diagnostic: {}",
        ts_after["params"]["diagnostics"]
    );

    write_message(
        &mut writer,
        &json!({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": null}),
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
fn cli_baseline_ratchet_mode_and_multi_turn_cost_diff_end_to_end() {
    let repo = init_temp_git_repo();
    turn_on_experimental_rules(repo.path());
    let src = repo.path().join("src");
    std::fs::create_dir_all(&src).unwrap();

    let app_py = src.join("app.py");
    let v1 = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4-0613",
    prompt_cache_key="v1",
    max_completion_tokens=256,
    n=3,
    messages=[{"role": "user", "content": "hi"}],
)
"#;
    std::fs::write(&app_py, v1).unwrap();
    run_git(repo.path(), &["add", "."]);
    run_git(repo.path(), &["commit", "-m", "initial"]);

    // 1. --write-baseline writes .tokentrimmer/baseline.json and exits 0 even with High findings.
    let write_out = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([".", "--write-baseline"])
        .output()
        .expect("run --write-baseline");
    assert!(
        write_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&write_out.stderr)
    );
    let baseline_path = repo.path().join(".tokentrimmer/baseline.json");
    assert!(baseline_path.is_file());
    let base_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&baseline_path).unwrap()).unwrap();
    assert_eq!(base_json["schema_version"], 1);
    assert!(!base_json["entries"].as_array().unwrap().is_empty());

    // 2. Shift lines down by inserting header comments -> --baseline still suppresses everything & exits 0!
    let v2 = format!("# shifted 1\n# shifted 2\n{v1}");
    std::fs::write(&app_py, &v2).unwrap();
    let check_shifted = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([
            ".",
            "--baseline",
            ".tokentrimmer/baseline.json",
            "--format",
            "json",
            "--fail-on",
            "low",
        ])
        .output()
        .expect("run --baseline after line shift");
    assert!(
        check_shifted.status.success(),
        "baselined shifted lines should exit 0; stderr: {}",
        String::from_utf8_lossy(&check_shifted.stderr)
    );
    let shifted_remaining: Vec<Value> = serde_json::from_slice(&check_shifted.stdout).unwrap();
    assert!(shifted_remaining.is_empty());
    let shifted_stderr = String::from_utf8_lossy(&check_shifted.stderr);
    assert!(
        shifted_stderr.contains("baseline:") && shifted_stderr.contains("suppressed"),
        "expected baseline summary on stderr: {shifted_stderr}"
    );

    // 3. Fix `n=3` -> `n=1` in app.py (resolved!) and add a NEW Medium finding (`n=5`) in a new file
    //    -> fails under `--fail-on medium` AND reports 1 resolved on stderr.
    let v3 = r#"from openai import OpenAI
client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-4-0613",
    prompt_cache_key="v1",
    max_completion_tokens=256,
    n=1,
    messages=[{"role": "user", "content": "hi"}],
)
"#;
    std::fs::write(&app_py, v3).unwrap();
    let new_py = src.join("new_call.py");
    let new_call = r#"from openai import OpenAI
client = OpenAI()
resp2 = client.chat.completions.create(
    model="claude-sonnet-4-6",
    prompt_cache_key="v2",
    max_completion_tokens=256,
    n=5,
    messages=[{"role": "user", "content": "new"}],
)
"#;
    std::fs::write(&new_py, new_call).unwrap();
    // Stage new_py so `git diff HEAD` sees it for the cost-diff check below too.
    run_git(repo.path(), &["add", "src/new_call.py"]);
    let check_new = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([
            ".",
            "--baseline",
            ".tokentrimmer/baseline.json",
            "--format",
            "json",
            "--fail-on",
            "medium",
        ])
        .output()
        .expect("run --baseline with new finding");
    assert!(
        !check_new.status.success(),
        "new Medium finding must fail under --fail-on medium even with --baseline"
    );
    let new_remaining: Vec<Value> = serde_json::from_slice(&check_new.stdout).unwrap();
    assert!(new_remaining
        .iter()
        .any(|f| f["rule_id"] == "output-n-greater-than-one"));
    let new_stderr = String::from_utf8_lossy(&check_new.stderr);
    assert!(
        new_stderr.contains("1 resolved (run --write-baseline to ratchet)"),
        "expected resolved ratchet notice: {new_stderr}"
    );

    // 4. Fail-closed on missing or bad baseline file.
    let bad_base = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([".", "--baseline", "does-not-exist.json"])
        .output()
        .expect("run --baseline missing");
    assert!(!bad_base.status.success());

    // 5. Multi-turn cache-aware --cost-diff via CLI flags (Markdown + JSON).
    let cd_md = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([
            ".",
            "--cost-diff",
            "--base",
            "HEAD",
            "--input-tokens",
            "10000",
            "--output-tokens",
            "1000",
            "--turns",
            "10",
            "--cache-hit-rate",
            "0.8",
        ])
        .output()
        .expect("run multi-turn --cost-diff");
    assert!(
        cd_md.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cd_md.stderr)
    );
    let cd_md_str = String::from_utf8_lossy(&cd_md.stdout);
    assert!(cd_md_str.contains("Projected cost increase"), "{cd_md_str}");
    assert!(cd_md_str.contains("$/session (cached)"), "{cd_md_str}");
    assert!(
        cd_md_str.contains("10 turns · 80% cached input"),
        "{cd_md_str}"
    );

    let cd_json = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args([
            ".",
            "--cost-diff",
            "--base",
            "HEAD",
            "--input-tokens",
            "10000",
            "--output-tokens",
            "1000",
            "--turns",
            "10",
            "--cache-hit-rate",
            "0.8",
            "--format",
            "json",
        ])
        .output()
        .expect("run multi-turn --cost-diff json");
    assert!(cd_json.status.success());
    let cd_val: Value = serde_json::from_slice(&cd_json.stdout).unwrap();
    let sonnet = cd_val["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["model"] == "claude-sonnet-4-6")
        .expect("claude-sonnet-4-6 in cost-diff JSON");
    assert!(
        sonnet["projected_session_cached_usd"].as_f64().unwrap()
            < sonnet["projected_session_uncached_usd"].as_f64().unwrap()
    );
    assert!(cd_val["net_projected_cached_usd"].as_f64().unwrap() > 0.0);

    // 6. `tt-inspect init --vscode` with `.gitlab-ci.yml` prints LSP guidance and GitLab tip.
    std::fs::write(repo.path().join(".gitlab-ci.yml"), "stages:\n  - test\n").unwrap();
    let init_out = Command::new(tt_inspect_bin())
        .current_dir(repo.path())
        .args(["init", "--vscode"])
        .output()
        .expect("run tt-inspect init --vscode");
    assert!(
        init_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let init_stdout = String::from_utf8_lossy(&init_out.stdout);
    assert!(init_stdout.contains(".vscode/tasks.json"), "{init_stdout}");
    assert!(init_stdout.contains("tt-inspect lsp"), "{init_stdout}");
    assert!(init_stdout.contains(".gitlab-ci.yml"), "{init_stdout}");
    assert!(repo.path().join(".vscode/tasks.json").is_file());
}
