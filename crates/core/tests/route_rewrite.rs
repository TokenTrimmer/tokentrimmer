//! End-to-end test: plant a route, send a chat request, assert the gateway
//! rewrote the model and dispatched to the routed target.
//!
//! Mirrors the dashboard → tt-api → routes table → gateway loop without the
//! DB roundtrip: an [`InMemoryRoutingStore`] stands in for the Postgres
//! backend, wrapped in the production [`CachingRoutingStore`].

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::stream::{BoxStream, StreamExt};
use serde_json::json;
use tokio_util::task::TaskTracker;
use tower::util::ServiceExt;

use tt_auth::{
    keys::{issue, Environment},
    InMemoryKeyStore, KeyStore,
};
use tt_cache::memory::InMemoryL1Cache;
use tt_core::{build_router, AppState, ProviderRegistry};
use tt_routing::{
    CachingRoutingStore, InMemoryRoutingStore, Route, RouteAction, RouteConditions, RoutingStore,
    RoutingStoreError, RuntimeRoute,
};
use tt_shared::{
    messages::{Choice, Message, MessageContent},
    pricing::Capability,
    ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse, EmbeddingsRequest,
    EmbeddingsResponse, ModelInfo, ModelPricing, Provider, ProviderError, RequestContext, Usage,
};
use tt_telemetry::audit::{Actor, InMemoryAuditWriter};
use tt_telemetry::request_logs::InMemoryRequestLogWriter;
use uuid::Uuid;

/// Provider that records the model it was asked to serve.
struct RecordingProvider {
    served_models: Arc<Mutex<Vec<String>>>,
    calls: Arc<AtomicUsize>,
}

/// Test-only store that supplies the route definition and its immutable ledger
/// identity together. Its plain route accessor deliberately omits the ID, so
/// the integration test proves the production cache asks for runtime routes.
#[derive(Debug)]
struct VersionedRuntimeStore {
    org_id: Uuid,
    routes: Vec<RuntimeRoute>,
}

#[async_trait]
impl RoutingStore for VersionedRuntimeStore {
    async fn list_for_org(&self, org_id: Uuid) -> Result<Vec<Route>, RoutingStoreError> {
        Ok(if org_id == self.org_id {
            self.routes
                .iter()
                .map(|runtime| runtime.route.clone())
                .collect()
        } else {
            Vec::new()
        })
    }

    async fn list_runtime_for_org(
        &self,
        org_id: Uuid,
    ) -> Result<Vec<RuntimeRoute>, RoutingStoreError> {
        Ok(if org_id == self.org_id {
            self.routes.clone()
        } else {
            Vec::new()
        })
    }
}

