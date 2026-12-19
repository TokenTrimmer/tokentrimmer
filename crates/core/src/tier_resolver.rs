//! Per-org subscription tier resolution for request-time enforcement.
//!
//! ## Responsibility
//!
//! The [`TierResolver`] trait maps an `org_id` to the [`BudgetLimits`] the
//! gateway should enforce and the [`CallerTier`] that should be stamped on
//! [`tt_auth::ApiKeyContext`]. It is the single join point between the
//! subscription state in the cloud DB and per-request enforcement.
//!
//! ## Postgres implementation
//!
//! [`PostgresTierResolver`] issues a `SELECT tier, status FROM subscriptions
//! WHERE org_id = $1` query against the shared cloud-schema pool. No-row →
//! Free (safe default for orgs without a subscription record). The
//! `effective_tier` collapse (canceled/unpaid/incomplete → Free) is applied
//! in [`crate::budget::tier_budget_limits`], which is the gateway-side mirror
//! of `cloud/crates/api/src/tier.rs::effective_tier`.
//!
//! ## Short-TTL in-process cache
//!
//! [`CachedTierResolver`] wraps any resolver with a 30-second TTL
//! [`dashmap::DashMap`] cache, mirroring the pattern used by
//! [`crate::middleware::key_cache::KeyVerifyCache`]. This means:
//!
//! * The DB is NOT hit on every request (avoid per-request latency + load).
//! * A webhook-triggered tier change (upgrade/downgrade/cancel) is picked up
//!   within ~30 s without any explicit cache invalidation. If sub-30s
//!   propagation is ever required, a Redis pub/sub invalidation event can be
//!   layered on top without changing the trait surface.
//!
//! ## Fail-open contract
//!
//! A resolver error (DB blip, pool exhausted, etc.) MUST NOT hard-fail the
//! request. The middleware calls [`TierResolver::resolve`] and, on `Err`,
//! falls back to Free limits and logs a `warn`. Legitimate traffic is never
//! blocked because tier resolution errored. The independent cache-compliance
//! posture fails closed, however: an unknown `semantic_cache_disabled` value
//! disables caching until the resolver can prove the org has not opted out.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;
use thiserror::Error;
use tracing::warn;
use uuid::Uuid;

use tt_shared::CallerTier;

use crate::budget::{tier_budget_limits, BreachPolicy, BudgetLimits, KeyBudgetCap};

/// Errors from tier resolution. The middleware keeps requests available with
/// Free limits while disabling cache use, so the variant detail is for logging.
#[derive(Debug, Error)]
pub enum TierResolverError {
    /// Database query failed.
    #[error("db error resolving tier for org {org_id}: {source}")]
    Db {
        org_id: Uuid,
        #[source]
        source: sqlx::Error,
    },
}

/// The resolved tier + enforcement limits for a single org.
#[derive(Debug, Clone, Copy)]
pub struct ResolvedTier {
    /// Effective tier after the cancel-downgrade collapse.
    pub caller_tier: CallerTier,
    /// Gateway enforcement limits derived from the tier.
    pub limits: BudgetLimits,
    /// Per-org compliance control: `true` means the org has opted OUT of the
    /// semantic (L2) cache and the request path must force caching off for it.
    /// `false` (the default for every org that has not opted out) means caching
    /// behaves exactly as today. Read best-effort alongside the tier so it rides
    /// the same [`CachedTierResolver`] cache; read failures fail closed to
    /// `true` without rejecting the request (see
    /// [`PostgresTierResolver::fetch_semantic_cache_disabled`]).
    pub semantic_cache_disabled: bool,
}

impl ResolvedTier {
    /// Known Free default used when no subscription record exists or a caller
    /// deliberately constructs Free entitlement state. Caching is enabled
    /// because this value represents a known unset/false compliance flag.
    /// Resolution errors use [`Self::degraded_default`] instead.
    pub fn free_default() -> Self {
        Self {
            caller_tier: CallerTier::Free,
            limits: BudgetLimits::free_tier(),
            semantic_cache_disabled: false,
        }
    }

    /// Degraded fallback used when tier/compliance resolution errors.
    ///
    /// Requests still receive Free limits and continue, but caching is disabled
    /// because the resolver cannot prove that the organization has not opted
    /// out. This keeps availability fail-open and privacy fail-closed.
    pub fn degraded_default() -> Self {
        Self {
            semantic_cache_disabled: true,
            ..Self::free_default()
        }
    }
}

