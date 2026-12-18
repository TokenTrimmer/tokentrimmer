//! The deterministic replay loop. No async, no I/O, no clock reads — pure
//! function of the input. Determinism is the contract enforced by
//! `tests/replay.rs`.

use std::collections::{BTreeSet, HashMap};

use uuid::Uuid;

use crate::{
    bootstrap, cost,
    error::PlanError,
    routing,
    types::{
        Aggregates, ConfidenceIntervals, PerRouteBreakdown, PlanInput, PlanResult, ProposedRoute,
        RequestLog,
    },
};

/// The Plan replay entry point.
///
/// Pure function: same `(historical_rows, proposed_config, seed)` →
/// bit-identical [`PlanResult`]. Determinism is the contract; the CI
/// snapshot test in `tests/replay.rs` verifies it.
///
/// # Errors
///
/// Returns [`PlanError::InvalidWindow`] when `window_end <= window_start`,
/// [`PlanError::ZeroBootstrapIterations`] when the caller passes zero
/// iterations, [`PlanError::AmbiguousRoutePriority`] when equal-priority route
/// conditions may overlap but the live store tie order is unavailable, or a
/// route condition/action contract error when a proposed route cannot cross
/// the canonical gateway wire boundary.
pub fn replay(input: PlanInput) -> Result<PlanResult, PlanError> {
    validate(&input)?;
    let condition_caveats = replay_condition_caveats(&input.requests, &input.proposed_routes);
    let action_caveats = replay_action_caveats(&input.proposed_routes);

    // Sort routes by priority descending. Validation has already proved that
    // every enabled equal-priority pair is condition-disjoint, so the UUID
    // suffix is only a deterministic iteration order and can never select a
    // different winner. Plan fails closed instead of fabricating the live
    // store's creation-order tie break for a potentially overlapping pair.
    let mut routes = input.proposed_routes.clone();
    routes.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));
    let routes = routing::prepare_routes(routes)?;

    // Walk requests in deterministic order (by id).
    let mut requests = input.requests.clone();
    requests.sort_by_key(|r| r.id);

    // Project L1 cache hits (exact-match) under the proposed TTL. A projected
    // hit serves the response for free, so its projected cost is zeroed in the
    // cost loop — otherwise a cache-adding diff would show $0 savings.
    // (L2 semantic-hit cost-zeroing is a follow-up: it needs a per-request hit
    // set at the chosen threshold, and L2 isn't wired in the live gateway yet.)
    let cache_hit_ids = crate::cache_projection::project_l1_hit_ids(&requests, &input.config);
    let projection = project_requests(&requests, &routes, &input.pricing, &cache_hit_ids);

    let mut aggregates = aggregate(&projection);

    // Apply L1 cache projection from the proposed PlanConfig (if any TTL is set).
    // This overrides the historical cache_hit_rate echo with the projected rate
    // under the proposed TTL window — the actual answer to "would this cache
    // config have helped?"
    if input.config.l1_ttl_seconds.is_some() {
        let proj = crate::cache_projection::project_l1_hits(&requests, &input.config);
        aggregates.cache_hit_rate_projected = proj.projected_l1_hit_rate;
    }

    // Apply L2 (semantic) projection when any request in the window carries
    // an embedding. The projection module short-circuits on missing
    // configuration (TTL `None`, empty sweep, no embeddings present) — the
    // outer guard here keeps the snapshot test stable on embedding-less
    // fixtures by ensuring the new fields stay at their `Default::default()`.
    if !requests.is_empty() && requests.iter().any(|r| r.embedding.is_some()) {
        let l2 = crate::l2_projection::project_l2_hits(&requests, &input.config);
        aggregates.l2_projections = l2.per_threshold;
        aggregates.l2_poisoning_candidates = l2.poisoning_candidates;
        aggregates.l2_per_class = l2.per_class;
    }

    let confidence_intervals = compute_cis(&projection, input.seed, input.bootstrap_iterations);
    let per_route_breakdown = build_per_route(projection.per_route);

    // Carry the proposed routes through to the result so the apply path can
    // persist them. We move the *original* (unsorted) input vec and preserve
    // the caller's authored ordering for round-trip fidelity. This is a
    // partial move out of `input`; the remaining fields read below (`plan_id`,
    // `org_id`, the window bounds) are all `Copy`.
    let proposed_routes = input.proposed_routes;

    let mut caveats = build_caveats(
        requests.len(),
        aggregates.requests_unprice_able,
        projection.latency_unprojected,
        projection.would_block,
        projection.action_projection_unavailable,
        projection.batch_deferred,
        projection.batch_opportunity_usd,
        projection.batch_unpriced,
        projection.flex_applied,
        projection.flex_inapplicable,
        projection.diff_realized_count,
        projection.diff_realized_usd,
        projection.minify_estimated_count,
        projection.minify_estimated_usd,
    );
    caveats.extend(condition_caveats);
    caveats.extend(action_caveats);
    caveats.extend(wide_ci_caveats(&aggregates, &confidence_intervals));

    Ok(PlanResult {
        plan_id: input.plan_id,
        org_id: input.org_id,
        window_start: input.window_start,
        window_end: input.window_end,
        sample_size: requests.len() as u32,
        aggregates,
        confidence_intervals,
        per_route_breakdown,
        caveats,
        // Tier 3 quality scoring is opt-in and dispatched via
        // `replay_with_quality`; bare `replay()` returns `None` here so the
        // existing JSON snapshot stays byte-identical.
        quality: None,
        proposed_routes,
    })
}