#[async_trait]
impl Provider for RecordingProvider {
    fn id(&self) -> &'static str {
        "recording"
    }
    fn models(&self) -> Vec<ModelInfo> {
        vec![
            ModelInfo {
                id: "gpt-4o".into(),
                provider: "recording".into(),
                capabilities: vec![Capability::Text],
                max_input_tokens: 4096,
                max_output_tokens: 4096,
            },
            ModelInfo {
                id: "gpt-4o-mini".into(),
                provider: "recording".into(),
                capabilities: vec![Capability::Text],
                max_input_tokens: 4096,
                max_output_tokens: 4096,
            },
        ]
    }
    fn pricing(&self, model: &str) -> Option<ModelPricing> {
        // Model-aware so a downgrade route produces a measurable saving:
        // gpt-4o is ~33x the price of gpt-4o-mini on input, 25x on output.
        let (input_per_million, output_per_million) = match model {
            "gpt-4o" => (5.0, 15.0),
            "gpt-4o-mini" => (0.15, 0.6),
            _ => (1.0, 2.0),
        };
        Some(ModelPricing {
            input_per_million,
            output_per_million,
            cached_input_per_million: None,
            cache_write_per_million: None,
            batch_input_per_million: None,
            batch_output_per_million: None,
            flex_input_per_million: None,
            flex_output_per_million: None,
            prompt_cache_min_tokens: None,
            effective_at: chrono::Utc::now(),
            verified_at: None,
        })
    }
    async fn chat_completion(
        &self,
        req: ChatCompletionRequest,
        _ctx: &RequestContext,
    ) -> Result<ChatCompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.served_models.lock().unwrap().push(req.model.clone());
        Ok(ChatCompletionResponse {
            id: "chatcmpl-rec".into(),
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
            usage: Usage {
                prompt_tokens: 5,
                completion_tokens: 5,
                total_tokens: 10,
                cached_tokens: 0,
                cache_creation_input_tokens: None,
                cache_creation_5m_input_tokens: None,
                cache_creation_1h_input_tokens: None,
                cache_read_input_tokens: None,
            },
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

fn chat_request(model: &str, bearer: &str) -> Request<Body> {
    let body = json!({
        "model": model,
        "messages": [{ "role": "user", "content": "hello world" }],
        "stream": false,
    });
    Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// Provision an org with an issued live key + plumbed key store.
async fn issue_key_for(store: &InMemoryKeyStore, org_id: Uuid) -> String {
    let audit = InMemoryAuditWriter::new();
    let issued = issue(
        store,
        &audit,
        org_id,
        "test-key",
        Environment::Live,
        Actor::System,
    )
    .await
    .expect("issue tt_live_ key");
    issued.plaintext
}

#[tokio::test]
async fn route_rewrites_model_when_org_has_matching_rule() {
    let calls = Arc::new(AtomicUsize::new(0));
    let served = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(RecordingProvider {
        served_models: Arc::clone(&served),
        calls: Arc::clone(&calls),
    }));

    let raw_store = InMemoryKeyStore::new();
    let org_id = Uuid::now_v7();
    let plaintext = issue_key_for(&raw_store, org_id).await;
    let key_store: Arc<dyn KeyStore> = Arc::new(raw_store);

    // Plant a route: gpt-4o → gpt-4o-mini for this org.
    let routes_backing = Arc::new(InMemoryRoutingStore::new());
    let route_id = Uuid::now_v7();
    routes_backing.set_routes(
        org_id,
        vec![Route {
            paused: false,
            id: route_id,
            name: "downgrade-4o".into(),
            priority: 100,
            enabled: true,
            when: RouteConditions {
                model_in: vec!["gpt-4o".into()],
                ..Default::default()
            },
            then: RouteAction {
                workflow: None,
                format_switch: None,
                diff: false,
                auto_pause: false,
                pause_floor_pass_rate: None,
                pause_min_verdicts: None,
                minify_json: false,
                reasoning_max_effort: None,
                reasoning_budget_tokens: None,
                agentic_budget: None,
                target_model: Some("gpt-4o-mini".into()),
                fallbacks: Vec::new(),
                disable_cache: false,
                max_cost_usd: None,
                flex: false,
                batch: false,
                compress: false,
                doc_compaction: false,
                document_lane: false,
                content_compress: false,
                canonicalize_tools: false,
                redact: false,
                traffic_pct: None,
                shadow_model: None,
                panel: None,
            },
        }],
    );
    let routing = Arc::new(CachingRoutingStore::new(
        routes_backing as Arc<dyn RoutingStore>,
    ));

    let app = build_router(
        AppState::new(registry)
            .with_key_store(key_store)
            .with_credential_store(common::provider_keys())
            .with_routing_store(routing),
    );

    let resp = app
        .oneshot(chat_request("gpt-4o", &plaintext))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "provider should be called exactly once"
    );

    // Provider observed the REWRITTEN model — the dashboard wrote a route, the
    // gateway read it, the rewrite landed before dispatch.
    let saw = served.lock().unwrap().clone();
    assert_eq!(saw, vec!["gpt-4o-mini".to_string()]);

    // The response advertises the served model (which is now the routed target).
    assert_eq!(
        resp.headers()["x-tokentrimmer-model-used"]
            .to_str()
            .unwrap(),
        "gpt-4o-mini"
    );
}

/// A normal cache-miss request must retain the immutable ledger identity that
/// arrived with its route definition. This exercises the real runtime-store →
/// cache → engine → route-match → normal request-log path; the value is not a
/// route revision and cannot be reconstructed from the public `Route` shape.
#[tokio::test]
async fn normal_routed_cache_miss_logs_immutable_runtime_route_version() {
    let calls = Arc::new(AtomicUsize::new(0));
    let served = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(RecordingProvider {
        served_models: Arc::clone(&served),
        calls: Arc::clone(&calls),
    }));

    let raw_store = InMemoryKeyStore::new();
    let org_id = Uuid::now_v7();
    let plaintext = issue_key_for(&raw_store, org_id).await;
    let key_store: Arc<dyn KeyStore> = Arc::new(raw_store);
    let route_id = Uuid::now_v7();
    let route_version_id = 9_876_543_210_i64;
    let routing = Arc::new(CachingRoutingStore::new(Arc::new(VersionedRuntimeStore {
        org_id,
        routes: vec![RuntimeRoute {
            route: Route {
                paused: false,
                id: route_id,
                name: "versioned-downgrade".into(),
                priority: 100,
                enabled: true,
                when: RouteConditions {
                    model_in: vec!["gpt-4o".into()],
                    ..Default::default()
                },
                then: RouteAction {
                    target_model: Some("gpt-4o-mini".into()),
                    ..Default::default()
                },
            },
            route_version_id: Some(route_version_id),
        }],
    }) as Arc<dyn RoutingStore>));
    let writer = Arc::new(InMemoryRequestLogWriter::new());
    let tracker = TaskTracker::new();
    let app = build_router(
        AppState::new(registry)
            .with_key_store(key_store)
            .with_credential_store(common::provider_keys())
            .with_routing_store(routing)
            .with_request_log_writer(writer.clone())
            .with_telemetry_tracker(tracker.clone()),
    );

    let response = app
        .oneshot(chat_request("gpt-4o", &plaintext))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "normal request dispatches once"
    );
    assert_eq!(served.lock().unwrap().as_slice(), ["gpt-4o-mini"]);

    tracker.close();
    tracker.wait().await;
    let rows = writer.rows();
    assert_eq!(rows.len(), 1, "normal request writes one telemetry row");
    assert!(!rows[0].cached, "this is the normal cache-miss log path");
    assert_eq!(rows[0].route_id, Some(route_id));
    assert_eq!(rows[0].route_version_id, Some(route_version_id));
}

