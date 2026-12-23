//! The retired-model check, compiled for the browser.
//!
//! The website's shutdown checker calls this for each file. The files never
//! leave the visitor's browser. The rules are the ones `tt-inspect` runs, so the
//! page and the command line agree.

#[cfg(any(target_arch = "wasm32", test))]
mod c_alloc;

use std::path::Path;

use serde::Serialize;
use tt_inspect_core::walk::{is_skipped_path, is_test_path, MAX_FILE_SIZE};
use tt_inspect_core::Language;
use tt_inspect_rules_tier1::model_migration::{
    retired_model_calls, retired_model_mentions, talks_to_another_service,
};
use tt_inspect_rules_tier1::model_retirements::{
    model_retirements, ModelRetirement, RETIREMENTS_AS_OF,
};
use wasm_bindgen::prelude::wasm_bindgen;

/// How a file is read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Parsed, so calls can be confirmed.
    Parsed(Language),
    /// Searched for model names in quotes.
    OtherCode,
    /// Searched for model names with or without quotes.
    Settings,
}

fn kind_of(path: &Path) -> Option<Kind> {
    let name = path.file_name()?.to_str()?;
    if name.starts_with(".env") {
        return Some(Kind::Settings);
    }
    let is_generated = [".min.js", "-lock.json", "-lock.yaml", ".lock.json"]
        .iter()
        .any(|suffix| name.ends_with(suffix));
    if is_generated {
        return None;
    }
    let extension = path.extension()?.to_str()?;
    match Language::from_extension(extension) {
        Some(Language::Markdown) => None,
        Some(language) => Some(Kind::Parsed(language)),
        None => match extension {
            "go" | "rb" | "java" | "kt" | "cs" | "php" | "rs" | "swift" | "scala" | "ex"
            | "vue" | "svelte" | "astro" | "ipynb" => Some(Kind::OtherCode),
            "yaml" | "yml" | "json" | "toml" | "ini" | "cfg" | "properties" => Some(Kind::Settings),
            _ => None,
        },
    }
}

/// Whether the checker reads a file, given its path in the repository and its
/// size. Test code, installed packages and build output are left out.
#[wasm_bindgen]
#[must_use]
pub fn wants_file(path: &str, bytes: u32) -> bool {
    let path = Path::new(path);
    u64::from(bytes) <= MAX_FILE_SIZE
        && kind_of(path).is_some()
        && !is_skipped_path(path)
        && !is_test_path(path)
}

#[derive(Serialize)]
struct Report {
    calls: Vec<Call>,
    mentions: Vec<Mention>,
    /// The file points its client at Azure, a proxy or another service.
    other_service: bool,
}

#[derive(Serialize)]
struct Retired {
    model: &'static str,
    vendor: &'static str,
    shutdown: &'static str,
    replacement: &'static str,
    /// `false` when the replacement works through a different endpoint.
    name_change_only: bool,
}

impl From<ModelRetirement> for Retired {
    fn from(r: ModelRetirement) -> Self {
        Self {
            model: r.model,
            vendor: r.vendor,
            shutdown: r.shutdown,
            replacement: r.replacement,
            name_change_only: r.name_change_only,
        }
    }
}

#[derive(Serialize)]
struct Call {
    line: u32,
    model_line: u32,
    #[serde(flatten)]
    retired: Retired,
    obstacles: Vec<String>,
}

#[derive(Serialize)]
struct Mention {
    line: u32,
    #[serde(flatten)]
    retired: Retired,
}

fn report(path: &str, source: &str) -> Report {
    let kind = kind_of(Path::new(path));
    let mentions = retired_model_mentions(source, kind == Some(Kind::Settings));
    let other_service = talks_to_another_service(source);
    let calls = match kind {
        // A call has to name its model, so most files need no parsing.
        Some(Kind::Parsed(language)) if !other_service && !mentions.is_empty() => {
            retired_model_calls(source, language)
        }
        _ => vec![],
    };
    let mentions = mentions
        .into_iter()
        .filter(|m| {
            !calls
                .iter()
                .any(|c| c.model_line == m.line && c.retirement == m.retirement)
        })
        .map(|m| Mention {
            line: m.line,
            retired: m.retirement.into(),
        })
        .collect();
    Report {
        calls: calls
            .into_iter()
            .map(|c| Call {
                line: c.line,
                model_line: c.model_line,
                retired: c.retirement.into(),
                obstacles: c.obstacles,
            })
            .collect(),
        mentions,
        other_service,
    }
}

