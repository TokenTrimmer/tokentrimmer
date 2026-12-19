//! One-command CI workflow, cost-budget, and pre-commit scaffolder (`tt-inspect init`).
//!
//! Generates:
//! - `.tokentrimmer/budgets.toml` (validated against [`crate::budgets::BudgetFile`])
//! - `.github/workflows/tokentrimmer-inspect.yml` (least-privilege permissions,
//!   pinned `actions/checkout`, and prebuilt `inspect-v0.8.0` release guidance)
//! - `.pre-commit-config.yaml` (when `--pre-commit` is passed; creates or
//!   cleanly appends the pinned `tt-inspect` hook)

use std::fs;
use std::path::{Path, PathBuf};

/// Release tag advertised in the scaffolded GitHub Actions workflow and
/// pre-commit hook config.
pub const DEFAULT_RELEASE_TAG: &str = "inspect-v0.8.0";

/// Verified SHA-256 digest for `tt-inspect-linux-x86_64.tar.gz` on
/// [`DEFAULT_RELEASE_TAG`] (for `ubuntu-latest` GitHub Actions runners).
pub const DEFAULT_LINUX_RELEASE_SHA256: &str =
    "5f9af9175ba95fa34b6aad679ed6f1406a8950962fa34ab6f36d9eec12bf012b";

/// Pinned `actions/checkout` commit SHA used in scaffolded workflows.
pub const PINNED_CHECKOUT_ACTION: &str =
    "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1";

/// Documented immutable TokenTrimmer repository commit SHA.
pub const PINNED_COMMIT_SHA: &str = "3f60c1f968b8f2deb90e3d7028ade0e3d9e7d351";

/// Documented immutable `TokenTrimmer/tokentrimmer/inspect-action` commit SHA.
pub const PINNED_INSPECT_ACTION: &str =
    "TokenTrimmer/tokentrimmer/inspect-action@3f60c1f968b8f2deb90e3d7028ade0e3d9e7d351";

const SKIP_DIRS: &[&str] = &["node_modules", "target", ".git", "dist", "build", ".venv"];

const SOURCE_EXTENSIONS: &[&str] = &["py", "ts", "tsx", "js", "jsx"];

/// Maximum single source file size inspected during provider auto-detection (2 MiB).
const MAX_DETECT_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// User-selected `--provider` flag for `tt-inspect init`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderChoice {
    Auto,
    Anthropic,
    Openai,
    Both,
}

/// Resolved LLM SDK provider footprint for the target repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedProvider {
    Anthropic,
    Openai,
    Both,
    /// Neither Anthropic nor OpenAI SDK imports were found during auto-detect.
    None,
}

impl DetectedProvider {
    /// Human-readable label for summary output and generated file comments.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Openai => "openai",
            Self::Both => "anthropic + openai",
            Self::None => "auto (none detected; generic defaults)",
        }
    }
}

/// Repository visibility mode for `--visibility`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoVisibility {
    /// Private repos without GitHub Advanced Security (GHAS): uses PR comment
    /// findings (`include-findings: true`) and does not request `security-events`.
    Private,
    /// Public repos (or GHAS-enabled repos): uploads SARIF 2.1.0 to the
    /// Security / Code Scanning tab (`upload-sarif: true`).
    Public,
}

/// Options controlling `tt-inspect init`.
#[derive(Debug, Clone)]
pub struct InitOptions {
    pub path: PathBuf,
    pub provider: ProviderChoice,
    pub visibility: RepoVisibility,
    pub advisory: bool,
    pub max_pr_delta_usd: f64,
    pub max_call_usd: f64,
    pub pre_commit: bool,
    pub force: bool,
    pub dry_run: bool,
}

impl Default for InitOptions {
    fn default() -> Self {
        Self {
            path: PathBuf::from("."),
            provider: ProviderChoice::Auto,
            visibility: RepoVisibility::Private,
            advisory: false,
            max_pr_delta_usd: 5.0,
            max_call_usd: 0.25,
            pre_commit: false,
            force: false,
            dry_run: false,
        }
    }
}

/// Action taken (or planned under `--dry-run`) for a single scaffolded file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Created,
    Updated,
    Overwritten,
    SkippedExisting,
    WouldCreate,
    WouldUpdate,
    WouldOverwrite,
}