/// Resolve the effective tier and [`BudgetLimits`] for a given org.
///
/// Implementors must be `Send + Sync` (shared via `Arc` across async tasks).
#[async_trait]
pub trait TierResolver: Send + Sync {
    /// Return the [`ResolvedTier`] for `org_id`, or an error.
    ///
    /// The middleware ALWAYS falls back to Free on error — implementors do not
    /// need to handle the fallback themselves.
    async fn resolve(&self, org_id: Uuid) -> Result<ResolvedTier, TierResolverError>;

    /// Return the per-API-key spend cap (P2) for `api_key_id` scoped to
    /// `org_id`, read from `api_key_budget_caps`. The all-`None`
    /// [`KeyBudgetCap`] means "no per-key override" (the org cap / tier default
    /// is the only ceiling).
    ///
    /// **Fail-soft, NOT fail-open-to-deny:** any error (table not migrated, DB
    /// blip) returns the empty cap — a missing/erroring per-key cap table must
    /// never *add* a cap. The default implementation returns the empty cap so
    /// resolvers that don't track per-key caps (test stubs) need no change.
    async fn resolve_key_cap(&self, _org_id: Uuid, _api_key_id: Uuid) -> KeyBudgetCap {
        KeyBudgetCap::default()
    }
}

// ─── CallerTier helpers ─────────────────────────────────────────────────────

/// Fold a self-serve budget-cap override (from `org_budget_caps`, written by
/// the dashboard "Budget cap" setting — rv-budget-cap-ui §7.6) into `limits`.
///
/// Semantics:
/// * `monthly_cap_usd` — **sets** a spend cap where the tier has none. A paid
///   tier has `monthly_cap_usd: None` (overage-billed); a user-set value adds
///   the hard spend stop the pricing FAQ promises.
/// * `monthly_request_cap` — **only tightens**, never loosens. The Free tier's
///   25 000/mo hard-stop must survive a user setting a *larger* request cap, so
///   we take the `min` of the existing and user values.
///
/// `None` on a field leaves that dimension untouched. Pure + unit-tested; the
/// DB read that produces the arguments is best-effort (see
/// [`PostgresTierResolver::fetch_cap_override`]).
pub fn apply_cap_override(
    limits: &mut BudgetLimits,
    monthly_cap_usd: Option<f64>,
    monthly_request_cap: Option<u32>,
    breach_policy: BreachPolicy,
) {
    if let Some(cap) = monthly_cap_usd {
        if cap.is_finite() && cap >= 0.0 {
            limits.monthly_cap_usd = Some(cap);
        }
    }
    if let Some(user_cap) = monthly_request_cap {
        limits.monthly_request_cap = Some(match limits.monthly_request_cap {
            Some(existing) => existing.min(user_cap),
            None => user_cap,
        });
    }
    limits.breach_policy = breach_policy;
}

/// Parse the `tier` DB string + `status` DB string into a [`CallerTier`] after
/// applying the cancel-downgrade collapse. Unknown values → Free.
fn caller_tier_from_strs(tier: &str, status: &str) -> (CallerTier, BudgetLimits) {
    let limits = tier_budget_limits(tier, status);
    // Derive CallerTier directly from `(limits.l2_cache, tier)`:
    // `tier_budget_limits` sets `l2_cache = true` iff `(tier, status)` is an
    // active/trialing/past_due paid tier (`pro`, `team`, or `scale`) and
    // collapses everything else (including `enterprise`, unknown tiers, and
    // non-paying statuses) to Free (`l2_cache = false`). Matching `(l2_cache,
    // tier)` keeps trialing Pro (120 RPM) mapped to `CallerTier::Pro`.
    let caller_tier = match (limits.l2_cache, tier) {
        (false, _) => CallerTier::Free,
        (true, "scale") => CallerTier::Scale,
        (true, "team") => CallerTier::Team,
        (true, "pro") => CallerTier::Pro,
        _ => CallerTier::Free,
    };
    (caller_tier, limits)
}

// ─── Postgres implementation ─────────────────────────────────────────────────

/// Postgres-backed [`TierResolver`].
///
/// Queries `subscriptions WHERE org_id = $1`. No row → Free (an org without
/// a subscription record is treated as Free). Uses the shared pool wired into
/// the `AppState` at startup.
#[derive(Clone)]
pub struct PostgresTierResolver {
    pool: sqlx::PgPool,
}

