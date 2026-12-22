//! End-to-end smoke test for `tt inspect --fix` and `tt inspect --fix-dry-run`.

use std::process::{Command, Stdio};

fn run_tt(home: &std::path::Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_tt"))
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("TT_API_KEY")
        .env_remove("TT_API_BASE")
        .stdin(Stdio::null())
        .output()
        .expect("spawn tt binary");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn tt_inspect_fix_dry_run_and_fix_apply_end_to_end() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let file = src.join("triage.py");
    let original = r#"from openai import OpenAI

client = OpenAI()
resp = client.chat.completions.create(
    model="gpt-5.4",
    max_tokens=256,
    n=4,
    tools=list(tool_registry.values()),
    messages=[{"role": "user", "content": "triage"}],
)
"#;
    std::fs::write(&file, original).unwrap();

    // Dry-run emits unified diff without modifying disk.
    let (ok_dry, stdout_dry, stderr_dry) = run_tt(
        home.path(),
        &[
            "inspect",
            src.to_str().unwrap(),
            "--experimental",
            "--fix-dry-run",
        ],
    );
    assert!(ok_dry, "tt inspect --fix-dry-run failed:\n{stderr_dry}");
    assert!(stdout_dry.contains("prompt_cache_key=\"triage-v1\""));
    assert!(stdout_dry.contains("-    n=4,"));
    assert!(stdout_dry.contains("+    n=1,"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), original);

    // Apply fixes in place and exit 0 with 0 remaining findings.
    let (ok_fix, _stdout_fix, stderr_fix) = run_tt(
        home.path(),
        &[
            "inspect",
            src.to_str().unwrap(),
            "--experimental",
            "--fix",
            "--fail-on",
            "low",
        ],
    );
    assert!(ok_fix, "tt inspect --fix failed:\n{stderr_fix}");
    let updated = std::fs::read_to_string(&file).unwrap();
    assert!(updated.contains("prompt_cache_key=\"triage-v1\""));
    assert!(updated.contains("n=1,"));
    assert!(updated.contains("sorted(tool_registry.values()"));
}