#[tokio::test]
async fn routed_request_reports_savings_against_original_model() {
    // A downgrade route (gpt-4o → gpt-4o-mini) must report the saving the
    // customer actually got: baseline priced against the ORIGINAL requested
    // model, cost against the routed-to model. Before the routing-baseline
    // fix this reported saved == 0 because baseline was priced against the
    // cheap routed model.
    let calls = Arc::new(AtomicUsize::new(0));
    let served = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(RecordingProvider {
        served_models: Arc::clone(&served),
        calls: Arc::clone(&calls),
    }));

    let raw_store = InMemoryKeyStore::new();
    let org_id = Uuid::now_v7();
    let plaintext = issue_key_for(&raw_store, org_id).await;
    let key_store: Arc<dyn KeyStore> = Arc::new(raw_store);

    let routes_backing = Arc::new(InMemoryRoutingStore::new());
    routes_backing.set_routes(
        org_id,
        vec![Route {
            paused: false,
            id: Uuid::now_v7(),
            name: "downgrade-4o".into(),
            priority: 100,
            enabled: true,
            when: RouteConditions {
                model_in: vec!["gpt-4o".into()],
                ..Default::default()
            },
            then: RouteAction {
                workflow: None,
                format_switch: None,
                diff: false,
                auto_pause: false,
                pause_floor_pass_rate: None,
                pause_min_verdicts: None,
                minify_json: false,
                reasoning_max_effort: None,
                reasoning_budget_tokens: None,
                agentic_budget: None,
                target_model: Some("gpt-4o-mini".into()),
                fallbacks: Vec::new(),
                disable_cache: false,
                max_cost_usd: None,
                flex: false,
                batch: false,
                compress: false,
                doc_compaction: false,
                document_lane: false,
                content_compress: false,
                canonicalize_tools: false,
                redact: false,
                traffic_pct: None,
                shadow_model: None,
                panel: None,
            },
        }],
    );
    let routing = Arc::new(CachingRoutingStore::new(
        routes_backing as Arc<dyn RoutingStore>,
    ));

    let app = build_router(
        AppState::new(registry)
            .with_key_store(key_store)
            .with_credential_store(common::provider_keys())
            .with_routing_store(routing),
    );

    let resp = app
        .oneshot(chat_request("gpt-4o", &plaintext))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let header_f64 = |name: &str| -> f64 {
        resp.headers()[name]
            .to_str()
            .unwrap()
            .parse::<f64>()
            .unwrap()
    };
    let cost = header_f64("x-tokentrimmer-cost-usd");
    let baseline = header_f64("x-tokentrimmer-baseline-cost-usd");
    let saved = header_f64("x-tokentrimmer-saved-usd");

    // Cost is the routed (cheap) model; baseline is the original (expensive)
    // model; the saving is the difference and must be positive.
    assert!(
        baseline > cost,
        "baseline ({baseline}) should exceed routed cost ({cost})"
    );
    assert!(
        saved > 0.0,
        "routing a flagship model down should report a positive saving, got {saved}"
    );
    assert!(
        (saved - (baseline - cost)).abs() < 1e-9,
        "saved ({saved}) should equal baseline - cost ({})",
        baseline - cost
    );
}

