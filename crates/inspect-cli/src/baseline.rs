//! Deterministic finding baseline / ratchet mode (`--write-baseline`, `--baseline`).
//!
//! Snapshots existing findings as content-anchored fingerprints
//! `(file, rule_id, line_hash)` in `.tokentrimmer/baseline.json` (schema v1) so
//! teams can adopt `tt-inspect` incrementally: pre-existing findings remain
//! suppressed even when line numbers shift, newly introduced findings fail CI,
//! and resolved findings are counted so teams can ratchet the baseline down.
//!
//! Zero extra Cargo dependencies — uses a deterministic 64-bit FNV-1a hash of
//! the trimmed source line at `finding.line`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;

use serde::{Deserialize, Serialize};
use tt_inspect_core::Finding;

/// Current baseline JSON schema version.
pub const BASELINE_SCHEMA_VERSION: u32 = 1;

/// Default baseline file path when `--write-baseline` is passed without a path.
pub const DEFAULT_BASELINE_PATH: &str = ".tokentrimmer/baseline.json";

const FNV1A_64_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_64_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Deterministic finding fingerprint anchored to slash-normalized relative file
/// path, rule ID, and the 16-hex-char FNV-1a 64-bit hash of the trimmed source
/// line.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Fingerprint {
    pub file: String,
    pub rule_id: String,
    pub line_hash: String,
}

/// One aggregated fingerprint entry stored in [`BaselineFile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineEntry {
    pub file: String,
    pub rule_id: String,
    pub line_hash: String,
    pub count: usize,
}

/// On-disk JSON schema v1 baseline snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineFile {
    pub schema_version: u32,
    pub entries: Vec<BaselineEntry>,
}

/// Result of applying a [`BaselineFile`] against a set of scanned [`Finding`]s.
#[derive(Debug, Clone)]
pub struct BaselineFilterResult {
    /// Findings not covered by the baseline (to be reported and gated).
    pub remaining: Vec<Finding>,
    /// Number of scanned findings matched and suppressed by baseline entries.
    pub suppressed_count: usize,
    /// Number of baseline entries no longer present in the scan (ratchet opportunities).
    pub resolved_count: usize,
}

/// Compute a deterministic 16-lowercase-hex-character FNV-1a 64-bit digest.
#[must_use]
pub fn fnv1a_64_hex(input: &str) -> String {
    let mut hash = FNV1A_64_OFFSET_BASIS;
    for &byte in input.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_64_PRIME);
    }
    format!("{hash:016x}")
}