impl FileStatus {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Updated => "updated",
            Self::Overwritten => "overwritten",
            Self::SkippedExisting => "skipped (exists; pass --force to overwrite)",
            Self::WouldCreate => "would create",
            Self::WouldUpdate => "would update",
            Self::WouldOverwrite => "would overwrite",
        }
    }
}

/// Outcome for one scaffolded file.
#[derive(Debug, Clone)]
pub struct PlannedFile {
    pub relative_path: PathBuf,
    pub full_path: PathBuf,
    pub status: FileStatus,
    pub content: String,
}

/// Complete result of executing [`scaffold`].
#[derive(Debug, Clone)]
pub struct InitOutcome {
    pub provider: DetectedProvider,
    pub files: Vec<PlannedFile>,
}

/// Scan `root` recursively (skipping `node_modules`, `target`, `.git`, `dist`,
/// `build`, and `.venv`) for Anthropic and/or OpenAI SDK usage in
/// `.py`/`.ts`/`.tsx`/`.js`/`.jsx` files.
#[must_use]
pub fn detect_providers(root: &Path) -> DetectedProvider {
    let mut found_anthropic = false;
    let mut found_openai = false;
    scan_dir_for_providers(root, &mut found_anthropic, &mut found_openai);

    match (found_anthropic, found_openai) {
        (true, true) => DetectedProvider::Both,
        (true, false) => DetectedProvider::Anthropic,
        (false, true) => DetectedProvider::Openai,
        (false, false) => DetectedProvider::None,
    }
}

fn scan_dir_for_providers(dir: &Path, found_anthropic: &mut bool, found_openai: &mut bool) {
    if *found_anthropic && *found_openai {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if *found_anthropic && *found_openai {
            return;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let skip = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| SKIP_DIRS.contains(&name));
            if !skip {
                scan_dir_for_providers(&path, found_anthropic, found_openai);
            }
            continue;
        }
        if !meta.is_file() || meta.len() > MAX_DETECT_FILE_BYTES {
            continue;
        }
        let is_supported = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| SOURCE_EXTENSIONS.contains(&ext));
        if !is_supported {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if !*found_anthropic && looks_like_anthropic(&content) {
            *found_anthropic = true;
        }
        if !*found_openai && looks_like_openai(&content) {
            *found_openai = true;
        }
    }
}

fn looks_like_anthropic(source: &str) -> bool {
    source.contains("from anthropic")
        || source.contains("import anthropic")
        || source.contains("@anthropic-ai/sdk")
        || source.contains("new Anthropic")
        || source.contains("Anthropic(")
        || source.contains("AsyncAnthropic")
}

fn looks_like_openai(source: &str) -> bool {
    source.contains("from openai")
        || source.contains("import openai")
        || source.contains("\"openai\"")
        || source.contains("'openai'")
        || source.contains("new OpenAI")
        || source.contains("OpenAI(")
        || source.contains("AsyncOpenAI")
}

fn resolve_provider(opts: &InitOptions) -> DetectedProvider {
    match opts.provider {
        ProviderChoice::Auto => detect_providers(&opts.path),
        ProviderChoice::Anthropic => DetectedProvider::Anthropic,
        ProviderChoice::Openai => DetectedProvider::Openai,
        ProviderChoice::Both => DetectedProvider::Both,
    }
}

