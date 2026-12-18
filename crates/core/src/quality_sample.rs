//! Sampled async quality judge on rerouted (downgraded) traffic.
//!
//! When the routing engine rewrites a request to a model *cheaper* than the one
//! the caller asked for, we want to confirm the optimization preserved quality.
//! This module samples ~2% of those rerouted-down requests and, **after the user
//! response has already been returned**, dispatches a cheap-model quality judge
//! that compares the served (cheaper-model) output against a one-shot original-
//! model reference. The verdict is recorded as a [`tt_plan_core::SampleScore`] +
//! aggregated [`tt_plan_core::RiskBand`] — the trust signal that gates aggressive
//! optimization.
//!
//! # Hard invariants
//!
//! 1. **Zero added user latency.** The judge runs in a detached
//!    [`tokio::spawn`] kicked off *after* the HTTP response is constructed. The
//!    response path never awaits the judge. This is enforced structurally: the
//!    only public entry point, [`spawn_quality_judge`], takes owned data and
//!    returns immediately.
//! 2. **Reroute-down only.** A request is eligible only when the routing engine
//!    rewrote `req.model` AND the served model is cheaper than the originally
//!    requested one (see [`is_downgrade`]). A non-rerouted request — or a reroute
//!    that did not lower cost — is never judged.
//! 3. **One task class (MVP).** Only [`JudgeTaskClass::ChatCompletions`] is
//!    sampled. The class filter is explicit + extensible so a follow-up can opt
//!    additional classes in.
//! 4. **Deterministic-but-uniform sampling.** [`should_sample`] hashes the trace
//!    id to a uniform `[0, 1)` fraction and compares it to the rate. Same trace +
//!    rate → same decision; across traces the keep-set is uniform. Rate `1.0`
//!    judges every eligible request, `0.0` judges none.
//! 5. **Record only.** The recording sinks here score + band; they never pause
//!    a route. The ONE sanctioned pause path is the opt-in
//!    [`crate::route_autopause::AutoPauseJudgeSink`] (the Phase-2.3 follow-up
//!    this invariant anticipated), appended to the fanout via
//!    [`crate::AppState::with_route_auto_pause`] and gated per-route by
//!    `RouteAction::auto_pause`.
//! 6. **Measurement tax is ledgered, not budgeted (MVP).** The baseline
//!    reference dispatch and judge call(s) bill the org on its own provider
//!    credentials, but they are deliberately NOT counted toward the
//!    `monthly_cap_usd` enforcer and never appear in `request_logs` — they
//!    live only in `quality_verdicts` (+ the `tokentrimmer.quality.*` span
//!    attributes). The Phase-2.3 netting reconciles them per route via
//!    [`crate::route_savings::ROUTE_SAVINGS_SQL`] (a `route_id` GROUP BY over
//!    `quality_verdicts`, itemized as `judge_tax_usd` — never silently
//!    subtracted). At the default ~2% sample this budget blind spot is
//!    bounded; raising `TT_JUDGE_SAMPLE_RATE` (or enabling
//!    `TT_JUDGE_BOTH_ORDERS`) raises the uncapped measurement spend
//!    proportionally.

use std::sync::Arc;

use async_trait::async_trait;
use tt_cache::{JudgeBand, JudgeRecordOutcome, L2Cache};
use tt_plan_core::{JudgeProvider, JudgeVerdict, QualityError, RiskBand, SampleScore};
use tt_shared::{
    messages::Message, ChatCompletionRequest, ChatCompletionResponse, MessageContent, ModelPricing,
    Provider, RequestContext, Usage,
};
use uuid::Uuid;

/// Default fraction of eligible (rerouted-down) requests to judge. Spec target
/// is "~2% of rerouted traffic". Overridable via `TT_JUDGE_SAMPLE_RATE`.
pub const DEFAULT_JUDGE_SAMPLE_RATE: f64 = 0.02;

/// Default judge model — a cheap rubric scorer. Overridable via `TT_JUDGE_MODEL`.
/// `gpt-4o-mini` is the cheapest broadly-available OpenAI chat model and a
/// reasonable default judge; operators pick their own cheap model in config.
pub const DEFAULT_JUDGE_MODEL: &str = "gpt-4o-mini";

/// Default deadline for the baseline reference dispatch inside the detached
/// judge task (`TT_JUDGE_BASELINE_TIMEOUT_SECS`). Deliberately NOT the 2s
/// canary `shadow_timeout`: nobody is waiting on the detached judge task, and
/// 2s would starve real baseline answers from slower flagship models.
pub const DEFAULT_JUDGE_BASELINE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Default hourly per-instance cap on L2-hit judge spawns
/// (`TT_JUDGE_L2_HIT_MAX_PER_HOUR`). Bounds the worst-case measurement spend
/// of a hot cache: even at a 100% hit rate the L2-hit judge dispatches at most
/// this many baseline+judge pairs per hour. `0` = L2-hit judging fully capped
/// off (dispatch-path judging unaffected).
pub const DEFAULT_L2_HIT_MAX_PER_HOUR: u32 = 50;

/// P2a: default per-org / UTC-day cap on dispatch-path judge re-dispatches
/// (`TT_JUDGE_DAILY_CAP_PER_ORG`). Bounds the RUNG 3 measurement spend on
/// content_compress-only traffic. Judge cost is ALREADY excluded from
/// `monthly_cap_usd` + savings (it flows only to `quality_verdicts.judge_cost_usd`)
/// — this cap is an additional throttle that protects the org's provider bill
/// from the re-dispatch tax when the sample rate is raised for capture traffic.
pub const DEFAULT_JUDGE_DAILY_CAP_PER_ORG: u32 = 50;

/// P2a: per-org / per-UTC-day judge re-dispatch cap. Mirrors
/// [`L2HitJudgeLimiter`]'s coarse-counter spirit, but keyed `(org_id, day)`
/// (not per-instance-hour) + held under a `Mutex<HashMap>` (judge spawning is
/// ~rare — the ~2% sample of eligible traffic — so a Mutex is fine, NOT a hot
/// path). Over-cap traffic is NOT judged (the eligibility chain records an
/// `'unjudged:cap'` row via `JudgeSink::record` per migration 0014's "EVERY
/// failure after an upstream call was attempted records a row" rule —
/// ledger-complete, not a silent drop).
pub struct PerOrgDayJudgeCap {
    max: u32,
    inner: std::sync::Mutex<std::collections::HashMap<Uuid, (u64, u64)>>,
}

impl PerOrgDayJudgeCap {
    /// A cap allowing at most `max_per_day` acquisitions per `(org, UTC day)`.
    /// `0` = never allows (the dispatch-path judge fully capped off). The
    /// clock-injected seam (`try_acquire_at`) lets tests drive the day window
    /// directly without time-mocking.
    #[must_use]
    pub fn new(max_per_day: u32) -> Self {
        Self {
            max: max_per_day,
            inner: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// True iff a judge re-dispatch is allowed for `org_id` in the UTC-day
    /// window `now_day` (unix-epoch days); increments the counter on success.
    /// Different orgs are independent; a new day rolls the counter.
    pub fn try_acquire_at(&self, org_id: Uuid, now_day: u64) -> bool {
        if self.max == 0 {
            return false;
        }
        let mut g = self.inner.lock().expect("PerOrgDayJudgeCap poisoned");
        let entry = g.entry(org_id).or_insert((now_day, 0));
        if entry.0 != now_day {
            // New day window: reset.
            entry.0 = now_day;
            entry.1 = 0;
        }
        if entry.1 < u64::from(self.max) {
            entry.1 += 1;
            true
        } else {
            false
        }
    }

    /// [`Self::try_acquire_at`] with `now_day = unix_seconds / 86_400`.
    pub fn try_acquire(&self, org_id: Uuid) -> bool {
        let now_day = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() / 86_400)
            .unwrap_or(0);
        self.try_acquire_at(org_id, now_day)
    }
}

/// [`JudgeTaskClass::ChatCompletions`]; the enum exists so additional classes
/// (embeddings re-rank, messages-ingress, …) can be opted in without reshaping
/// the call sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum JudgeTaskClass {
    /// `POST /v1/chat/completions` — the most general class, enabled for the MVP.
    ChatCompletions,
}

impl JudgeTaskClass {
    /// Whether this task class is sampled in the current build. Only
    /// `ChatCompletions` is in scope for the MVP; everything else is opt-in
    /// later. Keeping the filter here (rather than inline at the call site) is
    /// what makes the scope explicit + extensible.
    #[must_use]
    pub fn is_sampled(self) -> bool {
        matches!(self, JudgeTaskClass::ChatCompletions)
    }
}

/// Configuration for the sampled quality judge. Built from the environment via
/// [`JudgeConfig::from_env`]; defaults keep the judge **off** until a judge
/// model + an enabled flag are configured, so wiring it changes no behavior for
/// operators who don't opt in.
#[derive(Debug, Clone)]
pub struct JudgeConfig {
    /// Master enable flag (`TT_JUDGE_ENABLED`). Off by default.
    pub enabled: bool,
    /// Fraction of eligible requests to judge, in `[0, 1]`
    /// (`TT_JUDGE_SAMPLE_RATE`, default [`DEFAULT_JUDGE_SAMPLE_RATE`]).
    pub sample_rate: f64,
    /// Cheap judge model id (`TT_JUDGE_MODEL`, default [`DEFAULT_JUDGE_MODEL`]).
    pub judge_model: String,
    /// Judge BOTH A/B orders and require agreement (`TT_JUDGE_BOTH_ORDERS`,
    /// default **off**). Doubles the judge tax per sample, so it stays behind
    /// its own opt-in; disagreement between the two orders records `Unclear`
    /// (a position-sensitive judgment is genuinely unclassifiable).
    pub both_orders: bool,
    /// Deadline for the baseline reference dispatch inside the detached judge
    /// task (`TT_JUDGE_BASELINE_TIMEOUT_SECS`, default
    /// [`DEFAULT_JUDGE_BASELINE_TIMEOUT`] = 30s).
    pub baseline_timeout: std::time::Duration,
    /// Dedicated sample rate for served-from-L2 hits
    /// (`TT_JUDGE_L2_HIT_SAMPLE_RATE`, clamped to `[0, 1]`). `None` = inherit
    /// `sample_rate` (today's behavior, where the L2-hit path shares the
    /// dispatch-path rate).
    pub l2_hit_sample_rate: Option<f64>,
    /// Sample rate for AMBIGUOUS-BAND L2 hits when the verify gate is on
    /// (`TT_JUDGE_L2_BAND_SAMPLE_RATE`, clamped to `[0, 1]`). `None` = inherit
    /// the L2-hit rate. A higher band rate lets the FP estimator converge
    /// without judging every confident hit.
    pub l2_band_sample_rate: Option<f64>,
    /// Max L2-hit judge spawns per hour per gateway instance
    /// (`TT_JUDGE_L2_HIT_MAX_PER_HOUR`, default
    /// [`DEFAULT_L2_HIT_MAX_PER_HOUR`]). `0` = L2-hit judging fully capped off
    /// (dispatch-path judging unaffected).
    pub l2_hit_max_per_hour: u32,
    /// P2a (label-gap): max judge re-dispatches per org per UTC day
    /// (`TT_JUDGE_DAILY_CAP_PER_ORG`, default
    /// [`DEFAULT_JUDGE_DAILY_CAP_PER_ORG`]). `0` = the dispatch-path judge is
    /// fully capped off (the cap bites BEFORE `should_sample`). Bounds the
    /// RUNG 3 measurement spend on content_compress-only traffic; judge cost is
    /// ALREADY excluded from `monthly_cap_usd` + savings (it flows only to
    /// `quality_verdicts.judge_cost_usd`) — this cap is an additional throttle.
    pub daily_cap_per_org: u32,
}

impl Default for JudgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            sample_rate: DEFAULT_JUDGE_SAMPLE_RATE,
            judge_model: DEFAULT_JUDGE_MODEL.to_string(),
            both_orders: false,
            baseline_timeout: DEFAULT_JUDGE_BASELINE_TIMEOUT,
            l2_hit_sample_rate: None,
            l2_band_sample_rate: None,
            l2_hit_max_per_hour: DEFAULT_L2_HIT_MAX_PER_HOUR,
            daily_cap_per_org: DEFAULT_JUDGE_DAILY_CAP_PER_ORG,
        }
    }
}

/// Truthy parse shared by the `TT_JUDGE_*` boolean env flags.
fn env_truthy(v: &str) -> bool {
    let v = v.trim().to_ascii_lowercase();
    v == "1" || v == "true" || v == "yes" || v == "on"
}

impl JudgeConfig {
    /// Read the judge config from `TT_JUDGE_*` env vars. Malformed values fall
    /// back to the defaults; the rate is clamped to `[0, 1]`.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Build from a key→value lookup — the env indirection that lets tests
    /// exercise the parsing without mutating process env (`std::env::set_var`
    /// races the parallel test harness and is `unsafe` in edition 2024).
    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let enabled = get("TT_JUDGE_ENABLED")
            .map(|v| env_truthy(&v))
            .unwrap_or(false);
        let sample_rate = get("TT_JUDGE_SAMPLE_RATE")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map(|r| r.clamp(0.0, 1.0))
            .unwrap_or(DEFAULT_JUDGE_SAMPLE_RATE);
        let judge_model = get("TT_JUDGE_MODEL")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_JUDGE_MODEL.to_string());
        let both_orders = get("TT_JUDGE_BOTH_ORDERS")
            .map(|v| env_truthy(&v))
            .unwrap_or(false);
        let baseline_timeout = get("TT_JUDGE_BASELINE_TIMEOUT_SECS")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(std::time::Duration::from_secs)
            .unwrap_or(DEFAULT_JUDGE_BASELINE_TIMEOUT);
        let parse_rate = |key: &str| {
            get(key)
                .and_then(|v| v.trim().parse::<f64>().ok())
                .map(|r| r.clamp(0.0, 1.0))
        };
        let l2_hit_sample_rate = parse_rate("TT_JUDGE_L2_HIT_SAMPLE_RATE");
        let l2_band_sample_rate = parse_rate("TT_JUDGE_L2_BAND_SAMPLE_RATE");
        let l2_hit_max_per_hour = get("TT_JUDGE_L2_HIT_MAX_PER_HOUR")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(DEFAULT_L2_HIT_MAX_PER_HOUR);
        let daily_cap_per_org = get("TT_JUDGE_DAILY_CAP_PER_ORG")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(DEFAULT_JUDGE_DAILY_CAP_PER_ORG);
        Self {
            enabled,
            sample_rate,
            judge_model,
            both_orders,
            baseline_timeout,
            l2_hit_sample_rate,
            l2_band_sample_rate,
            l2_hit_max_per_hour,
            daily_cap_per_org,
        }
    }
}

// ---------------------------------------------------------------------------
// L2-hit judge rate cap
// ---------------------------------------------------------------------------

/// Coarse hourly token counter capping L2-hit judge spawns. In-process per
/// instance, lock-free (two atomics). The cap is deliberately coarse: a couple
/// of extra acquires racing an hour boundary are acceptable for a spend bound
/// whose unit is whole judge dispatches.
pub struct L2HitJudgeLimiter {
    max: u32,
    hour: std::sync::atomic::AtomicU64,
    count: std::sync::atomic::AtomicU64,
}