impl PostgresTierResolver {
    /// Construct from an existing pool.
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }

    /// Best-effort read of `orgs.is_internal`. Fail-soft → `false` (never
    /// grants unlimited on error). Kept separate from the subscriptions read.
    async fn fetch_is_internal(&self, org_id: Uuid) -> bool {
        let row: Result<Option<(bool,)>, sqlx::Error> =
            sqlx::query_as(r#"SELECT is_internal FROM orgs WHERE id = $1"#)
                .bind(org_id)
                .fetch_optional(&self.pool)
                .await;
        matches!(row, Ok(Some((true,))))
    }

    /// Best-effort read of `orgs.semantic_cache_disabled` — a per-org compliance
    /// control letting a no-cache tenant opt OUT of the L2 semantic cache
    /// entirely. Read errors fail closed → `true` (caching DISABLED) without
    /// rejecting the request.
    ///
    /// **Runtime `sqlx::query_as`, NOT a compile-checked `query!`** — mirrors
    /// [`Self::fetch_is_internal`] exactly. The `semantic_cache_disabled` column
    /// is added by a SEPARATE cloud migration that may not have run yet against
    /// the pool this gateway is pointed at; a compile-time-checked `query!` would
    /// fail to *build* against a schema without the column. With the runtime
    /// form, a missing column is a runtime `Err` that this function folds to
    /// cache-disabled, so the gateway keeps serving traffic without persisting
    /// cache data until the control-plane migration is present.
    ///
    /// **Failure posture.** Because this flag protects a privacy choice, an
    /// unknown value must not be treated as consent to cache. A query error
    /// therefore disables caching while the separate tier fallback still lets
    /// the request proceed. An absent row or an explicit `false` correctly means
    /// "caching enabled" for an org that has not opted out. Read alongside
    /// `is_internal` (a separate query, so a missing
    /// `semantic_cache_disabled` column never breaks the entitlement read) and
    /// cached by [`CachedTierResolver`], so this adds no per-request DB round-trip.
    async fn fetch_semantic_cache_disabled(&self, org_id: Uuid) -> bool {
        let row: Result<Option<(bool,)>, sqlx::Error> =
            sqlx::query_as(r#"SELECT semantic_cache_disabled FROM orgs WHERE id = $1"#)
                .bind(org_id)
                .fetch_optional(&self.pool)
                .await;
        match row {
            Ok(Some((disabled,))) => disabled,
            Ok(None) => false,
            Err(error) => {
                warn!(
                    %error,
                    %org_id,
                    "semantic-cache opt-out read failed — disabling cache for this org"
                );
                true
            }
        }
    }

    /// Best-effort read of the per-org budget-cap override from
    /// `org_budget_caps` (rv-budget-cap-ui). Returns `(monthly_cap_usd,
    /// monthly_request_cap)`.
    ///
    /// **Fail-soft, NOT fail-open-to-Free:** any error (table not yet migrated,
    /// DB blip) returns `(None, None)` — i.e. *no override* — and logs `debug`.
    /// A missing/erroring cap table must never collapse a paid org's resolved
    /// tier; it only ever means "the user hasn't set a cap." The query is kept
    /// separate from the `subscriptions` read for exactly this reason.
    async fn fetch_cap_override(&self, org_id: Uuid) -> (Option<f64>, Option<u32>, BreachPolicy) {
        // (monthly_cap_usd, monthly_request_cap, breach_policy) — cap cols
        // nullable; breach_policy NOT NULL DEFAULT 'block' (CO-4, migration 0039).
        type CapRow = (Option<f64>, Option<i32>, String);
        let row: Result<Option<CapRow>, sqlx::Error> = sqlx::query_as(
            r#"SELECT monthly_cap_usd, monthly_request_cap, breach_policy
               FROM org_budget_caps WHERE org_id = $1"#,
        )
        .bind(org_id)
        .fetch_optional(&self.pool)
        .await;
        match row {
            Ok(Some((usd, req, policy))) => (
                usd,
                req.map(|r| r.max(0) as u32),
                BreachPolicy::from_db_str(&policy),
            ),
            Ok(None) => (None, None, BreachPolicy::Block),
            Err(e) => {
                tracing::debug!(error = %e, %org_id, "budget-cap read failed — no override applied");
                (None, None, BreachPolicy::Block)
            }
        }
    }

    /// Best-effort read of the per-API-key budget cap (P2) from
    /// `api_key_budget_caps`, scoped to `(api_key_id, org_id)` so a cross-org
    /// key id can't be capped. Mirrors cloud
    /// `key_budget_caps::get_key_budget_cap`. Returns the gateway-side
    /// [`KeyBudgetCap`].
    ///
    /// **Fail-soft → empty cap:** any error (table not yet migrated, DB blip)
    /// returns [`KeyBudgetCap::default`] (no per-key cap) and logs `debug`. A
    /// missing/erroring cap table must never *add* a cap or downgrade enforcement
    /// — it only ever means "no per-key cap is set." Kept separate from the
    /// `subscriptions` read for exactly this reason.
    async fn fetch_key_cap_override(&self, org_id: Uuid, api_key_id: Uuid) -> KeyBudgetCap {
        // (monthly_cap_usd, monthly_request_cap) — both nullable columns.
        type CapRow = (Option<f64>, Option<i32>);
        let row: Result<Option<CapRow>, sqlx::Error> = sqlx::query_as(
            r#"SELECT monthly_cap_usd, monthly_request_cap
               FROM api_key_budget_caps WHERE api_key_id = $1 AND org_id = $2"#,
        )
        .bind(api_key_id)
        .bind(org_id)
        .fetch_optional(&self.pool)
        .await;
        match row {
            Ok(Some((usd, req))) => KeyBudgetCap {
                // Reject non-finite / negative USD caps (the DB CHECK already
                // bars negatives, but be defensive on the gateway side too).
                monthly_cap_usd: usd.filter(|c| c.is_finite() && *c >= 0.0),
                monthly_request_cap: req.map(|r| r.max(0) as u32),
            },
            Ok(None) => KeyBudgetCap::default(),
            Err(e) => {
                tracing::debug!(
                    error = %e, %org_id, %api_key_id,
                    "per-key budget-cap read failed — no per-key cap applied"
                );
                KeyBudgetCap::default()
            }
        }
    }
}

impl std::fmt::Debug for PostgresTierResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresTierResolver")
            .field("pool", &"PgPool { .. }")
            .finish()
    }
}

