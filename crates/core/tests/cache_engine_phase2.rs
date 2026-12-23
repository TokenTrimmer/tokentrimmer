//! Route-level integration tests for Phase 2 prompt-cache engine features:
//! 1. Anthropic 5m vs 1h cache-write cost accounting & `/v1/messages` passthrough.
//! 2. OpenAI `prompt_cache_key` & `prompt_cache_retention` end-to-end passthrough.
//! 3. Opt-in deterministic tool-schema canonicalization (`X-TokenTrimmer-Canonicalize-Tools`)
//!    on both `/v1/chat/completions` and `/v1/messages`.

mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::stream::{BoxStream, StreamExt};
use serde_json::{json, Value};
use tower::util::ServiceExt;

use tt_core::{build_router, AppState, ProviderRegistry};
use tt_shared::{
    messages::{Choice, Message, MessageContent},
    pricing::Capability,
    ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse, EmbeddingsRequest,
    EmbeddingsResponse, ModelInfo, ModelPricing, Provider, ProviderError, RequestContext, Usage,
};

struct CapturingProvider {
    id: &'static str,
    model_id: &'static str,
    pricing: ModelPricing,
    usage: Usage,
    captured: Arc<Mutex<Vec<ChatCompletionRequest>>>,
}

#[async_trait]
impl Provider for CapturingProvider {
    fn id(&self) -> &'static str {
        self.id
    }

    fn models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo {
            id: self.model_id.into(),
            provider: self.id.into(),
            capabilities: vec![
                Capability::Text,
                Capability::Tools,
                Capability::PromptCaching,
            ],
            max_input_tokens: 200_000,
            max_output_tokens: 16_000,
        }]
    }

    fn pricing(&self, _: &str) -> Option<ModelPricing> {
        Some(self.pricing.clone())
    }

    async fn chat_completion(
        &self,
        req: ChatCompletionRequest,
        _ctx: &RequestContext,
    ) -> Result<ChatCompletionResponse, ProviderError> {
        self.captured.lock().unwrap().push(req.clone());
        Ok(ChatCompletionResponse {
            id: "msg_phase2".into(),
            object: "chat.completion".into(),
            created: 0,
            model: req.model,
            choices: vec![Choice {
                index: 0,
                message: Message::Assistant {
                    content: Some(MessageContent::Text("ok".into())),
                    tool_calls: vec![],
                    name: None,
                },
                finish_reason: Some("stop".into()),
            }],
            usage: self.usage.clone(),
        })
    }

    async fn chat_completion_stream(
        &self,
        _req: ChatCompletionRequest,
        _ctx: &RequestContext,
    ) -> Result<BoxStream<'static, Result<ChatCompletionChunk, ProviderError>>, ProviderError> {
        Ok(futures::stream::iter(vec![]).boxed())
    }

    async fn embeddings(
        &self,
        _req: EmbeddingsRequest,
        _ctx: &RequestContext,
    ) -> Result<EmbeddingsResponse, ProviderError> {
        Err(ProviderError::Unsupported("no".into()))
    }
}

fn sonnet_pricing() -> ModelPricing {
    ModelPricing {
        input_per_million: 3.0,
        output_per_million: 15.0,
        cached_input_per_million: Some(0.30),
        cache_write_per_million: Some(3.75),
        batch_input_per_million: Some(1.50),
        batch_output_per_million: Some(7.50),
        flex_input_per_million: None,
        flex_output_per_million: None,
        prompt_cache_min_tokens: Some(2048),
        effective_at: chrono::Utc::now(),
        verified_at: None,
    }
}

fn openai_pricing() -> ModelPricing {
    ModelPricing {
        input_per_million: 5.0,
        output_per_million: 30.0,
        cached_input_per_million: Some(0.50),
        cache_write_per_million: None,
        batch_input_per_million: Some(2.50),
        batch_output_per_million: Some(15.0),
        flex_input_per_million: Some(2.50),
        flex_output_per_million: Some(15.0),
        prompt_cache_min_tokens: Some(1024),
        effective_at: chrono::Utc::now(),
        verified_at: None,
    }
}

fn build_app(
    id: &'static str,
    model_id: &'static str,
    pricing: ModelPricing,
    usage: Usage,
) -> (axum::Router, Arc<Mutex<Vec<ChatCompletionRequest>>>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(CapturingProvider {
        id,
        model_id,
        pricing,
        usage,
        captured: Arc::clone(&captured),
    }));
    let state = AppState::new(registry);
    (build_router(state), captured)
}