#[tokio::test]
async fn no_routing_store_passes_request_through_unchanged() {
    let calls = Arc::new(AtomicUsize::new(0));
    let served = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(RecordingProvider {
        served_models: Arc::clone(&served),
        calls: Arc::clone(&calls),
    }));

    let raw_store = InMemoryKeyStore::new();
    let org_id = Uuid::now_v7();
    let plaintext = issue_key_for(&raw_store, org_id).await;
    let key_store: Arc<dyn KeyStore> = Arc::new(raw_store);

    // No `with_routing_store(...)`.
    let app = build_router(
        AppState::new(registry)
            .with_key_store(key_store)
            .with_credential_store(common::provider_keys()),
    );

    let resp = app
        .oneshot(chat_request("gpt-4o", &plaintext))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(served.lock().unwrap().clone(), vec!["gpt-4o".to_string()]);
}

#[tokio::test]
async fn route_for_other_org_does_not_match() {
    let calls = Arc::new(AtomicUsize::new(0));
    let served = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(RecordingProvider {
        served_models: Arc::clone(&served),
        calls: Arc::clone(&calls),
    }));

    let raw_store = InMemoryKeyStore::new();
    let our_org = Uuid::now_v7();
    let other_org = Uuid::now_v7();
    let plaintext = issue_key_for(&raw_store, our_org).await;
    let key_store: Arc<dyn KeyStore> = Arc::new(raw_store);

    // Route belongs to a DIFFERENT org → must not fire for our caller.
    let routes_backing = Arc::new(InMemoryRoutingStore::new());
    routes_backing.set_routes(
        other_org,
        vec![Route {
            paused: false,
            id: Uuid::now_v7(),
            name: "wrong-org".into(),
            priority: 100,
            enabled: true,
            when: RouteConditions {
                model_in: vec!["gpt-4o".into()],
                ..Default::default()
            },
            then: RouteAction {
                workflow: None,
                format_switch: None,
                diff: false,
                auto_pause: false,
                pause_floor_pass_rate: None,
                pause_min_verdicts: None,
                minify_json: false,
                reasoning_max_effort: None,
                reasoning_budget_tokens: None,
                agentic_budget: None,
                target_model: Some("gpt-4o-mini".into()),
                fallbacks: Vec::new(),
                disable_cache: false,
                max_cost_usd: None,
                flex: false,
                batch: false,
                compress: false,
                doc_compaction: false,
                document_lane: false,
                content_compress: false,
                canonicalize_tools: false,
                redact: false,
                traffic_pct: None,
                shadow_model: None,
                panel: None,
            },
        }],
    );
    let routing = Arc::new(CachingRoutingStore::new(
        routes_backing as Arc<dyn RoutingStore>,
    ));

    let app = build_router(
        AppState::new(registry)
            .with_key_store(key_store)
            .with_credential_store(common::provider_keys())
            .with_routing_store(routing),
    );

    let resp = app
        .oneshot(chat_request("gpt-4o", &plaintext))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        served.lock().unwrap().clone(),
        vec!["gpt-4o".to_string()],
        "route from another org must not bleed into this org's request"
    );
}

