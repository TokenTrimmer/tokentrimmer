//! What a scan covers by default, and how to widen it.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

const CODE: &str = r#"from openai import OpenAI
client = OpenAI()
client.chat.completions.create(
    model="gpt-4-0613",
    n=3,
    messages=[{"role": "user", "content": "hi"}],
)
"#;

/// Runs `tt-inspect <args>` in `dir` and returns `rule@file` for each finding.
fn scan(dir: &Path, args: &[&str]) -> BTreeSet<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_tt-inspect"))
        .current_dir(dir)
        .args(args)
        .args(["--format", "json", "--fail-on", "none"])
        .output()
        .expect("run tt-inspect");
    let findings: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    findings
        .iter()
        .map(|f| {
            let file = f["file"].as_str().unwrap().trim_start_matches("./");
            format!("{}@{file}", f["rule_id"].as_str().unwrap())
        })
        .collect()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for file in ["src/app.py", "tests/test_app.py", "src/types.test-d.py"] {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, CODE).unwrap();
    }
    dir
}

#[test]
fn a_plain_scan_runs_default_rules_and_skips_tests() {
    let dir = project();
    assert_eq!(
        scan(dir.path(), &["."]),
        set(&["model-deprecated@src/app.py"])
    );
}

#[test]
fn experimental_rules_run_when_asked_for() {
    let dir = project();
    let all = scan(dir.path(), &[".", "--experimental"]);
    assert!(all.contains("model-deprecated@src/app.py"));
    assert!(all.contains("output-n-greater-than-one@src/app.py"));

    assert_eq!(
        scan(dir.path(), &[".", "--only", "output-n-greater-than-one"]),
        set(&["output-n-greater-than-one@src/app.py"]),
        "naming a rule is enough to run it"
    );
}

#[test]
fn test_files_are_scanned_when_asked_for() {
    let dir = project();
    let everything = set(&[
        "model-deprecated@src/app.py",
        "model-deprecated@src/types.test-d.py",
        "model-deprecated@tests/test_app.py",
    ]);
    assert_eq!(scan(dir.path(), &[".", "--include-tests"]), everything);
    assert_eq!(
        scan(dir.path(), &["tests"]),
        set(&["model-deprecated@tests/test_app.py"]),
        "naming a test folder is enough to scan it"
    );
}

#[test]
fn inspect_toml_can_widen_the_scan() {
    let dir = project();
    std::fs::create_dir_all(dir.path().join(".tokentrimmer")).unwrap();
    std::fs::write(
        dir.path().join(".tokentrimmer/inspect.toml"),
        "experimental = true\ninclude_tests = true\n",
    )
    .unwrap();
    let found = scan(dir.path(), &["."]);
    assert!(found.contains("output-n-greater-than-one@src/app.py"));
    assert!(found.contains("model-deprecated@tests/test_app.py"));
}