#[async_trait]
impl TierResolver for PostgresTierResolver {
    async fn resolve(&self, org_id: Uuid) -> Result<ResolvedTier, TierResolverError> {
        // Per-org semantic-cache compliance flag — read best-effort alongside
        // `is_internal` (a separate query) so it rides the same `CachedTierResolver`
        // cache and every returned `ResolvedTier` carries it. Read errors
        // disable caching without rejecting the request.
        let semantic_cache_disabled = self.fetch_semantic_cache_disabled(org_id).await;

        // Internal orgs (platform-admin SP-0) get unlimited limits regardless
        // of their subscription record. Fail-soft: any DB error → false →
        // normal resolution continues.
        if self.fetch_is_internal(org_id).await {
            return Ok(ResolvedTier {
                caller_tier: CallerTier::Scale, // top tier label; semantics carried by unlimited limits
                limits: BudgetLimits::internal_unlimited(),
                semantic_cache_disabled,
            });
        }

        let row: Option<(String, String)> =
            sqlx::query_as(r#"SELECT tier, status FROM subscriptions WHERE org_id = $1"#)
                .bind(org_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|source| TierResolverError::Db { org_id, source })?;

        // No subscription row → Free default (safe for unregistered orgs);
        // otherwise map (tier, status) → limits.
        let (caller_tier, mut limits) = match row {
            Some((tier, status)) => caller_tier_from_strs(&tier, &status),
            None => {
                let d = ResolvedTier::free_default();
                (d.caller_tier, d.limits)
            }
        };

        // Fold in the self-serve budget cap (best-effort; never downgrades).
        let (cap_usd, cap_req, policy) = self.fetch_cap_override(org_id).await;
        apply_cap_override(&mut limits, cap_usd, cap_req, policy);

        Ok(ResolvedTier {
            caller_tier,
            limits,
            semantic_cache_disabled,
        })
    }

    async fn resolve_key_cap(&self, org_id: Uuid, api_key_id: Uuid) -> KeyBudgetCap {
        self.fetch_key_cap_override(org_id, api_key_id).await
    }
}

// ─── Short-TTL in-process cache ──────────────────────────────────────────────

/// Cache entry — the resolved value plus the instant it was inserted.
#[derive(Clone)]
struct CacheEntry {
    resolved: ResolvedTier,
    inserted_at: Instant,
}

/// TTL for a cached tier resolution. 30 s is short enough that a
/// webhook-triggered tier change (upgrade/cancel) is picked up within one
/// minute, while long enough to avoid a DB query on every request.
pub const TIER_CACHE_TTL_SECS: u64 = 30;

/// Wraps a [`TierResolver`] with a short-TTL in-process cache keyed by org_id.
///
/// ## Invalidation
///
/// No explicit invalidation is provided. Tier changes (webhook events) are
/// reflected within [`TIER_CACHE_TTL_SECS`] seconds. If sub-30s propagation is
/// ever required, a Redis pub/sub invalidation channel can be added without
/// changing this type's interface.
pub struct CachedTierResolver<R: TierResolver> {
    inner: R,
    cache: DashMap<Uuid, CacheEntry>,
    /// Per-`(org_id, api_key_id)` cache for per-key caps (P2), same TTL as the
    /// org-tier cache — a dashboard per-key cap edit propagates within
    /// [`TIER_CACHE_TTL_SECS`], matching the org-cap propagation window.
    key_cap_cache: DashMap<(Uuid, Uuid), KeyCapEntry>,
    ttl: Duration,
}

/// Per-key cap cache entry — the resolved cap plus the instant it was inserted.
#[derive(Clone)]
struct KeyCapEntry {
    cap: KeyBudgetCap,
    inserted_at: Instant,
}

impl<R: TierResolver> CachedTierResolver<R> {
    /// Wrap `inner` with the default [`TIER_CACHE_TTL_SECS`] TTL.
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            cache: DashMap::new(),
            key_cap_cache: DashMap::new(),
            ttl: Duration::from_secs(TIER_CACHE_TTL_SECS),
        }
    }

    /// Wrap `inner` with a custom TTL (useful for tests).
    pub fn with_ttl(inner: R, ttl: Duration) -> Self {
        Self {
            inner,
            cache: DashMap::new(),
            key_cap_cache: DashMap::new(),
            ttl,
        }
    }
}