#[tokio::test]
async fn route_skipped_when_no_resolvable_org() {
    // No auth ctx → org_id == Uuid::nil() → routing skips even if a store is
    // wired (otherwise every unauthed request would share an "anonymous" route
    // pool, which is a footgun).
    let calls = Arc::new(AtomicUsize::new(0));
    let served = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(RecordingProvider {
        served_models: Arc::clone(&served),
        calls: Arc::clone(&calls),
    }));

    let routes_backing = Arc::new(InMemoryRoutingStore::new());
    routes_backing.set_routes(
        Uuid::nil(),
        vec![Route {
            paused: false,
            id: Uuid::now_v7(),
            name: "anonymous-route".into(),
            priority: 100,
            enabled: true,
            when: RouteConditions::default(),
            then: RouteAction {
                workflow: None,
                format_switch: None,
                diff: false,
                auto_pause: false,
                pause_floor_pass_rate: None,
                pause_min_verdicts: None,
                minify_json: false,
                reasoning_max_effort: None,
                reasoning_budget_tokens: None,
                agentic_budget: None,
                target_model: Some("gpt-4o-mini".into()),
                fallbacks: Vec::new(),
                disable_cache: false,
                max_cost_usd: None,
                flex: false,
                batch: false,
                compress: false,
                doc_compaction: false,
                document_lane: false,
                content_compress: false,
                canonicalize_tools: false,
                redact: false,
                traffic_pct: None,
                shadow_model: None,
                panel: None,
            },
        }],
    );
    let routing = Arc::new(CachingRoutingStore::new(
        routes_backing as Arc<dyn RoutingStore>,
    ));

    let app = build_router(AppState::new(registry).with_routing_store(routing));

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "hi"}],
                        "stream": false,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(served.lock().unwrap().clone(), vec!["gpt-4o".to_string()]);
}