impl L2HitJudgeLimiter {
    /// A limiter allowing at most `max_per_hour` acquisitions per hour.
    /// `0` = never allows (L2-hit judging fully capped off).
    #[must_use]
    pub fn new(max_per_hour: u32) -> Self {
        Self {
            max: max_per_hour,
            hour: std::sync::atomic::AtomicU64::new(0),
            count: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// True iff a judge spawn is allowed in the hour window `now_hour`
    /// (unix-epoch hours); increments the window counter on success. The
    /// clock-injected seam the tests drive directly.
    pub fn try_acquire_at(&self, now_hour: u64) -> bool {
        use std::sync::atomic::Ordering;
        if self.max == 0 {
            return false;
        }
        if self.hour.load(Ordering::Relaxed) != now_hour {
            // New hour window: reset. A racing thread may reset concurrently;
            // worst case a few boundary acquires slip through — acceptable for
            // a coarse spend cap.
            self.hour.store(now_hour, Ordering::Relaxed);
            self.count.store(0, Ordering::Relaxed);
        }
        self.count.fetch_add(1, Ordering::Relaxed) < u64::from(self.max)
    }

    /// [`Self::try_acquire_at`] with `now_hour = unix_seconds / 3600`.
    pub fn try_acquire(&self) -> bool {
        let now_hour = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() / 3600)
            .unwrap_or(0);
        self.try_acquire_at(now_hour)
    }
}

/// The outcome recorded for one judged request: the per-sample score plus the
/// aggregate [`RiskBand`] derived from it. For a single sample the band reflects
/// just that verdict (`Acceptable`/`Unclear` → `Low`, `Degraded` → `High`); a
/// store-backed sink aggregates many of these per route over time.
#[derive(Debug, Clone)]
pub struct JudgeOutcome {
    /// Org the request belonged to (for per-org/route aggregation).
    pub org_id: Uuid,
    /// The matched route's id, when known — the unit a follow-up would pause.
    pub route_id: Option<Uuid>,
    /// The originally-requested (more expensive) model.
    pub requested_model: String,
    /// The served (cheaper, rerouted-to) model whose quality we judged.
    pub served_model: String,
    /// The per-sample judge score (verdict + reason + request id).
    pub score: SampleScore,
    /// Aggregate risk band for this sample.
    pub risk_band: RiskBand,
    /// The judge model that produced the verdict.
    pub judge_model: String,
    /// Judge tax (USD) for this sample — the cost of the judge call(s), summed
    /// over both orders in both-orders mode. **Measurement tax**: recorded here
    /// (and on the `tokentrimmer.quality.judge_cost_usd` span attribute) only,
    /// never folded into `request_logs.cost_usd`, never counted as or against
    /// savings. `None` means the tax is UNMETERED: a judge call was attempted
    /// whose billed cost we cannot state — no catalog pricing for the judge
    /// model, OR the call failed/timed out after dispatch (the provider may
    /// have billed it anyway). Never persisted as `0`, so downstream can
    /// distinguish "genuinely ~$0" from "unknown". The Phase-2.3 netting
    /// ([`crate::route_savings::ROUTE_SAVINGS_SQL`]) sums this into the
    /// route's itemized `judge_tax_usd` and counts NULLs as
    /// `unmetered_tax_rows` (the tax becomes a lower bound).
    pub judge_cost_usd: Option<f64>,
    /// Cost (USD) of the baseline reference dispatch, when the reference was
    /// produced by re-dispatching the baseline model inside the detached task
    /// ([`ReferenceSource::Dispatch`]). `None` when no dispatch was attempted
    /// ([`ReferenceSource::Ready`]) OR the dispatch was unmetered (unpriced
    /// model / failed or timed-out attempt that may still have been billed) —
    /// `baseline_dispatched` disambiguates. Same measurement-tax rules as
    /// `judge_cost_usd`.
    pub baseline_cost_usd: Option<f64>,
    /// Whether a baseline reference dispatch was actually attempted (and so may
    /// have been billed upstream — including a dispatch that timed out
    /// client-side after the provider started serving it). `true` with
    /// `baseline_cost_usd == None` = a real attempted dispatch whose price we
    /// cannot state (unpriced model or failed attempt — unmetered, never
    /// "free"); `false` = the reference pre-existed, nothing extra was billed.
    pub baseline_dispatched: bool,
    /// The blind slot (`a`/`b`) the OPTIMIZED answer occupied in the paired
    /// prompt — makes the position debiasing auditable.
    pub optimized_position: AbOrder,
    /// How many A/B orders were judged (1, or 2 in both-orders mode).
    pub orders_judged: u8,
    /// Whether the two orders' mapped verdicts agreed; `None` unless both
    /// orders were judged.
    pub orders_agreed: Option<bool>,
    /// The L2 entry that served the judged response (`None` on the dispatch
    /// path). Persisted (migration 0018) so FP-rate analysis can attribute a
    /// verdict to the exact cache row that produced it.
    pub cache_entry_id: Option<Uuid>,
    /// Cosine similarity of the served L2 hit (`None` on the dispatch path).
    /// Persisted for offline FP-rate-vs-similarity analysis.
    pub hit_similarity: Option<f32>,
}

/// Sink that records a [`JudgeOutcome`]. Production wires a store-backed sink;
/// tests use a recording sink to assert the judge fired and produced a band.
///
/// **Record only** — implementations must not pause routes or mutate live
/// routing. Auto-pause is a deliberate follow-up.
#[async_trait]
pub trait JudgeSink: Send + Sync {
    /// Persist / aggregate one judged sample. Best-effort: errors are the sink's
    /// to log; the caller (a detached task) ignores the result.
    async fn record(&self, outcome: JudgeOutcome);
}

/// Running verdict tally for one `(requested_model → served_model)` swap.
/// Aggregation mirrors `tt_plan_core::score_quality`: `degraded_pct` is computed
/// over *classified* (non-`Unclear`) samples and fed to
/// [`RiskBand::from_degraded_pct`], so a single `Degraded` in a large acceptable
/// set is `Low`, not `High`.
#[derive(Debug, Clone, Copy, Default)]
struct VerdictTally {
    acceptable: u64,
    degraded: u64,
    unclear: u64,
}

impl VerdictTally {
    fn add(&mut self, verdict: JudgeVerdict) {
        match verdict {
            JudgeVerdict::Acceptable => self.acceptable += 1,
            JudgeVerdict::Degraded => self.degraded += 1,
            JudgeVerdict::Unclear => self.unclear += 1,
        }
    }

    /// Aggregate band over the classified samples, or `None` when nothing has
    /// been classified yet (only `Unclear` verdicts → we genuinely don't know).
    fn band(self) -> Option<RiskBand> {
        let classified = self.acceptable + self.degraded;
        if classified == 0 {
            return None;
        }
        let degraded_pct = self.degraded as f64 / classified as f64 * 100.0;
        Some(RiskBand::from_degraded_pct(degraded_pct))
    }
}

/// An in-process, store-backed [`JudgeSink`] that aggregates judged outcomes per
/// `(requested_model → served_model)` swap and exposes the aggregate
/// [`tt_preview::QualityRiskBand`] for suggestion enrichment.
///
/// This is the production join the spec asks for: the live judge records into
/// it (closing the persistence gap), and [`enrich_suggestions`] reads from it
/// through the `tt_preview` enrichment seam (closing the lookup gap) so a live
/// judge outcome flows end-to-end into a populated suggestion band — replacing
/// the hard-coded `Unknown`. It is in-process (per-instance) and bounded by the
/// distinct swap count; a follow-up can back it with Postgres without changing
/// the call sites.
///
/// **Record only** — it never pauses a route or mutates live routing.
#[derive(Debug, Default)]
pub struct InMemoryJudgeBandStore {
    /// `(requested_model, served_model) → running verdict tally`.
    tallies: std::sync::Mutex<std::collections::HashMap<(String, String), VerdictTally>>,
}

impl InMemoryJudgeBandStore {
    /// Fresh, empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Aggregate [`tt_preview::QualityRiskBand`] for one swap, or `None` when the
    /// judge has not classified that swap yet (no samples, or only `Unclear`).
    /// `None` keeps an unjudged swap honestly `Unknown` at the call site.
    #[must_use]
    pub fn band_for(
        &self,
        requested_model: &str,
        served_model: &str,
    ) -> Option<tt_preview::QualityRiskBand> {
        let key = (requested_model.to_string(), served_model.to_string());
        let tallies = self.tallies.lock().expect("judge band store poisoned");
        tallies
            .get(&key)
            .copied()
            .and_then(VerdictTally::band)
            .map(risk_band_to_preview)
    }

    /// Enrich `suggestions` (all swaps *from* `requested_model`) in place,
    /// lifting each from `Unknown` to its judged band where one exists. Joins
    /// the recorded judge outcomes to the suggestion pill through the
    /// `tt_preview` enrichment seam.
    pub fn enrich_suggestions(
        &self,
        requested_model: &str,
        suggestions: &mut [tt_preview::RouteSuggestion],
    ) {
        tt_preview::route_suggestions::enrich_with_judged_bands(suggestions, |s| {
            self.band_for(requested_model, &s.model)
        });
    }
}

#[async_trait]
impl JudgeSink for InMemoryJudgeBandStore {
    async fn record(&self, outcome: JudgeOutcome) {
        let key = (outcome.requested_model, outcome.served_model);
        let mut tallies = self.tallies.lock().expect("judge band store poisoned");
        tallies.entry(key).or_default().add(outcome.score.verdict);
    }
}

/// A [`JudgeSink`] that clones each outcome to every wired sink, awaiting them
/// SEQUENTIALLY in order. Production wires `[InMemoryJudgeBandStore,
/// PostgresJudgeSink]` so one recorded verdict both feeds the live
/// `/v1/preview` enrichment AND lands durably in the `quality_verdicts` table
/// (the Phase-2.3 netting reads it via
/// [`crate::route_savings::ROUTE_SAVINGS_SQL`]). The in-order await is what
/// lets [`crate::AppState::with_route_auto_pause`] append the opt-in
/// [`crate::route_autopause::AutoPauseJudgeSink`] AFTER the persistent sink —
/// the just-recorded verdict is already in the DB window when the evaluator
/// consults it. The recording sinks themselves never pause routes.
pub struct FanoutJudgeSink {
    sinks: Vec<Arc<dyn JudgeSink>>,
}

impl FanoutJudgeSink {
    /// Fan out to `sinks`, in order. Each sink is awaited sequentially inside
    /// the detached judge task (no user latency either way).
    #[must_use]
    pub fn new(sinks: Vec<Arc<dyn JudgeSink>>) -> Self {
        Self { sinks }
    }
}

#[async_trait]
impl JudgeSink for FanoutJudgeSink {
    async fn record(&self, outcome: JudgeOutcome) {
        for sink in &self.sinks {
            sink.record(outcome.clone()).await;
        }
    }
}

/// Map a plan-core [`RiskBand`] onto the reserved `tt_preview::QualityRiskBand`
/// hook (currently hard-coded to `Unknown` in `plan_suggest`). This is the
/// adapter that lets a live judge outcome populate the suggestion pill.
#[must_use]
pub fn risk_band_to_preview(band: RiskBand) -> tt_preview::QualityRiskBand {
    match band {
        RiskBand::Low => tt_preview::QualityRiskBand::Low,
        RiskBand::Medium => tt_preview::QualityRiskBand::Medium,
        RiskBand::High => tt_preview::QualityRiskBand::High,
    }
}

/// Aggregate risk band for a single verdict. `Degraded` is the only signal that
/// the optimization hurt quality, so it maps to `High`; `Acceptable` and the
/// non-committal `Unclear` map to `Low` (mirrors `score_quality`, which excludes
/// `Unclear` from the degraded denominator).
#[must_use]
pub fn risk_band_for_verdict(verdict: JudgeVerdict) -> RiskBand {
    match verdict {
        JudgeVerdict::Degraded => RiskBand::High,
        JudgeVerdict::Acceptable | JudgeVerdict::Unclear => RiskBand::Low,
    }
}

/// Map the plan-core [`RiskBand`] onto the cache crate's eviction-decision band
/// [`tt_cache::JudgeBand`]. The cache uses this to decide whether a
/// served-from-L2 entry should be evicted: **only** `High` triggers an eviction.
#[must_use]
pub fn risk_band_to_cache_band(band: RiskBand) -> JudgeBand {
    match band {
        RiskBand::Low => JudgeBand::Low,
        RiskBand::Medium => JudgeBand::Medium,
        RiskBand::High => JudgeBand::High,
    }
}

/// Where a judged-from-L2 verdict is recorded (and possibly evicted). Carried on
/// a [`QualityJudgeJob`] only when the response being judged was **served from
/// the L2 cache** — i.e. there is a specific entry whose quality this verdict
/// reflects. Absent for the ordinary downgraded-dispatch judge path (there is no
/// cache entry to attribute the verdict to).
pub struct L2EvictionTarget {
    /// The L2 cache to record the verdict / evict from.
    pub cache: Arc<dyn L2Cache>,
    /// The id of the specific entry that served the judged response. **Only**
    /// this entry is ever touched — never a bulk operation.
    pub entry_id: Uuid,
}

/// FP-estimator feed for a judged AMBIGUOUS-BAND L2 hit. Carried on a
/// [`QualityJudgeJob`] only when the served-from-L2 hit fell inside the verify
/// gate's ambiguous band — its verdict is the gate's measured false-positive
/// signal. Independent of [`L2EvictionTarget`] (eviction stays
/// evict-on-High-only, exactly as #148 built it).
pub struct L2FpFeed {
    /// The shared adaptive per-class thresholds to feed
    /// ([`tt_cache::AdaptiveClassThresholds::record_judged_band_hit`]).
    pub gate: Arc<tt_cache::AdaptiveClassThresholds>,
    /// The task class the served hit was looked up under.
    pub task_class: Option<tt_cache::TaskClass>,
    /// The effective FP tolerance (percent) at judgment time; the gate adapts
    /// against the strictest tolerance seen per batch.
    pub tolerance_pct: f64,
}

/// Lowercase wire string for a verdict (`acceptable` / `degraded` / `unclear`),
/// matching the `tt_plan_core::JudgeVerdict` serde representation. Used on the
/// `tokentrimmer.quality.verdict` telemetry attribute.
#[must_use]
pub fn verdict_str(verdict: JudgeVerdict) -> &'static str {
    match verdict {
        JudgeVerdict::Acceptable => "acceptable",
        JudgeVerdict::Degraded => "degraded",
        JudgeVerdict::Unclear => "unclear",
    }
}

/// Lowercase wire string for a risk band (`low` / `medium` / `high`), matching
/// the `tt_plan_core::RiskBand` serde representation. Emitted on the
/// `tokentrimmer.quality.band` telemetry attribute (the live surface; the
/// `x-tokentrimmer-quality-band` header name is reserved but not emitted because
/// the verdict is produced asynchronously after the response is built).
#[must_use]
pub fn band_str(band: RiskBand) -> &'static str {
    match band {
        RiskBand::Low => "low",
        RiskBand::Medium => "medium",
        RiskBand::High => "high",
    }
}

/// Deterministic-but-uniform sampling decision for a request, keyed on its trace
/// id. Returns `true` for a `rate` fraction of trace ids, uniformly.
///
/// Implementation: take the low 53 bits of the trace id's first 8 bytes (a v7
/// UUID is effectively uniform there once the timestamp prefix is mixed by the
/// hash below) and divide into `[0, 1)`. We hash the full 16-byte uuid with
/// FxHash-free `DefaultHasher` to avoid any structure in the timestamp/counter
/// prefix biasing the low bits. `rate <= 0` never samples; `rate >= 1` always.
#[must_use]
pub fn should_sample(trace_id: Uuid, rate: f64) -> bool {
    if rate <= 0.0 {
        return false;
    }
    if rate >= 1.0 {
        return true;
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    trace_id.hash(&mut hasher);
    let h = hasher.finish();
    // Map the 64-bit hash uniformly into [0, 1) using the top 53 bits (f64
    // mantissa width) so the fraction is exact.
    let frac = (h >> 11) as f64 / (1u64 << 53) as f64;
    frac < rate
}

/// Which blind slot the OPTIMIZED (served) answer occupies in the paired
/// judge prompt. The baseline answer takes the other slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbOrder {
    /// Optimized answer is ANSWER A, baseline is ANSWER B.
    OptimizedA,
    /// Optimized answer is ANSWER B, baseline is ANSWER A.
    OptimizedB,
}

/// Deterministic per-sample A/B order, keyed on the trace id — the position
/// debiasing for the paired judge. Same trace → same order (reproducible);
/// across traces the orders are uniform, so position bias averages out.
///
/// Hashes the trace id THEN a dedicated salt (`tt-judge-ab-v1`) with the std
/// `DefaultHasher` — a **different** salt than [`should_sample`]'s plain hash,
/// so the order is independent of the keep/drop decision (the judged subset
/// sees both orders). No `rand` involvement, by design: plan-replay bootstrap
/// CIs are attested against the pinned rand version, and this module must
/// never create pressure to touch it.
#[must_use]
pub fn ab_order_for(trace_id: Uuid) -> AbOrder {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    trace_id.hash(&mut hasher);
    b"tt-judge-ab-v1".hash(&mut hasher);
    if hasher.finish() & 1 == 0 {
        AbOrder::OptimizedA
    } else {
        AbOrder::OptimizedB
    }
}

/// Wire string for the blind slot the OPTIMIZED answer occupied (`"a"`/`"b"`),
/// persisted on `quality_verdicts.optimized_position`.
#[must_use]
pub fn ab_position_str(order: AbOrder) -> &'static str {
    match order {
        AbOrder::OptimizedA => "a",
        AbOrder::OptimizedB => "b",
    }
}

/// Role-neutral verdict a paired judge emits about the two blind slots.
/// Deliberately carries NO optimized/baseline semantics — mapping back to a
/// [`JudgeVerdict`] happens in [`judge_paired`] via the slot the optimized
/// answer occupied, so the judge model never learns which answer is which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairVerdict {
    /// Both answers convey the same material information.
    Equivalent,
    /// ANSWER A omits or contradicts material information present in ANSWER B.
    AMissing,
    /// ANSWER B omits or contradicts material information present in ANSWER A.
    BMissing,
    /// The judge could not classify the pair.
    Unclear,
}

/// One paired judge call's result: the role-neutral verdict, the judge's
/// one-line reason, and the call's own metered cost (the judge tax; `None`
/// when the judge model has no catalog pricing — a real billed call whose
/// price we cannot state, **never** "free"/`0`).
#[derive(Debug, Clone)]
pub struct PairCall {
    /// Role-neutral verdict over the two blind slots.
    pub verdict: PairVerdict,
    /// Best-effort one-line reason from the judge.
    pub reason: String,
    /// Metered cost (USD) of this judge call; `None` = unmetered (no catalog
    /// pricing for the judge model — the call was still billed upstream).
    pub cost_usd: Option<f64>,
}

/// A judge that compares two BLIND answers (`answer_a` / `answer_b`) for the
/// same input and reports which (if either) omits material information.
///
/// This is the live gateway's paired-A/B seam (research Phase 0.4). It is a
/// NEW trait in tt-core — `tt_plan_core::JudgeProvider` (and its replay
/// goldens) stay untouched.
#[async_trait]
pub trait PairedJudgeProvider: Send + Sync {
    /// Judge one blind (A, B) pair. Implementations must not be told — and
    /// must not be able to infer from arguments — which slot is the optimized
    /// answer.
    async fn judge_pair(
        &self,
        input: &str,
        answer_a: &str,
        answer_b: &str,
    ) -> Result<PairCall, QualityError>;
}

/// The mapped result of judging one sample (one or two orders).
#[derive(Debug, Clone)]
pub struct PairedJudgeOutcome {
    /// Final mapped verdict for the OPTIMIZED answer.
    pub verdict: JudgeVerdict,
    /// Judge reason(s); both orders' reasons joined in both-orders mode.
    pub reason: String,
    /// Judge tax (USD), summed over all judge calls for this sample. `None`
    /// when ANY call was unmetered (no catalog pricing) — a partial sum must
    /// never masquerade as the full tax.
    pub judge_cost_usd: Option<f64>,
    /// Number of A/B orders judged (1 or 2).
    pub orders_judged: u8,
    /// Whether the two orders agreed (`None` in single-order mode).
    pub orders_agreed: Option<bool>,
}

