//! Persistent repository configuration (`.tokentrimmer/inspect.toml`).
//!
//! Auto-discovered by walking up from the scan target (or LSP workspace root)
//! to the repository root, overrideable via `--config <PATH>`, and disableable
//! via `--no-config`.
//!
//! Validation is strictly **fail-closed**: invalid TOML, unknown fields,
//! invalid `fail_on` thresholds, `default_max_tokens = 0`, blank paths, or
//! unknown Tier-1 rule IDs (checked via [`RuleFilter::new`]) always produce an
//! explicit error instead of silently falling back to defaults.

use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use tt_inspect_core::{Finding, Severity};
use tt_inspect_rules_tier1::catalog::RuleFilter;

use crate::budgets::glob_matches;

/// Default repository-relative path for the Inspect config file.
pub const DEFAULT_CONFIG_REL_PATH: &str = ".tokentrimmer/inspect.toml";

/// Default severity threshold when neither `--fail-on` nor `inspect.toml`
/// specifies one.
pub const DEFAULT_FAIL_ON: &str = "high";

/// Parsed `--fail-on` / `inspect.toml` failure threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailOn {
    /// Never fail the process based on finding severity.
    None,
    /// Fail when any finding has `severity >= min`.
    Severity(Severity),
}

impl FailOn {
    /// Parse `critical | high | medium | low | none` (case-insensitive).
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "low" => Ok(Self::Severity(Severity::Low)),
            "medium" => Ok(Self::Severity(Severity::Medium)),
            "high" => Ok(Self::Severity(Severity::High)),
            "critical" => Ok(Self::Severity(Severity::Critical)),
            other => anyhow::bail!(
                "invalid fail_on value '{other}' (expected one of: critical, high, medium, low, none)"
            ),
        }
    }

    /// Returns `true` when a finding of `severity` should fail the process.
    #[must_use]
    pub fn triggers(self, severity: Severity) -> bool {
        match self {
            Self::None => false,
            Self::Severity(min) => severity.weight() >= min.weight(),
        }
    }
}

impl fmt::Display for FailOn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("none"),
            Self::Severity(Severity::Low) => f.write_str("low"),
            Self::Severity(Severity::Medium) => f.write_str("medium"),
            Self::Severity(Severity::High) => f.write_str("high"),
            Self::Severity(Severity::Critical) => f.write_str("critical"),
        }
    }
}

/// Persistent `.tokentrimmer/inspect.toml` schema.
///
/// Unknown fields are rejected via `#[serde(deny_unknown_fields)]` so typos
/// fail closed loudly rather than silently disabling rules or gates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectConfig {
    /// Optional allowlist of Tier-1 rule IDs to execute.
    pub only: Option<Vec<String>>,
    /// Optional denylist of Tier-1 rule IDs to exclude.
    pub exclude: Option<Vec<String>>,
    /// Repo-relative glob patterns (matched with [`crate::budgets::glob_matches`])
    /// for files excluded from scanning, autofixing, and LSP diagnostics.
    pub ignore_paths: Option<Vec<String>>,
    /// Failure severity gate: `critical | high | medium | low | none`.
    pub fail_on: Option<String>,
    /// Opt-in token ceiling for `output-no-max-tokens` autofix (`>= 1`).
    pub default_max_tokens: Option<u32>,
    /// Optional baseline JSON path (resolved relative to repository root).
    pub baseline: Option<String>,
    /// Run the experimental rules as well as the default ones.
    pub experimental: Option<bool>,
    /// Scan test files, which are skipped by default.
    pub include_tests: Option<bool>,
}

impl InspectConfig {
    /// Validate all fields fail-closed.
    pub fn validate(&self) -> anyhow::Result<()> {
        if let Some(fail_on) = self.fail_on.as_deref() {
            FailOn::parse(fail_on)?;
        }

        if let Some(max_tokens) = self.default_max_tokens {
            if max_tokens == 0 {
                anyhow::bail!("default_max_tokens must be >= 1 (got 0)");
            }
        }

        if let Some(baseline) = self.baseline.as_deref() {
            if baseline.trim().is_empty() {
                anyhow::bail!("baseline path must not be empty");
            }
        }

        if let Some(patterns) = self.ignore_paths.as_deref() {
            for pattern in patterns {
                if pattern.trim().is_empty() {
                    anyhow::bail!("ignore_paths entries must not be empty");
                }
            }
        }

        let only = self.only.clone().unwrap_or_default();
        let exclude = self.exclude.clone().unwrap_or_default();
        if !only.is_empty() || !exclude.is_empty() {
            RuleFilter::with_options(only, exclude, self.experimental.unwrap_or(false))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        }

        Ok(())
    }