/// Routing-baseline is preserved into the L1 cache envelope so that a second
/// request (cache hit) reports the *routing* baseline — not zero, and not the
/// cheap routed model's price. This proves routing savings and L1 cache savings
/// compose rather than collapse.
///
/// Savings math (RecordingProvider usage: prompt=5, completion=5):
///   cost_r1      = (5 × $0.15/M  + 5 × $0.6/M)  ≈ 3.75e-6  (gpt-4o-mini)
///   baseline_r1  = (5 × $5.0/M   + 5 × $15.0/M) = 1.0e-4   (gpt-4o)
///   saved_r1     = baseline_r1 - cost_r1         (verified via r1 headers)
///
///   Request 2 is an L1 cache hit whose envelope carries the routing baseline
///   from r1. The hit path sets saved == baseline (cost=0), so:
///   baseline_r2  = baseline_r1   (routing baseline preserved in envelope)
///   saved_r2     = baseline_r2   (100% saving on cache hit)
///
/// NOTE: cost_r1 and saved_r1 are asserted via the saved = baseline − cost
/// relationship (mirroring routed_request_reports_savings_against_original_model)
/// because the :.6 header format rounds 3.75e-6 → "0.000004" (6th decimal).
/// The r2 assertions use r1's parsed header values directly, so no rounding gap.
#[tokio::test]
async fn routing_baseline_preserved_in_l1_cache_hit() {
    let calls = Arc::new(AtomicUsize::new(0));
    let served = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(RecordingProvider {
        served_models: Arc::clone(&served),
        calls: Arc::clone(&calls),
    }));

    let raw_store = InMemoryKeyStore::new();
    let org_id = Uuid::now_v7();
    let plaintext = issue_key_for(&raw_store, org_id).await;
    let key_store: Arc<dyn KeyStore> = Arc::new(raw_store);

    let routes_backing = Arc::new(InMemoryRoutingStore::new());
    routes_backing.set_routes(
        org_id,
        vec![Route {
            paused: false,
            id: Uuid::now_v7(),
            name: "downgrade-4o-combined".into(),
            priority: 100,
            enabled: true,
            when: RouteConditions {
                model_in: vec!["gpt-4o".into()],
                ..Default::default()
            },
            then: RouteAction {
                workflow: None,
                format_switch: None,
                diff: false,
                auto_pause: false,
                pause_floor_pass_rate: None,
                pause_min_verdicts: None,
                minify_json: false,
                reasoning_max_effort: None,
                reasoning_budget_tokens: None,
                agentic_budget: None,
                target_model: Some("gpt-4o-mini".into()),
                fallbacks: Vec::new(),
                disable_cache: false,
                max_cost_usd: None,
                flex: false,
                batch: false,
                compress: false,
                doc_compaction: false,
                document_lane: false,
                content_compress: false,
                canonicalize_tools: false,
                redact: false,
                traffic_pct: None,
                shadow_model: None,
                panel: None,
            },
        }],
    );
    let routing = Arc::new(CachingRoutingStore::new(
        routes_backing as Arc<dyn RoutingStore>,
    ));

    let l1 = Arc::new(InMemoryL1Cache::new());
    let app = build_router(
        AppState::new(registry)
            .with_key_store(key_store)
            .with_credential_store(common::provider_keys())
            .with_routing_store(routing)
            .with_l1(l1, None),
    );

    let header_f64 = |headers: &axum::http::HeaderMap, name: &str| -> f64 {
        headers[name].to_str().unwrap().parse::<f64>().unwrap()
    };

    // ── Request 1: routing miss (gpt-4o → gpt-4o-mini downgrade) ─────────────
    let r1 = app
        .clone()
        .oneshot(chat_request("gpt-4o", &plaintext))
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(calls.load(Ordering::Relaxed), 1, "provider called for miss");
    assert_eq!(served.lock().unwrap().as_slice(), ["gpt-4o-mini"]);

    let cost_r1 = header_f64(r1.headers(), "x-tokentrimmer-cost-usd");
    let baseline_r1 = header_f64(r1.headers(), "x-tokentrimmer-baseline-cost-usd");
    let saved_r1 = header_f64(r1.headers(), "x-tokentrimmer-saved-usd");

    // Routing baseline (gpt-4o, exact via headers): 5×$5/M + 5×$15/M = 0.0001.
    // Since baseline_r1 is formatted as :.6 and 0.0001 is representable exactly
    // at 6 decimal places, we can assert the exact value.
    let expected_baseline_r1 = (5.0_f64 * 5.0 + 5.0_f64 * 15.0) / 1_000_000.0; // = 0.0001
    assert!(
        (baseline_r1 - expected_baseline_r1).abs() < 1e-9,
        "r1 baseline should be {expected_baseline_r1} (gpt-4o pricing); got {baseline_r1}"
    );
    // Routing saving: baseline (expensive model) must exceed cost (cheap model).
    assert!(
        baseline_r1 > cost_r1,
        "routing baseline ({baseline_r1}) must exceed routed cost ({cost_r1})"
    );
    assert!(
        saved_r1 > 0.0,
        "routing saving must be positive; got {saved_r1}"
    );
    // saved must equal baseline − cost even across rounding.
    assert!(
        (saved_r1 - (baseline_r1 - cost_r1)).abs() < 1e-9,
        "r1 saved ({saved_r1}) must equal baseline − cost ({})",
        baseline_r1 - cost_r1
    );

    // Allow the spawned L1 insert to land.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // ── Request 2: L1 cache hit — routing baseline must survive in envelope ───
    let r2 = app
        .oneshot(chat_request("gpt-4o", &plaintext))
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(
        r2.headers()
            .get("x-tokentrimmer-cache")
            .and_then(|v| v.to_str().ok()),
        Some("hit-l1"),
        "second identical request must be an L1 cache hit"
    );
    // Provider must NOT have been called again.
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "provider must not be called on L1 hit"
    );

    let baseline_r2 = header_f64(r2.headers(), "x-tokentrimmer-baseline-cost-usd");
    let saved_r2 = header_f64(r2.headers(), "x-tokentrimmer-saved-usd");

    // The routing baseline is preserved in the L1 envelope (chat.rs ~925):
    // L1Entry::new captures baseline_cost_usd at insert time.
    // On the hit path: saved == baseline (cost = 0).
    assert!(
        (baseline_r2 - baseline_r1).abs() < 1e-9,
        "L1 hit must carry routing baseline from r1 ({baseline_r1}); got {baseline_r2}"
    );
    assert!(
        (saved_r2 - baseline_r2).abs() < 1e-9,
        "L1 hit saved should equal baseline ({baseline_r2}); got {saved_r2}"
    );
}