/// Resolve the logical project root used to normalize baseline file paths.
///
/// Prefers the git repository root (`git rev-parse --show-toplevel`) derived
/// from `paths`, falling back to a single target directory (or parent of a
/// single target file) and finally the current working directory.
#[must_use]
pub fn resolve_baseline_root(paths: &[PathBuf]) -> PathBuf {
    let hint = find_dir_hint(paths);
    if let Some(git_root) = git_repo_root(&hint) {
        return git_root;
    }
    if paths.len() == 1 {
        let p = &paths[0];
        if p.is_dir() {
            return std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        }
        if let Some(parent) = p.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            return std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    std::fs::canonicalize(&cwd).unwrap_or(cwd)
}

fn find_dir_hint(paths: &[PathBuf]) -> PathBuf {
    for p in paths {
        if p.is_dir() {
            return p.clone();
        }
        if p.is_file() {
            if let Some(parent) = p.parent().filter(|parent| !parent.as_os_str().is_empty()) {
                return parent.to_path_buf();
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn git_repo_root(hint: &Path) -> Option<PathBuf> {
    let out = ProcCommand::new("git")
        .arg("-C")
        .arg(hint)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let root = PathBuf::from(&raw);
    Some(std::fs::canonicalize(&root).unwrap_or(root))
}

fn slash_normalize_rel(raw: &str) -> String {
    let mut s = raw.replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    s
}

fn normalize_finding_file(file: &str, root: &Path, canonical_root: Option<&Path>) -> String {
    let path = Path::new(file);
    if let Ok(rel) = path.strip_prefix(root) {
        return slash_normalize_rel(&rel.to_string_lossy());
    }

    if let Some(canon_root) = canonical_root {
        let candidate_canon = if path.is_absolute() {
            std::fs::canonicalize(path).ok()
        } else {
            std::fs::canonicalize(path)
                .ok()
                .or_else(|| std::fs::canonicalize(root.join(path)).ok())
        };
        if let Some(canon_file) = candidate_canon {
            if let Ok(rel) = canon_file.strip_prefix(canon_root) {
                return slash_normalize_rel(&rel.to_string_lossy());
            }
        }
    }

    slash_normalize_rel(file)
}

fn load_lines_cached<'a>(
    cache: &'a mut HashMap<String, Option<Vec<String>>>,
    finding_file: &str,
    normalized_rel: &str,
    root: &Path,
) -> Option<&'a [String]> {
    if !cache.contains_key(finding_file) {
        let direct = Path::new(finding_file);
        let content = std::fs::read_to_string(direct)
            .or_else(|_| std::fs::read_to_string(root.join(normalized_rel)))
            .or_else(|_| std::fs::read_to_string(root.join(direct)))
            .ok();
        let lines = content.map(|text| {
            text.split('\n')
                .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
                .collect()
        });
        cache.insert(finding_file.to_string(), lines);
    }
    cache.get(finding_file).and_then(|opt| opt.as_deref())
}

fn fingerprint_finding(
    finding: &Finding,
    root: &Path,
    canonical_root: Option<&Path>,
    line_cache: &mut HashMap<String, Option<Vec<String>>>,
) -> Fingerprint {
    let file = normalize_finding_file(&finding.file, root, canonical_root);
    let line_hash = load_lines_cached(line_cache, &finding.file, &file, root)
        .and_then(|lines| {
            let idx = finding.line.checked_sub(1)? as usize;
            lines.get(idx).map(|line| fnv1a_64_hex(line.trim()))
        })
        .unwrap_or_default();

    Fingerprint {
        file,
        rule_id: finding.rule_id.clone(),
        line_hash,
    }
}

/// Build a deterministic schema v1 [`BaselineFile`] snapshot from `findings`.
#[must_use]
pub fn build_baseline(findings: &[Finding], root: &Path) -> BaselineFile {
    let canonical_root = std::fs::canonicalize(root).ok();
    let mut line_cache: HashMap<String, Option<Vec<String>>> = HashMap::new();
    let mut counts: BTreeMap<Fingerprint, usize> = BTreeMap::new();

    for finding in findings {
        let fp = fingerprint_finding(finding, root, canonical_root.as_deref(), &mut line_cache);
        *counts.entry(fp).or_insert(0) += 1;
    }

    let entries = counts
        .into_iter()
        .map(|(fp, count)| BaselineEntry {
            file: fp.file,
            rule_id: fp.rule_id,
            line_hash: fp.line_hash,
            count,
        })
        .collect();

    BaselineFile {
        schema_version: BASELINE_SCHEMA_VERSION,
        entries,
    }
}

/// Serialize and write a [`BaselineFile`] as pretty-printed JSON with a
/// trailing newline, creating parent directories if needed.
pub fn write_baseline(path: &Path, baseline: &BaselineFile) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| {
            anyhow::anyhow!(
                "failed to create baseline directory {}: {e}",
                parent.display()
            )
        })?;
    }
    let mut json = serde_json::to_string_pretty(baseline)
        .map_err(|e| anyhow::anyhow!("failed to serialize baseline JSON: {e}"))?;
    json.push('\n');
    std::fs::write(path, json)
        .map_err(|e| anyhow::anyhow!("failed to write baseline file {}: {e}", path.display()))?;
    Ok(())
}

/// Load and validate a [`BaselineFile`] fail-closed.
///
/// Errors if the file is missing, unreadable, invalid JSON, or has a
/// `schema_version` other than `1`.
pub fn load_baseline(path: &Path) -> anyhow::Result<BaselineFile> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("failed to read baseline file {}: {e}", path.display()))?;
    let parsed: BaselineFile = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("failed to parse baseline file {}: {e}", path.display()))?;
    if parsed.schema_version != BASELINE_SCHEMA_VERSION {
        anyhow::bail!(
            "unsupported baseline schema_version {} in {} (expected {})",
            parsed.schema_version,
            path.display(),
            BASELINE_SCHEMA_VERSION
        );
    }
    Ok(parsed)
}