    /// Parse and validate TOML text into an [`InspectConfig`].
    pub fn parse_toml(toml_text: &str) -> anyhow::Result<Self> {
        let parsed: Self = toml::from_str(toml_text)?;
        parsed.validate()?;
        Ok(parsed)
    }
}

/// Glob-based file path ignorer anchored to the repository/config root.
#[derive(Debug, Clone)]
pub struct PathIgnore {
    root_dir: PathBuf,
    canonical_root: PathBuf,
    patterns: Vec<String>,
    /// Scan roots under which test files are skipped; empty when tests are scanned.
    skip_tests_under: Vec<PathBuf>,
}

impl PathIgnore {
    /// Construct a [`PathIgnore`] anchored at `root_dir`.
    #[must_use]
    pub fn new(root_dir: PathBuf, patterns: Vec<String>) -> Self {
        let canonical_root = canonicalize_best_effort(&root_dir);
        let cleaned = patterns
            .into_iter()
            .map(|p| normalize_glob_pattern(&p))
            .filter(|p| !p.is_empty())
            .collect();
        Self {
            root_dir,
            canonical_root,
            patterns: cleaned,
            skip_tests_under: Vec::new(),
        }
    }

    /// Also skip test files found while walking `scan_paths`. A file or test
    /// folder that `scan_paths` names directly is still scanned.
    #[must_use]
    pub fn skipping_tests_under(mut self, scan_paths: &[PathBuf]) -> Self {
        self.skip_tests_under = scan_paths
            .iter()
            .map(|p| canonicalize_best_effort(p))
            .filter(|p| p.is_dir() && !p.file_name().is_some_and(is_test_dir_name))
            .collect();
        self
    }

    /// Returns `true` when nothing is ignored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty() && self.skip_tests_under.is_empty()
    }

    /// Returns `true` when `file` matches a configured ignore glob pattern, or
    /// is a test file under a root where tests are skipped.
    #[must_use]
    pub fn is_ignored(&self, file: &Path) -> bool {
        if !self.skip_tests_under.is_empty() {
            let canonical = canonicalize_best_effort(file);
            let is_test = self
                .skip_tests_under
                .iter()
                .filter_map(|root| canonical.strip_prefix(root).ok())
                .any(is_test_path);
            if is_test {
                return true;
            }
        }
        if self.patterns.is_empty() {
            return false;
        }
        let rel = self.to_relative_slash(file);
        self.patterns.iter().any(|pat| glob_matches(pat, &rel))
    }

    /// Filter out all findings whose file matches any configured ignore glob.
    #[must_use]
    pub fn filter_findings(&self, findings: Vec<Finding>) -> Vec<Finding> {
        if self.is_empty() {
            return findings;
        }
        findings
            .into_iter()
            .filter(|f| !self.is_ignored(Path::new(&f.file)))
            .collect()
    }

    fn to_relative_slash(&self, file: &Path) -> String {
        // 1. Try canonicalizing `file` (relative to cwd if needed) and stripping `canonical_root`.
        let candidate_abs = if file.is_absolute() {
            file.to_path_buf()
        } else if let Ok(cwd) = std::env::current_dir() {
            let from_cwd = cwd.join(file);
            if from_cwd.exists() {
                from_cwd
            } else {
                self.root_dir.join(file)
            }
        } else {
            self.root_dir.join(file)
        };

        let canon_file = canonicalize_best_effort(&candidate_abs);
        if let Ok(rel) = canon_file.strip_prefix(&self.canonical_root) {
            return normalize_rel_slash(rel);
        }
        if let Ok(rel) = file.strip_prefix(&self.root_dir) {
            return normalize_rel_slash(rel);
        }
        if let Ok(rel) = file.strip_prefix(&self.canonical_root) {
            return normalize_rel_slash(rel);
        }
        normalize_rel_slash(file)
    }
}