/// A `not_reasoning_class:true` route must be SKIPPED for requests that
/// classify as Math/Code/Legal/Medical, and APPLIED for plain requests.
///
/// Case A: reasoning prompt ("prove that the square root of 2 is irrational"
///   → MATH via the "prove" keyword) → route must NOT fire → model stays gpt-4o.
/// Case B: plain prompt ("translate hello into french" → no keyword match)
///   → route fires → model rewritten to gpt-4o-mini.
#[tokio::test]
async fn not_reasoning_class_route_skips_reasoning_requests() {
    // ── shared setup ──────────────────────────────────────────────────────────
    let calls_a = Arc::new(AtomicUsize::new(0));
    let served_a = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut registry_a = ProviderRegistry::new();
    registry_a.register(Arc::new(RecordingProvider {
        served_models: Arc::clone(&served_a),
        calls: Arc::clone(&calls_a),
    }));

    let raw_store_a = InMemoryKeyStore::new();
    let org_id_a = Uuid::now_v7();
    let plaintext_a = issue_key_for(&raw_store_a, org_id_a).await;
    let key_store_a: Arc<dyn KeyStore> = Arc::new(raw_store_a);

    let routes_backing_a = Arc::new(InMemoryRoutingStore::new());
    routes_backing_a.set_routes(
        org_id_a,
        vec![Route {
            paused: false,
            id: Uuid::now_v7(),
            name: "skip-reasoning".into(),
            priority: 100,
            enabled: true,
            when: RouteConditions {
                model_in: vec!["gpt-4o".into()],
                not_reasoning_class: true,
                ..Default::default()
            },
            then: RouteAction {
                workflow: None,
                format_switch: None,
                diff: false,
                auto_pause: false,
                pause_floor_pass_rate: None,
                pause_min_verdicts: None,
                minify_json: false,
                reasoning_max_effort: None,
                reasoning_budget_tokens: None,
                agentic_budget: None,
                target_model: Some("gpt-4o-mini".into()),
                fallbacks: Vec::new(),
                disable_cache: false,
                max_cost_usd: None,
                flex: false,
                batch: false,
                compress: false,
                doc_compaction: false,
                document_lane: false,
                content_compress: false,
                canonicalize_tools: false,
                redact: false,
                traffic_pct: None,
                shadow_model: None,
                panel: None,
            },
        }],
    );
    let routing_a = Arc::new(CachingRoutingStore::new(
        routes_backing_a as Arc<dyn RoutingStore>,
    ));

    let app_a = build_router(
        AppState::new(registry_a)
            .with_key_store(key_store_a)
            .with_credential_store(common::provider_keys())
            .with_routing_store(routing_a),
    );

    // ── Case A: reasoning prompt → route must be SKIPPED → model stays gpt-4o ─
    // "prove" is in MATH_KEYWORDS, so classify() → Some(Math) → is_reasoning_class=true
    // → not_reasoning_class route does NOT fire.
    let reasoning_body = json!({
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": "prove that the square root of 2 is irrational"}],
        "stream": false,
    });
    let resp_a = app_a
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {plaintext_a}"))
                .body(Body::from(reasoning_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_a.status(), StatusCode::OK);
    assert_eq!(
        served_a.lock().unwrap().as_slice(),
        ["gpt-4o"],
        "Case A: reasoning prompt must NOT be rewritten by not_reasoning_class route"
    );
    assert_eq!(
        resp_a.headers()["x-tokentrimmer-model-used"]
            .to_str()
            .unwrap(),
        "gpt-4o",
        "Case A: response model-used header must reflect the original model"
    );

    // ── Case B: plain prompt → route FIRES → model rewritten to gpt-4o-mini ──
    // "translate hello into french" has no Math/Code/Legal/Medical keywords →
    // classify() → None → is_reasoning_class=false → route fires.
    let calls_b = Arc::new(AtomicUsize::new(0));
    let served_b = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut registry_b = ProviderRegistry::new();
    registry_b.register(Arc::new(RecordingProvider {
        served_models: Arc::clone(&served_b),
        calls: Arc::clone(&calls_b),
    }));

    let raw_store_b = InMemoryKeyStore::new();
    let org_id_b = Uuid::now_v7();
    let plaintext_b = issue_key_for(&raw_store_b, org_id_b).await;
    let key_store_b: Arc<dyn KeyStore> = Arc::new(raw_store_b);

    let routes_backing_b = Arc::new(InMemoryRoutingStore::new());
    routes_backing_b.set_routes(
        org_id_b,
        vec![Route {
            paused: false,
            id: Uuid::now_v7(),
            name: "skip-reasoning-b".into(),
            priority: 100,
            enabled: true,
            when: RouteConditions {
                model_in: vec!["gpt-4o".into()],
                not_reasoning_class: true,
                ..Default::default()
            },
            then: RouteAction {
                workflow: None,
                format_switch: None,
                diff: false,
                auto_pause: false,
                pause_floor_pass_rate: None,
                pause_min_verdicts: None,
                minify_json: false,
                reasoning_max_effort: None,
                reasoning_budget_tokens: None,
                agentic_budget: None,
                target_model: Some("gpt-4o-mini".into()),
                fallbacks: Vec::new(),
                disable_cache: false,
                max_cost_usd: None,
                flex: false,
                batch: false,
                compress: false,
                doc_compaction: false,
                document_lane: false,
                content_compress: false,
                canonicalize_tools: false,
                redact: false,
                traffic_pct: None,
                shadow_model: None,
                panel: None,
            },
        }],
    );
    let routing_b = Arc::new(CachingRoutingStore::new(
        routes_backing_b as Arc<dyn RoutingStore>,
    ));

    let app_b = build_router(
        AppState::new(registry_b)
            .with_key_store(key_store_b)
            .with_credential_store(common::provider_keys())
            .with_routing_store(routing_b),
    );

    let plain_body = json!({
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": "translate hello into french"}],
        "stream": false,
    });
    let resp_b = app_b
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {plaintext_b}"))
                .body(Body::from(plain_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_b.status(), StatusCode::OK);
    assert_eq!(
        served_b.lock().unwrap().as_slice(),
        ["gpt-4o-mini"],
        "Case B: plain prompt must be rewritten by not_reasoning_class route"
    );
    assert_eq!(
        resp_b.headers()["x-tokentrimmer-model-used"]
            .to_str()
            .unwrap(),
        "gpt-4o-mini",
        "Case B: response model-used header must reflect the rewritten model"
    );
}