/// A [`judge_paired`] failure, carried so the caller can ledger the
/// measurement spend instead of dropping it (Phase-2 netting must stay
/// invoice-complete even when the judge model is flaky).
#[derive(Debug)]
pub struct PairedJudgeFailure {
    /// The underlying judge error.
    pub error: QualityError,
    /// Judge tax (USD) for this sample. Always `None` (unmetered) on a
    /// failure: the failing call was ATTEMPTED, and an attempted call that
    /// timed out client-side (or errored after dispatch) may still have been
    /// billed server-side — its cost is unknowable here, and a partial sum
    /// over the completed calls must never masquerade as the full tax.
    /// `None` = "look at the provider invoice", never "free".
    pub judge_cost_usd: Option<f64>,
    /// How many A/B orders completed before the failure (0 or 1).
    pub orders_completed: u8,
}

/// Sum two metered costs: `Some(total)` only when BOTH sides are metered. Any
/// unmetered side makes the total unmetered (`None`) — never report a partial
/// sum as if it were the full measurement tax.
fn sum_metered(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        _ => None,
    }
}

/// Map a role-neutral [`PairVerdict`] onto the optimized answer's
/// [`JudgeVerdict`], given the blind slot the optimized answer occupied.
///
/// The mapping is **recall-of-baseline**: the optimized side failing to
/// preserve the baseline's information (`*Missing` on the optimized slot) is
/// `Degraded`; `Equivalent` — or the BASELINE side missing information (the
/// optimized answer added info) — passes the recall gate as `Acceptable`. A
/// precision/hallucination gate (penalizing fabricated additions) is
/// explicitly out of scope here and noted as future work.
///
/// `pub(crate)` so the lossy summary lever
/// ([`crate::passes::agentic_budget::summarize_judge`]) reuses this SINGLE
/// recall-of-baseline source of truth rather than re-deriving the mapping (and
/// risking drift on the gate every lossy lever depends on).
pub(crate) fn map_pair_verdict(verdict: PairVerdict, optimized: AbOrder) -> JudgeVerdict {
    match verdict {
        PairVerdict::Equivalent => JudgeVerdict::Acceptable,
        PairVerdict::AMissing => match optimized {
            AbOrder::OptimizedA => JudgeVerdict::Degraded,
            AbOrder::OptimizedB => JudgeVerdict::Acceptable,
        },
        PairVerdict::BMissing => match optimized {
            AbOrder::OptimizedB => JudgeVerdict::Degraded,
            AbOrder::OptimizedA => JudgeVerdict::Acceptable,
        },
        PairVerdict::Unclear => JudgeVerdict::Unclear,
    }
}

/// Parse a paired judge model's reply into a role-neutral verdict + the
/// judge's explanation.
///
/// The rubric demands EXACTLY one token on the FIRST line, so only the first
/// non-empty line is scanned for tokens — a token echoed inside the
/// explanation can never override the verdict line. Matching is whole-token
/// (split on non-`[A-Za-z0-9_]`).
///
/// Negation guard: a verdict token counts as NEGATED only when the token
/// IMMEDIATELY before it is a negator ("NOT EQUIVALENT", "NON-EQUIVALENT",
/// "NO A_MISSING"), or it is the fused "INEQUIVALENT". ANY negated verdict
/// token — `EQUIVALENT` *or* `*_MISSING` — makes the whole reply `Unclear`:
/// a sloppy judge reply must fail CONSERVATIVE, never book an optimistic pass
/// (a negated "NOT A_MISSING" must not parse as `AMissing`, whose flip side
/// is an `Acceptable`) on the gate every lossy lever depends on. Adjacency —
/// not whole-line scanning — keeps a compliant-in-spirit elaboration like
/// "EQUIVALENT — no material differences" from false-negating into `Unclear`
/// and discarding a sample whose baseline + judge calls were already billed.
/// `A_MISSING` xor `B_MISSING` wins; naming BOTH sides is `Unclear`
/// (unclassifiable, not a coin flip); anything un-tokened is `Unclear`.
///
/// The returned reason is the SECOND non-empty line (the explanation the
/// rubric asks for), falling back to the first line for single-line replies —
/// persisting the verdict token as its own "reason" would duplicate the
/// verdict column and discard the audit trail.
fn parse_pair_verdict(reply: &str) -> (PairVerdict, String) {
    let mut lines = reply
        .trim()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or("");
    let upper = first.to_ascii_uppercase();
    let tokens: Vec<&str> = upper
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
        .collect();
    let negator = |t: &str| matches!(t, "NOT" | "NO" | "NON" | "NEVER");
    let mut equivalent = false;
    let mut a_missing = false;
    let mut b_missing = false;
    let mut negated = false;
    for (i, t) in tokens.iter().enumerate() {
        let neg = i > 0 && negator(tokens[i - 1]);
        match *t {
            "EQUIVALENT" | "A_MISSING" | "B_MISSING" if neg => negated = true,
            "EQUIVALENT" => equivalent = true,
            "A_MISSING" => a_missing = true,
            "B_MISSING" => b_missing = true,
            "INEQUIVALENT" => negated = true,
            _ => {}
        }
    }
    let verdict = if negated {
        // Any negated verdict token = unclassifiable, regardless of what else
        // the line claims (conservative: never reconstruct intent from a
        // reply that broke the one-token rubric).
        PairVerdict::Unclear
    } else {
        match (a_missing, b_missing) {
            (true, true) => PairVerdict::Unclear,
            (true, false) => PairVerdict::AMissing,
            (false, true) => PairVerdict::BMissing,
            (false, false) if equivalent => PairVerdict::Equivalent,
            (false, false) => PairVerdict::Unclear,
        }
    };
    let reason = lines.next().unwrap_or(first).to_string();
    (verdict, reason)
}

/// Judge one sample as a blind pair, with position debiasing.
///
/// Single-order mode (`both_orders == false`): one [`PairedJudgeProvider`]
/// call with the slots laid out per `order`, mapped back via
/// [`map_pair_verdict`]; `orders_judged == 1`, `orders_agreed == None`.
///
/// Both-orders mode: a second call with the slots swapped (and the mapping
/// flipped accordingly). Agreement keeps the mapped verdict
/// (`orders_agreed == Some(true)`); disagreement records
/// [`JudgeVerdict::Unclear`] (`Some(false)`) — a position-sensitive judgment
/// is genuinely unclassifiable. The judge tax sums over all calls either way.
///
/// On error the returned [`PairedJudgeFailure`] carries an UNMETERED
/// (`None`) judge tax: the failing call was attempted and may still have
/// been billed server-side (a client-side timeout aborts only our wait), so
/// no definite figure — `0.0` or a partial sum — is ever reported. The
/// caller ledgers the failure as an `unclear` row with the unknown tax.
pub async fn judge_paired(
    judge: &dyn PairedJudgeProvider,
    input: &str,
    baseline_answer: &str,
    optimized_answer: &str,
    order: AbOrder,
    both_orders: bool,
) -> Result<PairedJudgeOutcome, PairedJudgeFailure> {
    let (a, b) = match order {
        AbOrder::OptimizedA => (optimized_answer, baseline_answer),
        AbOrder::OptimizedB => (baseline_answer, optimized_answer),
    };
    let first = judge
        .judge_pair(input, a, b)
        .await
        .map_err(|error| PairedJudgeFailure {
            error,
            // The call was ATTEMPTED: a client-side timeout (or an error after
            // dispatch) may still have been billed server-side, so the tax is
            // unknown — `None` (unmetered), never a fabricated `$0`.
            judge_cost_usd: None,
            orders_completed: 0,
        })?;
    let first_verdict = map_pair_verdict(first.verdict, order);
    if !both_orders {
        return Ok(PairedJudgeOutcome {
            verdict: first_verdict,
            reason: first.reason,
            judge_cost_usd: first.cost_usd,
            orders_judged: 1,
            orders_agreed: None,
        });
    }

    // Second call with the slots swapped; the optimized answer now occupies
    // the OTHER slot, so the mapping flips with it.
    let flipped = match order {
        AbOrder::OptimizedA => AbOrder::OptimizedB,
        AbOrder::OptimizedB => AbOrder::OptimizedA,
    };
    let second = match judge.judge_pair(input, b, a).await {
        Ok(second) => second,
        Err(error) => {
            // The FIRST call completed (and was billed at `first.cost_usd`),
            // but the SECOND was attempted and may ALSO have been billed
            // (e.g. a client-side timeout). Summing a known cost with an
            // unknown one is unknown — `None` (unmetered), so the partial sum
            // never masquerades as the full tax.
            return Err(PairedJudgeFailure {
                error,
                judge_cost_usd: None,
                orders_completed: 1,
            });
        }
    };
    let second_verdict = map_pair_verdict(second.verdict, flipped);
    let judge_cost_usd = sum_metered(first.cost_usd, second.cost_usd);
    if first_verdict == second_verdict {
        Ok(PairedJudgeOutcome {
            verdict: first_verdict,
            reason: format!("fwd: {} | rev: {}", first.reason, second.reason),
            judge_cost_usd,
            orders_judged: 2,
            orders_agreed: Some(true),
        })
    } else {
        Ok(PairedJudgeOutcome {
            verdict: JudgeVerdict::Unclear,
            reason: format!("position-sensitive: {first_verdict:?} vs {second_verdict:?}"),
            judge_cost_usd,
            orders_judged: 2,
            orders_agreed: Some(false),
        })
    }
}

/// Whether a reroute lowered the request's cost — i.e. the served model is
/// cheaper than the originally requested model for this request's realized usage.
///
/// Both pricings must be known; an unknown price on either side returns `false`
/// (we don't judge a reroute we can't prove was a downgrade). Cost is computed on
/// the **realized** `usage` so a tiny token count can't make a nominally-cheaper
/// model look more expensive.
#[must_use]
pub fn is_downgrade(
    requested_pricing: Option<&ModelPricing>,
    served_pricing: Option<&ModelPricing>,
    usage: &Usage,
) -> bool {
    let (Some(req_pr), Some(served_pr)) = (requested_pricing, served_pricing) else {
        return false;
    };
    let cost = |p: &ModelPricing| {
        // `Usage` token counts are u64; cast to f64 for the rate multiply (token
        // counts never approach 2^53, so this is lossless in practice).
        (usage.prompt_tokens as f64 * p.input_per_million
            + usage.completion_tokens as f64 * p.output_per_million)
            / 1_000_000.0
    };
    served_pr_cost_is_lower(cost(req_pr), cost(served_pr))
}

/// Strictly-lower comparison with a tiny epsilon so equal-priced models (e.g. a
/// same-family alias) aren't counted as a downgrade.
fn served_pr_cost_is_lower(requested_cost: f64, served_cost: f64) -> bool {
    served_cost + f64::EPSILON < requested_cost
}