#[tokio::test]
async fn messages_route_prices_mixed_5m_1h_writes_and_emits_cache_creation_breakdown() {
    // 1M cache writes = 400k (5m @ $3.75/M = $1.50) + 600k (1h @ $6.00/M = $3.60)
    // + 500k cache read (@ $0.30/M = $0.15) + 500k fresh (@ $3.00/M = $1.50)
    // + 100k output (@ $15.00/M = $1.50) => $8.250000
    let usage = Usage {
        prompt_tokens: 2_000_000,
        completion_tokens: 100_000,
        total_tokens: 2_100_000,
        cached_tokens: 500_000,
        cache_creation_input_tokens: Some(1_000_000),
        cache_creation_5m_input_tokens: Some(400_000),
        cache_creation_1h_input_tokens: Some(600_000),
        cache_read_input_tokens: Some(500_000),
    };
    let (app, _) = build_app("anthropic", "claude-sonnet-4-6", sonnet_pricing(), usage);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .header("x-api-key", "sk-ant-test")
        .body(Body::from(
            json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 128,
                "messages": [{"role": "user", "content": "hi"}]
            })
            .to_string(),
        ))
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let cost_hdr: f64 = resp
        .headers()
        .get("x-tokentrimmer-cost-usd")
        .expect("cost header present")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        (cost_hdr - 8.25).abs() < 1e-6,
        "expected $8.25 for mixed 5m+1h cache writes, got {cost_hdr}"
    );

    let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(v["usage"]["input_tokens"], 500_000);
    assert_eq!(v["usage"]["cache_read_input_tokens"], 500_000);
    assert_eq!(v["usage"]["cache_creation_input_tokens"], 1_000_000);
    assert_eq!(
        v["usage"]["cache_creation"],
        json!({
            "ephemeral_5m_input_tokens": 400_000,
            "ephemeral_1h_input_tokens": 600_000
        })
    );
}

#[tokio::test]
async fn chat_completions_passes_through_prompt_cache_key_and_retention() {
    let usage = Usage {
        prompt_tokens: 100,
        completion_tokens: 20,
        total_tokens: 120,
        cached_tokens: 0,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        cache_read_input_tokens: None,
    };
    let (app, captured) = build_app("openai", "gpt-5.5", openai_pricing(), usage);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer sk-test")
        .body(Body::from(
            json!({
                "model": "gpt-5.5",
                "messages": [{"role": "user", "content": "hi"}],
                "prompt_cache_key": "agent-v3-static",
                "prompt_cache_retention": "24h"
            })
            .to_string(),
        ))
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let recorded = captured.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].prompt_cache_key.as_deref(),
        Some("agent-v3-static")
    );
    assert_eq!(recorded[0].prompt_cache_retention.as_deref(), Some("24h"));

    // Confirm serialized OpenAI upstream payload carries both fields verbatim.
    let wire = tt_provider_openai::translate::translate_request(recorded[0].clone()).unwrap();
    let wire_val = serde_json::to_value(&wire).unwrap();
    assert_eq!(wire_val["prompt_cache_key"], "agent-v3-static");
    assert_eq!(wire_val["prompt_cache_retention"], "24h");
}