#[async_trait]
impl<R: TierResolver> TierResolver for CachedTierResolver<R> {
    async fn resolve(&self, org_id: Uuid) -> Result<ResolvedTier, TierResolverError> {
        let now = Instant::now();
        // Cache hit path.
        if let Some(entry) = self.cache.get(&org_id) {
            if now.duration_since(entry.inserted_at) <= self.ttl {
                return Ok(entry.resolved);
            }
            // Expired — drop the ref and re-query.
        }
        // Cache miss or expired: call the inner resolver.
        let resolved = self.inner.resolve(org_id).await?;
        self.cache.insert(
            org_id,
            CacheEntry {
                resolved,
                inserted_at: Instant::now(),
            },
        );
        Ok(resolved)
    }

    async fn resolve_key_cap(&self, org_id: Uuid, api_key_id: Uuid) -> KeyBudgetCap {
        let now = Instant::now();
        let cache_key = (org_id, api_key_id);
        if let Some(entry) = self.key_cap_cache.get(&cache_key) {
            if now.duration_since(entry.inserted_at) <= self.ttl {
                return entry.cap;
            }
        }
        let cap = self.inner.resolve_key_cap(org_id, api_key_id).await;
        self.key_cap_cache.insert(
            cache_key,
            KeyCapEntry {
                cap,
                inserted_at: Instant::now(),
            },
        );
        cap
    }
}

// ─── Fail-open middleware helper ─────────────────────────────────────────────