fn is_test_dir_name(name: &std::ffi::OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(
            "test"
                | "tests"
                | "__tests__"
                | "__mocks__"
                | "__fixtures__"
                | "fixtures"
                | "testdata"
                | "e2e"
        )
    )
}

/// `true` when a path relative to the scan root is test code, by the folder and
/// file names pytest, Jest, Vitest and Playwright use.
#[must_use]
pub fn is_test_path(relative: &Path) -> bool {
    let Some(file) = relative.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    // Agent instruction files are live wherever they sit: a key in
    // `tests/CLAUDE.md` is as exposed as one in the root.
    if [".md", ".mdc", ".cursorrules"]
        .iter()
        .any(|ext| file.ends_with(ext))
    {
        return false;
    }
    let in_test_dir = relative
        .parent()
        .is_some_and(|dir| dir.iter().any(is_test_dir_name));
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    in_test_dir
        || file == "conftest.py"
        || (file.ends_with(".py") && (stem.starts_with("test_") || stem.ends_with("_test")))
        // `-d` marks type tests, which never run.
        || [".test", ".spec", ".test-d", ".spec-d"]
            .iter()
            .any(|suffix| stem.ends_with(suffix))
}

/// Scan `root` with `engine`, leaving out findings in test code.
#[must_use]
pub fn scan_outside_tests(engine: &tt_inspect_core::Engine, root: &Path) -> Vec<Finding> {
    let mut findings = engine.scan(root);
    findings.retain(|f| {
        let file = Path::new(&f.file);
        !is_test_path(file.strip_prefix(root).unwrap_or(file))
    });
    findings
}

/// A validated, loaded `.tokentrimmer/inspect.toml` together with its location
/// and logical repository root.
#[derive(Debug, Clone)]
pub struct LoadedInspectConfig {
    /// Path to the loaded TOML file.
    pub path: PathBuf,
    /// Logical root directory (the repo root containing `.tokentrimmer/`, or
    /// the parent directory of a custom `--config` path).
    pub root_dir: PathBuf,
    /// Validated configuration payload.
    pub config: InspectConfig,
}

impl LoadedInspectConfig {
    /// Read, parse, and validate a config file from disk (fail-closed).
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("read inspect config {}: {e}", path.display()))?;
        let config = InspectConfig::parse_toml(&text)
            .map_err(|e| anyhow::anyhow!("invalid inspect config {}: {e}", path.display()))?;
        let root_dir = root_dir_for_config(path);
        Ok(Self {
            path: path.to_path_buf(),
            root_dir,
            config,
        })
    }

    /// Build a [`RuleFilter`] unless the config asks for the default rules.
    pub fn rule_filter(&self) -> anyhow::Result<Option<RuleFilter>> {
        build_rule_filter(
            self.config.only.clone().unwrap_or_default(),
            self.config.exclude.clone().unwrap_or_default(),
            self.config.experimental.unwrap_or(false),
        )
    }

    /// Build a [`PathIgnore`] matcher if `ignore_paths` is non-empty.
    #[must_use]
    pub fn path_ignore(&self) -> Option<PathIgnore> {
        let patterns = self.config.ignore_paths.as_ref()?;
        let matcher = PathIgnore::new(self.root_dir.clone(), patterns.clone());
        (!matcher.is_empty()).then_some(matcher)
    }

    /// Resolve the configured `baseline` path relative to `root_dir`.
    #[must_use]
    pub fn resolve_baseline_path(&self) -> Option<PathBuf> {
        let raw = self.config.baseline.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            Some(p)
        } else {
            Some(self.root_dir.join(p))
        }
    }
}

fn build_rule_filter(
    only: Vec<String>,
    exclude: Vec<String>,
    experimental: bool,
) -> anyhow::Result<Option<RuleFilter>> {
    let filter = RuleFilter::with_options(only, exclude, experimental)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok((!filter.is_empty()).then_some(filter))
}