#[tokio::test]
async fn canonicalize_tools_header_default_off_and_opt_in_byte_identical_on_chat() {
    let usage = Usage::default();
    let (app, captured) = build_app("openai", "gpt-5.5", openai_pricing(), usage);

    let payload_order_a = r#"{
        "model": "gpt-5.5",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [
            {
                "type": "function",
                "function": {
                    "name": "zeta_tool",
                    "description": "Z",
                    "parameters": {
                        "type": "object",
                        "required": ["b", "a"],
                        "properties": {
                            "z": {"type": "string", "description": "last"},
                            "a": {"description": "first", "type": "number"}
                        }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "alpha_tool",
                    "description": "A",
                    "parameters": {"properties": {"y": {"type": "boolean"}, "x": {"type": "string"}}, "type": "object"}
                }
            }
        ]
    }"#;

    let payload_order_b = r#"{
        "model": "gpt-5.5",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [
            {
                "type": "function",
                "function": {
                    "name": "alpha_tool",
                    "description": "A",
                    "parameters": {"type": "object", "properties": {"x": {"type": "string"}, "y": {"type": "boolean"}}}
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "zeta_tool",
                    "description": "Z",
                    "parameters": {
                        "properties": {
                            "a": {"type": "number", "description": "first"},
                            "z": {"description": "last", "type": "string"}
                        },
                        "required": ["b", "a"],
                        "type": "object"
                    }
                }
            }
        ]
    }"#;

    // 1. Default OFF (no header): original tool order and schema key order untouched.
    let resp_off = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-test")
                .body(Body::from(payload_order_a))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_off.status(), StatusCode::OK);

    // 2. Opt-in with `1` on payload A and `TRUE` on payload B.
    let resp_a = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-test")
                .header("X-TokenTrimmer-Canonicalize-Tools", "1")
                .body(Body::from(payload_order_a))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_a.status(), StatusCode::OK);

    let resp_b = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer sk-test")
                .header("X-TokenTrimmer-Canonicalize-Tools", "TRUE")
                .body(Body::from(payload_order_b))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_b.status(), StatusCode::OK);

    let recorded = captured.lock().unwrap();
    assert_eq!(recorded.len(), 3);

    // Default-off preserved original order (`zeta_tool` first).
    assert_eq!(recorded[0].tools[0].function.name, "zeta_tool");
    assert_eq!(recorded[0].tools[1].function.name, "alpha_tool");

    // Opt-in sorted both and produced byte-identical upstream OpenAI wire JSON.
    let wire_a = serde_json::to_string(
        &tt_provider_openai::translate::translate_request(recorded[1].clone()).unwrap(),
    )
    .unwrap();
    let wire_b = serde_json::to_string(
        &tt_provider_openai::translate::translate_request(recorded[2].clone()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        wire_a, wire_b,
        "canonicalized OpenAI JSON must match byte-for-byte"
    );
    assert_eq!(recorded[1].tools[0].function.name, "alpha_tool");
    assert_eq!(recorded[1].tools[1].function.name, "zeta_tool");
}

#[tokio::test]
async fn canonicalize_tools_header_preserves_trailing_cache_control_on_messages() {
    let usage = Usage::default();
    let (app, captured) = build_app("anthropic", "claude-sonnet-4-6", sonnet_pricing(), usage);

    let payload_unsorted = r#"{
        "model": "claude-sonnet-4-6",
        "max_tokens": 128,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [
            {
                "name": "write_file",
                "description": "Write",
                "input_schema": {"type": "object", "properties": {"path": {"type": "string"}, "body": {"type": "string"}}}
            },
            {
                "name": "read_file",
                "description": "Read",
                "input_schema": {"properties": {"path": {"type": "string"}}, "type": "object"},
                "cache_control": {"type": "ephemeral", "ttl": "1h"}
            }
        ]
    }"#;

    let payload_sorted = r#"{
        "model": "claude-sonnet-4-6",
        "max_tokens": 128,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [
            {
                "name": "read_file",
                "description": "Read",
                "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}
            },
            {
                "name": "write_file",
                "description": "Write",
                "input_schema": {"properties": {"body": {"type": "string"}, "path": {"type": "string"}}, "type": "object"},
                "cache_control": {"type": "ephemeral", "ttl": "1h"}
            }
        ]
    }"#;

    for payload in [payload_unsorted, payload_sorted] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/messages")
                    .header("content-type", "application/json")
                    .header("x-api-key", "sk-ant-test")
                    .header("X-TokenTrimmer-Canonicalize-Tools", "true")
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    let recorded = captured.lock().unwrap();
    assert_eq!(recorded.len(), 2);

    let anthropic_a =
        tt_provider_anthropic::translate::translate_request(recorded[0].clone()).unwrap();
    let anthropic_b =
        tt_provider_anthropic::translate::translate_request(recorded[1].clone()).unwrap();

    let wire_a = serde_json::to_string(&anthropic_a).unwrap();
    let wire_b = serde_json::to_string(&anthropic_b).unwrap();
    assert_eq!(
        wire_a, wire_b,
        "canonicalized Anthropic upstream JSON must be byte-identical"
    );

    // Trailing `cache_control` breakpoint MUST stay on the last tool (`write_file`), NOT move to `read_file`.
    assert_eq!(anthropic_a.tools[0].name, "read_file");
    assert!(anthropic_a.tools[0].cache_control.is_none());
    assert_eq!(anthropic_a.tools[1].name, "write_file");
    assert_eq!(
        anthropic_a.tools[1]
            .cache_control
            .as_ref()
            .and_then(|c| c.ttl.as_deref()),
        Some("1h")
    );
}