/// Resolve the tier for `org_id` using `resolver`, falling back to
/// [`ResolvedTier::degraded_default()`] on any error.
///
/// This is the function the auth middleware calls. It logs a `warn` on error,
/// continues with Free limits, and disables caching until the compliance value
/// can be resolved. Availability fails open; privacy fails closed.
pub async fn resolve_or_free(resolver: &dyn TierResolver, org_id: Uuid) -> ResolvedTier {
    match resolver.resolve(org_id).await {
        Ok(t) => t,
        Err(e) => {
            warn!(
                error = %e,
                %org_id,
                "tier resolution failed — continuing with Free limits and cache disabled"
            );
            ResolvedTier::degraded_default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    // ── Counting stub resolver ──────────────────────────────────────────────

    struct StubResolver {
        result: Result<ResolvedTier, ()>,
        call_count: Arc<AtomicU32>,
    }

    impl StubResolver {
        fn ok(t: ResolvedTier) -> (Self, Arc<AtomicU32>) {
            let counter = Arc::new(AtomicU32::new(0));
            (
                Self {
                    result: Ok(t),
                    call_count: counter.clone(),
                },
                counter,
            )
        }

        fn err() -> (Self, Arc<AtomicU32>) {
            let counter = Arc::new(AtomicU32::new(0));
            (
                Self {
                    result: Err(()),
                    call_count: counter.clone(),
                },
                counter,
            )
        }
    }

    #[async_trait]
    impl TierResolver for StubResolver {
        async fn resolve(&self, _org_id: Uuid) -> Result<ResolvedTier, TierResolverError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            self.result.map_err(|_| TierResolverError::Db {
                org_id: Uuid::nil(),
                source: sqlx::Error::RowNotFound,
            })
        }
    }

    // ── caller_tier_from_strs ───────────────────────────────────────────────

    #[test]
    fn free_maps_to_caller_free() {
        let (ct, l) = caller_tier_from_strs("free", "active");
        assert_eq!(ct, CallerTier::Free);
        assert!(!l.l2_cache);
        assert_eq!(l.max_requests_per_min, Some(60));
    }

    #[test]
    fn pro_maps_to_caller_pro() {
        let (ct, l) = caller_tier_from_strs("pro", "active");
        assert_eq!(ct, CallerTier::Pro);
        assert!(l.l2_cache);
        assert_eq!(l.max_requests_per_min, Some(600));
        assert_eq!(
            l.monthly_served_cap,
            Some(crate::budget::PRO_MONTHLY_SERVED_CAP)
        );
    }

    #[test]
    fn trialing_pro_maps_to_caller_pro_with_trial_caps() {
        let (ct, l) = caller_tier_from_strs("pro", "trialing");
        assert_eq!(
            ct,
            CallerTier::Pro,
            "trialing Pro (120 RPM) must still resolve to CallerTier::Pro"
        );
        assert!(l.l2_cache);
        assert_eq!(
            l.max_requests_per_min,
            Some(crate::budget::TRIAL_MAX_REQUESTS_PER_MIN)
        );
        assert_eq!(
            l.monthly_request_cap,
            Some(crate::budget::TRIAL_MONTHLY_REQUEST_CAP)
        );
        assert_eq!(
            l.monthly_served_cap,
            Some(crate::budget::TRIAL_MONTHLY_SERVED_CAP)
        );
    }

    #[test]
    fn trialing_team_and_scale_preserve_caller_tier_with_trial_caps() {
        let (team_ct, team_l) = caller_tier_from_strs("team", "trialing");
        assert_eq!(team_ct, CallerTier::Team);
        assert!(team_l.l2_cache);
        assert_eq!(
            team_l.max_requests_per_min,
            Some(crate::budget::TRIAL_MAX_REQUESTS_PER_MIN)
        );
        assert_eq!(
            team_l.monthly_request_cap,
            Some(crate::budget::TRIAL_MONTHLY_REQUEST_CAP)
        );
        assert_eq!(
            team_l.monthly_served_cap,
            Some(crate::budget::TRIAL_MONTHLY_SERVED_CAP)
        );

        let (scale_ct, scale_l) = caller_tier_from_strs("scale", "trialing");
        assert_eq!(scale_ct, CallerTier::Scale);
        assert!(scale_l.l2_cache);
        assert_eq!(
            scale_l.monthly_served_cap,
            Some(crate::budget::TRIAL_MONTHLY_SERVED_CAP)
        );
    }

    #[test]
    fn team_maps_to_caller_team() {
        let (ct, l) = caller_tier_from_strs("team", "active");
        assert_eq!(ct, CallerTier::Team);
        assert_eq!(
            l.monthly_served_cap,
            Some(crate::budget::TEAM_MONTHLY_SERVED_CAP)
        );
    }

    #[test]
    fn scale_maps_to_caller_scale() {
        let (ct, l) = caller_tier_from_strs("scale", "active");
        assert_eq!(ct, CallerTier::Scale);
        assert_eq!(
            l.monthly_served_cap,
            Some(crate::budget::SCALE_MONTHLY_SERVED_CAP)
        );
    }

    #[test]
    fn canceled_pro_collapses_to_free_caller_tier() {
        let (ct, l) = caller_tier_from_strs("pro", "canceled");
        assert_eq!(ct, CallerTier::Free);
        assert!(!l.l2_cache);
    }

    // ── apply_cap_override ──────────────────────────────────────────────────

    #[test]
    fn cap_override_sets_spend_cap_on_paid_tier() {
        // Pro has no USD cap; a user-set cap adds the hard stop.
        let (_ct, mut l) = caller_tier_from_strs("pro", "active");
        assert_eq!(l.monthly_cap_usd, None);
        apply_cap_override(&mut l, Some(250.0), None, BreachPolicy::Block);
        assert_eq!(l.monthly_cap_usd, Some(250.0));
        // Pro's rpm + L2 are untouched.
        assert_eq!(l.max_requests_per_min, Some(600));
        assert!(l.l2_cache);
    }

    #[test]
    fn cap_override_request_cap_only_tightens() {
        // Free has a 25 000/mo hard stop; a *larger* user value must NOT loosen it.
        let mut free = BudgetLimits::free_tier();
        apply_cap_override(&mut free, None, Some(50_000), BreachPolicy::Block);
        assert_eq!(
            free.monthly_request_cap,
            Some(25_000),
            "must not loosen Free cap"
        );
        // A smaller value tightens.
        let mut free2 = BudgetLimits::free_tier();
        apply_cap_override(&mut free2, None, Some(2_000), BreachPolicy::Block);
        assert_eq!(free2.monthly_request_cap, Some(2_000));
    }

    #[test]
    fn cap_override_request_cap_sets_where_none() {
        // Pro has no request cap; a user value sets one.
        let (_ct, mut l) = caller_tier_from_strs("pro", "active");
        assert_eq!(l.monthly_request_cap, None);
        apply_cap_override(&mut l, None, Some(100_000), BreachPolicy::Block);
        assert_eq!(l.monthly_request_cap, Some(100_000));
    }

    #[test]
    fn cap_override_none_is_noop() {
        let (_ct, before) = caller_tier_from_strs("team", "active");
        let mut after = before;
        apply_cap_override(&mut after, None, None, BreachPolicy::Block);
        assert_eq!(after.monthly_cap_usd, before.monthly_cap_usd);
        assert_eq!(after.monthly_request_cap, before.monthly_request_cap);
        assert_eq!(after.max_requests_per_min, before.max_requests_per_min);
    }

    #[test]
    fn cap_override_rejects_nonfinite_or_negative_usd() {
        let mut l = BudgetLimits::free_tier();
        apply_cap_override(&mut l, Some(f64::NAN), None, BreachPolicy::Block);
        assert_eq!(l.monthly_cap_usd, None, "NaN must be ignored");
        apply_cap_override(&mut l, Some(-5.0), None, BreachPolicy::Block);
        assert_eq!(l.monthly_cap_usd, None, "negative must be ignored");
        apply_cap_override(&mut l, Some(0.0), None, BreachPolicy::Block);
        assert_eq!(
            l.monthly_cap_usd,
            Some(0.0),
            "zero is a valid (hard-stop) cap"
        );
    }

    // ── is_internal DB path ─────────────────────────────────────────────────
    //
    // `fetch_is_internal` and the `resolve()` short-circuit are exercised by
    // the SP-0 manual verification (see docs/superpowers/plans). No DB test is
    // added here because the existing `PostgresTierResolver` tests require a
    // live DATABASE_URL and are not run locally without one; adding a flaky DB
    // test would break the offline test suite. The pure unit coverage is
    // provided by `budget::tests::internal_unlimited_has_no_caps_and_l2_enabled`.

    // ── CachedTierResolver caching ──────────────────────────────────────────

    #[tokio::test]
    async fn second_resolve_hits_cache_not_inner() {
        let org = Uuid::from_u128(1);
        let (stub, counter) = StubResolver::ok(ResolvedTier::free_default());
        let cached = CachedTierResolver::new(stub);

        // First call — cache miss, inner called once.
        cached.resolve(org).await.expect("first");
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        // Second call within TTL — cache hit, inner NOT called again.
        cached.resolve(org).await.expect("second");
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "inner should not be called on cache hit"
        );
    }

    #[tokio::test]
    async fn expired_entry_re_queries_inner() {
        let org = Uuid::from_u128(2);
        let (stub, counter) = StubResolver::ok(ResolvedTier::free_default());
        // Zero TTL forces every access to be a miss.
        let cached = CachedTierResolver::with_ttl(stub, Duration::ZERO);

        cached.resolve(org).await.expect("first");
        cached.resolve(org).await.expect("second");
        assert_eq!(
            counter.load(Ordering::SeqCst),
            2,
            "zero-TTL must re-query on every call"
        );
    }

    // ── resolve_or_free: fail-open ──────────────────────────────────────────

    #[tokio::test]
    async fn resolver_error_fails_open_to_free() {
        let org = Uuid::from_u128(3);
        let (stub, _counter) = StubResolver::err();
        let resolved = resolve_or_free(&stub, org).await;
        // Must not panic; must return Free defaults.
        assert_eq!(resolved.caller_tier, CallerTier::Free);
        assert!(!resolved.limits.l2_cache);
        assert_eq!(resolved.limits.max_requests_per_min, Some(60));
        assert!(
            resolved.semantic_cache_disabled,
            "an unknown compliance value must fail closed for caching"
        );
    }

    // ── semantic_cache_disabled (per-org compliance control) ────────────────

    #[test]
    fn known_free_default_has_caching_enabled() {
        // The unset/unresolved default MUST be caching-ENABLED (the flag only
        // ever tightens), so an org that never opted out sees zero change.
        assert!(
            !ResolvedTier::free_default().semantic_cache_disabled,
            "unset semantic_cache_disabled must default to false (caching enabled)"
        );
    }

    #[tokio::test]
    async fn resolver_error_fails_closed_for_caching() {
        // A resolver/DB error does not reject the request, but an unknown
        // privacy setting cannot be treated as permission to cache.
        let org = Uuid::from_u128(7);
        let (stub, _counter) = StubResolver::err();
        let resolved = resolve_or_free(&stub, org).await;
        assert!(
            resolved.semantic_cache_disabled,
            "a resolver error must fail closed to caching DISABLED"
        );
    }

    #[tokio::test]
    async fn resolved_tier_carries_semantic_cache_disabled_through_cache() {
        // An opted-out org's flag survives resolution + the CachedTierResolver.
        let org = Uuid::from_u128(8);
        let disabled = ResolvedTier {
            caller_tier: CallerTier::Pro,
            limits: BudgetLimits::free_tier(),
            semantic_cache_disabled: true,
        };
        let (stub, _counter) = StubResolver::ok(disabled);
        let cached = CachedTierResolver::new(stub);
        let resolved = cached.resolve(org).await.expect("resolve");
        assert!(
            resolved.semantic_cache_disabled,
            "an opted-out org's flag must be carried through resolution + cache"
        );
        // Cache hit on the second call preserves the flag.
        let again = cached.resolve(org).await.expect("resolve again");
        assert!(again.semantic_cache_disabled);
    }

    // ── resolve_key_cap: default + caching (P2) ─────────────────────────────

    #[tokio::test]
    async fn default_resolve_key_cap_is_empty() {
        // A resolver that doesn't override resolve_key_cap returns the empty
        // cap — a missing per-key cap source never adds enforcement.
        let (stub, _counter) = StubResolver::ok(ResolvedTier::free_default());
        let cap = stub
            .resolve_key_cap(Uuid::from_u128(1), Uuid::from_u128(2))
            .await;
        assert!(cap.is_empty(), "default per-key cap must be empty");
    }

    /// Counts `resolve_key_cap` calls and returns a fixed non-empty cap.
    struct KeyCapStub {
        cap: KeyBudgetCap,
        calls: Arc<AtomicU32>,
    }

    #[async_trait]
    impl TierResolver for KeyCapStub {
        async fn resolve(&self, _org_id: Uuid) -> Result<ResolvedTier, TierResolverError> {
            Ok(ResolvedTier::free_default())
        }
        async fn resolve_key_cap(&self, _org_id: Uuid, _api_key_id: Uuid) -> KeyBudgetCap {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.cap
        }
    }

    #[tokio::test]
    async fn cached_resolver_caches_per_key_cap() {
        let calls = Arc::new(AtomicU32::new(0));
        let stub = KeyCapStub {
            cap: KeyBudgetCap {
                monthly_cap_usd: Some(25.0),
                monthly_request_cap: None,
            },
            calls: calls.clone(),
        };
        let cached = CachedTierResolver::new(stub);
        let org = Uuid::from_u128(1);
        let key = Uuid::from_u128(2);

        let c1 = cached.resolve_key_cap(org, key).await;
        assert_eq!(c1.monthly_cap_usd, Some(25.0));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Second call within TTL → cache hit, inner NOT called again.
        let c2 = cached.resolve_key_cap(org, key).await;
        assert_eq!(c2, c1);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "per-key cap cache must not re-query inner within TTL"
        );

        // A different key under the same org is a distinct cache entry.
        let _ = cached.resolve_key_cap(org, Uuid::from_u128(3)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a different key id must miss the cache"
        );
    }
}