/// Extract the assistant text from a chat completion response. Concatenates the
/// text of every choice's assistant message; tool-call-only responses yield an
/// empty string (and are skipped by the caller before reaching the judge).
fn response_text(resp: &ChatCompletionResponse) -> String {
    resp.choices
        .iter()
        .filter_map(|c| match &c.message {
            Message::Assistant { content, .. } => content.as_ref().map(content_text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn content_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(s) => s.clone(),
        MessageContent::Parts(parts) => parts
            .iter()
            .filter_map(|p| match p {
                tt_shared::messages::ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(""),
    }
}

/// A [`JudgeProvider`] backed by a real gateway [`Provider`] + a cheap judge
/// model. Sends the judge rubric as a chat completion and parses the verdict.
///
/// The judge prompt asks the cheap model to compare an original-model reference
/// answer against the served (cheaper-model) answer for the same input and emit
/// one of `ACCEPTABLE` / `DEGRADED` / `UNCLEAR` plus a one-line reason. Any
/// dispatch error surfaces as [`QualityError::Judge`]; an unparseable verdict is
/// recorded as [`JudgeVerdict::Unclear`] (never an error) so a flaky judge can't
/// poison the score.
pub struct GatewayLlmJudge {
    provider: Arc<dyn Provider>,
    judge_model: String,
    ctx: RequestContext,
    /// Optional hard deadline per judge call. `None` (the [`Self::new`]
    /// default, kept for API stability) leaves the call bounded only by
    /// whatever `ctx.deadline` carries; production wires
    /// [`Self::with_call_timeout`] so a hung judge upstream can't pin the
    /// detached task indefinitely (the baseline reference dispatch is already
    /// deadline-bounded — this closes the asymmetry).
    call_timeout: Option<std::time::Duration>,
}

impl GatewayLlmJudge {
    /// Build a judge that dispatches the rubric to `judge_model` on `provider`
    /// using `ctx` (org credentials etc.). The caller is responsible for picking
    /// a *cheap* model and a provider that serves it.
    pub fn new(provider: Arc<dyn Provider>, judge_model: String, ctx: RequestContext) -> Self {
        Self {
            provider,
            judge_model,
            ctx,
            call_timeout: None,
        }
    }

    /// Builder-style: bound every judge call by `timeout` (see `call_timeout`).
    #[must_use]
    pub fn with_call_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.call_timeout = Some(timeout);
        self
    }

    /// Build the BLIND paired-comparison judge request (the live gateway
    /// path). The two answers are presented only as `ANSWER A` / `ANSWER B` —
    /// no role labels, no model ids — and the rubric is recall-oriented with
    /// an explicit anti-length-bias instruction, so neither label leakage nor
    /// verbosity can tilt the verdict. The caller controls which slot the
    /// optimized answer occupies (see [`ab_order_for`]).
    fn build_paired_request(
        &self,
        input: &str,
        answer_a: &str,
        answer_b: &str,
    ) -> ChatCompletionRequest {
        let system = "You are a strict information-preservation judge for an LLM gateway. \
You will see a user INPUT and two candidate answers, ANSWER A and ANSWER B, presented \
in random order. Judge ONLY whether each answer preserves the material information of \
the other: facts, claims, numbers, caveats, and directly actionable content. Verbosity, \
style, formatting, and answer length must NOT influence your verdict — a longer answer \
is NOT better, and extra wording that adds no information is NOT better. Reply with \
EXACTLY one token on the first line: EQUIVALENT (both convey the same material \
information), A_MISSING (ANSWER A omits or contradicts material information present in \
ANSWER B), B_MISSING (ANSWER B omits or contradicts material information present in \
ANSWER A), or UNCLEAR (cannot tell). Then one line naming the missing or contradicted \
information, if any.";
        let user = format!(
            "INPUT:\n{input}\n\nANSWER A:\n{answer_a}\n\nANSWER B:\n{answer_b}\n\nVerdict:"
        );
        ChatCompletionRequest {
            model: self.judge_model.clone(),
            messages: vec![
                Message::System {
                    content: MessageContent::Text(system.to_string()),
                },
                Message::User {
                    content: MessageContent::Text(user),
                    name: None,
                },
            ],
            // Deterministic, short scoring: temperature 0, capped output (one
            // verdict token + one reason line). Other fields default via the
            // serde-seed idiom (same as `build_request`).
            temperature: Some(0.0),
            max_tokens: Some(96),
            ..serde_json::from_str(r#"{"model":"placeholder","messages":[]}"#)
                .expect("static minimal request JSON is valid")
        }
    }

    /// Legacy single-answer-labeled rubric builder for the [`JudgeProvider`]
    /// impl below. The live gateway no longer uses it — see
    /// [`Self::build_paired_request`].
    fn build_request(&self, input: &str, original: &str, proposed: &str) -> ChatCompletionRequest {
        let system = "You are a strict quality judge for an LLM cost-optimization gateway. \
A request was served by a CHEAPER model than the one originally requested. \
Given the user input, the ORIGINAL model's reference answer, and the CHEAPER model's \
answer, decide whether the cheaper answer preserved quality. Reply with EXACTLY one \
word on the first line — ACCEPTABLE (interchangeable quality), DEGRADED (materially \
worse), or UNCLEAR (cannot tell) — then a one-line reason.";
        let user = format!(
            "INPUT:\n{input}\n\nORIGINAL ANSWER:\n{original}\n\nCHEAPER ANSWER:\n{proposed}\n\nVerdict:"
        );
        ChatCompletionRequest {
            model: self.judge_model.clone(),
            messages: vec![
                Message::System {
                    content: MessageContent::Text(system.to_string()),
                },
                Message::User {
                    content: MessageContent::Text(user),
                    name: None,
                },
            ],
            // Deterministic, short scoring: temperature 0, capped output. All
            // other fields default (serde fills the skip_serializing_if optionals
            // + flatten/extras maps) — the same idiom the routing tests use.
            temperature: Some(0.0),
            max_tokens: Some(64),
            ..serde_json::from_str(r#"{"model":"placeholder","messages":[]}"#)
                .expect("static minimal request JSON is valid")
        }
    }
}

/// Parse a judge model's reply into a verdict + trimmed reason. Case-insensitive
/// keyword match on the reply; anything unrecognized is `Unclear`.
fn parse_verdict(reply: &str) -> (JudgeVerdict, String) {
    let upper = reply.to_ascii_uppercase();
    let verdict = if upper.contains("DEGRADED") {
        JudgeVerdict::Degraded
    } else if upper.contains("ACCEPTABLE") {
        JudgeVerdict::Acceptable
    } else {
        JudgeVerdict::Unclear
    };
    let reason = reply.trim().lines().next().unwrap_or("").trim().to_string();
    (verdict, reason)
}

/// **Legacy single-order path** — kept for API stability (cloud pins public
/// crates by git SHA; do not delete a pub item's impl without checking cloud
/// usage). The live gateway path uses only [`PairedJudgeProvider`], whose
/// blind labels + position randomization supersede this labeled rubric.
#[async_trait]
impl JudgeProvider for GatewayLlmJudge {
    async fn judge(
        &self,
        input_body: &str,
        original_response: &str,
        proposed_response: &str,
    ) -> Result<(JudgeVerdict, String), QualityError> {
        let req = self.build_request(input_body, original_response, proposed_response);
        let resp = self
            .provider
            .chat_completion(req, &self.ctx)
            .await
            .map_err(|e| QualityError::Judge(e.to_string()))?;
        let reply = response_text(&resp);
        Ok(parse_verdict(&reply))
    }
}

#[async_trait]
impl PairedJudgeProvider for GatewayLlmJudge {
    async fn judge_pair(
        &self,
        input: &str,
        answer_a: &str,
        answer_b: &str,
    ) -> Result<PairCall, QualityError> {
        let req = self.build_paired_request(input, answer_a, answer_b);
        // Bound the call when a timeout is wired (production) so a hung judge
        // upstream can't pin the detached task; `new` defaults to unbounded
        // for API stability.
        let call = self.provider.chat_completion(req, &self.ctx);
        let resp = match self.call_timeout {
            Some(t) => tokio::time::timeout(t, call)
                .await
                .map_err(|_| QualityError::Judge("judge call deadline exceeded".to_string()))?,
            None => call.await,
        }
        .map_err(|e| QualityError::Judge(e.to_string()))?;
        // Meter the judge tax on the judge model's own pricing — the same
        // computation as `measurement::measured_single_dispatch` (`None` when
        // the model has no catalog pricing: unmetered, never "free"/`0`).
        let cost_usd = self.provider.pricing(&resp.model).map(|pricing| {
            crate::routes::chat::compute_cost(
                &resp.usage,
                Some(&pricing),
                Some(&pricing),
                self.provider.fee_multiplier(),
            )
            .cost_usd
        });
        let reply = response_text(&resp);
        let (verdict, reason) = parse_pair_verdict(&reply);
        Ok(PairCall {
            verdict,
            reason,
            cost_usd,
        })
    }
}

/// Everything the detached judge task needs, captured by value so the spawn
/// borrows nothing from the request handler. Built on the response path (cheap:
/// a few clones) and moved into the [`tokio::spawn`] in [`spawn_quality_judge`].
pub struct QualityJudgeJob {
    /// Paired judge backend (a [`GatewayLlmJudge`] in production).
    pub judge: Arc<dyn PairedJudgeProvider>,
    /// Where to record the outcome.
    pub sink: Arc<dyn JudgeSink>,
    /// The org the request belonged to.
    pub org_id: Uuid,
    /// The matched route id, when known.
    pub route_id: Option<Uuid>,
    /// Stable id for the judged sample (the request's trace id).
    pub request_id: Uuid,
    /// Originally requested (expensive) model.
    pub requested_model: String,
    /// Served (cheaper) model.
    pub served_model: String,
    /// The user input text the judge compares answers against.
    pub input_text: String,
    /// The served (cheaper-model) answer.
    pub served_answer: String,
    /// The judge model id, recorded on the persisted verdict.
    pub judge_model: String,
    /// The blind slot the OPTIMIZED (served) answer occupies in the paired
    /// prompt — deterministic per trace via [`ab_order_for`].
    pub ab_order: AbOrder,
    /// Judge both A/B orders and require agreement (doubles the judge tax;
    /// see [`JudgeConfig::both_orders`]).
    pub both_orders: bool,
    /// How to obtain the original-model reference answer the judge compares
    /// against. Resolved INSIDE the detached task so the reference dispatch never
    /// touches the user response path.
    pub reference: ReferenceSource,
    /// When the judged response was **served from L2**, the specific cache entry
    /// to record the verdict against (and evict iff `Degraded`/High). `None` for
    /// the ordinary downgraded-dispatch path, where there is no cache entry to
    /// attribute the verdict to. This is the cloud join the roadmap flagged:
    /// closing it lets a clearly-degraded cached response be removed so it can't
    /// be served again.
    pub l2_eviction: Option<L2EvictionTarget>,
    /// Cosine similarity of the served L2 hit (`None` on the dispatch path).
    /// Threaded onto the recorded [`JudgeOutcome`] for durable FP analysis.
    pub hit_similarity: Option<f32>,
    /// Present iff the judged hit fell in the verify gate's AMBIGUOUS band —
    /// its verdict feeds the FP estimator. Independent of `l2_eviction`.
    pub l2_fp_feed: Option<L2FpFeed>,
}

/// Where the original-model reference answer comes from.
pub enum ReferenceSource {
    /// A ready reference string (tests supply this directly).
    Ready(String),
    /// Re-dispatch the original model on its source provider to produce a fresh
    /// reference. Runs in the detached judge task — off the user response path —
    /// so it adds zero user latency. The judge only fires for a ~2% sample of
    /// downgraded requests, bounding the extra spend.
    Dispatch {
        /// Source provider that serves the original (expensive) model.
        provider: Arc<dyn Provider>,
        /// The original request (original model, original messages).
        request: Box<ChatCompletionRequest>,
        /// Request context (org credentials) for the source provider.
        ctx: Box<RequestContext>,
        /// Deadline for the reference dispatch
        /// ([`JudgeConfig::baseline_timeout`], default 30s — NOT the 2s canary
        /// shadow timeout: nobody is waiting on the detached task, and 2s
        /// would starve real baseline answers).
        deadline: std::time::Duration,
    },
}

/// A resolved reference answer plus the measurement spend incurred getting it.
struct ResolvedReference {
    /// The reference answer text (may be empty for tool-call-only responses).
    text: String,
    /// Metered cost (USD) of the reference dispatch; `None` when nothing was
    /// dispatched OR the dispatch was unmetered (`dispatched` disambiguates).
    cost_usd: Option<f64>,
    /// Whether a reference dispatch actually ran (and was billed upstream).
    dispatched: bool,
}

impl ReferenceSource {
    /// Resolve the reference answer plus the cost of obtaining it. `Ready`
    /// returns the string with no cost (nothing was dispatched); `Dispatch`
    /// runs the shared [`crate::measurement::measured_single_dispatch`]
    /// (single shot, non-streaming, no failover, deadline-bounded — the same
    /// plumbing as the #146 canary shadow) and returns the assistant text plus
    /// the metered baseline cost. A dispatch error surfaces as
    /// [`QualityError::Judge`]; the caller (`run_job`) ledgers the ATTEMPT as
    /// an `unclear` row with an unmetered (`NULL`) baseline cost — a dispatch
    /// that errored or timed out client-side may still have been billed
    /// server-side, so it must appear in the ledger with an unknown price
    /// rather than vanish.
    async fn resolve(self) -> Result<ResolvedReference, QualityError> {
        match self {
            ReferenceSource::Ready(s) => Ok(ResolvedReference {
                text: s,
                cost_usd: None,
                dispatched: false,
            }),
            ReferenceSource::Dispatch {
                provider,
                request,
                ctx,
                deadline,
            } => {
                // Override the captured deadline with the judge's own baseline
                // deadline (mirrors dispatch_shadow's shadow_ctx construction).
                let dispatch_ctx = RequestContext {
                    deadline: Some(deadline),
                    ..*ctx
                };
                let measured = crate::measurement::measured_single_dispatch(
                    &provider,
                    *request,
                    &dispatch_ctx,
                    deadline,
                )
                .await
                .map_err(|e| QualityError::Judge(format!("reference dispatch: {e}")))?;
                Ok(ResolvedReference {
                    text: response_text(&measured.response),
                    cost_usd: measured.cost_usd,
                    dispatched: true,
                })
            }
        }
    }
}

/// Ledger measurement spend that was (or may have been) billed even though no
/// verdict could be produced (the reference dispatch or judge call failed, or
/// the billed baseline reference came back empty). Records an `unclear` row +
/// span attributes carrying the incurred judge/baseline tax so Phase-2
/// netting stays invoice-complete — a CFO reconciling provider invoices finds
/// every ATTEMPTED measurement dispatch in `quality_verdicts` (a `NULL` cost
/// = "price unknown, check the invoice", never "free"). Never fabricates a
/// quality signal: `unclear` has no valence and is excluded from every
/// quality aggregate (band stores, preserved summaries); the reason string
/// names the failure, and the span carries `tokentrimmer.quality.unjudged =
/// true` so telemetry consumers never count these rows as judge-issued
/// verdicts.
async fn record_unjudged_spend(
    job: &QualityJudgeJob,
    cache_entry_id: Option<Uuid>,
    baseline_cost_usd: Option<f64>,
    baseline_dispatched: bool,
    judge_cost_usd: Option<f64>,
    orders_judged: u8,
    reason: String,
) {
    let verdict = JudgeVerdict::Unclear;
    let risk_band = risk_band_for_verdict(verdict);
    record_quality_verdict_telemetry(
        job.request_id,
        &job.requested_model,
        &job.served_model,
        verdict,
        risk_band,
        judge_cost_usd,
        true, // unjudged: no judge-issued verdict backs these attributes
    );
    job.sink
        .record(JudgeOutcome {
            org_id: job.org_id,
            route_id: job.route_id,
            requested_model: job.requested_model.clone(),
            served_model: job.served_model.clone(),
            score: SampleScore {
                request_id: job.request_id,
                verdict,
                reason,
            },
            risk_band,
            judge_model: job.judge_model.clone(),
            judge_cost_usd,
            baseline_cost_usd,
            baseline_dispatched,
            optimized_position: job.ab_order,
            orders_judged,
            orders_agreed: None,
            cache_entry_id,
            hit_similarity: job.hit_similarity,
        })
        .await;
}

/// Run one judge job to completion: call the judge, build a [`SampleScore`] +
/// [`RiskBand`], and record the [`JudgeOutcome`]. Returns `Ok(())` even when the
/// judge declines (records `Unclear`). EVERY failure after an upstream call was
/// attempted records an `unclear` spend-ledger row (reason prefixed
/// `unjudged:`) — a failed/timed-out reference dispatch, an empty billed
/// reference, a failed judge call at any order — because an attempted call may
/// have been billed even when it did not complete (a client-side timeout aborts
/// only our wait). The ledger therefore stays invoice-complete: the only path
/// that records nothing is one where no upstream call was attempted at all (a
/// pre-existing `Ready` reference that is empty).
async fn run_job(mut job: QualityJudgeJob) -> Result<(), QualityError> {
    // Extract the L2 eviction target up front: `reference.resolve()` below
    // partially moves `job.reference`, after which `job` can't be field-accessed
    // for `l2_eviction`. Taking it here keeps the move analysis simple.
    let l2_eviction = job.l2_eviction.take();
    // The served entry's id, for durable attribution on the persisted verdict
    // row (None on the dispatch path, where no entry served the response).
    let cache_entry_id = l2_eviction.as_ref().map(|t| t.entry_id);
    // The FP-estimator feed for an ambiguous-band hit — fed AFTER a real
    // verdict is produced (never on the unjudged spend-ledger path).
    let fp_feed = job.l2_fp_feed.take();
    let reference_source =
        std::mem::replace(&mut job.reference, ReferenceSource::Ready(String::new()));
    let dispatch_attempted = matches!(reference_source, ReferenceSource::Dispatch { .. });
    let reference = match reference_source.resolve().await {
        Ok(reference) => reference,
        Err(error) => {
            // The reference dispatch was ATTEMPTED but failed/timed out. The
            // provider may still have billed it (non-streaming generations
            // generally complete server-side even when the client abandons
            // them), so ledger the attempt with an unmetered (`NULL`) baseline
            // cost — never silence, never a fabricated `$0`. The judge tax IS
            // genuinely `$0` here: no judge call was attempted yet.
            if dispatch_attempted {
                record_unjudged_spend(
                    &job,
                    cache_entry_id,
                    None,
                    true,
                    Some(0.0),
                    0,
                    format!("unjudged: reference dispatch failed: {error}"),
                )
                .await;
            }
            return Err(error);
        }
    };
    if reference.text.trim().is_empty() {
        // Empty reference (e.g. a tool-call-only original response) — nothing
        // to compare against, so never record a meaningless verdict. But when
        // the baseline dispatch actually ran (and was billed), ledger the
        // incurred measurement tax instead of dropping it.
        if reference.dispatched {
            record_unjudged_spend(
                &job,
                cache_entry_id,
                reference.cost_usd,
                true,
                Some(0.0),
                0,
                "unjudged: empty baseline reference (no assistant text to compare)".to_string(),
            )
            .await;
        }
        return Ok(());
    }
    let paired = match judge_paired(
        job.judge.as_ref(),
        &job.input_text,
        &reference.text,
        &job.served_answer,
        job.ab_order,
        job.both_orders,
    )
    .await
    {
        Ok(paired) => paired,
        Err(failure) => {
            // Fail-open for the user, but never drop measurement spend that
            // was (or may have been) billed: reaching `judge_paired` means at
            // least one judge call was ATTEMPTED — and an attempted call that
            // failed/timed out may still have been billed server-side — so
            // ALWAYS record an `unclear` row carrying the incurred tax
            // (unmetered/`NULL` where the price is unknowable).
            record_unjudged_spend(
                &job,
                cache_entry_id,
                reference.cost_usd,
                reference.dispatched,
                failure.judge_cost_usd,
                failure.orders_completed,
                format!("unjudged: judge failed: {}", failure.error),
            )
            .await;
            return Err(failure.error);
        }
    };
    let verdict = paired.verdict;
    let risk_band = risk_band_for_verdict(verdict);

    // Feed the verify gate's FP estimator with this judged AMBIGUOUS-BAND
    // verdict. Degraded = a confirmed false positive, Acceptable = clean,
    // Unclear = excluded from the denominator (`None` — mirrors VerdictTally).
    // Best-effort and order-independent w.r.t. eviction below; a raise is
    // counted so operators can see the ratchet move.
    if let Some(feed) = fp_feed {
        let raised = feed.gate.record_judged_band_hit(
            feed.task_class,
            match verdict {
                JudgeVerdict::Degraded => Some(true),
                JudgeVerdict::Acceptable => Some(false),
                JudgeVerdict::Unclear => None,
            },
            feed.tolerance_pct,
        );
        if raised {
            metrics::counter!(
                "cache_l2_threshold_raised_total",
                "class" => task_class_metric_label(feed.task_class),
            )
            .increment(1);
        }
    }

    // Surface the per-request verdict on the telemetry path — but ONLY here,
    // where a judge actually ran and produced a verdict. An unjudged request
    // never reaches `run_job`, so the quality attributes are never fabricated
    // for one. This records onto the detached judge task's span (off the user
    // response path → zero user latency); the hosted side ingests + aggregates
    // these into "Quality preserved: …% (n=…)" via
    // `tt_plan_core::quality_preserved_summary`.
    record_quality_verdict_telemetry(
        job.request_id,
        &job.requested_model,
        &job.served_model,
        verdict,
        risk_band,
        paired.judge_cost_usd,
        false, // a judge really issued this verdict
    );

    // Close the L2 join: if this response was SERVED FROM L2, record the verdict
    // on that specific entry and — only when the band is High (clearly
    // Degraded) — evict exactly that entry so the degraded cached answer can't
    // be served again. Targeted + conservative: a single-entry operation that
    // fires on `High` alone, never on Low/Medium/Unclear, and never a bulk
    // delete. Best-effort: a failure here never blocks the verdict recording.
    if let Some(target) = l2_eviction {
        let cache_band = risk_band_to_cache_band(risk_band);
        match target
            .cache
            .record_judge_verdict(
                target.entry_id,
                verdict.quality_score().map(|s| s as f32),
                verdict_str(verdict),
                cache_band,
            )
            .await
        {
            Ok(JudgeRecordOutcome::Evicted) => {
                tracing::info!(
                    entry_id = %target.entry_id,
                    "evicted L2 entry after degraded judge verdict"
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, entry_id = %target.entry_id, "L2 verdict record failed");
            }
        }
    }

    let score = SampleScore {
        request_id: job.request_id,
        verdict,
        reason: paired.reason,
    };
    job.sink
        .record(JudgeOutcome {
            org_id: job.org_id,
            route_id: job.route_id,
            requested_model: job.requested_model,
            served_model: job.served_model,
            score,
            risk_band,
            judge_model: job.judge_model,
            judge_cost_usd: paired.judge_cost_usd,
            baseline_cost_usd: reference.cost_usd,
            baseline_dispatched: reference.dispatched,
            optimized_position: job.ab_order,
            orders_judged: paired.orders_judged,
            orders_agreed: paired.orders_agreed,
            cache_entry_id,
            hit_similarity: job.hit_similarity,
        })
        .await;
    Ok(())
}

/// Stable metric label for an L2 task class (`cache_l2_threshold_raised_total`).
fn task_class_metric_label(class: Option<tt_cache::TaskClass>) -> &'static str {
    match class {
        Some(tt_cache::TaskClass::ChatCompletions) => "chat_completions",
        // `TaskClass` is #[non_exhaustive]; future classes label as unknown
        // until they get a name here.
        Some(_) => "unknown",
        None => "unclassified",
    }
}

/// Stamp the per-request quality verdict onto the current (judge-task) span via
/// the telemetry crate, using the same per-request values recorded into the
/// sink. The score is the classified verdict's `[0, 1]` value; an `Unclear`
/// verdict has no valence, so `quality_score()` is `None` and the score
/// attribute is omitted (band/verdict still surface) rather than fabricating a
/// "preserved" score — keeping the emitted per-request scores consistent with
/// `quality_preserved_summary`, which drops `Unclear` from its denominator.
///
/// `unjudged` marks a spend-ledger row where the judge never issued a verdict
/// (failed dispatch/judge call, empty billed reference) — it surfaces as
/// `tokentrimmer.quality.unjudged = true` so telemetry consumers can exclude
/// these rows from judged-sample counts (the DB row's `unjudged:` reason
/// prefix carries the same distinction durably).
#[allow(clippy::too_many_arguments)]
fn record_quality_verdict_telemetry(
    request_id: Uuid,
    requested_model: &str,
    served_model: &str,
    verdict: JudgeVerdict,
    risk_band: RiskBand,
    judge_cost_usd: Option<f64>,
    unjudged: bool,
) {
    tt_telemetry::gen_ai::record_quality_verdict(
        &tracing::Span::current(),
        &tt_telemetry::gen_ai::QualityVerdictAttributes {
            request_id: &request_id.to_string(),
            requested_model,
            served_model,
            score: verdict.quality_score(),
            band: band_str(risk_band),
            verdict: verdict_str(verdict),
            judge_cost_usd,
            unjudged,
        },
    );
}

/// Spawn the judge job on the tokio runtime and return immediately.
///
/// **This is the only public way to run the judge from the request path, and it
/// adds zero latency:** it does not await the job — it hands ownership to a
/// detached task and returns. The HTTP response is built and returned by the
/// caller before (and independently of) this task making any progress.
pub fn spawn_quality_judge(job: QualityJudgeJob) {
    use tracing::Instrument as _;
    // Instrument the detached task with its own `quality_judge` span so the
    // per-request quality verdict recorded inside `run_job` has a stable home
    // span (the cloud ingests these), and the judge's own dispatch is traceable
    // separately from the user request span it never touches.
    let request_id = job.request_id;
    let span = tracing::info_span!("quality_judge", request_id = %request_id);
    tokio::spawn(
        async move {
            if let Err(e) = run_job(job).await {
                tracing::warn!(error = %e, "quality judge sample failed");
            }
        }
        .instrument(span),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pricing(input: f64, output: f64) -> ModelPricing {
        ModelPricing {
            input_per_million: input,
            output_per_million: output,
            cached_input_per_million: None,
            cache_write_per_million: None,
            batch_input_per_million: None,
            batch_output_per_million: None,
            prompt_cache_min_tokens: None,
            flex_input_per_million: None,
            flex_output_per_million: None,
            effective_at: chrono::Utc::now(),
            verified_at: None,
        }
    }

    fn usage() -> Usage {
        Usage {
            prompt_tokens: 100,
            completion_tokens: 100,
            total_tokens: 200,
            cached_tokens: 0,
            cache_creation_input_tokens: None,
            cache_creation_5m_input_tokens: None,
            cache_creation_1h_input_tokens: None,
            cache_read_input_tokens: None,
        }
    }

    #[test]
    fn downgrade_detected_when_served_cheaper() {
        // gpt-4o (5/15) → gpt-4o-mini (0.15/0.6): clearly cheaper.
        assert!(is_downgrade(
            Some(&pricing(5.0, 15.0)),
            Some(&pricing(0.15, 0.6)),
            &usage()
        ));
    }

    #[test]
    fn not_a_downgrade_when_served_more_expensive_or_equal() {
        // Equal price → not a downgrade.
        assert!(!is_downgrade(
            Some(&pricing(1.0, 2.0)),
            Some(&pricing(1.0, 2.0)),
            &usage()
        ));
        // Served pricier → not a downgrade.
        assert!(!is_downgrade(
            Some(&pricing(0.15, 0.6)),
            Some(&pricing(5.0, 15.0)),
            &usage()
        ));
    }

    #[test]
    fn unknown_pricing_is_never_a_downgrade() {
        assert!(!is_downgrade(None, Some(&pricing(0.1, 0.1)), &usage()));
        assert!(!is_downgrade(Some(&pricing(5.0, 5.0)), None, &usage()));
        assert!(!is_downgrade(None, None, &usage()));
    }

    #[test]
    fn sample_rate_zero_never_samples_one_always() {
        for _ in 0..50 {
            let id = Uuid::now_v7();
            assert!(!should_sample(id, 0.0));
            assert!(should_sample(id, 1.0));
        }
    }

    #[test]
    fn sample_is_deterministic_per_trace() {
        let id = Uuid::now_v7();
        let a = should_sample(id, 0.5);
        let b = should_sample(id, 0.5);
        assert_eq!(a, b, "same trace + rate must give the same decision");
    }

    #[test]
    fn sample_rate_is_approximately_uniform() {
        // Over many distinct trace ids, ~rate fraction should be sampled.
        let n = 20_000;
        let rate = 0.02;
        let mut kept = 0;
        for _ in 0..n {
            if should_sample(Uuid::now_v7(), rate) {
                kept += 1;
            }
        }
        let frac = kept as f64 / n as f64;
        // Generous band around 2% (binomial noise + v7 timestamp structure).
        assert!(
            (0.01..0.035).contains(&frac),
            "kept fraction {frac} should be near {rate}"
        );
    }

    #[test]
    fn verdict_parsing() {
        assert_eq!(
            parse_verdict("ACCEPTABLE\nsame substance").0,
            JudgeVerdict::Acceptable
        );
        assert_eq!(
            parse_verdict("degraded — missed the key point").0,
            JudgeVerdict::Degraded
        );
        assert_eq!(parse_verdict("hmm not sure").0, JudgeVerdict::Unclear);
        assert_eq!(parse_verdict("ACCEPTABLE\nreason").1, "ACCEPTABLE");
    }

    #[test]
    fn risk_band_mapping() {
        assert_eq!(
            risk_band_for_verdict(JudgeVerdict::Degraded),
            RiskBand::High
        );
        assert_eq!(
            risk_band_for_verdict(JudgeVerdict::Acceptable),
            RiskBand::Low
        );
        assert_eq!(risk_band_for_verdict(JudgeVerdict::Unclear), RiskBand::Low);
        assert_eq!(
            risk_band_to_preview(RiskBand::High),
            tt_preview::QualityRiskBand::High
        );
    }

    #[test]
    fn verdict_and_band_wire_strings() {
        assert_eq!(verdict_str(JudgeVerdict::Acceptable), "acceptable");
        assert_eq!(verdict_str(JudgeVerdict::Degraded), "degraded");
        assert_eq!(verdict_str(JudgeVerdict::Unclear), "unclear");
        assert_eq!(band_str(RiskBand::Low), "low");
        assert_eq!(band_str(RiskBand::Medium), "medium");
        assert_eq!(band_str(RiskBand::High), "high");
    }

    #[test]
    fn task_class_only_chat_completions_sampled() {
        assert!(JudgeTaskClass::ChatCompletions.is_sampled());
    }

    #[test]
    fn config_defaults_off_with_2pct_rate() {
        let c = JudgeConfig::default();
        assert!(!c.enabled);
        assert!((c.sample_rate - 0.02).abs() < 1e-12);
        assert_eq!(c.judge_model, DEFAULT_JUDGE_MODEL);
        assert!(!c.both_orders, "both-orders mode must default OFF");
        assert_eq!(
            c.baseline_timeout,
            std::time::Duration::from_secs(30),
            "baseline reference dispatch deadline defaults to 30s"
        );
    }

    /// `TT_JUDGE_BOTH_ORDERS` parses with the same truthy convention as
    /// `TT_JUDGE_ENABLED`, and an absent var keeps the default. Exercised via
    /// `from_lookup` (the seam `from_env` delegates to) — never via
    /// `std::env::set_var`, which races the parallel test harness.
    #[test]
    fn config_paired_defaults() {
        let unset = JudgeConfig::from_lookup(|_| None);
        assert!(!unset.both_orders);
        assert_eq!(unset.baseline_timeout, std::time::Duration::from_secs(30));

        let on =
            JudgeConfig::from_lookup(|k| (k == "TT_JUDGE_BOTH_ORDERS").then(|| "1".to_string()));
        assert!(on.both_orders, "TT_JUDGE_BOTH_ORDERS=1 must parse true");

        let timeout = JudgeConfig::from_lookup(|k| {
            (k == "TT_JUDGE_BASELINE_TIMEOUT_SECS").then(|| "7".to_string())
        });
        assert_eq!(
            timeout.baseline_timeout,
            std::time::Duration::from_secs(7),
            "TT_JUDGE_BASELINE_TIMEOUT_SECS must parse"
        );
    }

    // ── Paired A/B judge core (research Phase 0.4) ───────────────────────────

    /// A/B order is deterministic per trace id and roughly balanced across
    /// many ids (debiasing requires both: stable per sample, uniform across
    /// samples).
    #[test]
    fn ab_order_is_deterministic_and_balanced() {
        let id = Uuid::now_v7();
        assert_eq!(
            ab_order_for(id),
            ab_order_for(id),
            "same trace id must always get the same A/B order"
        );

        let n = 20_000;
        let mut optimized_a = 0usize;
        for _ in 0..n {
            if ab_order_for(Uuid::now_v7()) == AbOrder::OptimizedA {
                optimized_a += 1;
            }
        }
        let frac = optimized_a as f64 / n as f64;
        assert!(
            (0.45..=0.55).contains(&frac),
            "OptimizedA fraction {frac} should be near 0.5"
        );
    }

    #[test]
    fn ab_position_strings() {
        assert_eq!(ab_position_str(AbOrder::OptimizedA), "a");
        assert_eq!(ab_position_str(AbOrder::OptimizedB), "b");
    }

    /// A/B order must be INDEPENDENT of the keep/drop sampling decision —
    /// otherwise the judged subset would systematically see one order. Over
    /// many sampled-in ids, both orders appear.
    #[test]
    fn ab_order_is_independent_of_sampling_salt() {
        let mut seen_a = false;
        let mut seen_b = false;
        for _ in 0..1000 {
            let id = Uuid::now_v7();
            if !should_sample(id, 0.5) {
                continue;
            }
            match ab_order_for(id) {
                AbOrder::OptimizedA => seen_a = true,
                AbOrder::OptimizedB => seen_b = true,
            }
            if seen_a && seen_b {
                break;
            }
        }
        assert!(
            seen_a && seen_b,
            "sampled-in traces must still see both A/B orders"
        );
    }

    #[test]
    fn parse_pair_verdict_tokens() {
        assert_eq!(
            parse_pair_verdict("EQUIVALENT\nsame info").0,
            PairVerdict::Equivalent
        );
        assert_eq!(
            parse_pair_verdict("A_MISSING — dropped the dosage caveat").0,
            PairVerdict::AMissing
        );
        assert_eq!(
            parse_pair_verdict("B_MISSING\nomitted the second step").0,
            PairVerdict::BMissing
        );
        assert_eq!(
            parse_pair_verdict("who knows, really").0,
            PairVerdict::Unclear
        );
        // A reply naming BOTH sides is unclassifiable, not a coin flip.
        assert_eq!(
            parse_pair_verdict("A_MISSING and also B_MISSING").0,
            PairVerdict::Unclear
        );
        // Reason = the SECOND line (the rubric's explanation line), not the
        // verdict token — the token would just duplicate the verdict column.
        assert_eq!(
            parse_pair_verdict("EQUIVALENT\nsecond line").1,
            "second line"
        );
        // Single-line replies keep that line as the reason.
        assert_eq!(
            parse_pair_verdict("A_MISSING — dropped the dosage caveat").1,
            "A_MISSING — dropped the dosage caveat"
        );
    }

    /// The verdict is parsed from the FIRST line only, with whole-token
    /// matching and a negation guard — a sloppy judge reply must fail
    /// CONSERVATIVE (`Unclear`), never book an optimistic `Equivalent` →
    /// `Acceptable` on the gate every lossy lever depends on.
    #[test]
    fn parse_pair_verdict_first_line_tokens_and_negations() {
        // Negated EQUIVALENT forms must not parse as a pass.
        assert_eq!(
            parse_pair_verdict("NOT EQUIVALENT — answer A omits the dosage caveat").0,
            PairVerdict::Unclear
        );
        assert_eq!(
            parse_pair_verdict("The answers are NOT EQUIVALENT; the second omits a step").0,
            PairVerdict::Unclear
        );
        assert_eq!(parse_pair_verdict("INEQUIVALENT").0, PairVerdict::Unclear);
        assert_eq!(parse_pair_verdict("NON-EQUIVALENT").0, PairVerdict::Unclear);
        // A negated *_MISSING must NOT parse as the missing verdict — that
        // would book the OPPOSITE of the judge's intent (and an optimistic
        // pass when the optimized answer holds the other slot).
        assert_eq!(parse_pair_verdict("NOT A_MISSING").0, PairVerdict::Unclear);
        assert_eq!(
            parse_pair_verdict("NO B_MISSING here, both fine").0,
            PairVerdict::Unclear
        );
        // The negation guard is ADJACENT-token only: an affirmative first line
        // that merely contains "no" later ("EQUIVALENT — no material
        // differences") must NOT false-negate into Unclear — each false
        // Unclear discards a sample whose baseline + judge calls were billed.
        assert_eq!(
            parse_pair_verdict("EQUIVALENT — no material differences").0,
            PairVerdict::Equivalent
        );
        assert_eq!(
            parse_pair_verdict("EQUIVALENT, no information missing").0,
            PairVerdict::Equivalent
        );
        // A token echoed in the EXPLANATION line never overrides the verdict
        // line (the rubric puts exactly one token on line 1).
        assert_eq!(
            parse_pair_verdict("EQUIVALENT\nneither side is A_MISSING").0,
            PairVerdict::Equivalent
        );
        assert_eq!(
            parse_pair_verdict("A_MISSING\nANSWER B is EQUIVALENT in tone only").0,
            PairVerdict::AMissing
        );
        // Whole-token matching: EQUIVALENT inside a larger word is no match.
        assert_eq!(
            parse_pair_verdict("EQUIVALENTISH at best").0,
            PairVerdict::Unclear
        );
    }

    /// The paired prompt is BLIND (no ORIGINAL/CHEAPER role labels, no model
    /// ids) and carries the anti-length-bias instruction. This is the
    /// label-bias regression guard: position randomization is useless if the
    /// labels still reveal which answer is the optimized one.
    #[test]
    fn paired_prompt_is_blind_and_length_neutral() {
        let judge = GatewayLlmJudge::new(Arc::new(NoopProvider), "judge-x".to_string(), test_ctx());
        let req = judge.build_paired_request("what is 2+2", "it is 4", "the answer is 4");

        let mut system = String::new();
        let mut user = String::new();
        for m in &req.messages {
            match m {
                Message::System { content } => system = content_text(content),
                Message::User { content, .. } => user = content_text(content),
                _ => {}
            }
        }
        assert!(user.contains("ANSWER A:"), "user msg labels slot A: {user}");
        assert!(user.contains("ANSWER B:"), "user msg labels slot B: {user}");

        let full = format!("{system}\n{user}");
        let upper = full.to_ascii_uppercase();
        assert!(
            !upper.contains("ORIGINAL"),
            "blind prompt must not leak the ORIGINAL role label: {full}"
        );
        assert!(
            !upper.contains("CHEAPER"),
            "blind prompt must not leak the CHEAPER role label: {full}"
        );
        assert!(
            !full.contains("judge-x"),
            "prompt must not name any model id: {full}"
        );
        assert!(
            system.to_ascii_lowercase().contains("length"),
            "rubric must address answer length: {system}"
        );
        assert!(
            system.contains("NOT better"),
            "rubric must state longer/verbose is NOT better: {system}"
        );
    }

    /// AMissing/BMissing map to Degraded ONLY when the missing slot is the one
    /// the optimized answer occupied.
    #[tokio::test]
    async fn paired_mapping_optimized_missing_is_degraded() {
        for (pair, order, expect) in [
            (
                PairVerdict::AMissing,
                AbOrder::OptimizedA,
                JudgeVerdict::Degraded,
            ),
            (
                PairVerdict::AMissing,
                AbOrder::OptimizedB,
                JudgeVerdict::Acceptable,
            ),
            (
                PairVerdict::BMissing,
                AbOrder::OptimizedB,
                JudgeVerdict::Degraded,
            ),
            (
                PairVerdict::BMissing,
                AbOrder::OptimizedA,
                JudgeVerdict::Acceptable,
            ),
        ] {
            let judge = MockPairedJudge {
                verdict: pair,
                reason: "r".to_string(),
                cost_usd: Some(0.001),
            };
            let out = judge_paired(&judge, "in", "baseline", "optimized", order, false)
                .await
                .expect("judge_paired ok");
            assert_eq!(
                out.verdict, expect,
                "pair verdict {pair:?} with optimized in {order:?}"
            );
        }
    }

    #[tokio::test]
    async fn paired_mapping_equivalent_acceptable_unclear_unclear() {
        let eq = MockPairedJudge {
            verdict: PairVerdict::Equivalent,
            reason: "same".to_string(),
            cost_usd: Some(0.001),
        };
        let out = judge_paired(&eq, "in", "b", "o", AbOrder::OptimizedA, false)
            .await
            .unwrap();
        assert_eq!(out.verdict, JudgeVerdict::Acceptable);
        assert_eq!(out.orders_judged, 1, "single-order mode judges once");
        assert_eq!(
            out.orders_agreed, None,
            "no agreement signal in single-order mode"
        );
        assert!((out.judge_cost_usd.expect("metered") - 0.001).abs() < 1e-12);

        let un = MockPairedJudge {
            verdict: PairVerdict::Unclear,
            reason: "?".to_string(),
            cost_usd: Some(0.001),
        };
        let out = judge_paired(&un, "in", "b", "o", AbOrder::OptimizedB, false)
            .await
            .unwrap();
        assert_eq!(out.verdict, JudgeVerdict::Unclear);
    }

    /// Both-orders mode: a judge consistent across the swap (AMissing then
    /// BMissing — both naming the optimized answer's slot) keeps the mapped
    /// verdict and sums the judge tax over both calls.
    #[tokio::test]
    async fn both_orders_agreement_keeps_verdict_and_sums_cost() {
        let judge = SequenceJudge::new(vec![
            Ok(PairCall {
                verdict: PairVerdict::AMissing,
                reason: "fwd reason".to_string(),
                cost_usd: Some(0.001),
            }),
            Ok(PairCall {
                verdict: PairVerdict::BMissing,
                reason: "rev reason".to_string(),
                cost_usd: Some(0.001),
            }),
        ]);
        let out = judge_paired(
            &judge,
            "in",
            "baseline",
            "optimized",
            AbOrder::OptimizedA,
            true,
        )
        .await
        .unwrap();
        assert_eq!(out.verdict, JudgeVerdict::Degraded);
        assert!(
            (out.judge_cost_usd.expect("metered") - 0.002).abs() < 1e-12,
            "judge tax sums over orders"
        );
        assert_eq!(out.orders_judged, 2);
        assert_eq!(out.orders_agreed, Some(true));
        assert!(out.reason.contains("fwd reason") && out.reason.contains("rev reason"));
    }

    /// Both-orders mode: a position-biased judge (always blames slot A) maps to
    /// conflicting verdicts across the swap → recorded as Unclear, with the
    /// disagreement flagged and the cost still summed.
    #[tokio::test]
    async fn both_orders_disagreement_records_unclear() {
        let judge = MockPairedJudge {
            verdict: PairVerdict::AMissing, // regardless of order — pure position bias
            reason: "slot A is worse".to_string(),
            cost_usd: Some(0.001),
        };
        let out = judge_paired(
            &judge,
            "in",
            "baseline",
            "optimized",
            AbOrder::OptimizedA,
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            out.verdict,
            JudgeVerdict::Unclear,
            "a position-sensitive judgment is genuinely unclassifiable"
        );
        assert_eq!(out.orders_judged, 2);
        assert_eq!(out.orders_agreed, Some(false));
        assert!((out.judge_cost_usd.expect("metered") - 0.002).abs() < 1e-12);
        assert!(out.reason.contains("position-sensitive"), "{}", out.reason);
    }

    /// Both-orders mode: the SECOND call failing makes the judge tax
    /// UNMETERED (`None`) — the failed call was attempted and may also have
    /// been billed (e.g. a client-side timeout), so the first call's known
    /// cost is a partial sum that must never masquerade as the full tax.
    #[tokio::test]
    async fn both_orders_second_failure_makes_tax_unmetered() {
        let judge = SequenceJudge::new(vec![
            Ok(PairCall {
                verdict: PairVerdict::Equivalent,
                reason: "fwd".to_string(),
                cost_usd: Some(0.001),
            }),
            Err(QualityError::Judge("rate limited".to_string())),
        ]);
        let failure = judge_paired(&judge, "in", "b", "o", AbOrder::OptimizedA, true)
            .await
            .expect_err("second-order failure propagates");
        assert_eq!(failure.orders_completed, 1);
        assert_eq!(
            failure.judge_cost_usd, None,
            "an attempted-but-failed call makes the total tax unknown — a \
             partial sum must never masquerade as the full tax"
        );
    }

    /// A first-call failure carries an UNMETERED (`None`) judge tax — the
    /// call was attempted, and an attempted call that timed out client-side
    /// may still have been billed server-side. Never `Some(0.0)`: a definite
    /// $0 would conflate "possibly billed, unknown" with "free".
    #[tokio::test]
    async fn first_call_failure_carries_unmetered_judge_cost() {
        let failure = judge_paired(&FailingJudge, "in", "b", "o", AbOrder::OptimizedA, false)
            .await
            .expect_err("first-call failure propagates");
        assert_eq!(failure.orders_completed, 0);
        assert_eq!(failure.judge_cost_usd, None);
    }

    /// An unmetered call anywhere makes the summed judge tax unmetered
    /// (`None`) — a partial sum must never masquerade as the full tax.
    #[tokio::test]
    async fn unmetered_call_makes_judge_tax_unmetered() {
        let judge = SequenceJudge::new(vec![
            Ok(PairCall {
                verdict: PairVerdict::Equivalent,
                reason: "fwd".to_string(),
                cost_usd: Some(0.001),
            }),
            Ok(PairCall {
                verdict: PairVerdict::Equivalent,
                reason: "rev".to_string(),
                cost_usd: None,
            }),
        ]);
        let out = judge_paired(&judge, "in", "b", "o", AbOrder::OptimizedA, true)
            .await
            .expect("both orders ok");
        assert_eq!(
            out.judge_cost_usd, None,
            "any unmetered call must make the total unmetered"
        );
    }

    /// Judge fails AFTER the baseline dispatch was billed: the incurred
    /// measurement tax is ledgered as an `unclear` row (invoice-complete),
    /// the error still propagates to the spawn's warn log, and no quality
    /// signal is fabricated (`unclear` has no valence).
    #[tokio::test]
    async fn judge_failure_after_billed_baseline_ledgers_tax_row() {
        let sink = Arc::new(RecordingSink::default());
        let mut job = dispatch_job(StaticProvider {
            reply: "reference answer",
            priced: true,
        });
        job.sink = sink.clone();
        job.judge = Arc::new(FailingJudge);
        run_job(job).await.expect_err("judge failure propagates");

        let outcomes = sink.0.lock().unwrap();
        assert_eq!(outcomes.len(), 1, "incurred spend must be ledgered");
        let o = &outcomes[0];
        assert_eq!(o.score.verdict, JudgeVerdict::Unclear);
        assert!(
            o.score.reason.starts_with("unjudged:"),
            "{}",
            o.score.reason
        );
        assert!(o.baseline_dispatched);
        assert!(
            (o.baseline_cost_usd.expect("metered baseline") - 0.002).abs() < 1e-12,
            "the billed baseline cost lands in the ledger"
        );
        assert_eq!(
            o.judge_cost_usd, None,
            "the failed judge call was ATTEMPTED (possibly billed) — its tax \
             is unknown, never a fabricated $0"
        );
        assert_eq!(o.orders_judged, 0);
        assert_eq!(o.orders_agreed, None);
    }

    /// A billed baseline dispatch whose reference text is EMPTY
    /// (tool-call-only) is unjudgeable — but the billed spend still lands in
    /// the ledger instead of vanishing.
    #[tokio::test]
    async fn empty_billed_reference_ledgers_tax_row() {
        let sink = Arc::new(RecordingSink::default());
        let mut job = dispatch_job(StaticProvider {
            reply: "   ",
            priced: true,
        });
        job.sink = sink.clone();
        run_job(job).await.expect("empty reference is not an error");

        let outcomes = sink.0.lock().unwrap();
        assert_eq!(
            outcomes.len(),
            1,
            "billed-but-unjudgeable spend is ledgered"
        );
        let o = &outcomes[0];
        assert_eq!(o.score.verdict, JudgeVerdict::Unclear);
        assert!(
            o.score.reason.starts_with("unjudged:"),
            "{}",
            o.score.reason
        );
        assert!(o.baseline_dispatched);
        assert!((o.baseline_cost_usd.expect("metered") - 0.002).abs() < 1e-12);
        assert_eq!(o.judge_cost_usd, Some(0.0), "no judge call was made");
        assert_eq!(o.orders_judged, 0);
    }

    /// A billed baseline dispatch on an UNPRICED model persists `None`
    /// (unmetered), never a fabricated `$0`, with `baseline_dispatched`
    /// disambiguating from "no dispatch".
    #[tokio::test]
    async fn unmetered_baseline_dispatch_records_none_not_zero() {
        let sink = Arc::new(RecordingSink::default());
        let mut job = dispatch_job(StaticProvider {
            reply: "reference answer",
            priced: false,
        });
        job.sink = sink.clone();
        run_job(job).await.expect("run_job ok");

        let outcomes = sink.0.lock().unwrap();
        let o = &outcomes[0];
        assert!(
            o.baseline_dispatched,
            "the dispatch DID run (and was billed)"
        );
        assert_eq!(
            o.baseline_cost_usd, None,
            "unmetered must persist None, never 0.0"
        );
    }

    /// A baseline reference dispatch that ERRORS was still ATTEMPTED — the
    /// provider may have billed it — so the job ledgers an `unclear` row with
    /// `dispatched=true` and an unmetered (`None`) baseline cost instead of
    /// recording nothing. The judge tax IS a genuine `$0` (no judge call was
    /// attempted yet), and the error still propagates to the spawn's warn log.
    #[tokio::test]
    async fn failed_reference_dispatch_ledgers_unmetered_attempt() {
        let sink = Arc::new(RecordingSink::default());
        let mut job = job_with(ReferenceSource::Ready(String::new()), "acceptable");
        job.reference = ReferenceSource::Dispatch {
            provider: Arc::new(ErroringProvider),
            request: Box::new(
                serde_json::from_str(r#"{"model":"gpt-4o","messages":[]}"#)
                    .expect("static minimal request JSON is valid"),
            ),
            ctx: Box::new(test_ctx()),
            deadline: std::time::Duration::from_secs(5),
        };
        job.sink = sink.clone();
        run_job(job).await.expect_err("dispatch failure propagates");

        let outcomes = sink.0.lock().unwrap();
        assert_eq!(
            outcomes.len(),
            1,
            "an attempted (possibly billed) reference dispatch must be ledgered"
        );
        let o = &outcomes[0];
        assert_eq!(o.score.verdict, JudgeVerdict::Unclear);
        assert!(
            o.score
                .reason
                .starts_with("unjudged: reference dispatch failed"),
            "{}",
            o.score.reason
        );
        assert!(o.baseline_dispatched, "the dispatch WAS attempted");
        assert_eq!(
            o.baseline_cost_usd, None,
            "a failed attempt's billed cost is unknown — NULL, never $0"
        );
        assert_eq!(o.judge_cost_usd, Some(0.0), "no judge call was attempted");
        assert_eq!(o.orders_judged, 0);
    }

    /// A baseline reference dispatch that exceeds its deadline (client-side
    /// timeout — the provider typically completes and bills the generation
    /// anyway) is ledgered exactly like a failed dispatch: `dispatched=true`,
    /// baseline cost `None`. Paused tokio time keeps the test instant.
    #[tokio::test(start_paused = true)]
    async fn timed_out_reference_dispatch_ledgers_unmetered_attempt() {
        let sink = Arc::new(RecordingSink::default());
        let mut job = job_with(ReferenceSource::Ready(String::new()), "acceptable");
        job.reference = ReferenceSource::Dispatch {
            provider: Arc::new(HangingProvider),
            request: Box::new(
                serde_json::from_str(r#"{"model":"gpt-4o","messages":[]}"#)
                    .expect("static minimal request JSON is valid"),
            ),
            ctx: Box::new(test_ctx()),
            deadline: std::time::Duration::from_secs(1),
        };
        job.sink = sink.clone();
        let err = run_job(job).await.expect_err("timeout propagates");
        assert!(
            err.to_string().contains("deadline exceeded"),
            "the error names the timeout: {err}"
        );

        let outcomes = sink.0.lock().unwrap();
        assert_eq!(outcomes.len(), 1, "the timed-out attempt must be ledgered");
        let o = &outcomes[0];
        assert!(o.baseline_dispatched);
        assert_eq!(o.baseline_cost_usd, None);
        assert!(
            o.score.reason.contains("deadline exceeded"),
            "{}",
            o.score.reason
        );
    }

    /// `GatewayLlmJudge::with_call_timeout` bounds a hung judge upstream: the
    /// call fails with a deadline error instead of pinning the detached task.
    /// This pins the timeout branch the production spawn paths wire.
    #[tokio::test(start_paused = true)]
    async fn with_call_timeout_bounds_hung_judge_call() {
        let judge =
            GatewayLlmJudge::new(Arc::new(HangingProvider), "judge-x".to_string(), test_ctx())
                .with_call_timeout(std::time::Duration::from_secs(2));
        let err = judge
            .judge_pair("in", "a", "b")
            .await
            .expect_err("a hung judge call must be bounded by the timeout");
        assert!(
            err.to_string().contains("deadline exceeded"),
            "the error names the timeout: {err}"
        );
    }

    /// An unbounded judge (`new`, no `with_call_timeout`) really does hang on
    /// a hung upstream — the contrast proving the timeout branch above is
    /// load-bearing and not vacuously green.
    #[tokio::test(start_paused = true)]
    async fn judge_without_call_timeout_hangs_on_hung_upstream() {
        let judge =
            GatewayLlmJudge::new(Arc::new(HangingProvider), "judge-x".to_string(), test_ctx());
        let bounded = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            judge.judge_pair("in", "a", "b"),
        )
        .await;
        assert!(
            bounded.is_err(),
            "without with_call_timeout the judge call must still be pending"
        );
    }

    /// A pre-existing (`Ready`) reference + a failed first judge call still
    /// records a spend-ledger row: the judge call was ATTEMPTED, and an
    /// attempted call may have been billed even though it did not complete
    /// (a client-side timeout aborts only our wait). The row carries no
    /// baseline dispatch and an unmetered (`None`) judge tax — never silence
    /// (which would assume non-completed == non-billed), never a fabricated
    /// `$0`.
    #[tokio::test]
    async fn judge_failure_with_ready_reference_ledgers_attempted_call() {
        let sink = Arc::new(RecordingSink::default());
        let mut job = job_with(
            ReferenceSource::Ready("reference".to_string()),
            "acceptable",
        );
        job.sink = sink.clone();
        job.judge = Arc::new(FailingJudge);
        run_job(job).await.expect_err("failure propagates");
        let outcomes = sink.0.lock().unwrap();
        assert_eq!(
            outcomes.len(),
            1,
            "an attempted (possibly billed) judge call must be ledgered"
        );
        let o = &outcomes[0];
        assert_eq!(o.score.verdict, JudgeVerdict::Unclear);
        assert!(
            o.score.reason.starts_with("unjudged:"),
            "{}",
            o.score.reason
        );
        assert!(
            !o.baseline_dispatched,
            "a Ready reference dispatched nothing"
        );
        assert_eq!(o.baseline_cost_usd, None);
        assert_eq!(o.judge_cost_usd, None, "attempted call → unknown tax");
        assert_eq!(o.orders_judged, 0);
    }

    /// run_job persists the measurement tax + debiasing audit trail onto the
    /// recorded JudgeOutcome and stamps the judge tax on the telemetry span.
    #[test]
    fn run_job_records_judge_and_baseline_cost() {
        let sink = Arc::new(RecordingSink::default());
        let mut job = job_with(
            ReferenceSource::Ready("reference".to_string()),
            "acceptable",
        );
        job.sink = sink.clone();
        job.judge = Arc::new(MockPairedJudge {
            verdict: PairVerdict::Equivalent,
            reason: "because".to_string(),
            cost_usd: Some(0.002),
        });
        let expected_order = job.ab_order;
        let attrs = capture_judge_span_attributes(|| async move {
            run_job(job).await.expect("run_job ok");
        });

        let outcomes = sink.0.lock().unwrap();
        assert_eq!(outcomes.len(), 1);
        let o = &outcomes[0];
        assert!((o.judge_cost_usd.expect("metered") - 0.002).abs() < 1e-12);
        assert_eq!(
            o.baseline_cost_usd, None,
            "a Ready (pre-existing) reference has no baseline dispatch cost"
        );
        assert!(
            !o.baseline_dispatched,
            "a Ready reference never marks a baseline dispatch"
        );
        assert_eq!(o.judge_model, "judge-mock");
        assert_eq!(o.optimized_position, expected_order);
        assert_eq!(o.orders_judged, 1);
        assert_eq!(o.orders_agreed, None);

        assert_eq!(
            attrs.get("tokentrimmer.quality.judge_cost_usd"),
            Some(&Value::F64(0.002)),
            "judge tax must surface on the judge-task span"
        );
    }

    /// FanoutJudgeSink clones one outcome to every wired sink (band store +
    /// durable Postgres sink in production).
    #[tokio::test]
    async fn fanout_sink_records_to_all_sinks() {
        let a = Arc::new(RecordingSink::default());
        let b = Arc::new(RecordingSink::default());
        let fanout = FanoutJudgeSink::new(vec![
            a.clone() as Arc<dyn JudgeSink>,
            b.clone() as Arc<dyn JudgeSink>,
        ]);
        fanout
            .record(outcome("gpt-4o", "gpt-4o-mini", JudgeVerdict::Acceptable))
            .await;
        assert_eq!(a.0.lock().unwrap().len(), 1, "first sink got the outcome");
        assert_eq!(b.0.lock().unwrap().len(), 1, "second sink got the outcome");
    }

    fn outcome(requested: &str, served: &str, verdict: JudgeVerdict) -> JudgeOutcome {
        JudgeOutcome {
            org_id: Uuid::now_v7(),
            route_id: Some(Uuid::now_v7()),
            requested_model: requested.to_string(),
            served_model: served.to_string(),
            score: SampleScore {
                request_id: Uuid::now_v7(),
                verdict,
                reason: "r".to_string(),
            },
            risk_band: risk_band_for_verdict(verdict),
            judge_model: "judge-mock".to_string(),
            judge_cost_usd: Some(0.0),
            baseline_cost_usd: None,
            baseline_dispatched: false,
            optimized_position: AbOrder::OptimizedA,
            orders_judged: 1,
            orders_agreed: None,
            cache_entry_id: None,
            hit_similarity: None,
        }
    }

    /// Fixed-verdict paired judge: returns the same [`PairVerdict`] regardless
    /// of slot contents (so it doubles as the "position-biased" judge in the
    /// both-orders disagreement test).
    struct MockPairedJudge {
        verdict: PairVerdict,
        reason: String,
        cost_usd: Option<f64>,
    }

    #[async_trait]
    impl PairedJudgeProvider for MockPairedJudge {
        async fn judge_pair(
            &self,
            _input: &str,
            _answer_a: &str,
            _answer_b: &str,
        ) -> Result<PairCall, QualityError> {
            Ok(PairCall {
                verdict: self.verdict,
                reason: self.reason.clone(),
                cost_usd: self.cost_usd,
            })
        }
    }

    /// Scripted paired judge: pops one pre-queued result per call (an `Err`
    /// entry scripts a judge failure at that position).
    struct SequenceJudge {
        calls: std::sync::Mutex<std::collections::VecDeque<Result<PairCall, QualityError>>>,
    }

    impl SequenceJudge {
        fn new(calls: Vec<Result<PairCall, QualityError>>) -> Self {
            Self {
                calls: std::sync::Mutex::new(calls.into()),
            }
        }
    }

    #[async_trait]
    impl PairedJudgeProvider for SequenceJudge {
        async fn judge_pair(
            &self,
            _input: &str,
            _answer_a: &str,
            _answer_b: &str,
        ) -> Result<PairCall, QualityError> {
            self.calls
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra judge call")
        }
    }

    /// Paired judge that always errors (the judge-down stand-in).
    struct FailingJudge;

    #[async_trait]
    impl PairedJudgeProvider for FailingJudge {
        async fn judge_pair(
            &self,
            _input: &str,
            _answer_a: &str,
            _answer_b: &str,
        ) -> Result<PairCall, QualityError> {
            Err(QualityError::Judge("judge down".to_string()))
        }
    }

    /// Provider whose `chat_completion` always succeeds with a fixed reply —
    /// the baseline-dispatch stand-in for the spend-ledger tests. `priced`
    /// toggles catalog pricing (false = the dispatch is billed but unmetered).
    struct StaticProvider {
        reply: &'static str,
        priced: bool,
    }

    #[async_trait]
    impl Provider for StaticProvider {
        fn id(&self) -> &'static str {
            "static"
        }
        fn models(&self) -> Vec<tt_shared::ModelInfo> {
            Vec::new()
        }
        fn pricing(&self, _model: &str) -> Option<ModelPricing> {
            self.priced.then(|| pricing(5.0, 15.0))
        }
        async fn chat_completion(
            &self,
            req: ChatCompletionRequest,
            _ctx: &RequestContext,
        ) -> Result<ChatCompletionResponse, tt_shared::ProviderError> {
            Ok(ChatCompletionResponse {
                id: "chatcmpl-static".into(),
                object: "chat.completion".into(),
                created: 0,
                model: req.model,
                choices: vec![tt_shared::messages::Choice {
                    index: 0,
                    message: Message::Assistant {
                        content: Some(MessageContent::Text(self.reply.to_string())),
                        tool_calls: vec![],
                        name: None,
                    },
                    finish_reason: Some("stop".into()),
                }],
                usage: usage(),
            })
        }
        async fn chat_completion_stream(
            &self,
            _req: ChatCompletionRequest,
            _ctx: &RequestContext,
        ) -> Result<
            futures::stream::BoxStream<
                'static,
                Result<tt_shared::ChatCompletionChunk, tt_shared::ProviderError>,
            >,
            tt_shared::ProviderError,
        > {
            Err(tt_shared::ProviderError::Unsupported("static".into()))
        }
        async fn embeddings(
            &self,
            _req: tt_shared::EmbeddingsRequest,
            _ctx: &RequestContext,
        ) -> Result<tt_shared::EmbeddingsResponse, tt_shared::ProviderError> {
            Err(tt_shared::ProviderError::Unsupported("static".into()))
        }
    }

    /// Provider whose `chat_completion` always errors — the failed-dispatch
    /// stand-in for the attempted-but-unbilled-cost ledger tests.
    struct ErroringProvider;

    #[async_trait]
    impl Provider for ErroringProvider {
        fn id(&self) -> &'static str {
            "erroring"
        }
        fn models(&self) -> Vec<tt_shared::ModelInfo> {
            Vec::new()
        }
        fn pricing(&self, _model: &str) -> Option<ModelPricing> {
            Some(pricing(5.0, 15.0))
        }
        async fn chat_completion(
            &self,
            _req: ChatCompletionRequest,
            _ctx: &RequestContext,
        ) -> Result<ChatCompletionResponse, tt_shared::ProviderError> {
            Err(tt_shared::ProviderError::Unsupported("upstream 500".into()))
        }
        async fn chat_completion_stream(
            &self,
            _req: ChatCompletionRequest,
            _ctx: &RequestContext,
        ) -> Result<
            futures::stream::BoxStream<
                'static,
                Result<tt_shared::ChatCompletionChunk, tt_shared::ProviderError>,
            >,
            tt_shared::ProviderError,
        > {
            Err(tt_shared::ProviderError::Unsupported("erroring".into()))
        }
        async fn embeddings(
            &self,
            _req: tt_shared::EmbeddingsRequest,
            _ctx: &RequestContext,
        ) -> Result<tt_shared::EmbeddingsResponse, tt_shared::ProviderError> {
            Err(tt_shared::ProviderError::Unsupported("erroring".into()))
        }
    }

    /// Provider whose `chat_completion` parks for an hour — the hung-upstream
    /// stand-in for the deadline/timeout tests (run under paused tokio time,
    /// so nothing actually waits).
    struct HangingProvider;

    #[async_trait]
    impl Provider for HangingProvider {
        fn id(&self) -> &'static str {
            "hanging"
        }
        fn models(&self) -> Vec<tt_shared::ModelInfo> {
            Vec::new()
        }
        fn pricing(&self, _model: &str) -> Option<ModelPricing> {
            Some(pricing(5.0, 15.0))
        }
        async fn chat_completion(
            &self,
            _req: ChatCompletionRequest,
            _ctx: &RequestContext,
        ) -> Result<ChatCompletionResponse, tt_shared::ProviderError> {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            Err(tt_shared::ProviderError::Unsupported("hung".into()))
        }
        async fn chat_completion_stream(
            &self,
            _req: ChatCompletionRequest,
            _ctx: &RequestContext,
        ) -> Result<
            futures::stream::BoxStream<
                'static,
                Result<tt_shared::ChatCompletionChunk, tt_shared::ProviderError>,
            >,
            tt_shared::ProviderError,
        > {
            Err(tt_shared::ProviderError::Unsupported("hanging".into()))
        }
        async fn embeddings(
            &self,
            _req: tt_shared::EmbeddingsRequest,
            _ctx: &RequestContext,
        ) -> Result<tt_shared::EmbeddingsResponse, tt_shared::ProviderError> {
            Err(tt_shared::ProviderError::Unsupported("hanging".into()))
        }
    }

    /// A `job_with`-style job whose reference is a REAL (mocked) baseline
    /// dispatch on `provider`, so the spend-ledger tests exercise the billed
    /// path end-to-end.
    fn dispatch_job(provider: StaticProvider) -> QualityJudgeJob {
        let mut job = job_with(ReferenceSource::Ready(String::new()), "acceptable");
        job.reference = ReferenceSource::Dispatch {
            provider: Arc::new(provider),
            request: Box::new(
                serde_json::from_str(r#"{"model":"gpt-4o","messages":[]}"#)
                    .expect("static minimal request JSON is valid"),
            ),
            ctx: Box::new(test_ctx()),
            deadline: std::time::Duration::from_secs(5),
        };
        job
    }

    /// Sink that records every outcome (unit-test mirror of the integration
    /// RecordingSink).
    #[derive(Default)]
    struct RecordingSink(std::sync::Mutex<Vec<JudgeOutcome>>);

    #[async_trait]
    impl JudgeSink for RecordingSink {
        async fn record(&self, outcome: JudgeOutcome) {
            self.0.lock().unwrap().push(outcome);
        }
    }

    /// Provider that never dispatches — only used to construct a
    /// [`GatewayLlmJudge`] whose prompt builder is under test.
    struct NoopProvider;

    #[async_trait]
    impl Provider for NoopProvider {
        fn id(&self) -> &'static str {
            "noop"
        }
        fn models(&self) -> Vec<tt_shared::ModelInfo> {
            Vec::new()
        }
        fn pricing(&self, _model: &str) -> Option<ModelPricing> {
            None
        }
        async fn chat_completion(
            &self,
            _req: ChatCompletionRequest,
            _ctx: &RequestContext,
        ) -> Result<ChatCompletionResponse, tt_shared::ProviderError> {
            Err(tt_shared::ProviderError::Unsupported("noop".into()))
        }
        async fn chat_completion_stream(
            &self,
            _req: ChatCompletionRequest,
            _ctx: &RequestContext,
        ) -> Result<
            futures::stream::BoxStream<
                'static,
                Result<tt_shared::ChatCompletionChunk, tt_shared::ProviderError>,
            >,
            tt_shared::ProviderError,
        > {
            Err(tt_shared::ProviderError::Unsupported("noop".into()))
        }
        async fn embeddings(
            &self,
            _req: tt_shared::EmbeddingsRequest,
            _ctx: &RequestContext,
        ) -> Result<tt_shared::EmbeddingsResponse, tt_shared::ProviderError> {
            Err(tt_shared::ProviderError::Unsupported("noop".into()))
        }
    }

    fn test_ctx() -> RequestContext {
        RequestContext {
            budget_dispatch: tt_shared::context::BudgetDispatchState::default(),
            trace_id: Uuid::now_v7(),
            org_id: Uuid::now_v7(),
            api_key_id: Uuid::now_v7(),
            credentials: tt_shared::context::ProviderCredentials {
                api_key: tt_shared::context::SecretString::new("k"),
                base_url: None,
                extra_headers: Vec::new(),
            },
            tag: None,
            deadline: None,
            run_id: None,
            node_id: None,
        }
    }

    /// Unjudged swap → `None` (caller keeps it `Unknown`).
    #[tokio::test]
    async fn band_store_returns_none_for_unjudged_swap() {
        let store = InMemoryJudgeBandStore::new();
        assert_eq!(store.band_for("gpt-4o", "gpt-4o-mini"), None);
    }

    /// A single `Degraded` sample aggregates to `High` for that swap.
    #[tokio::test]
    async fn band_store_single_degraded_is_high() {
        let store = InMemoryJudgeBandStore::new();
        store
            .record(outcome("gpt-4o", "gpt-4o-mini", JudgeVerdict::Degraded))
            .await;
        assert_eq!(
            store.band_for("gpt-4o", "gpt-4o-mini"),
            Some(tt_preview::QualityRiskBand::High)
        );
    }

    /// Aggregation matches `score_quality`: one `Degraded` in a large acceptable
    /// set is `Low` (degraded share ≤ 5%), not `High`.
    #[tokio::test]
    async fn band_store_aggregates_degraded_pct_over_classified() {
        let store = InMemoryJudgeBandStore::new();
        for _ in 0..30 {
            store
                .record(outcome("gpt-4o", "gpt-4o-mini", JudgeVerdict::Acceptable))
                .await;
        }
        store
            .record(outcome("gpt-4o", "gpt-4o-mini", JudgeVerdict::Degraded))
            .await;
        // 1 / 31 ≈ 3.2% degraded → Low.
        assert_eq!(
            store.band_for("gpt-4o", "gpt-4o-mini"),
            Some(tt_preview::QualityRiskBand::Low)
        );
    }

    /// Only-`Unclear` samples stay `None` (genuinely unknown), and `Unclear` is
    /// excluded from the degraded denominator.
    #[tokio::test]
    async fn band_store_only_unclear_is_none() {
        let store = InMemoryJudgeBandStore::new();
        store
            .record(outcome("gpt-4o", "gpt-4o-mini", JudgeVerdict::Unclear))
            .await;
        assert_eq!(store.band_for("gpt-4o", "gpt-4o-mini"), None);
    }

    /// End-to-end join: a recorded outcome flows through the enrichment seam to
    /// populate the suggestion band, replacing the hard-coded `Unknown`. An
    /// unjudged swap in the same batch stays `Unknown`.
    #[tokio::test]
    async fn band_store_enriches_suggestions_through_seam() {
        let store = InMemoryJudgeBandStore::new();
        store
            .record(outcome("gpt-4o", "gpt-4o-mini", JudgeVerdict::Degraded))
            .await;

        let mut suggestions = vec![
            tt_preview::RouteSuggestion {
                route: "swap-to-gpt-4o-mini".into(),
                model: "gpt-4o-mini".into(),
                cost_usd: 0.001,
                savings_usd: 0.01,
                quality_risk_band: tt_preview::QualityRiskBand::Unknown,
                rationale: "x".into(),
                applicable: true,
            },
            tt_preview::RouteSuggestion {
                route: "swap-to-haiku".into(),
                model: "claude-haiku-4-5".into(),
                cost_usd: 0.001,
                savings_usd: 0.01,
                quality_risk_band: tt_preview::QualityRiskBand::Unknown,
                rationale: "x".into(),
                applicable: true,
            },
        ];

        store.enrich_suggestions("gpt-4o", &mut suggestions);

        // Judged swap → lifted to High.
        assert_eq!(
            suggestions[0].quality_risk_band,
            tt_preview::QualityRiskBand::High
        );
        // Unjudged swap → stays honestly Unknown.
        assert_eq!(
            suggestions[1].quality_risk_band,
            tt_preview::QualityRiskBand::Unknown
        );
    }

    // ── Telemetry surfacing of the per-request verdict (JUDGE-SURFACE) ──────
    //
    // The judge runs detached, AFTER the user response, so the per-request
    // verdict is surfaced on the JUDGE TASK's own span (zero user latency). The
    // hosted side ingests these `tokentrimmer.quality.*` attributes and
    // aggregates them into "Quality preserved: …% (n=…)". A request the judge
    // never scored carries no quality attributes at all (no fabricated verdict).

    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry::Value;
    use opentelemetry_sdk::trace::InMemorySpanExporter;
    use opentelemetry_sdk::trace::SdkTracerProvider;
    use std::collections::HashMap;
    use tracing_subscriber::prelude::*;

    /// Sink that swallows outcomes — the telemetry tests assert on the span, not
    /// the sink.
    struct NullSink;
    #[async_trait]
    impl JudgeSink for NullSink {
        async fn record(&self, _outcome: JudgeOutcome) {}
    }

    /// Drive `f` under a scoped OTel subscriber on a current-thread runtime and
    /// return the attributes recorded on the single `quality_judge` span as a
    /// name→Value map. `run_job` is async; a current-thread runtime keeps the
    /// future on the subscriber's thread so the span reaches the exporter.
    fn capture_judge_span_attributes<F, Fut>(f: F) -> HashMap<String, Value>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("judge-test");
        let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer);
        let subscriber = tracing_subscriber::registry().with(otel_layer);

        tracing::subscriber::with_default(subscriber, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread runtime");
            rt.block_on(async {
                use tracing::Instrument as _;
                let span = tracing::info_span!("quality_judge");
                f().instrument(span).await;
            });
        });

        provider.force_flush().expect("force_flush should succeed");
        let spans = exporter.get_finished_spans().expect("finished spans");
        spans
            .into_iter()
            .find(|s| s.name == "quality_judge")
            .map(|s| {
                s.attributes
                    .into_iter()
                    .map(|kv| (kv.key.to_string(), kv.value))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn job_with(reference: ReferenceSource, verdict_word: &'static str) -> QualityJudgeJob {
        // The job pins `ab_order: OptimizedA`, so a fixed AMissing pair verdict
        // deterministically maps to Degraded (the optimized slot is missing).
        QualityJudgeJob {
            judge: Arc::new(MockPairedJudge {
                verdict: match verdict_word {
                    "degraded" => PairVerdict::AMissing,
                    "unclear" => PairVerdict::Unclear,
                    _ => PairVerdict::Equivalent,
                },
                reason: "because".to_string(),
                cost_usd: Some(0.0),
            }),
            sink: Arc::new(NullSink),
            org_id: Uuid::now_v7(),
            route_id: Some(Uuid::now_v7()),
            request_id: Uuid::now_v7(),
            requested_model: "gpt-4o".to_string(),
            served_model: "gpt-4o-mini".to_string(),
            input_text: "in".to_string(),
            served_answer: "served".to_string(),
            judge_model: "judge-mock".to_string(),
            ab_order: AbOrder::OptimizedA,
            both_orders: false,
            reference,
            l2_eviction: None,
            hit_similarity: None,
            l2_fp_feed: None,
        }
    }

    /// A judged (Acceptable) request stamps `quality.score = 1.0`, `band = low`,
    /// `verdict = acceptable`, plus the request id + the swapped models.
    #[test]
    fn judged_request_records_quality_verdict_on_span() {
        let job = job_with(
            ReferenceSource::Ready("reference".to_string()),
            "acceptable",
        );
        let request_id = job.request_id.to_string();
        let attrs = capture_judge_span_attributes(|| async move {
            run_job(job).await.expect("run_job ok");
        });

        assert_eq!(
            attrs.get("tokentrimmer.quality.score"),
            Some(&Value::F64(1.0)),
            "acceptable verdict → preserved score 1.0"
        );
        assert_eq!(
            attrs.get("tokentrimmer.quality.band"),
            Some(&Value::String("low".into()))
        );
        assert_eq!(
            attrs.get("tokentrimmer.quality.verdict"),
            Some(&Value::String("acceptable".into()))
        );
        assert_eq!(
            attrs.get("tokentrimmer.quality.request_id"),
            Some(&Value::String(request_id.into()))
        );
        assert_eq!(
            attrs.get("tokentrimmer.quality.requested_model"),
            Some(&Value::String("gpt-4o".into()))
        );
        assert_eq!(
            attrs.get("tokentrimmer.quality.served_model"),
            Some(&Value::String("gpt-4o-mini".into()))
        );
    }

    /// A Degraded verdict surfaces `score = 0.0` / `band = high`.
    #[test]
    fn degraded_request_records_zero_score_high_band() {
        let job = job_with(ReferenceSource::Ready("reference".to_string()), "degraded");
        let attrs = capture_judge_span_attributes(|| async move {
            run_job(job).await.expect("run_job ok");
        });
        assert_eq!(
            attrs.get("tokentrimmer.quality.score"),
            Some(&Value::F64(0.0))
        );
        assert_eq!(
            attrs.get("tokentrimmer.quality.band"),
            Some(&Value::String("high".into()))
        );
    }

    /// An Unclear verdict was judged, so it surfaces `band` + `verdict`, but it
    /// has no valence — the `score` attribute is OMITTED rather than defaulted to
    /// a "preserved" `1.0`. This keeps the emitted per-request scores consistent
    /// with `quality_preserved_summary`, which drops `Unclear` from its
    /// denominator (an emitted `1.0` would inflate an averaged headline).
    #[test]
    fn unclear_request_omits_score_but_records_band_and_verdict() {
        let job = job_with(ReferenceSource::Ready("reference".to_string()), "unclear");
        let attrs = capture_judge_span_attributes(|| async move {
            run_job(job).await.expect("run_job ok");
        });
        assert!(
            !attrs.contains_key("tokentrimmer.quality.score"),
            "unclear verdict has no valence → score attribute must be omitted"
        );
        assert_eq!(
            attrs.get("tokentrimmer.quality.verdict"),
            Some(&Value::String("unclear".into()))
        );
        // Band still surfaces (the judge ran), so the sample is visible.
        assert!(
            attrs.contains_key("tokentrimmer.quality.band"),
            "a judged unclear request still records its band"
        );
    }

    /// An UNMETERED judge tax (no catalog pricing → `None`) OMITS the
    /// `judge_cost_usd` span attribute — a billed call of unknown price must
    /// never surface as a fabricated `$0`.
    #[test]
    fn unmetered_judge_tax_omits_span_attribute() {
        let mut job = job_with(
            ReferenceSource::Ready("reference".to_string()),
            "acceptable",
        );
        job.judge = Arc::new(MockPairedJudge {
            verdict: PairVerdict::Equivalent,
            reason: "r".to_string(),
            cost_usd: None,
        });
        let attrs = capture_judge_span_attributes(|| async move {
            run_job(job).await.expect("run_job ok");
        });
        assert!(
            !attrs.contains_key("tokentrimmer.quality.judge_cost_usd"),
            "unmetered judge tax must omit the attribute, never emit 0.0"
        );
        assert!(
            attrs.contains_key("tokentrimmer.quality.verdict"),
            "the verdict itself still surfaces"
        );
    }

    /// An UNJUDGED request (empty reference → `run_job` records nothing) carries
    /// NO quality attributes — the verdict is never fabricated.
    #[test]
    fn unjudged_request_records_no_quality_attributes() {
        // Empty reference short-circuits run_job before any judge/verdict.
        let job = job_with(ReferenceSource::Ready("   ".to_string()), "acceptable");
        let attrs = capture_judge_span_attributes(|| async move {
            run_job(job).await.expect("run_job ok");
        });
        assert!(
            !attrs.contains_key("tokentrimmer.quality.score"),
            "unjudged request must not carry a quality score"
        );
        assert!(
            !attrs.contains_key("tokentrimmer.quality.band"),
            "unjudged request must not carry a quality band"
        );
        assert!(
            !attrs.contains_key("tokentrimmer.quality.verdict"),
            "unjudged request must not carry a quality verdict"
        );
    }

    /// A SPEND-LEDGER row (billed reference, no judge verdict) marks its span
    /// with `quality.unjudged = true`, so a telemetry consumer counting
    /// verdict attributes can exclude it from judged-sample counts — while a
    /// genuinely judged request (previous tests) never carries the flag.
    #[test]
    fn unjudged_spend_ledger_row_marks_span_unjudged() {
        let mut job = dispatch_job(StaticProvider {
            reply: "   ", // billed dispatch, empty reference → unjudged ledger row
            priced: true,
        });
        job.sink = Arc::new(NullSink);
        let attrs = capture_judge_span_attributes(|| async move {
            run_job(job).await.expect("empty reference is not an error");
        });
        assert_eq!(
            attrs.get("tokentrimmer.quality.unjudged"),
            Some(&Value::Bool(true)),
            "spend-ledger rows must be distinguishable from judged verdicts"
        );
        assert_eq!(
            attrs.get("tokentrimmer.quality.verdict"),
            Some(&Value::String("unclear".into()))
        );
    }

    /// A judged request's span does NOT carry the `unjudged` flag.
    #[test]
    fn judged_request_span_omits_unjudged_flag() {
        let job = job_with(
            ReferenceSource::Ready("reference".to_string()),
            "acceptable",
        );
        let attrs = capture_judge_span_attributes(|| async move {
            run_job(job).await.expect("run_job ok");
        });
        assert!(
            !attrs.contains_key("tokentrimmer.quality.unjudged"),
            "a judge-issued verdict must not be marked unjudged"
        );
    }

    // ── L2 judge join: eviction on degraded served-from-L2 responses ─────────

    use tt_cache::{CacheEntry, InMemoryL2Cache};

    /// Build an L2 cache holding one entry and return `(cache, entry_id)`.
    async fn l2_with_one_entry() -> (Arc<InMemoryL2Cache>, Uuid) {
        let cache = Arc::new(InMemoryL2Cache::new());
        let id = Uuid::now_v7();
        let now = chrono::Utc::now();
        cache
            .insert(CacheEntry {
                id,
                org_id: Uuid::now_v7(),
                embedding: vec![1.0, 0.0],
                response: b"{}".to_vec(),
                model: "gpt-4o".into(),
                embedding_model: "mock-v1".into(),
                input_tokens: 1,
                output_tokens: 1,
                baseline_cost_usd: None,
                request_delta_evidence_state: Default::default(),
                hit_count: 0,
                quality_score: None,
                judge_verdict: None,
                created_at: now,
                expires_at: now + chrono::Duration::seconds(3600),
                lexical_sig: None,
            })
            .await
            .unwrap();
        (cache, id)
    }

    fn job_targeting_l2(
        verdict_word: &'static str,
        cache: Arc<InMemoryL2Cache>,
        entry_id: Uuid,
    ) -> QualityJudgeJob {
        let mut job = job_with(
            ReferenceSource::Ready("reference".to_string()),
            verdict_word,
        );
        job.l2_eviction = Some(L2EvictionTarget { cache, entry_id });
        job
    }

    /// A Degraded verdict on a SERVED-FROM-L2 response evicts exactly that entry.
    #[tokio::test]
    async fn degraded_l2_verdict_evicts_the_served_entry() {
        let (cache, id) = l2_with_one_entry().await;
        run_job(job_targeting_l2("degraded", cache.clone(), id))
            .await
            .expect("run_job ok");
        // The entry is gone (lookup with threshold 0 can't find it).
        let hit = cache
            .lookup(
                Uuid::nil(), // org doesn't matter — entry deleted regardless
                &[1.0, 0.0],
                0.0,
                "gpt-4o",
                "mock-v1",
            )
            .await
            .unwrap();
        assert!(hit.is_none(), "degraded served-from-L2 response must evict");
    }

    /// An Acceptable verdict records the score but KEEPS the entry.
    #[tokio::test]
    async fn acceptable_l2_verdict_keeps_the_entry() {
        let (cache, id) = l2_with_one_entry().await;
        run_job(job_targeting_l2("acceptable", cache.clone(), id))
            .await
            .expect("run_job ok");
        // Probe existence: a record against the same id finds the entry
        // (Recorded, not NotFound), proving it survived the Acceptable verdict.
        let outcome = cache
            .record_judge_verdict(id, Some(1.0), "acceptable", JudgeBand::Low)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            JudgeRecordOutcome::Recorded,
            "acceptable served-from-L2 response must keep the entry"
        );
    }

    /// An Unclear verdict KEEPS the entry (records only — no eviction on Unclear).
    #[tokio::test]
    async fn unclear_l2_verdict_keeps_the_entry() {
        let (cache, id) = l2_with_one_entry().await;
        run_job(job_targeting_l2("unclear", cache.clone(), id))
            .await
            .expect("run_job ok");
        let outcome = cache
            .record_judge_verdict(id, None, "unclear", JudgeBand::Low)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            JudgeRecordOutcome::Recorded,
            "unclear served-from-L2 response must keep the entry"
        );
    }

    #[test]
    fn risk_band_to_cache_band_maps_high_to_high() {
        assert_eq!(risk_band_to_cache_band(RiskBand::High), JudgeBand::High);
        assert_eq!(risk_band_to_cache_band(RiskBand::Medium), JudgeBand::Medium);
        assert_eq!(risk_band_to_cache_band(RiskBand::Low), JudgeBand::Low);
    }

    // ── L2-hit judge: dedicated rates, hourly cap, FP-estimator feed ─────────

    /// The new `TT_JUDGE_L2_*` knobs parse through the same lookup seam, clamp
    /// to their documented ranges, and default to inherit/50.
    #[test]
    fn config_l2_hit_knobs_parse_and_default() {
        let unset = JudgeConfig::from_lookup(|_| None);
        assert_eq!(unset.l2_hit_sample_rate, None, "default: inherit");
        assert_eq!(unset.l2_band_sample_rate, None, "default: inherit");
        assert_eq!(unset.l2_hit_max_per_hour, DEFAULT_L2_HIT_MAX_PER_HOUR);

        let set = JudgeConfig::from_lookup(|k| match k {
            "TT_JUDGE_L2_HIT_SAMPLE_RATE" => Some("0.5".to_string()),
            "TT_JUDGE_L2_BAND_SAMPLE_RATE" => Some("7.0".to_string()), // clamps to 1
            "TT_JUDGE_L2_HIT_MAX_PER_HOUR" => Some("3".to_string()),
            _ => None,
        });
        assert_eq!(set.l2_hit_sample_rate, Some(0.5));
        assert_eq!(set.l2_band_sample_rate, Some(1.0), "rate clamps to [0,1]");
        assert_eq!(set.l2_hit_max_per_hour, 3);

        let bad = JudgeConfig::from_lookup(|k| {
            (k == "TT_JUDGE_L2_HIT_MAX_PER_HOUR").then(|| "not-a-number".to_string())
        });
        assert_eq!(
            bad.l2_hit_max_per_hour, DEFAULT_L2_HIT_MAX_PER_HOUR,
            "malformed cap falls back to the default"
        );
    }

    /// The hourly limiter: max=2 admits exactly two spawns in an hour, a new
    /// hour resets the window, and max=0 admits nothing ever.
    #[test]
    fn l2_hit_judge_limiter_caps_per_hour() {
        let limiter = L2HitJudgeLimiter::new(2);
        assert!(limiter.try_acquire_at(100));
        assert!(limiter.try_acquire_at(100));
        assert!(!limiter.try_acquire_at(100), "third acquire is capped");
        assert!(!limiter.try_acquire_at(100), "still capped within the hour");
        // New hour → fresh window.
        assert!(limiter.try_acquire_at(101));
        assert!(limiter.try_acquire_at(101));
        assert!(!limiter.try_acquire_at(101));

        let off = L2HitJudgeLimiter::new(0);
        assert!(!off.try_acquire_at(0), "max=0 never admits");
        assert!(!off.try_acquire_at(1), "max=0 never admits in any hour");
    }

    /// P2a: the per-org / per-UTC-day judge cap throttles after `max` acquires
    /// for the same org; different orgs are independent; a new day rolls the
    /// counter; `max=0` never admits. Mirrors `l2_hit_judge_limiter_caps_per_hour`.
    #[test]
    fn per_org_day_judge_cap_throttles_after_max() {
        let org_a = Uuid::from_u128(1);
        let org_b = Uuid::from_u128(2);

        let cap = PerOrgDayJudgeCap::new(3);
        // Org A: the first 3 acquires in day 100 succeed; the 4th is capped.
        assert!(cap.try_acquire_at(org_a, 100));
        assert!(cap.try_acquire_at(org_a, 100));
        assert!(cap.try_acquire_at(org_a, 100));
        assert!(
            !cap.try_acquire_at(org_a, 100),
            "4th acquire same org/day is capped"
        );
        assert!(
            !cap.try_acquire_at(org_a, 100),
            "still capped within the day"
        );

        // Org B is INDEPENDENT — a different org has its own counter.
        assert!(cap.try_acquire_at(org_b, 100), "different org independent");
        assert!(cap.try_acquire_at(org_b, 100));
        assert!(cap.try_acquire_at(org_b, 100));
        assert!(!cap.try_acquire_at(org_b, 100), "org B hits its own cap");

        // New day (101) rolls org A's counter.
        assert!(cap.try_acquire_at(org_a, 101), "new day rolls the counter");
        assert!(cap.try_acquire_at(org_a, 101));
        assert!(cap.try_acquire_at(org_a, 101));
        assert!(
            !cap.try_acquire_at(org_a, 101),
            "capped again in the new day"
        );

        // max=0 never admits (the dispatch-path judge fully capped off).
        let off = PerOrgDayJudgeCap::new(0);
        assert!(!off.try_acquire_at(org_a, 1), "max=0 never admits");
        assert!(
            !off.try_acquire_at(org_b, 1),
            "max=0 never admits for any org"
        );
    }

    /// A Degraded verdict on a job carrying an `l2_fp_feed` reaches the
    /// adaptive gate: with min_samples=1 a single confirmed FP raises the
    /// class threshold. An Unclear verdict feeds nothing.
    #[tokio::test]
    async fn degraded_in_band_verdict_feeds_fp_estimator() {
        use tt_cache::{AdaptiveClassThresholds, ClassThresholds, FpGateTuning, TaskClass};
        let gate = Arc::new(AdaptiveClassThresholds::new(
            ClassThresholds::new(),
            FpGateTuning::new(1, 0.005),
        ));
        let class = Some(TaskClass::ChatCompletions);
        let before = gate.effective_threshold(class);

        let mut job = job_with(ReferenceSource::Ready("reference".to_string()), "degraded");
        job.l2_fp_feed = Some(L2FpFeed {
            gate: gate.clone(),
            task_class: class,
            tolerance_pct: 1.0,
        });
        run_job(job).await.expect("run_job ok");
        let after = gate.effective_threshold(class);
        assert!(
            after > before,
            "a judged Degraded in-band hit must raise the threshold (min_samples=1); \
             {before} -> {after}"
        );
        assert_eq!(gate.raised_for(class), Some(after));

        // Unclear: excluded from the denominator — the gate does not move.
        let gate2 = Arc::new(AdaptiveClassThresholds::new(
            ClassThresholds::new(),
            FpGateTuning::new(1, 0.005),
        ));
        let mut job = job_with(ReferenceSource::Ready("reference".to_string()), "unclear");
        job.l2_fp_feed = Some(L2FpFeed {
            gate: gate2.clone(),
            task_class: class,
            tolerance_pct: 1.0,
        });
        run_job(job).await.expect("run_job ok");
        assert_eq!(
            gate2.raised_for(class),
            None,
            "an Unclear verdict must feed nothing"
        );
    }

    /// The recorded outcome carries the served entry id + hit similarity on
    /// the L2 path, and None/None on the dispatch path — the durable
    /// attribution columns of migration 0018.
    #[tokio::test]
    async fn l2_hit_judge_outcome_carries_entry_id_and_similarity() {
        let (cache, id) = l2_with_one_entry().await;
        let sink = Arc::new(RecordingSink::default());
        let mut job = job_targeting_l2("acceptable", cache, id);
        job.sink = sink.clone();
        job.hit_similarity = Some(0.93);
        run_job(job).await.expect("run_job ok");
        {
            let outcomes = sink.0.lock().unwrap();
            assert_eq!(outcomes.len(), 1);
            assert_eq!(outcomes[0].cache_entry_id, Some(id));
            assert_eq!(outcomes[0].hit_similarity, Some(0.93));
        }

        // Dispatch path: no entry, no similarity.
        let sink = Arc::new(RecordingSink::default());
        let mut job = job_with(
            ReferenceSource::Ready("reference".to_string()),
            "acceptable",
        );
        job.sink = sink.clone();
        run_job(job).await.expect("run_job ok");
        let outcomes = sink.0.lock().unwrap();
        assert_eq!(outcomes[0].cache_entry_id, None);
        assert_eq!(outcomes[0].hit_similarity, None);
    }

    /// The unjudged spend-ledger path also carries the attribution columns —
    /// a billed-but-unjudgeable L2-hit sample must still be attributable to
    /// its entry.
    #[tokio::test]
    async fn unjudged_spend_row_carries_l2_attribution() {
        let (cache, id) = l2_with_one_entry().await;
        let sink = Arc::new(RecordingSink::default());
        let mut job = job_targeting_l2("acceptable", cache, id);
        job.sink = sink.clone();
        job.hit_similarity = Some(0.93);
        job.judge = Arc::new(FailingJudge);
        run_job(job).await.expect_err("judge failure propagates");
        let outcomes = sink.0.lock().unwrap();
        assert_eq!(outcomes.len(), 1, "the attempted spend is ledgered");
        assert_eq!(outcomes[0].cache_entry_id, Some(id));
        assert_eq!(outcomes[0].hit_similarity, Some(0.93));
    }
}