fn format_usd_toml(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

/// Render a strict-schema `.tokentrimmer/budgets.toml` valid for
/// [`crate::budgets::BudgetFile`].
#[must_use]
pub fn render_budgets_toml(opts: &InitOptions, provider: DetectedProvider) -> String {
    let max_pr_delta = format_usd_toml(opts.max_pr_delta_usd);
    let max_call = format_usd_toml(opts.max_call_usd);

    let provider_tip = match provider {
        DetectedProvider::Anthropic => {
            "# Detected SDK: Anthropic (check cache_control breakpoints & tool ordering with `tt-inspect .`)."
        }
        DetectedProvider::Openai => {
            "# Detected SDK: OpenAI (check prompt_cache_key & long static system prefixes with `tt-inspect .`)."
        }
        DetectedProvider::Both => {
            "# Detected SDKs: Anthropic + OpenAI (check prompt caching & tool stability across both with `tt-inspect .`)."
        }
        DetectedProvider::None => {
            "# Provider auto-detection found no Anthropic/OpenAI SDK imports yet; using generic defaults."
        }
    };

    let warn_only_line = if opts.advisory {
        "warn_only = true\n"
    } else {
        "# warn_only = true  # uncomment to report budget exceedances without failing PRs\n"
    };

    format!(
        "# Generated by `tt-inspect init` (strict schema — unknown keys fail loudly).\n\
         {provider_tip}\n\
         \n\
         [global]\n\
         # Ceiling on the whole-PR net projected per-call cost delta (USD).\n\
         max_pr_delta_usd = {max_pr_delta}\n\
         {warn_only_line}\
         \n\
         # Per-glob ceilings: no added model call in matching files may exceed max_call_usd.\n\
         [globs.\"src/**\"]\n\
         max_call_usd = {max_call}\n"
    )
}

/// Render a least-privilege `.github/workflows/tokentrimmer-inspect.yml`.
#[must_use]
pub fn render_workflow_yml(opts: &InitOptions, provider: DetectedProvider) -> String {
    let fail_on_cost_increase = if opts.advisory { "false" } else { "true" };

    let permissions_block = match opts.visibility {
        RepoVisibility::Private => {
            "permissions:\n\
             \x20\x20contents: read\n\
             \x20\x20pull-requests: write\n"
        }
        RepoVisibility::Public => {
            "permissions:\n\
             \x20\x20contents: read\n\
             \x20\x20pull-requests: write\n\
             \x20\x20security-events: write\n"
        }
    };

    let findings_block = match opts.visibility {
        RepoVisibility::Private => {
            "          # Private-repo friendly (no GitHub Advanced Security required):\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20include-findings: true\n"
                .to_string()
        }
        RepoVisibility::Public => {
            let sarif_fail_on = if opts.advisory { "critical" } else { "high" };
            format!(
                "          # Public-repo Code Scanning / Security tab integration:\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20upload-sarif: true\n\
                 \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20sarif-fail-on: {sarif_fail_on}\n"
            )
        }
    };

    format!(
        "# Generated by `tt-inspect init` (provider: {provider_label})\n\
         name: TokenTrimmer Inspect\n\
         \n\
         on:\n\
         \x20\x20pull_request:\n\
         \n\
         {permissions_block}\
         \n\
         jobs:\n\
         \x20\x20inspect:\n\
         \x20\x20\x20\x20runs-on: ubuntu-latest\n\
         \x20\x20\x20\x20steps:\n\
         \x20\x20\x20\x20\x20\x20- uses: {checkout}\n\
         \x20\x20\x20\x20\x20\x20\x20\x20with:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20fetch-depth: 0\n\
         \n\
         \x20\x20\x20\x20\x20\x20# Pinned to an immutable commit SHA (update to a reviewed commit SHA when upgrading).\n\
         \x20\x20\x20\x20\x20\x20- uses: {action}\n\
         \x20\x20\x20\x20\x20\x20\x20\x20with:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20path: .\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20budget-file: .tokentrimmer/budgets.toml\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20fail-on-cost-increase: {fail_on_cost_increase}\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20changed-only: 'true'\n\
         {findings_block}\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20# Fast prebuilt binary (~2s): verify SHA-256 for tt-inspect-linux-x86_64.tar.gz\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20# against SHA256SUMS.txt on the release when upgrading:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20# https://github.com/tokentrimmer/tokentrimmer/releases/download/{release_tag}/SHA256SUMS.txt\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20release-tag: {release_tag}\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20release-sha256: {release_sha256}\n",
        provider_label = provider.label(),
        checkout = PINNED_CHECKOUT_ACTION,
        action = PINNED_INSPECT_ACTION,
        release_tag = DEFAULT_RELEASE_TAG,
        release_sha256 = DEFAULT_LINUX_RELEASE_SHA256,
    )
}

/// Render a single pinned `repos:` entry for `.pre-commit-config.yaml` using
/// `indent` spaces before `- repo:`.
fn render_pre_commit_repo_entry(opts: &InitOptions, indent: &str) -> String {
    let fail_on = if opts.advisory { "critical" } else { "high" };
    format!(
        "{indent}- repo: https://github.com/tokentrimmer/tokentrimmer\n\
         {indent}  rev: {PINNED_COMMIT_SHA}  # {DEFAULT_RELEASE_TAG}\n\
         {indent}  hooks:\n\
         {indent}    - id: tt-inspect\n\
         {indent}      args: [\"--staged\", \"--fail-on\", \"{fail_on}\"]\n"
    )
}

/// Render a standalone `.pre-commit-config.yaml` with the pinned `tt-inspect`
/// hook.
#[must_use]
pub fn render_pre_commit_config(opts: &InitOptions) -> String {
    let entry = render_pre_commit_repo_entry(opts, "  ");
    format!(
        "# Generated by `tt-inspect init --pre-commit`\n\
         # Install the standalone `tt-inspect` binary locally:\n\
         #   curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/tokentrimmer/tokentrimmer/main/scripts/install-inspect.sh | bash\n\
         repos:\n\
         {entry}"
    )
}

fn has_tt_inspect_pre_commit_hook(yaml: &str) -> bool {
    yaml.lines().any(|line| {
        let trimmed = line.trim();
        trimmed == "- id: tt-inspect" || trimmed == "id: tt-inspect"
    })
}

fn detect_pre_commit_repo_indent(yaml: &str) -> &str {
    for line in yaml.lines() {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.starts_with("- repo:") {
            return &line[..line.len() - trimmed.len()];
        }
    }
    "  "
}

/// Merge the pinned `tt-inspect` hook into an existing `.pre-commit-config.yaml`
/// without clobbering existing repositories. Returns `None` when `tt-inspect`
/// is already configured.
#[must_use]
pub fn merge_pre_commit_config(existing: &str, opts: &InitOptions) -> Option<String> {
    if has_tt_inspect_pre_commit_hook(existing) {
        return None;
    }

    let has_repos_key = existing
        .lines()
        .any(|line| line.trim_start().starts_with("repos:"));

    let mut out = existing.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }

    if has_repos_key {
        let indent = detect_pre_commit_repo_indent(existing);
        out.push_str(&render_pre_commit_repo_entry(opts, indent));
    } else {
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str("repos:\n");
        out.push_str(&render_pre_commit_repo_entry(opts, "  "));
    }

    Some(out)
}