/// Convenience helper that runs [`replay`] then attaches a Tier 3 quality
/// score via [`crate::quality::score_quality`]. The CLI / hosted worker
/// calls this when the org has body logging enabled and supplied a judge.
///
/// `proposed_response_for` is the caller-owned hook that re-runs the
/// proposed model for a given request id; see
/// [`crate::quality::score_quality`] for the contract.
///
/// # Errors
///
/// - Any error [`replay`] would return (validation failures).
/// - Any error [`crate::quality::score_quality`] would return — these are
///   *not* converted to [`PlanError`] because they're distinct conditions
///   (opt-in gate, budget, judge failure) the caller surfaces differently.
pub async fn replay_with_quality<F>(
    input: PlanInput,
    judge: &dyn crate::quality::JudgeProvider,
    quality_config: &crate::quality::QualityConfig,
    proposed_response_for: F,
) -> Result<PlanResult, ReplayWithQualityError>
where
    F: Fn(&Uuid) -> Option<String>,
{
    // Clone the requests slice up front so we can hand it to both the
    // sync replay and the async quality scorer without juggling ownership.
    let requests = input.requests.clone();
    let mut result = replay(input).map_err(ReplayWithQualityError::Replay)?;
    let quality =
        crate::quality::score_quality(&requests, quality_config, judge, proposed_response_for)
            .await
            .map_err(ReplayWithQualityError::Quality)?;
    result.quality = Some(quality);
    Ok(result)
}