/// Check one file. Returns JSON: `{calls, mentions, other_service}`.
#[wasm_bindgen]
#[must_use]
pub fn check_file(path: &str, source: &str) -> String {
    serde_json::to_string(&report(path, source)).unwrap_or_default()
}

#[derive(Serialize)]
struct Table {
    /// When the vendors' shutdown pages were last read, as `YYYY-MM-DD`.
    as_of: &'static str,
    models: Vec<Retired>,
}

/// Every shutdown the checker knows about, as JSON: `{as_of, models}`.
#[wasm_bindgen]
#[must_use]
pub fn retirement_table() -> String {
    let table = Table {
        as_of: RETIREMENTS_AS_OF,
        models: model_retirements().map(Retired::from).collect(),
    };
    serde_json::to_string(&table).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_source_and_settings_but_not_tests_or_packages() {
        for path in [
            "app/main.py",
            "src/a.tsx",
            "config/llm.yaml",
            ".env.example",
            "cmd/x.go",
        ] {
            assert!(wants_file(path, 100), "should read {path}");
        }
        for path in [
            "README.md",
            "tests/test_app.py",
            "node_modules/x/index.js",
            ".venv/lib/a.py",
            "package-lock.json",
            "logo.png",
            "Makefile",
        ] {
            assert!(!wants_file(path, 100), "should skip {path}");
        }
        assert!(!wants_file("app/main.py", 2_000_000));
    }

    #[test]
    fn a_confirmed_call_is_not_listed_again_as_a_mention() {
        let r = report(
            "a.py",
            "M = \"gpt-4o\"\nD = \"gpt-4\"\nc.responses.create(model=M, input=q)\n",
        );
        assert_eq!(r.calls.len(), 1);
        let mentioned: Vec<_> = r
            .mentions
            .iter()
            .map(|m| (m.line, m.retired.model))
            .collect();
        assert_eq!(mentioned, [(2, "gpt-4")]);
    }

    #[test]
    fn another_service_gets_mentions_and_no_confirmed_calls() {
        let r = report(
            "a.py",
            "c = AzureOpenAI()\nc.chat.completions.create(model=\"gpt-4o\", messages=[])\n",
        );
        assert!(r.other_service && r.calls.is_empty());
        assert_eq!(r.mentions.len(), 1);
    }

    #[test]
    fn the_table_lists_every_model_once() {
        let json: serde_json::Value =
            serde_json::from_str(&retirement_table()).expect("valid JSON");
        let models = json["models"].as_array().expect("array");
        let mut names: Vec<_> = models.iter().map(|m| m["model"].as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), models.len());
        assert!(names.contains(&Some("gpt-4o")));
        assert_eq!(json["as_of"].as_str().map(str::len), Some(10));
    }

    #[test]
    fn json_has_the_fields_the_page_reads() {
        let json: serde_json::Value = serde_json::from_str(&check_file(
            "a.ts",
            "c.responses.create({ model: 'gpt-4o', temperature: 0, input });",
        ))
        .expect("valid JSON");
        let call = &json["calls"][0];
        assert_eq!(call["model"], "gpt-4o");
        assert_eq!(call["shutdown"], "2027-01-14");
        assert_eq!(call["replacement"], "gpt-6-luna");
        assert_eq!(call["line"], 1);
        assert_eq!(call["model_line"], 1);
        assert_eq!(call["name_change_only"], true);
        assert!(call["obstacles"][0]
            .as_str()
            .expect("text")
            .contains("temperature"));
    }
}