/// Walk up from `start` (or its parent if `start` is a file) looking for
/// `.tokentrimmer/inspect.toml`.
///
/// Stops after checking a directory that contains `.git` so configuration files
/// outside the repository boundary never leak in.
#[must_use]
pub fn discover_config_path(start: &Path) -> Option<PathBuf> {
    let abs = if start.is_absolute() {
        start.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(start)
    } else {
        start.to_path_buf()
    };

    let start_dir = if abs.is_dir() {
        abs
    } else {
        abs.parent().unwrap_or(&abs).to_path_buf()
    };

    let canonical_start = canonicalize_best_effort(&start_dir);
    for dir in canonical_start.ancestors() {
        let candidate = dir.join(DEFAULT_CONFIG_REL_PATH);
        if candidate.exists() || candidate.symlink_metadata().is_ok() {
            return Some(candidate);
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    None
}

/// Load a [`LoadedInspectConfig`] according to `--config`, `--no-config`, and
/// upward discovery from `scan_paths`.
pub fn load_for_paths(
    scan_paths: &[PathBuf],
    explicit_config: Option<&Path>,
    no_config: bool,
) -> anyhow::Result<Option<LoadedInspectConfig>> {
    if no_config {
        return Ok(None);
    }
    if let Some(path) = explicit_config {
        return LoadedInspectConfig::load(path).map(Some);
    }

    let start = scan_paths
        .iter()
        .find(|p| p.exists())
        .cloned()
        .or_else(|| scan_paths.first().cloned())
        .unwrap_or_else(|| PathBuf::from("."));

    match discover_config_path(&start) {
        Some(discovered) => LoadedInspectConfig::load(&discovered).map(Some),
        None => Ok(None),
    }
}

/// What a scan covers beyond the defaults (`--experimental`, `--include-tests`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanScope {
    /// Run the experimental rules as well as the default ones.
    pub experimental: bool,
    /// Scan test files, which are skipped by default.
    pub include_tests: bool,
}

/// CLI flag overrides passed into [`resolve_settings`].
#[derive(Debug, Clone, Default)]
pub struct CliOverrides<'a> {
    pub scope: ScanScope,
    /// Paths being scanned; test files are skipped relative to these.
    pub scan_paths: &'a [PathBuf],
    pub fail_on: Option<&'a str>,
    pub only: &'a [String],
    pub exclude: &'a [String],
    pub default_max_tokens: Option<u32>,
    pub baseline: Option<&'a Path>,
    pub write_baseline: Option<&'a Path>,
}

/// Effective Inspect settings after applying CLI-overrides-config precedence.
#[derive(Debug, Clone)]
pub struct ResolvedInspectSettings {
    pub fail_on: FailOn,
    pub rule_filter: Option<RuleFilter>,
    pub path_ignore: Option<PathIgnore>,
    pub default_max_tokens: Option<u32>,
    pub baseline_path: Option<PathBuf>,
}

