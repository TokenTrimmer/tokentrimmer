//! TokenTrimmer Gateway core: HTTP server, routing, middleware, provider registry.
//!
//! See `docs/04-gateway-api-reference.md` for the public API contract.
pub mod batch_store;
pub mod budget;
pub mod budget_reservation;
pub mod cache_volatility;
pub mod content_compress;
pub mod db;
pub mod document_lane;
pub mod error;
pub mod failover;
pub mod gateway_purge_auth;
pub mod master_key_rotation;
pub(crate) mod measurement;
pub mod metrics;
pub mod middleware;
pub mod passes;
pub mod quality_persist;
pub mod quality_sample;
pub mod reasoning_class;
pub mod registry;
pub mod retry;
pub mod route_autopause;
pub mod route_savings;
pub mod routes;
pub mod server;
pub mod settled_volume;
pub(crate) mod shaping;
pub mod single_flight;
pub mod spend;
pub mod state;
pub mod tier_resolver;
pub mod workflow;

pub use batch_store::{
    BatchJob, BatchStore, BatchStoreError, InMemoryBatchStore, PostgresBatchStore,
};
pub use budget::{
    tier_budget_limits, BudgetDecision, BudgetEnforcer, BudgetLimits, DynamicBudgetEnforcer,
    InMemoryBudgetEnforcer, SpendSink,
};
pub use budget_reservation::{
    BudgetDispatch, BudgetDispatchKind, BudgetReservation, BudgetReservationError,
    BudgetReservationRequest, BudgetReservationStore, PostgresBudgetReservationStore,
    ReservationAdmission, SettlementBasis,
};
pub use cache_volatility::{classify_volatility, l2_ttl_with_volatility, VolatilityClass};
pub use db::{connect, migrate, migrate_only, verify_migration_ledger, MIGRATOR};
pub use error::{ApiError, ApiResult};
pub use failover::{dispatch_with_failover, CircuitBreaker};
pub use gateway_purge_auth::GatewayPurgeAuthorizer;
pub use middleware::retrieval::RetrievalState;
pub use quality_sample::{
    ab_order_for, judge_paired, risk_band_to_preview, spawn_quality_judge, AbOrder,
    FanoutJudgeSink, GatewayLlmJudge, InMemoryJudgeBandStore, JudgeConfig, JudgeOutcome, JudgeSink,
    JudgeTaskClass, L2FpFeed, L2HitJudgeLimiter, PairCall, PairVerdict, PairedJudgeFailure,
    PairedJudgeOutcome, PairedJudgeProvider, QualityJudgeJob, ReferenceSource,
};
pub use registry::{
    register_providers, spawn_openrouter_catalog_refresh, ProviderRegistry, ProvidersConfig,
};
pub use retry::{with_retry, RetryPolicy};
pub use server::{
    build_router, build_router_with_retrieval, panel_enabled_from_env, panel_min_tier_from_env,
    prefix_normalization_from_env,
};
pub use state::AppState;

/// Fixed org id used in dogfood mode (`TT_DOGFOOD_GROQ_ROUTING=1` with no DB
/// pool). Unauthenticated requests are assigned this identity so the routing
/// engine can match them against the pre-seeded dogfood route.
pub const DOGFOOD_ORG_ID: uuid::Uuid = uuid::uuid!("00000000-0000-0000-0000-00000d0660fd");