/// Validate inputs, detect provider(s), and scaffold `.tokentrimmer/budgets.toml`,
/// `.github/workflows/tokentrimmer-inspect.yml`, and (when `opts.pre_commit` is
/// `true`) `.pre-commit-config.yaml` (or simulate when `opts.dry_run` is `true`).
pub fn scaffold(opts: &InitOptions) -> anyhow::Result<InitOutcome> {
    if !opts.max_pr_delta_usd.is_finite() || opts.max_pr_delta_usd < 0.0 {
        anyhow::bail!(
            "--max-pr-delta-usd must be a finite non-negative number (got {})",
            opts.max_pr_delta_usd
        );
    }
    if !opts.max_call_usd.is_finite() || opts.max_call_usd < 0.0 {
        anyhow::bail!(
            "--max-call-usd must be a finite non-negative number (got {})",
            opts.max_call_usd
        );
    }

    let provider = resolve_provider(opts);
    let budgets_content = render_budgets_toml(opts, provider);
    // Sanity-check that our generated TOML always parses under the strict schema.
    let _: crate::budgets::BudgetFile = toml::from_str(&budgets_content)
        .map_err(|e| anyhow::anyhow!("generated budgets.toml failed schema validation: {e}"))?;
    let workflow_content = render_workflow_yml(opts, provider);

    let candidates = [
        (PathBuf::from(".tokentrimmer/budgets.toml"), budgets_content),
        (
            PathBuf::from(".github/workflows/tokentrimmer-inspect.yml"),
            workflow_content,
        ),
    ];

    let mut files = Vec::with_capacity(candidates.len() + usize::from(opts.pre_commit));
    for (relative_path, content) in candidates {
        let full_path = opts.path.join(&relative_path);
        let exists = full_path.exists();

        let status = if exists && !opts.force {
            FileStatus::SkippedExisting
        } else if opts.dry_run {
            if exists {
                FileStatus::WouldOverwrite
            } else {
                FileStatus::WouldCreate
            }
        } else {
            if let Some(parent) = full_path.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    anyhow::anyhow!("failed to create directory {}: {e}", parent.display())
                })?;
            }
            fs::write(&full_path, &content)
                .map_err(|e| anyhow::anyhow!("failed to write {}: {e}", full_path.display()))?;
            if exists {
                FileStatus::Overwritten
            } else {
                FileStatus::Created
            }
        };

        files.push(PlannedFile {
            relative_path,
            full_path,
            status,
            content,
        });
    }

    if opts.pre_commit {
        let relative_path = PathBuf::from(".pre-commit-config.yaml");
        let full_path = opts.path.join(&relative_path);
        let exists = full_path.exists();
        let fresh_content = render_pre_commit_config(opts);

        let (status, content) = if !exists {
            if opts.dry_run {
                (FileStatus::WouldCreate, fresh_content)
            } else {
                fs::write(&full_path, &fresh_content)
                    .map_err(|e| anyhow::anyhow!("failed to write {}: {e}", full_path.display()))?;
                (FileStatus::Created, fresh_content)
            }
        } else if opts.force {
            if opts.dry_run {
                (FileStatus::WouldOverwrite, fresh_content)
            } else {
                fs::write(&full_path, &fresh_content)
                    .map_err(|e| anyhow::anyhow!("failed to write {}: {e}", full_path.display()))?;
                (FileStatus::Overwritten, fresh_content)
            }
        } else {
            let existing = fs::read_to_string(&full_path)
                .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", full_path.display()))?;
            if let Some(merged) = merge_pre_commit_config(&existing, opts) {
                if opts.dry_run {
                    (FileStatus::WouldUpdate, merged)
                } else {
                    fs::write(&full_path, &merged).map_err(|e| {
                        anyhow::anyhow!("failed to write {}: {e}", full_path.display())
                    })?;
                    (FileStatus::Updated, merged)
                }
            } else {
                (FileStatus::SkippedExisting, existing)
            }
        };

        files.push(PlannedFile {
            relative_path,
            full_path,
            status,
            content,
        });
    }

    Ok(InitOutcome { provider, files })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budgets::BudgetFile;

    #[test]
    fn provider_autodetect_identifies_anthropic_openai_both_and_fallback() {
        // Fallback (empty repo)
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(detect_providers(empty.path()), DetectedProvider::None);

        // Anthropic only
        let anth = tempfile::tempdir().unwrap();
        fs::create_dir_all(anth.path().join("src")).unwrap();
        fs::write(
            anth.path().join("src/claude.ts"),
            "import Anthropic from '@anthropic-ai/sdk';\nconst c = new Anthropic();\n",
        )
        .unwrap();
        assert_eq!(detect_providers(anth.path()), DetectedProvider::Anthropic);

        // OpenAI only
        let oai = tempfile::tempdir().unwrap();
        fs::create_dir_all(oai.path().join("app")).unwrap();
        fs::write(
            oai.path().join("app/bot.py"),
            "from openai import OpenAI\nclient = OpenAI()\n",
        )
        .unwrap();
        assert_eq!(detect_providers(oai.path()), DetectedProvider::Openai);

        // Both
        fs::write(
            oai.path().join("app/claude.py"),
            "import anthropic\nclient = anthropic.Anthropic()\n",
        )
        .unwrap();
        assert_eq!(detect_providers(oai.path()), DetectedProvider::Both);
    }

    #[test]
    fn provider_autodetect_skips_vendor_and_build_directories() {
        let dir = tempfile::tempdir().unwrap();
        for skipped in SKIP_DIRS {
            let sub = dir.path().join(skipped);
            fs::create_dir_all(&sub).unwrap();
            fs::write(
                sub.join("ignored.ts"),
                "import OpenAI from 'openai';\nimport Anthropic from '@anthropic-ai/sdk';\n",
            )
            .unwrap();
        }
        assert_eq!(
            detect_providers(dir.path()),
            DetectedProvider::None,
            "files inside skipped directories must not affect detection"
        );
    }

    #[test]
    fn scaffold_generates_valid_strict_schema_budgets_toml_and_private_workflow() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/index.ts"),
            "import OpenAI from 'openai';\nconst client = new OpenAI();\n",
        )
        .unwrap();

        let opts = InitOptions {
            path: dir.path().to_path_buf(),
            max_pr_delta_usd: 2.5,
            max_call_usd: 0.15,
            ..Default::default()
        };
        let outcome = scaffold(&opts).unwrap();
        assert_eq!(outcome.provider, DetectedProvider::Openai);
        assert_eq!(outcome.files.len(), 2);
        assert!(outcome
            .files
            .iter()
            .all(|f| f.status == FileStatus::Created));

        let budgets_path = dir.path().join(".tokentrimmer/budgets.toml");
        let parsed = BudgetFile::load(&budgets_path).expect("strict budgets.toml must parse");
        assert!(!parsed.is_warn_only());
        assert_eq!(parsed.global.unwrap().max_pr_delta_usd, 2.5);
        assert_eq!(parsed.globs["src/**"].max_call_usd, 0.15);

        let wf_path = dir
            .path()
            .join(".github/workflows/tokentrimmer-inspect.yml");
        let wf = fs::read_to_string(&wf_path).unwrap();
        assert!(wf.contains("include-findings: true"));
        assert!(!wf.contains("upload-sarif: true"));
        assert!(!wf.contains("security-events: write"));
        assert!(wf.contains("fail-on-cost-increase: true"));
        assert!(wf.contains("changed-only: 'true'"));
        assert!(wf.contains("release-tag: inspect-v0.8.0"));
        assert!(wf.contains(
            "release-sha256: 5f9af9175ba95fa34b6aad679ed6f1406a8950962fa34ab6f36d9eec12bf012b"
        ));
        assert!(wf.contains("3f60c1f968b8f2deb90e3d7028ade0e3d9e7d351"));
        assert!(wf.contains("SHA256SUMS.txt"));
        assert!(wf.contains(PINNED_CHECKOUT_ACTION));
        assert!(wf.contains(PINNED_INSPECT_ACTION));
    }

    #[test]
    fn public_and_advisory_modes_emit_expected_settings() {
        let dir = tempfile::tempdir().unwrap();
        let opts = InitOptions {
            path: dir.path().to_path_buf(),
            provider: ProviderChoice::Anthropic,
            visibility: RepoVisibility::Public,
            advisory: true,
            ..Default::default()
        };
        let outcome = scaffold(&opts).unwrap();
        assert_eq!(outcome.provider, DetectedProvider::Anthropic);

        let budgets = BudgetFile::load(&dir.path().join(".tokentrimmer/budgets.toml")).unwrap();
        assert!(budgets.is_warn_only());
        assert_eq!(budgets.global.unwrap().max_pr_delta_usd, 5.0);
        assert_eq!(budgets.globs["src/**"].max_call_usd, 0.25);

        let wf = fs::read_to_string(
            dir.path()
                .join(".github/workflows/tokentrimmer-inspect.yml"),
        )
        .unwrap();
        assert!(wf.contains("security-events: write"));
        assert!(wf.contains("upload-sarif: true"));
        assert!(!wf.contains("include-findings: true"));
        assert!(wf.contains("fail-on-cost-increase: false"));
        assert!(wf.contains("sarif-fail-on: critical"));
    }

    #[test]
    fn dry_run_writes_nothing_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let opts = InitOptions {
            path: dir.path().to_path_buf(),
            dry_run: true,
            ..Default::default()
        };
        let outcome = scaffold(&opts).unwrap();
        assert!(outcome
            .files
            .iter()
            .all(|f| f.status == FileStatus::WouldCreate));
        assert!(!dir.path().join(".tokentrimmer/budgets.toml").exists());
        assert!(!dir
            .path()
            .join(".github/workflows/tokentrimmer-inspect.yml")
            .exists());
    }

    #[test]
    fn default_does_not_clobber_existing_files_and_force_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let budgets_path = dir.path().join(".tokentrimmer/budgets.toml");
        fs::create_dir_all(budgets_path.parent().unwrap()).unwrap();
        fs::write(&budgets_path, "[global]\nmax_pr_delta_usd = 0.01\n").unwrap();

        // Without --force: existing file is preserved, missing workflow is created.
        let first = scaffold(&InitOptions {
            path: dir.path().to_path_buf(),
            max_pr_delta_usd: 9.0,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(first.files[0].status, FileStatus::SkippedExisting);
        assert_eq!(first.files[1].status, FileStatus::Created);
        assert!(fs::read_to_string(&budgets_path)
            .unwrap()
            .contains("max_pr_delta_usd = 0.01"));

        // With --force: both existing files are overwritten cleanly.
        let second = scaffold(&InitOptions {
            path: dir.path().to_path_buf(),
            max_pr_delta_usd: 9.0,
            force: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(second.files[0].status, FileStatus::Overwritten);
        assert_eq!(second.files[1].status, FileStatus::Overwritten);
        assert!(fs::read_to_string(&budgets_path)
            .unwrap()
            .contains("max_pr_delta_usd = 9.0"));
    }

    #[test]
    fn pre_commit_flag_creates_updates_and_skips_idempotently() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Fresh repo: creates .pre-commit-config.yaml with pinned rev & hook.
        let fresh = scaffold(&InitOptions {
            path: dir.path().to_path_buf(),
            pre_commit: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(fresh.files.len(), 3);
        assert_eq!(
            fresh.files[2].relative_path,
            PathBuf::from(".pre-commit-config.yaml")
        );
        assert_eq!(fresh.files[2].status, FileStatus::Created);

        let pc_path = dir.path().join(".pre-commit-config.yaml");
        let pc_text = fs::read_to_string(&pc_path).unwrap();
        assert!(pc_text.contains("repo: https://github.com/tokentrimmer/tokentrimmer"));
        assert!(pc_text.contains(PINNED_COMMIT_SHA));
        assert!(pc_text.contains(DEFAULT_RELEASE_TAG));
        assert!(pc_text.contains("- id: tt-inspect"));
        assert!(pc_text.contains(r#"args: ["--staged", "--fail-on", "high"]"#));

        // 2. Re-running without --force skips existing tt-inspect hook without duplicating.
        let rerun = scaffold(&InitOptions {
            path: dir.path().to_path_buf(),
            pre_commit: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(rerun.files[2].status, FileStatus::SkippedExisting);
        assert_eq!(fs::read_to_string(&pc_path).unwrap(), pc_text);

        // 3. Existing .pre-commit-config.yaml with other hooks gets updated cleanly.
        let existing_dir = tempfile::tempdir().unwrap();
        let existing_pc = existing_dir.path().join(".pre-commit-config.yaml");
        let existing_yaml = "repos:\n- repo: https://github.com/astral-sh/ruff-pre-commit\n  rev: v0.8.0\n  hooks:\n    - id: ruff\n";
        fs::write(&existing_pc, existing_yaml).unwrap();

        // Dry run previews WouldUpdate without mutating disk.
        let dry = scaffold(&InitOptions {
            path: existing_dir.path().to_path_buf(),
            pre_commit: true,
            advisory: true,
            dry_run: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(dry.files[2].status, FileStatus::WouldUpdate);
        assert_eq!(fs::read_to_string(&existing_pc).unwrap(), existing_yaml);

        // Real run appends tt-inspect matching 0-space `- repo:` indent and advisory args.
        let updated = scaffold(&InitOptions {
            path: existing_dir.path().to_path_buf(),
            pre_commit: true,
            advisory: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(updated.files[2].status, FileStatus::Updated);
        let merged = fs::read_to_string(&existing_pc).unwrap();
        assert!(merged.contains("ruff-pre-commit"));
        assert!(merged.contains("\n- repo: https://github.com/tokentrimmer/tokentrimmer\n"));
        assert!(merged.contains("- id: tt-inspect"));
        assert!(merged.contains(r#"args: ["--staged", "--fail-on", "critical"]"#));

        // 4. --force overwrites cleanly.
        let forced = scaffold(&InitOptions {
            path: existing_dir.path().to_path_buf(),
            pre_commit: true,
            force: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(forced.files[2].status, FileStatus::Overwritten);
        let overwritten = fs::read_to_string(&existing_pc).unwrap();
        assert!(!overwritten.contains("ruff-pre-commit"));
        assert!(overwritten.contains("- id: tt-inspect"));
    }
}