/// Merge explicit CLI overrides with an optional [`LoadedInspectConfig`].
///
/// Precedence: explicit CLI flags ALWAYS override config file values.
pub fn resolve_settings(
    cli: &CliOverrides<'_>,
    loaded: Option<&LoadedInspectConfig>,
) -> anyhow::Result<ResolvedInspectSettings> {
    let cfg = loaded.map(|l| &l.config);

    // 1. fail_on: CLI > config > "high"
    let fail_on_raw = cli
        .fail_on
        .or_else(|| cfg.and_then(|c| c.fail_on.as_deref()))
        .unwrap_or(DEFAULT_FAIL_ON);
    let fail_on = FailOn::parse(fail_on_raw)?;

    // 2. only / exclude: CLI flags always override config.
    //    If CLI supplies `--only` without `--exclude`, config's `exclude` does
    //    not silently suppress the rules explicitly requested on the CLI.
    let (only, exclude) = if !cli.only.is_empty() {
        (cli.only.to_vec(), cli.exclude.to_vec())
    } else if !cli.exclude.is_empty() {
        (
            cfg.and_then(|c| c.only.clone()).unwrap_or_default(),
            cli.exclude.to_vec(),
        )
    } else {
        (
            cfg.and_then(|c| c.only.clone()).unwrap_or_default(),
            cfg.and_then(|c| c.exclude.clone()).unwrap_or_default(),
        )
    };
    let experimental = cli.scope.experimental || cfg.and_then(|c| c.experimental).unwrap_or(false);
    let rule_filter = build_rule_filter(only, exclude, experimental)?;

    // 3. default_max_tokens: CLI > config
    let default_max_tokens = cli
        .default_max_tokens
        .or_else(|| cfg.and_then(|c| c.default_max_tokens));

    // 4. baseline: suppressed during `--write-baseline`; else CLI > config (root-resolved)
    let baseline_path = if cli.write_baseline.is_some() {
        None
    } else if let Some(explicit) = cli.baseline {
        Some(explicit.to_path_buf())
    } else {
        loaded.and_then(LoadedInspectConfig::resolve_baseline_path)
    };

    // 5. ignore_paths from config (disabled via `--no-config` since `loaded` is
    //    `None`), plus test files unless they were asked for.
    let mut path_ignore = loaded.and_then(LoadedInspectConfig::path_ignore);
    let include_tests =
        cli.scope.include_tests || cfg.and_then(|c| c.include_tests).unwrap_or(false);
    if !include_tests {
        let base = path_ignore.unwrap_or_else(|| PathIgnore::new(PathBuf::from("."), Vec::new()));
        path_ignore = Some(base.skipping_tests_under(cli.scan_paths)).filter(|p| !p.is_empty());
    }

    Ok(ResolvedInspectSettings {
        fail_on,
        rule_filter,
        path_ignore,
        default_max_tokens,
        baseline_path,
    })
}

fn root_dir_for_config(config_path: &Path) -> PathBuf {
    let abs = if config_path.is_absolute() {
        config_path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(config_path)
    } else {
        config_path.to_path_buf()
    };
    let canon = canonicalize_best_effort(&abs);
    let Some(parent) = canon.parent() else {
        return PathBuf::from(".");
    };
    if parent
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == ".tokentrimmer")
    {
        if let Some(repo_root) = parent.parent() {
            return repo_root.to_path_buf();
        }
    }
    parent.to_path_buf()
}

/// Canonicalize `path` if it exists; otherwise canonicalize the deepest existing
/// ancestor and re-append the remaining path segments (handles macOS `/var` →
/// `/private/var` symlinks even for unsaved LSP buffers).
fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            return base;
        }
        if parent == cur {
            break;
        }
        cur = parent;
    }
    path.to_path_buf()
}

fn normalize_glob_pattern(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    replaced.trim_start_matches("./").to_string()
}