/// Filter `findings` against `baseline` using multiset decrement so duplicate
/// identical lines and shifted line numbers suppress accurately while tracking
/// resolved baseline entries.
#[must_use]
pub fn apply_baseline(
    findings: Vec<Finding>,
    baseline: &BaselineFile,
    root: &Path,
) -> BaselineFilterResult {
    let canonical_root = std::fs::canonicalize(root).ok();
    let mut line_cache: HashMap<String, Option<Vec<String>>> = HashMap::new();
    let mut budget: BTreeMap<Fingerprint, usize> = BTreeMap::new();

    for entry in &baseline.entries {
        if entry.count == 0 {
            continue;
        }
        let fp = Fingerprint {
            file: slash_normalize_rel(&entry.file),
            rule_id: entry.rule_id.clone(),
            line_hash: entry.line_hash.clone(),
        };
        *budget.entry(fp).or_insert(0) += entry.count;
    }

    let mut remaining = Vec::new();
    let mut suppressed_count = 0usize;

    for finding in findings {
        let fp = fingerprint_finding(&finding, root, canonical_root.as_deref(), &mut line_cache);
        if let Some(avail) = budget.get_mut(&fp) {
            if *avail > 0 {
                *avail -= 1;
                suppressed_count += 1;
                continue;
            }
        }
        remaining.push(finding);
    }

    let resolved_count: usize = budget.values().sum();

    BaselineFilterResult {
        remaining,
        suppressed_count,
        resolved_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tt_inspect_core::Severity;

    fn mk_finding(file: &Path, line: u32, rule_id: &str) -> Finding {
        Finding {
            rule_id: rule_id.to_string(),
            severity: Severity::High,
            file: file.to_string_lossy().into_owned(),
            line,
            message: format!("finding from {rule_id}"),
            confidence: 0.9,
            fix_hint: None,
        }
    }

    #[test]
    fn fnv1a_64_hex_matches_known_vectors_and_width() {
        assert_eq!(fnv1a_64_hex(""), "cbf29ce484222325");
        assert_eq!(fnv1a_64_hex("foobar"), "85944171f73967e8");
        let h = fnv1a_64_hex("model=\"gpt-4-0613\"");
        assert_eq!(h.len(), 16);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn build_write_load_roundtrip_is_sorted_and_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let a = src.join("a.py");
        let b = src.join("b.py");
        std::fs::write(&a, "line1\n  model = 'gpt-4-0613'\n").unwrap();
        std::fs::write(&b, "n = 3\n").unwrap();

        // Feed findings in unsorted order; baseline must sort by (file, rule_id, line_hash).
        let findings = vec![
            mk_finding(&b, 1, "output-n-greater-than-one"),
            mk_finding(&a, 2, "model-deprecated"),
        ];
        let snapshot = build_baseline(&findings, dir.path());
        assert_eq!(snapshot.schema_version, 1);
        assert_eq!(snapshot.entries.len(), 2);
        assert_eq!(snapshot.entries[0].file, "src/a.py");
        assert_eq!(snapshot.entries[0].rule_id, "model-deprecated");
        assert_eq!(
            snapshot.entries[0].line_hash,
            fnv1a_64_hex("model = 'gpt-4-0613'")
        );
        assert_eq!(snapshot.entries[0].count, 1);
        assert_eq!(snapshot.entries[1].file, "src/b.py");

        let out_path = dir.path().join(".tokentrimmer/baseline.json");
        write_baseline(&out_path, &snapshot).unwrap();
        let raw = std::fs::read_to_string(&out_path).unwrap();
        assert!(raw.ends_with('\n'));

        let loaded = load_baseline(&out_path).unwrap();
        assert_eq!(loaded, snapshot);

        // Fail-closed: missing file.
        assert!(load_baseline(&dir.path().join("missing.json")).is_err());

        // Fail-closed: invalid JSON.
        let bad_json = dir.path().join("bad.json");
        std::fs::write(&bad_json, "{not json").unwrap();
        assert!(load_baseline(&bad_json).is_err());

        // Fail-closed: unsupported schema_version.
        let bad_ver = dir.path().join("v2.json");
        std::fs::write(&bad_ver, r#"{"schema_version": 2, "entries": []}"#).unwrap();
        assert!(load_baseline(&bad_ver).is_err());
    }

    #[test]
    fn apply_baseline_handles_line_shifts_duplicates_new_findings_and_resolutions() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app.py");
        std::fs::write(&app, "model='gpt-4-0613'\nmodel='gpt-4-0613'\nn=4\n").unwrap();

        let initial = vec![
            mk_finding(&app, 1, "model-deprecated"),
            mk_finding(&app, 2, "model-deprecated"),
            mk_finding(&app, 3, "output-n-greater-than-one"),
        ];
        let baseline = build_baseline(&initial, dir.path());
        assert_eq!(baseline.entries.len(), 2);
        assert_eq!(baseline.entries[0].count, 2);
        assert_eq!(baseline.entries[1].count, 1);

        // Shift lines down by 2, fix `n=4` (resolved!), keep 2 identical deprecated lines,
        // and add a 3rd identical deprecated line + a distinct new finding.
        std::fs::write(
            &app,
            "# header\n# comment\nmodel='gpt-4-0613'\nmodel='gpt-4-0613'\nmodel='gpt-4-0613'\nmodel='gpt-3.5-turbo'\n",
        )
        .unwrap();

        let current = vec![
            mk_finding(&app, 3, "model-deprecated"),
            mk_finding(&app, 4, "model-deprecated"),
            mk_finding(&app, 5, "model-deprecated"),
            mk_finding(&app, 6, "model-deprecated"),
        ];
        let res = apply_baseline(current, &baseline, dir.path());
        assert_eq!(res.suppressed_count, 2, "2 duplicate lines suppressed");
        assert_eq!(res.resolved_count, 1, "fixed n=4 counts as 1 resolved");
        assert_eq!(
            res.remaining.len(),
            2,
            "3rd duplicate + distinct line remain"
        );
        assert_eq!(res.remaining[0].line, 5);
        assert_eq!(res.remaining[1].line, 6);
    }

    #[test]
    fn unavailable_source_line_falls_back_to_empty_line_hash() {
        let dir = tempfile::tempdir().unwrap();
        let ghost = PathBuf::from("virtual/nonexistent.py");
        let f = mk_finding(&ghost, 99, "some-rule");
        let baseline = build_baseline(std::slice::from_ref(&f), dir.path());
        assert_eq!(baseline.entries[0].line_hash, "");

        let res = apply_baseline(vec![f], &baseline, dir.path());
        assert_eq!(res.suppressed_count, 1);
        assert_eq!(res.resolved_count, 0);
        assert!(res.remaining.is_empty());
    }
}