/// Combined error envelope for [`replay_with_quality`]. Variants stay
/// distinct so callers can render appropriate UX (`PlanError` is a
/// validation/config failure; `QualityError` is a runtime / opt-in issue).
#[derive(Debug, thiserror::Error)]
pub enum ReplayWithQualityError {
    /// The deterministic replay stage failed (invalid window, etc.).
    #[error("replay: {0}")]
    Replay(#[from] crate::error::PlanError),
    /// The Tier 3 quality scoring stage failed (no opt-in, over budget,
    /// judge error, …).
    #[error("quality: {0}")]
    Quality(#[from] crate::quality::QualityError),
}

fn validate(input: &PlanInput) -> Result<(), PlanError> {
    if input.window_end <= input.window_start {
        return Err(PlanError::InvalidWindow {
            start: input.window_start.to_rfc3339(),
            end: input.window_end.to_rfc3339(),
        });
    }
    if input.bootstrap_iterations == 0 {
        return Err(PlanError::ZeroBootstrapIterations);
    }
    if let Some((first, second)) = routing::ambiguous_equal_priority_pair(&input.proposed_routes) {
        return Err(PlanError::AmbiguousRoutePriority {
            priority: first.priority,
            first_route_id: first.id,
            second_route_id: second.id,
        });
    }
    Ok(())
}

/// Per-route accumulator built during the projection pass.
struct PerRouteBucket {
    route_id: Uuid,
    route_name: String,
    matched: u32,
    baseline_cost_usd: f64,
    projected_cost_usd: f64,
}

/// All the per-request vectors plus the per-route buckets the aggregation
/// pass needs. Kept as a struct (not a tuple) so the field meanings are
/// obvious at call sites.
struct Projection {
    per_request_baseline: Vec<f64>,
    per_request_projected: Vec<f64>,
    per_request_latency: Vec<f64>,
    per_request_cache_hit: Vec<f64>,
    per_route: HashMap<Uuid, PerRouteBucket>,
    requests_rerouted: u32,
    requests_unchanged: u32,
    requests_unprice_able: u32,
    /// Rerouted requests whose target model had no latency history in the
    /// window — their latency is shown unchanged (can't be projected).
    latency_unprojected: u32,
    /// Requests a matched route's `max_cost_usd` ceiling would reject at runtime
    /// — projected unchanged (no fabricated savings) and surfaced as a caveat.
    would_block: u32,
    /// Requests projected at the target's Batch API rate because the matched
    /// route carries the `batch` action AND the target has a catalog batch
    /// rate AND that rate actually lowers the projection (heavy provider-cache
    /// traffic can be cheaper at the cache-discounted standard rate — those
    /// requests keep the standard figure and are not counted). Surfaced ONLY
    /// as a caveat string: the discount is ADVISORY today, the synchronous
    /// gateway defers it until the async Batch Lane ships.
    batch_deferred: u32,
    /// Total HYPOTHETICAL USD savings if every Batch-eligible request were
    /// migrated to the async Batch API. SEPARATE from
    /// `projected_savings_usd` which contains only synchronous-gateway-realized
    /// savings. The headline stays honest.
    batch_opportunity_usd: f64,
    /// Requests matched by a `batch` route whose target has NO catalog batch
    /// rate — projected at the standard target cost (no fabricated 0.5×) and
    /// surfaced as a caveat.
    batch_unpriced: u32,
    /// Requests projected at the served model's Flex service-tier rate via a
    /// `flex` route (COST-7). UNLIKE batch this is a REALIZED discount — the
    /// gateway applies Flex in-band — so the delta folds into projected
    /// savings. Counted only when the served model carries a catalog Flex rate
    /// AND that rate actually LOWERS the projection; a blocked/cache-hit
    /// request is excluded (mirrors `batch_deferred`).
    flex_applied: u32,
    /// Requests matched by a `flex` route whose served model has NO catalog
    /// Flex rate — projected at the standard cost (no fabricated 0.5×) and
    /// surfaced as a caveat (mirrors the gateway's `flex_not_applied:<model>`).
    flex_inapplicable: u32,
    /// Requests matched by a `diff` route that carry a measured
    /// `diff_saved_usd` — count + summed USD. ALREADY realized at runtime and
    /// reflected in each row's baseline-vs-projected delta; surfaced for
    /// per-lever ROI attribution, NEVER folded on top (double-count guard).
    diff_realized_count: u32,
    diff_realized_usd: f64,
    /// Requests matched by a `minify_json` route that carry an estimated
    /// `minify_saved_est_usd` — count + summed USD. A LABELED ESTIMATE, never
    /// folded into the projected-savings headline (mirrors the runtime
    /// contract).
    minify_estimated_count: u32,
    minify_estimated_usd: f64,
    /// Matched requests whose configured action can change dispatch/cost but
    /// lacks the retained runtime evidence required for honest projection.
    action_projection_unavailable: u32,
}

fn project_requests(
    requests: &[RequestLog],
    routes: &[routing::PreparedRoute],
    pricing: &crate::types::PricingTable,
    cache_hit_ids: &std::collections::HashSet<Uuid>,
) -> Projection {
    let cap = requests.len();
    let mut per_request_baseline = Vec::with_capacity(cap);
    let mut per_request_projected = Vec::with_capacity(cap);
    let mut per_request_latency = Vec::with_capacity(cap);
    let mut per_request_cache_hit = Vec::with_capacity(cap);
    let mut per_route: HashMap<Uuid, PerRouteBucket> = HashMap::new();
    let mut requests_rerouted: u32 = 0;
    let mut requests_unchanged: u32 = 0;
    let mut requests_unprice_able: u32 = 0;
    let mut latency_unprojected: u32 = 0;
    let mut would_block: u32 = 0;
    let mut batch_deferred: u32 = 0;
    let mut batch_opportunity_usd: f64 = 0.0;
    let mut batch_unpriced: u32 = 0;
    let mut flex_applied: u32 = 0;
    let mut flex_inapplicable: u32 = 0;
    let mut diff_realized_count: u32 = 0;
    let mut diff_realized_usd: f64 = 0.0;
    let mut minify_estimated_count: u32 = 0;
    let mut minify_estimated_usd: f64 = 0.0;
    let mut action_projection_unavailable: u32 = 0;

    // Median latency per model across the window — used to project a rerouted
    // request's latency from its TARGET model's history rather than echoing the
    // original (baseline) model's latency.
    let model_medians = model_median_latencies(requests);

    // Map each priced model to its provider, derived from the pricing-table keys
    // ("{provider}:{model}"; provider ids never contain ':'). Built from SORTED
    // keys so the first-wins choice on a duplicate model id is deterministic (the
    // replay's bit-identical contract). Used to price a cross-provider route's
    // target by the target's OWN provider rather than the request's provider.
    let model_to_provider: HashMap<&str, &str> = {
        let mut keys: Vec<&str> = pricing.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut m: HashMap<&str, &str> = HashMap::new();
        for k in keys {
            if let Some((prov, model)) = k.split_once(':') {
                m.entry(model).or_insert(prov);
            }
        }
        m
    };

    for req in requests {
        per_request_baseline.push(req.baseline_cost_usd);
        per_request_cache_hit.push(if req.cached { 1.0 } else { 0.0 });

        // A projected cache hit serves the response for free unless the matched
        // canonical action disables cache. Keep the pre-route answer separate
        // so an unavailable action projection can conservatively retain the
        // historical row instead of partially applying its modifiers.
        let projected_cache_hit = cache_hit_ids.contains(&req.id);

        let matched = routing::match_prepared_route(req, routes);
        match matched {
            Some(prepared) => {
                let route = prepared.route();
                let action = prepared.action();
                if action_projection_blocked(action) {
                    // Preserve the historical row as a whole. Applying even an
                    // independently projected cache hit here would contradict
                    // the fail-closed "counted unchanged" contract and could
                    // overstate savings for an action that changes dispatch.
                    per_request_projected.push(req.cost_usd);
                    per_request_latency.push(f64::from(req.latency_ms));
                    requests_unchanged += 1;
                    action_projection_unavailable += 1;
                    continue;
                }
                let is_cache_hit = projected_cache_hit && !action.disable_cache;
                // Resolve the effective served model ONCE, mirroring the
                // gateway's `effective_target =
                // target_model.unwrap_or_else(|| req.model)`. A modifier-only
                // route (`then.target_model == None`) keeps the caller's chosen
                // model, so the served model is the ORIGINAL request model: the
                // model-rewrite cost delta is 0 (it prices at the request's own
                // pricing entry) and only the modifier levers (flex/batch/diff/
                // minify, …) project. A `Some` target behaves exactly as before
                // (rewrite to that model), so existing routes project
                // byte-identically.
                let effective_target = action.target_model.as_deref().unwrap_or_else(|| {
                    req.requested_model.as_deref().unwrap_or(req.model.as_str())
                });
                // Prefer the same-provider key (keeps same-provider replays
                // byte-identical); else resolve the target's own provider so a
                // cross-provider route is priced correctly.
                let same_provider_key = crate::types::pricing_key(&req.provider, effective_target);
                let target_key = if pricing.contains_key(&same_provider_key) {
                    same_provider_key
                } else {
                    let target_provider = model_to_provider
                        .get(effective_target)
                        .copied()
                        .unwrap_or(req.provider.as_str());
                    crate::types::pricing_key(target_provider, effective_target)
                };
                if let Some(p) = pricing.get(&target_key) {
                    let projected = cost::project_cost(req, effective_target, p);
                    let mut projected_cost = if is_cache_hit {
                        0.0
                    } else {
                        projected.cost_usd
                    };
                    // Per-request ceiling: a projected cost over max_cost_usd would
                    // be rejected at runtime — count it unchanged (never a saving)
                    // and surface a caveat. Cache hits are served for free and are
                    // never blocked. Evaluated on the STANDARD projected cost —
                    // the runtime ceiling check prices the synchronous dispatch,
                    // never a batch discount that is not realized today.
                    let blocked = !is_cache_hit
                        && action.max_cost_usd.is_some_and(|c| projected.cost_usd > c);
                    if blocked {
                        projected_cost = req.cost_usd;
                        would_block += 1;
                    }
                    // Batch-eligibility action (research Phase 2.1): project the
                    // Batch-API discount the marker would deliver — at the
                    // target's REAL catalog batch rate, never a fabricated 0.5×
                    // — and count it for the advisory caveat (#21 over-ceiling
                    // precedent: caveat string only, no new serialized field).
                    // A blocked or cache-hit request gets no batch discount, and
                    // the counter only increments when the batch rate actually
                    // LOWERS the projection: heavy provider-cache traffic can
                    // price cheaper at the cache-discounted standard rate than
                    // at the full-prompt batch rate, in which case the standard
                    // figure stands and the request is not claimed as
                    // batch-discounted (no negative "savings", no inflated
                    // caveat count).
                    if action.batch && !is_cache_hit && !blocked {
                        match cost::project_batch_cost(req, p) {
                            Some(b) if b.cost_usd < projected_cost => {
                                // C03: the Batch discount is SEPARATED from the
                                // executable headline. The standard rate stays
                                // in `projected_cost` (the synchronous gateway
                                // bills it). The delta is tracked as a
                                // hypothetical opportunity, never folded into
                                // `projected_savings_usd`.
                                batch_opportunity_usd += projected_cost - b.cost_usd;
                                batch_deferred += 1;
                            }
                            Some(_) => {} // batch rate delivers no discount — standard figure stands
                            None => {
                                batch_unpriced += 1;
                            }
                        }
                    }
                    // Flex service-tier action (COST-7): project the REALIZED
                    // Flex discount the route would deliver — at the served
                    // model's REAL catalog Flex rate, never a fabricated 0.5×.
                    // Unlike the advisory batch lane the gateway applies Flex
                    // synchronously, so the delta folds into projected savings
                    // as a true figure. Same guards as batch (no discount on a
                    // blocked/cache-hit request; counter increments only when
                    // the flex rate actually LOWERS the projection — heavy
                    // provider-cache traffic can price cheaper at the
                    // cache-discounted standard rate). A served model with no
                    // catalog Flex rate projects nothing and is counted
                    // inapplicable (mirrors the gateway leaving an ineligible
                    // model on the standard tier).
                    if action.flex && !is_cache_hit && !blocked {
                        match cost::project_flex_cost(req, p) {
                            Some(f) if f.cost_usd < projected_cost => {
                                projected_cost = f.cost_usd;
                                flex_applied += 1;
                            }
                            Some(_) => {} // flex rate delivers no discount — standard figure stands
                            None => {
                                flex_inapplicable += 1;
                            }
                        }
                    }
                    // Per-lever ROI attribution (COST-7) for `diff` / `minify`:
                    // surface the ALREADY-realized diff savings and the
                    // ESTIMATED minify savings the matched requests carry,
                    // WITHOUT folding them into the projected cost. Diff savings
                    // are already reflected in this row's baseline-vs-projected
                    // delta (the billed-patch token counts are what
                    // `project_cost` priced), so re-folding would double-count;
                    // minify is a labeled estimate the gateway never
                    // invoice-reconciles. Gated like `batch` on the route
                    // enabling the lever and the request actually being served.
                    if action.diff && !is_cache_hit && !blocked {
                        if let Some(saved) = req.diff_saved_usd {
                            if saved > 0.0 {
                                diff_realized_count += 1;
                                diff_realized_usd += saved;
                            }
                        }
                    }
                    if action.minify_json && !is_cache_hit && !blocked {
                        if let Some(est) = req.minify_saved_est_usd {
                            if est > 0.0 {
                                minify_estimated_count += 1;
                                minify_estimated_usd += est;
                            }
                        }
                    }
                    per_request_projected.push(projected_cost);
                    // Project latency from the target model's window history;
                    // fall back to the request's own latency (and flag it) when
                    // the target model has no history to project from.
                    match model_medians.get(effective_target) {
                        Some(&med) => per_request_latency.push(med),
                        None => {
                            per_request_latency.push(f64::from(req.latency_ms));
                            latency_unprojected += 1;
                        }
                    }
                    let bucket = per_route.entry(route.id).or_insert_with(|| PerRouteBucket {
                        route_id: route.id,
                        route_name: route.name.clone(),
                        matched: 0,
                        baseline_cost_usd: 0.0,
                        projected_cost_usd: 0.0,
                    });
                    bucket.matched += 1;
                    bucket.baseline_cost_usd += req.baseline_cost_usd;
                    bucket.projected_cost_usd += projected_cost;
                    requests_rerouted += 1;
                } else {
                    // No pricing for the target model — count as unchanged.
                    // Conservative invariant: never fabricate savings.
                    per_request_projected.push(if is_cache_hit { 0.0 } else { req.cost_usd });
                    per_request_latency.push(f64::from(req.latency_ms));
                    requests_unprice_able += 1;
                }
            }
            None => {
                per_request_projected.push(if projected_cache_hit {
                    0.0
                } else {
                    req.cost_usd
                });
                per_request_latency.push(f64::from(req.latency_ms));
                requests_unchanged += 1;
            }
        }
    }

    Projection {
        per_request_baseline,
        per_request_projected,
        per_request_latency,
        per_request_cache_hit,
        per_route,
        requests_rerouted,
        requests_unchanged,
        requests_unprice_able,
        latency_unprojected,
        would_block,
        batch_deferred,
        batch_opportunity_usd,
        batch_unpriced,
        flex_applied,
        flex_inapplicable,
        diff_realized_count,
        diff_realized_usd,
        minify_estimated_count,
        minify_estimated_usd,
        action_projection_unavailable,
    }
}

/// Median latency (ms) per model across the window. Deterministic: sorts the
/// per-model latencies and takes the upper-middle element. Empty input → empty
/// map.
fn model_median_latencies(requests: &[RequestLog]) -> HashMap<&str, f64> {
    let mut by_model: HashMap<&str, Vec<u32>> = HashMap::new();
    for r in requests {
        by_model
            .entry(r.model.as_str())
            .or_default()
            .push(r.latency_ms);
    }
    by_model
        .into_iter()
        .map(|(model, mut lat)| {
            lat.sort_unstable();
            (model, f64::from(lat[lat.len() / 2]))
        })
        .collect()
}

fn aggregate(p: &Projection) -> Aggregates {
    let total_baseline: f64 = p.per_request_baseline.iter().sum();
    let total_projected: f64 = p.per_request_projected.iter().sum();
    let projected_savings = (total_baseline - total_projected).max(0.0);
    let projected_savings_pct = if total_baseline > 0.0 {
        projected_savings / total_baseline * 100.0
    } else {
        0.0
    };
    let cache_hit_rate = if p.per_request_cache_hit.is_empty() {
        0.0
    } else {
        p.per_request_cache_hit.iter().sum::<f64>() / p.per_request_cache_hit.len() as f64
    };
    let p50_latency = percentile(&p.per_request_latency, 0.50);
    let p95_latency = percentile(&p.per_request_latency, 0.95);

    Aggregates {
        total_baseline_cost_usd: total_baseline,
        total_projected_cost_usd: total_projected,
        projected_savings_usd: projected_savings,
        projected_savings_pct,
        batch_opportunity_usd: p.batch_opportunity_usd,
        cache_hit_rate_projected: cache_hit_rate,
        p50_latency_ms_projected: p50_latency,
        p95_latency_ms_projected: p95_latency,
        requests_rerouted: p.requests_rerouted,
        requests_unchanged: p.requests_unchanged,
        requests_unprice_able: p.requests_unprice_able,
        // L2 sweep + poisoning + per-class are populated downstream by `replay`
        // when the window carries embeddings; default to empty/zero here.
        l2_projections: Vec::new(),
        l2_poisoning_candidates: 0,
        l2_per_class: Vec::new(),
    }
}

fn compute_cis(p: &Projection, seed: u64, iterations: u32) -> ConfidenceIntervals {
    // Savings (USD): bootstrap the per-request savings delta, scale the
    // resampled MEAN back to a TOTAL by multiplying by the original n.
    // (Each resample has the same n as the original, so mean × n = total.)
    let n = p.per_request_baseline.len() as f64;
    let savings_per_req: Vec<f64> = p
        .per_request_baseline
        .iter()
        .zip(p.per_request_projected.iter())
        .map(|(b, pr)| (b - pr).max(0.0))
        .collect();
    let (sv_lo_mean, sv_hi_mean) =
        bootstrap::bootstrap_ci(&savings_per_req, seed, iterations, (0.025, 0.975));
    let savings_usd_95 = (sv_lo_mean * n, sv_hi_mean * n);

    // Savings pct: must bootstrap baseline + projected jointly because
    // pct = (sum_b - sum_p) / sum_b is a ratio of two sums.
    let savings_pct_95 = bootstrap_pct_savings_ci(
        &p.per_request_baseline,
        &p.per_request_projected,
        seed.wrapping_add(1),
        iterations,
    );

    // Cache hit rate: bootstrap the 0/1 hit vector — the mean of bools is
    // exactly the hit rate.
    let cache_hit_rate_95 = bootstrap::bootstrap_ci(
        &p.per_request_cache_hit,
        seed.wrapping_add(2),
        iterations,
        (0.025, 0.975),
    );

    // Latency percentile CIs: percentile-of-percentiles bootstrap — each
    // resample computes its own p50/p95, then we take the 2.5/97.5 of those.
    let p50_latency_ms_95 = bootstrap_percentile_ci(
        &p.per_request_latency,
        0.50,
        seed.wrapping_add(3),
        iterations,
    );
    let p95_latency_ms_95 = bootstrap_percentile_ci(
        &p.per_request_latency,
        0.95,
        seed.wrapping_add(4),
        iterations,
    );

    ConfidenceIntervals {
        savings_usd_95,
        savings_pct_95,
        cache_hit_rate_95,
        p50_latency_ms_95,
        p95_latency_ms_95,
    }
}

/// Bootstrap a CI on a quantile of `values`. Each iteration: resample with
/// replacement, compute the requested percentile on the resample, collect.
/// Return the 2.5/97.5 percentiles of those resampled-percentile values.
fn bootstrap_percentile_ci(values: &[f64], q: f64, seed: u64, iterations: u32) -> (f64, f64) {
    use rand::{RngExt, SeedableRng};
    use rand_chacha::ChaCha8Rng;
    if values.is_empty() || iterations == 0 {
        return (0.0, 0.0);
    }
    let n = values.len();
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut samples: Vec<f64> = Vec::with_capacity(iterations as usize);
    let mut buf: Vec<f64> = Vec::with_capacity(n);
    for _ in 0..iterations {
        buf.clear();
        for _ in 0..n {
            buf.push(values[rng.random_range(0..n)]);
        }
        samples.push(percentile(&buf, q));
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let lo_idx = (0.025 * iterations as f64) as usize;
    let hi_idx = ((0.975 * iterations as f64) as usize).min(iterations as usize - 1);
    (samples[lo_idx], samples[hi_idx])
}

fn build_per_route(buckets: HashMap<Uuid, PerRouteBucket>) -> Vec<PerRouteBreakdown> {
    let mut rows: Vec<PerRouteBreakdown> = buckets
        .into_values()
        .map(|b| PerRouteBreakdown {
            route_id: b.route_id,
            route_name: b.route_name,
            matched: b.matched,
            baseline_cost_usd: b.baseline_cost_usd,
            projected_cost_usd: b.projected_cost_usd,
            savings_usd: (b.baseline_cost_usd - b.projected_cost_usd).max(0.0),
        })
        .collect();
    // Sort by route_id for determinism — savings-desc is unstable on ties
    // and would break the snapshot test on slight float drift.
    rows.sort_by_key(|r| r.route_id);
    rows
}

fn replay_condition_caveats(requests: &[RequestLog], routes: &[ProposedRoute]) -> Vec<String> {
    let enabled = routes
        .iter()
        .filter(|route| route.enabled)
        .collect::<Vec<_>>();
    let uses_model = enabled.iter().any(|route| !route.when.model_in.is_empty());
    let uses_tokens = enabled
        .iter()
        .any(|route| route.when.input_tokens_lt.is_some() || route.when.input_tokens_gt.is_some());
    let uses_cost = enabled.iter().any(|route| {
        route.when.estimated_cost_gt.is_some() || route.when.estimated_cost_lt.is_some()
    });
    let mut unavailable = BTreeSet::new();
    for route in enabled {
        let conditions = &route.when;
        if conditions.has_images.is_some() {
            unavailable.insert("has_images");
        }
        if conditions.has_audio.is_some() {
            unavailable.insert("has_audio");
        }
        if conditions.has_documents.is_some() {
            unavailable.insert("has_documents");
        }
        if conditions.content_type.is_some() {
            unavailable.insert("content_type");
        }
        if !conditions.prompt_contains_any_of.is_empty() {
            unavailable.insert("prompt_contains_any_of");
        }
        if conditions.upstream_latency_ms_p95_gt.is_some() {
            unavailable.insert("upstream_latency_ms_p95_gt");
        }
        if conditions.not_reasoning_class {
            unavailable.insert("not_reasoning_class");
        }
    }

    let mut caveats = Vec::new();
    if uses_model {
        let missing = requests
            .iter()
            .filter(|request| request.requested_model.is_none())
            .count();
        if missing > 0 {
            caveats.push(format!(
                "{missing} request(s) lack the exact pre-routing requested_model snapshot — model_in routes fail closed for those rows; the final served model is not substituted."
            ));
        }
    }
    if uses_tokens {
        caveats.push(
            "Historical input-token route predicates use realized provider input_tokens as an APPROXIMATE proxy for the gateway's pre-dispatch estimate; boundary matches can differ."
                .to_string(),
        );
    }
    if uses_cost {
        caveats.push(
            "Historical estimated-cost route predicates use realized baseline_cost_usd as an APPROXIMATE proxy for the gateway's pre-dispatch estimate; boundary matches can differ."
                .to_string(),
        );
    }
    if !unavailable.is_empty() {
        caveats.push(format!(
            "Historical route replay has no canonical retained feature for {} — routes requiring any of those conditions fail closed and are not projected.",
            unavailable.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    caveats
}

fn action_projection_blocked(action: &tt_routing::RouteAction) -> bool {
    action.traffic_pct.is_some_and(|percent| percent != 100)
        || action.shadow_model.is_some()
        || action.auto_pause
        || action.pause_floor_pass_rate.is_some()
        || action.pause_min_verdicts.is_some()
        || action.agentic_budget.is_some()
        || action.panel.is_some()
        || action.workflow.is_some()
}

fn replay_action_caveats(routes: &[ProposedRoute]) -> Vec<String> {
    let mut blocked = BTreeSet::new();
    let mut retained_only = BTreeSet::new();
    let mut uses_approximate_cost_ceiling = false;

    for action in routes
        .iter()
        .filter(|route| route.enabled)
        .map(|route| &route.then)
    {
        if action.traffic_pct.is_some_and(|percent| percent != 100) {
            blocked.insert("traffic_pct");
        }
        if action.shadow_model.is_some() {
            blocked.insert("shadow_model");
        }
        if action.auto_pause
            || action.pause_floor_pass_rate.is_some()
            || action.pause_min_verdicts.is_some()
        {
            blocked.insert("auto_pause");
        }
        if action.agentic_budget.is_some() {
            blocked.insert("agentic_budget");
        }
        if action.panel.is_some() {
            blocked.insert("panel");
        }
        if action.workflow.is_some() {
            blocked.insert("workflow");
        }

        if !action.fallbacks.is_empty() {
            retained_only.insert("fallbacks");
        }
        if action.compress {
            retained_only.insert("compress");
        }
        if action.doc_compaction {
            retained_only.insert("doc_compaction");
        }
        if action.document_lane {
            retained_only.insert("document_lane");
        }
        if action.content_compress {
            retained_only.insert("content_compress");
        }
        if action.canonicalize_tools {
            retained_only.insert("canonicalize_tools");
        }
        if action.redact {
            retained_only.insert("redact");
        }
        if action.format_switch.is_some() {
            retained_only.insert("format_switch");
        }
        if action.diff {
            retained_only.insert("diff");
        }
        if action.minify_json {
            retained_only.insert("minify_json");
        }
        if action.reasoning_max_effort.is_some() {
            retained_only.insert("reasoning_max_effort");
        }
        if action.reasoning_budget_tokens.is_some() {
            retained_only.insert("reasoning_budget_tokens");
        }
        uses_approximate_cost_ceiling |= action.max_cost_usd.is_some();
    }

    let mut caveats = Vec::new();
    if !blocked.is_empty() {
        caveats.push(format!(
            "Historical action replay lacks canonical runtime evidence for {} — matched routes carrying any of those configured actions fail cost/latency projection closed and are counted unchanged.",
            blocked.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if !retained_only.is_empty() {
        caveats.push(format!(
            "Configured action fields {} round-trip to the gateway but their incremental runtime effects are not re-executed from condensed request logs; target-model projection excludes those effects.",
            retained_only.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if uses_approximate_cost_ceiling {
        caveats.push(
            "Historical max_cost_usd admission uses target cost reconstructed from realized token counts as an APPROXIMATE proxy for the live pre-dispatch estimate; boundary outcomes can differ."
                .to_string(),
        );
    }
    caveats
}

#[allow(clippy::too_many_arguments)]
fn build_caveats(
    sample_size: usize,
    requests_unprice_able: u32,
    latency_unprojected: u32,
    would_block: u32,
    action_projection_unavailable: u32,
    batch_deferred: u32,
    batch_opportunity_usd: f64,
    batch_unpriced: u32,
    flex_applied: u32,
    flex_inapplicable: u32,
    diff_realized_count: u32,
    diff_realized_usd: f64,
    minify_estimated_count: u32,
    minify_estimated_usd: f64,
) -> Vec<String> {
    let mut caveats = Vec::new();
    if sample_size < 1000 {
        caveats.push(format!(
            "Small sample size ({sample_size} requests) — confidence intervals are wide."
        ));
    }
    if requests_unprice_able > 0 {
        caveats.push(format!(
            "{requests_unprice_able} request(s) routed to a target model with no pricing entry — counted as unchanged."
        ));
    }
    if latency_unprojected > 0 {
        caveats.push(format!(
            "{latency_unprojected} rerouted request(s) had no latency history for the target model — their latency is shown unchanged, not projected."
        ));
    }
    if would_block > 0 {
        caveats.push(format!(
            "{would_block} request(s) would be rejected by a max_cost_usd ceiling — counted unchanged, not as savings."
        ));
    }
    if action_projection_unavailable > 0 {
        caveats.push(format!(
            "{action_projection_unavailable} request(s) matched a route whose configured dispatch action cannot be reconstructed from retained runtime evidence — counted unchanged, not as savings."
        ));
    }
    if batch_deferred > 0 {
        caveats.push(format!(
            "{batch_deferred} request(s) carried a batch-eligibility route (${batch_opportunity_usd:.4} hypothetical batch-API savings, reported SEPARATELY from the executable savings above). The synchronous gateway does not realize this discount; it requires migrating to the async Batch API. Historical rows carry no streamed/interactive marker, so this count can include traffic the runtime gate would clear as batch-ineligible."
        ));
    }
    if batch_unpriced > 0 {
        caveats.push(format!(
            "{batch_unpriced} request(s) matched a batch-eligibility route whose target has no catalog batch rate — no batch discount projected."
        ));
    }
    if flex_applied > 0 {
        caveats.push(format!(
            "{flex_applied} request(s) projected at the served model's Flex service-tier rate via a flex route — OpenAI's Flex tier bills synchronous traffic at ~50% of standard and the gateway applies it in-band, so this is a REALIZED discount (unlike the advisory Batch Lane)."
        ));
    }
    if flex_inapplicable > 0 {
        caveats.push(format!(
            "{flex_inapplicable} request(s) matched a flex route whose served model has no Flex service-tier rate — no flex discount projected (an ineligible model stays on the standard tier, as the gateway does at runtime)."
        ));
    }
    if diff_realized_count > 0 {
        caveats.push(format!(
            "{diff_realized_count} request(s) matched a diff route and carry ${diff_realized_usd:.6} in measured output-diff savings (reconstructed-artifact minus billed-patch tokens). REALIZED at runtime and already reflected in the baseline-vs-projected delta — shown for per-lever attribution, not added on top."
        ));
    }
    if minify_estimated_count > 0 {
        caveats.push(format!(
            "{minify_estimated_count} request(s) matched a minify-JSON route with ${minify_estimated_usd:.6} in ESTIMATED whitespace savings (the gateway's pretty-vs-emitted re-tokenize estimate). Labeled estimate — never invoice-reconciled and NOT folded into the projected-savings headline."
        ));
    }
    caveats
}

/// Relative CI width > 30% means the projection is too uncertain to act on.
/// Called from `replay()` after CIs are computed so the caveat reflects the
/// actual bootstrap result rather than just the sample size.
pub(crate) fn wide_ci_caveats(aggregates: &Aggregates, cis: &ConfidenceIntervals) -> Vec<String> {
    let mut out = Vec::new();
    let rel_width = |lo: f64, hi: f64, center: f64| -> Option<f64> {
        if center.abs() < f64::EPSILON {
            return None;
        }
        Some((hi - lo).abs() / center.abs())
    };
    if let Some(w) = rel_width(
        cis.savings_usd_95.0,
        cis.savings_usd_95.1,
        aggregates.projected_savings_usd,
    ) {
        if w > 0.30 {
            out.push(format!(
                "Savings CI is wide: ±{:.0}% relative width. Treat the headline savings number as a rough estimate; consider scanning a larger window.",
                w * 100.0
            ));
        }
    }
    if let Some(w) = rel_width(
        cis.p50_latency_ms_95.0,
        cis.p50_latency_ms_95.1,
        aggregates.p50_latency_ms_projected,
    ) {
        if w > 0.30 {
            out.push(format!(
                "p50 latency CI is wide: ±{:.0}% relative width.",
                w * 100.0
            ));
        }
    }
    out
}

fn percentile(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = ((q * (v.len() as f64 - 1.0)).round() as usize).min(v.len() - 1);
    v[idx]
}

/// Bootstrap the percentage-savings CI by jointly resampling baseline and
/// projected costs. Distinct from `bootstrap_ci` because we need the
/// ratio of two sums, not the mean of a single sample.
fn bootstrap_pct_savings_ci(
    baseline: &[f64],
    projected: &[f64],
    seed: u64,
    iterations: u32,
) -> (f64, f64) {
    use rand::RngExt;
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;

    let n = baseline.len();
    if n == 0 || iterations == 0 || n != projected.len() {
        return (0.0, 0.0);
    }
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut pct_samples: Vec<f64> = Vec::with_capacity(iterations as usize);
    for _ in 0..iterations {
        let mut b_sum = 0.0;
        let mut p_sum = 0.0;
        for _ in 0..n {
            let idx = rng.random_range(0..n);
            b_sum += baseline[idx];
            p_sum += projected[idx];
        }
        let pct: f64 = if b_sum > 0.0 {
            (b_sum - p_sum) / b_sum * 100.0
        } else {
            0.0
        };
        pct_samples.push(pct.max(0.0));
    }
    pct_samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let iter_f = iterations as f64;
    let lo_idx = ((0.025 * iter_f) as usize).min(pct_samples.len() - 1);
    let hi_idx = ((0.975 * iter_f) as usize).min(pct_samples.len() - 1);
    (pct_samples[lo_idx], pct_samples[hi_idx])
}
