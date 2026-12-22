# Active session handoff

_Written at 2026-12-21T22:32:26Z by session `20261221-39083` on branch `review/trust-and-activation-2026-12` (@ ffb7738e)._

## Status: Local scan review export, native archive smoke, BYOK modeling and opt-in settled-volume checks implemented. No release or launch approval.

Active task: `review-trust-and-activation`

## What happened this session

- Tracked source diff at handoff: 14 files changed, 128 insertions(+), 72 deletions(-). Also include the new modules and scripts below in review.
- Files touched:
- `.claude/CONTEXT_MAP.md`
- `.github/workflows/release-inspect-bin.yml`
- `COMPATIBILITY.md`
- `GETTING_STARTED.md`
- `README.md`
- `crates/cli/src/main.rs`
- `crates/core/src/lib.rs`
- `crates/core/src/middleware/auth.rs`
- `crates/core/src/state.rs`
- `crates/inspect-cli/src/lib.rs`
- `crates/inspect-cli/src/main.rs`
- `crates/inspect-cli/src/pricing.rs`
- `crates/providers/openrouter/src/lib.rs`
- `docs/tt-proxy-usage.md`
- `crates/cli/src/gateway_budgets.rs`
- `crates/core/src/middleware/auth/tests/settled_volume.rs`
- `crates/core/src/settled_volume.rs`
- `crates/core/src/state/budgets.rs`
- `crates/inspect-cli/src/review.rs`
- `scripts/check-inspect-archive.sh`
- `scripts/settled-volume.sql`

## Next session should

Review the three local working trees against PROJECT_REVIEW_IMPLEMENTATION_2026-12-21.md. Keep settled volume off pending reservation, backfill and recovery review. Test the final signed native archives before release.

## Recent audit trail

```
    2026-09-15T00:33:57Z  session=20260915-19545  branch=main  head=c1f69a0  task="c05-d2-numeric-money-migration"  status="C05 stage 2 / D2 landed: migration 0053 migrates the six durable reservation money columns to NUMERIC(12,6) with ROUND backfill, preserved checks, restored DEFAULT 0; budget_reservation decodes via ::float8; a migrations guard test prevents float reintroduction. The DB-gated test caught a real dropped-default defect during development. Merged public #451 c1f69a0; pins advanced (cloud #651, web #75). Verified: public tt-core lib 1,132/0 + DB-gated budget suites, cloud 1,954/0 against the migrated schema, web 231. No deployment or launch approval."  diff=""
    2026-09-15T00:55:51Z  session=20260915-36271  branch=main  head=fb60e78  task="c05-d4-signed-money"  status="C05 D4 consolidation: added tt-shared SignedMoneyMicros (i64 micro-USD, biased constructors + from_usd_round + positive_magnitude) (public #452) and moved Cloud showback off its local (usd*1e6).round() onto it (Cloud #652), so the signed-money conversion rule lives in one place; a non-finite value now fails closed. Pins advanced (cloud #652, web #76). Verified: tt-shared 175/0, cloud tt-api 1,199/0, web 231, immutable-pin check. No deployment or launch approval."  diff=""
    2026-09-15T01:27:07Z  session=20260915-60609  branch=main  head=ecafa22  task="c05-d4-complete"  status="C05 D4 completed: the last production micros copy (run_receipt_savings) now delegates to tt-shared SignedMoneyMicros; all three Cloud receipt/showback conversions share one rule. Confirmed the existing --features pdf cross-surface population-parity test (digest/PDF/run-receipt/monthly-report) still passes after the D2 NUMERIC money migration. Merged Cloud #653. Verified: cloud tt-api run_receipt 10/0 and the parity test 1/0. No deployment or launch approval."  diff=""
    2026-09-15T01:31:38Z  session=20260915-65354  branch=main  head=eb036bf  task="data-retention-disclosure"  status="Closed a customer-facing honesty gap: the /data retention schedule omitted the value-free decision-trace ledger (90d, migration 0130) and the opt-in body capture (1-30d per-row); both now disclosed with a source contract pinning the schedule to the code. Merged Cloud #654. Verified: Dashboard 3,262/89, typecheck 0/0/0, build budgets. No deployment or launch approval."  diff=""
    2026-09-15T02:33:32Z  session=20260915-77258  branch=main  head=152db40  task="honesty-and-observability-fixes"  status="Two honesty/observability fixes: the /data retention schedule now discloses the decision-trace ledger (90d) and opt-in body capture (1-30d) with a source contract pinning schedule to code (Cloud #654); the retention sweep log now emits the trace/activation/funnel deletion counts it was hiding (Cloud #655). Verified on a FRESH disposable DB: tt-api lib 1,232/0, retention 9/0, route_decision_trace 4/0, dashboard 3,262/89. No deployment or launch approval."  diff=""
```

## Open decisions parked

(none — update if a decision was deferred)
