//! `explain_rule` — 100% offline, read-only plain-English TokenTrimmer Inspect
//! rule explainer and rule catalog browser.
//!
//! Zero network calls, zero API key required. Reads directly from the compiled
//! Tier-1 rule catalog (`tt_inspect_rules_tier1::catalog`).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tt_inspect_cli::explain::filter_catalog;
use tt_inspect_rules_tier1::catalog::{
    is_default_rule, lookup_rule, rule_catalog, suggest_similar_rule, RuleMetadata, RULE_CATEGORIES,
};

use crate::error::McpError;
use crate::protocol::ToolDef;
use crate::tools::Tool;

/// Offline, read-only MCP tool explaining any shipped Tier-1 Inspect rule in
/// plain English or listing rules filtered by category / autofix support.
pub struct ExplainRuleTool;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    rule_id: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    autofixable_only: Option<bool>,
}

#[derive(Serialize)]
struct RuleDetailJson<'a> {
    #[serde(flatten)]
    metadata: &'a RuleMetadata,
    runs_by_default: bool,
    docs_url: String,
    cli_command: String,
}

impl<'a> From<&'a RuleMetadata> for RuleDetailJson<'a> {
    fn from(metadata: &'a RuleMetadata) -> Self {
        Self {
            metadata,
            runs_by_default: is_default_rule(metadata.id),
            docs_url: metadata.docs_url(),
            cli_command: metadata.cli_command(),
        }
    }
}

#[async_trait]
impl Tool for ExplainRuleTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "explain_rule",
            description: "Explain any TokenTrimmer Inspect Tier-1 static-analysis rule in plain \
                English (what it catches, why it costs money, how to fix it, autofix status, \
                docs_url, and cli_command), or list every rule, default and experimental, filtered by category \
                and/or autofixable_only. 100% offline and read-only — no API key required.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "rule_id": {
                        "type": "string",
                        "description": "Optional exact Tier-1 rule ID (e.g. 'cache-anthropic-ttl-order-invalid'). When set, returns full plain-English rule metadata, docs_url, and cli_command; unknown IDs fail with a suggestion."
                    },
                    "category": {
                        "type": "string",
                        "description": format!(
                            "Optional category filter when listing rules without rule_id ({}).",
                            RULE_CATEGORIES.join(", ")
                        )
                    },
                    "autofixable_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true and rule_id is omitted, return only rules with default deterministic AST autofix support."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, params: Value) -> Result<Value, McpError> {
        let inp: Input = if params.is_null() {
            Input::default()
        } else {
            serde_json::from_value(params).map_err(|e| McpError::InvalidParams(e.to_string()))?
        };

        if let Some(raw_id) = inp.rule_id.as_deref() {
            let trimmed = raw_id.trim();
            if trimmed.is_empty() {
                return Err(McpError::InvalidParams(
                    "rule_id must not be blank".to_string(),
                ));
            }
            let Some(meta) = lookup_rule(trimmed) else {
                if let Some(suggestion) = suggest_similar_rule(trimmed) {
                    return Err(McpError::InvalidParams(format!(
                        "unknown rule_id '{trimmed}'; did you mean '{suggestion}'?"
                    )));
                }
                return Err(McpError::InvalidParams(format!(
                    "unknown rule_id '{trimmed}'. Call explain_rule without rule_id to list all available rules."
                )));
            };
            return serde_json::to_value(RuleDetailJson::from(meta))
                .map_err(|e| McpError::Internal(e.to_string()));
        }

        let matched = filter_catalog(
            inp.category.as_deref(),
            inp.autofixable_only.unwrap_or(false),
        )
        .map_err(McpError::InvalidParams)?;

        let rules: Vec<RuleDetailJson<'_>> =
            matched.into_iter().map(RuleDetailJson::from).collect();

        Ok(json!({
            "total_rules": rule_catalog().len(),
            "matched_count": rules.len(),
            "rules": rules,
        }))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::ExplainRuleTool;
    use crate::error::McpError;
    use crate::tools::Tool;

    #[tokio::test]
    async fn explain_rule_returns_full_metadata_docs_url_and_cli_command_for_valid_id() {
        let out = ExplainRuleTool
            .call(json!({ "rule_id": "cache-anthropic-ttl-order-invalid" }))
            .await
            .unwrap();
        assert_eq!(out["id"], json!("cache-anthropic-ttl-order-invalid"));
        assert_eq!(out["title"], json!("Anthropic Cache TTL Order Invalid"));
        assert_eq!(out["category"], json!("Prompt Cache"));
        assert_eq!(out["severity"], json!("critical"));
        assert_eq!(out["autofixable"], json!(true));
        assert!(out["what_it_catches"].as_str().unwrap().contains("5m"));
        assert!(out["why_it_costs_money"]
            .as_str()
            .unwrap()
            .contains("HTTP 400"));
        assert!(out["how_to_fix"].as_str().unwrap().contains("1h"));
        assert_eq!(
            out["docs_url"],
            json!("https://tokentrimmer.com/inspect/cache-anthropic-ttl-order-invalid")
        );
        assert_eq!(
            out["cli_command"],
            json!("tt-inspect . --only cache-anthropic-ttl-order-invalid --fix-dry-run")
        );
    }

    #[tokio::test]
    async fn explain_rule_unknown_id_returns_invalid_params_with_suggestion() {
        let err = ExplainRuleTool
            .call(json!({ "rule_id": "model-deprected" }))
            .await
            .unwrap_err();
        match err {
            McpError::InvalidParams(msg) => {
                assert!(
                    msg.contains("did you mean 'model-deprecated'?"),
                    "expected suggestion in error: {msg}"
                );
            }
            other => panic!("expected InvalidParams, got: {other:?}"),
        }

        let blank_err = ExplainRuleTool
            .call(json!({ "rule_id": "   " }))
            .await
            .unwrap_err();
        assert!(matches!(blank_err, McpError::InvalidParams(_)));
    }

    #[tokio::test]
    async fn explain_rule_without_id_lists_and_filters_by_category_and_autofixable() {
        let all = ExplainRuleTool.call(json!({})).await.unwrap();
        assert_eq!(all["total_rules"], json!(45));
        assert_eq!(all["matched_count"], json!(45));
        assert_eq!(all["rules"].as_array().unwrap().len(), 45);

        let autofix = ExplainRuleTool
            .call(json!({ "autofixable_only": true }))
            .await
            .unwrap();
        assert_eq!(autofix["total_rules"], json!(45));
        assert_eq!(autofix["matched_count"], json!(25));
        for item in autofix["rules"].as_array().unwrap() {
            assert_eq!(item["autofixable"], json!(true));
            assert!(item["docs_url"]
                .as_str()
                .unwrap()
                .starts_with("https://tokentrimmer.com/inspect/"));
        }

        let loops = ExplainRuleTool
            .call(json!({ "category": "Agent Loops", "autofixable_only": true }))
            .await
            .unwrap();
        assert_eq!(loops["total_rules"], json!(45));
        assert_eq!(loops["matched_count"], json!(3));
        for item in loops["rules"].as_array().unwrap() {
            assert_eq!(item["category"], json!("Agent Loops"));
            assert_eq!(item["autofixable"], json!(true));
        }

        let bad_cat = ExplainRuleTool
            .call(json!({ "category": "bogus-category" }))
            .await
            .unwrap_err();
        assert!(matches!(bad_cat, McpError::InvalidParams(_)));
    }
}