async fn build_routed_app(
    id: &'static str,
    model_id: &'static str,
    pricing: ModelPricing,
    canonicalize_tools: bool,
) -> (axum::Router, String, Arc<Mutex<Vec<ChatCompletionRequest>>>) {
    use tt_auth::{
        keys::{issue, Environment},
        InMemoryKeyStore, KeyStore,
    };
    use tt_routing::{
        CachingRoutingStore, InMemoryRoutingStore, Route, RouteAction, RouteConditions,
        RoutingStore,
    };
    use tt_telemetry::audit::{Actor, InMemoryAuditWriter};
    use uuid::Uuid;

    let captured = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(CapturingProvider {
        id,
        model_id,
        pricing,
        usage: Usage::default(),
        captured: Arc::clone(&captured),
    }));

    let org_id = Uuid::now_v7();
    let raw_key_store = InMemoryKeyStore::new();
    let audit = InMemoryAuditWriter::new();
    let plaintext = issue(
        &raw_key_store,
        &audit,
        org_id,
        "route-canon-key",
        Environment::Live,
        Actor::System,
    )
    .await
    .expect("issue key")
    .plaintext;
    let key_store: Arc<dyn KeyStore> = Arc::new(raw_key_store);

    let routes = Arc::new(InMemoryRoutingStore::new());
    routes.set_routes(
        org_id,
        vec![Route {
            id: Uuid::now_v7(),
            name: "route-canonicalize-tools".into(),
            priority: 100,
            enabled: true,
            paused: false,
            when: RouteConditions {
                model_in: vec![model_id.into()],
                ..Default::default()
            },
            then: RouteAction {
                target_model: Some(model_id.into()),
                canonicalize_tools,
                ..Default::default()
            },
        }],
    );

    let state = AppState::new(registry)
        .with_key_store(key_store)
        .with_credential_store(common::provider_keys())
        .with_routing_store(Arc::new(CachingRoutingStore::new(
            routes as Arc<dyn RoutingStore>,
        )));
    (build_router(state), plaintext, captured)
}

#[tokio::test]
async fn route_canonicalize_tools_modifier_triggers_on_chat_completions_without_header() {
    let payload = r#"{
        "model": "gpt-5.4",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [
            {
                "type": "function",
                "function": {
                    "name": "zeta_tool",
                    "description": "Z",
                    "parameters": {"type": "object", "properties": {"z": {"type": "string"}, "a": {"type": "number"}}}
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "alpha_tool",
                    "description": "A",
                    "parameters": {"properties": {"x": {"type": "string"}}, "type": "object"}
                }
            }
        ]
    }"#;

    let (app_on, key_on, cap_on) =
        build_routed_app("openai", "gpt-5.4", openai_pricing(), true).await;
    let resp_on = app_on
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {key_on}"))
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_on.status(), StatusCode::OK);
    {
        let rec_on = cap_on.lock().unwrap();
        assert_eq!(rec_on.len(), 1);
        assert_eq!(rec_on[0].tools[0].function.name, "alpha_tool");
        assert_eq!(rec_on[0].tools[1].function.name, "zeta_tool");
    }

    let (app_off, key_off, cap_off) =
        build_routed_app("openai", "gpt-5.4", openai_pricing(), false).await;
    let resp_off = app_off
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {key_off}"))
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_off.status(), StatusCode::OK);
    let rec_off = cap_off.lock().unwrap();
    assert_eq!(rec_off.len(), 1);
    assert_eq!(rec_off[0].tools[0].function.name, "zeta_tool");
    assert_eq!(rec_off[0].tools[1].function.name, "alpha_tool");
}

#[tokio::test]
async fn route_canonicalize_tools_modifier_preserves_trailing_cache_control_on_messages_without_header(
) {
    let (app, key, captured) =
        build_routed_app("anthropic", "claude-sonnet-4-6", sonnet_pricing(), true).await;

    let payload = r#"{
        "model": "claude-sonnet-4-6",
        "max_tokens": 128,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [
            {
                "name": "write_file",
                "description": "Write",
                "input_schema": {"type": "object", "properties": {"path": {"type": "string"}, "body": {"type": "string"}}}
            },
            {
                "name": "read_file",
                "description": "Read",
                "input_schema": {"properties": {"path": {"type": "string"}}, "type": "object"},
                "cache_control": {"type": "ephemeral", "ttl": "1h"}
            }
        ]
    }"#;

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .header("x-api-key", key)
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let recorded = captured.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    let anthropic =
        tt_provider_anthropic::translate::translate_request(recorded[0].clone()).unwrap();
    assert_eq!(anthropic.tools[0].name, "read_file");
    assert!(anthropic.tools[0].cache_control.is_none());
    assert_eq!(anthropic.tools[1].name, "write_file");
    assert_eq!(
        anthropic.tools[1]
            .cache_control
            .as_ref()
            .and_then(|c| c.ttl.as_deref()),
        Some("1h")
    );
}