fn normalize_rel_slash(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            Component::ParentDir => parts.push("..".to_string()),
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_paths_follow_the_common_test_runners() {
        for path in [
            "tests/client.py",
            "sdk/test/client.ts",
            "src/__tests__/client.ts",
            "src/test_client.py",
            "src/client_test.py",
            "src/client.test.ts",
            "src/client.spec.tsx",
            "src/client.test-d.ts",
            "src/conftest.py",
        ] {
            assert!(is_test_path(Path::new(path)), "{path} is test code");
        }
        for path in [
            "src/index.ts",
            "examples/cost.py",
            "src/latest.py",
            "src/contest/entry.py",
            "src/testing_plan.py",
            "tests/CLAUDE.md",
        ] {
            assert!(!is_test_path(Path::new(path)), "{path} is not test code");
        }
    }

    #[test]
    fn parse_valid_config_with_all_fields() {
        let toml = r#"
only = ["model-deprecated", "output-no-max-tokens"]
exclude = ["output-no-max-tokens"]
ignore_paths = ["tests/**", "generated/*.py"]
fail_on = "medium"
default_max_tokens = 2048
baseline = ".tokentrimmer/baseline.json"
"#;
        let cfg = InspectConfig::parse_toml(toml).expect("valid inspect.toml");
        assert_eq!(
            cfg.only.as_deref(),
            Some(
                &[
                    "model-deprecated".to_string(),
                    "output-no-max-tokens".to_string()
                ][..]
            )
        );
        assert_eq!(
            cfg.exclude.as_deref(),
            Some(&["output-no-max-tokens".to_string()][..])
        );
        assert_eq!(
            cfg.ignore_paths.as_deref(),
            Some(&["tests/**".to_string(), "generated/*.py".to_string()][..])
        );
        assert_eq!(cfg.fail_on.as_deref(), Some("medium"));
        assert_eq!(cfg.default_max_tokens, Some(2048));
        assert_eq!(cfg.baseline.as_deref(), Some(".tokentrimmer/baseline.json"));
    }

    #[test]
    fn fail_on_parses_all_five_values_and_rejects_invalid() {
        assert_eq!(FailOn::parse("none").unwrap(), FailOn::None);
        assert_eq!(FailOn::parse("NONE").unwrap(), FailOn::None);
        assert_eq!(
            FailOn::parse("low").unwrap(),
            FailOn::Severity(Severity::Low)
        );
        assert_eq!(
            FailOn::parse("medium").unwrap(),
            FailOn::Severity(Severity::Medium)
        );
        assert_eq!(
            FailOn::parse("high").unwrap(),
            FailOn::Severity(Severity::High)
        );
        assert_eq!(
            FailOn::parse("critical").unwrap(),
            FailOn::Severity(Severity::Critical)
        );

        assert!(!FailOn::None.triggers(Severity::Critical));
        assert!(FailOn::Severity(Severity::Medium).triggers(Severity::High));
        assert!(!FailOn::Severity(Severity::High).triggers(Severity::Medium));

        let err = FailOn::parse("severe").unwrap_err();
        assert!(err.to_string().contains("invalid fail_on value"));
    }

    #[test]
    fn parse_config_fails_closed_on_unknown_fields_bad_toml_bad_fail_on_and_unknown_rules() {
        // Unknown field rejected by deny_unknown_fields.
        let unknown_field = InspectConfig::parse_toml("unknown_key = true\n").unwrap_err();
        assert!(
            unknown_field.to_string().contains("unknown field"),
            "err = {unknown_field}"
        );

        // Invalid TOML syntax rejected.
        assert!(InspectConfig::parse_toml("fail_on = [unterminated").is_err());

        // Invalid fail_on value rejected.
        let bad_fail = InspectConfig::parse_toml("fail_on = \"blocker\"\n").unwrap_err();
        assert!(
            bad_fail.to_string().contains("invalid fail_on"),
            "err = {bad_fail}"
        );

        // Unknown rule ID rejected via RuleFilter::new with typo suggestion.
        let bad_rule = InspectConfig::parse_toml("only = [\"model-deprected\"]\n").unwrap_err();
        assert!(
            bad_rule
                .to_string()
                .contains("did you mean 'model-deprecated'?"),
            "err = {bad_rule}"
        );

        let bad_exclude =
            InspectConfig::parse_toml("exclude = [\"not-a-real-rule\"]\n").unwrap_err();
        assert!(
            bad_exclude.to_string().contains("unknown rule"),
            "err = {bad_exclude}"
        );

        // Zero default_max_tokens rejected.
        let bad_tokens = InspectConfig::parse_toml("default_max_tokens = 0\n").unwrap_err();
        assert!(bad_tokens.to_string().contains(">= 1"));

        // Blank ignore_paths entry rejected.
        assert!(InspectConfig::parse_toml("ignore_paths = [\"   \"]\n").is_err());

        // Blank baseline rejected.
        assert!(InspectConfig::parse_toml("baseline = \"\"\n").is_err());
    }

    #[test]
    fn discover_walks_up_to_repo_root_and_stops_at_git_boundary() {
        let outer = tempfile::tempdir().unwrap();
        // Outer config above git root must NOT be discovered from inside repo.
        std::fs::create_dir_all(outer.path().join(".tokentrimmer")).unwrap();
        std::fs::write(
            outer.path().join(".tokentrimmer/inspect.toml"),
            "fail_on = \"low\"\n",
        )
        .unwrap();

        let repo = outer.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let nested = repo.join("src/api");
        std::fs::create_dir_all(&nested).unwrap();
        let file = nested.join("app.py");
        std::fs::write(&file, "x = 1\n").unwrap();

        // Without repo-level inspect.toml, discovery stops at repo/.git and returns None.
        assert_eq!(discover_config_path(&file), None);

        // Adding repo/.tokentrimmer/inspect.toml makes discovery find it from nested file/dir.
        std::fs::create_dir_all(repo.join(".tokentrimmer")).unwrap();
        let repo_cfg = repo.join(".tokentrimmer/inspect.toml");
        std::fs::write(&repo_cfg, "fail_on = \"none\"\n").unwrap();

        let found = discover_config_path(&file).expect("must find repo config");
        assert_eq!(
            std::fs::canonicalize(&found).unwrap(),
            std::fs::canonicalize(&repo_cfg).unwrap()
        );
    }

    #[test]
    fn cli_overrides_config_precedence_and_no_config_disables_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".tokentrimmer")).unwrap();
        let cfg_path = tmp.path().join(".tokentrimmer/inspect.toml");
        std::fs::write(
            &cfg_path,
            r#"
only = ["model-deprecated", "output-n-greater-than-one"]
exclude = ["output-n-greater-than-one"]
ignore_paths = ["fixtures/**"]
fail_on = "none"
default_max_tokens = 1024
baseline = ".tokentrimmer/base.json"
"#,
        )
        .unwrap();

        let scan_paths = vec![tmp.path().to_path_buf()];

        // --no-config skips discovered config completely.
        assert!(load_for_paths(&scan_paths, None, true).unwrap().is_none());

        // Auto-discovery loads config.
        let loaded = load_for_paths(&scan_paths, None, false)
            .unwrap()
            .expect("config discovered");

        // No CLI overrides -> config wins for every field.
        let from_cfg = resolve_settings(&CliOverrides::default(), Some(&loaded)).unwrap();
        assert_eq!(from_cfg.fail_on, FailOn::None);
        assert_eq!(from_cfg.default_max_tokens, Some(1024));
        assert!(from_cfg
            .baseline_path
            .as_ref()
            .unwrap()
            .ends_with(".tokentrimmer/base.json"));
        let rf = from_cfg.rule_filter.as_ref().unwrap();
        assert!(rf.matches("model-deprecated"));
        assert!(!rf.matches("output-n-greater-than-one"));
        assert!(from_cfg
            .path_ignore
            .as_ref()
            .unwrap()
            .is_ignored(&tmp.path().join("fixtures/a.py")));

        // Explicit CLI flags override every corresponding config value.
        let cli_only = vec!["output-n-greater-than-one".to_string()];
        let cli_baseline = PathBuf::from("/tmp/explicit-base.json");
        let overrides = CliOverrides {
            scope: ScanScope::default(),
            scan_paths: &[],
            fail_on: Some("low"),
            only: &cli_only,
            exclude: &[],
            default_max_tokens: Some(4096),
            baseline: Some(&cli_baseline),
            write_baseline: None,
        };
        let resolved = resolve_settings(&overrides, Some(&loaded)).unwrap();
        assert_eq!(resolved.fail_on, FailOn::Severity(Severity::Low));
        assert_eq!(resolved.default_max_tokens, Some(4096));
        assert_eq!(
            resolved.baseline_path.as_deref(),
            Some(cli_baseline.as_path())
        );
        let rf2 = resolved.rule_filter.as_ref().unwrap();
        assert!(rf2.matches("output-n-greater-than-one"));
        assert!(!rf2.matches("model-deprecated"));
    }

    #[test]
    fn path_ignore_matches_nested_and_direct_globs_relative_to_root() {
        let tmp = tempfile::tempdir().unwrap();
        let matcher = PathIgnore::new(
            tmp.path().to_path_buf(),
            vec![
                "tests/**".to_string(),
                "src/generated/*.py".to_string(),
                "**/vendor/**".to_string(),
            ],
        );

        assert!(matcher.is_ignored(&tmp.path().join("tests/unit/test_a.py")));
        assert!(matcher.is_ignored(&tmp.path().join("src/generated/client.py")));
        assert!(!matcher.is_ignored(&tmp.path().join("src/generated/sub/client.py")));
        assert!(matcher.is_ignored(&tmp.path().join("pkg/vendor/lib.ts")));
        assert!(!matcher.is_ignored(&tmp.path().join("src/app.py")));
    }
}
