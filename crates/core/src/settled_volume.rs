//! Optional PostgreSQL pre-flight for *settled* request volume. Counters track
//! the same request_logs population as billing, not in-flight reservations.
//! Never add the process counter to this read: that would double count.
use crate::budget::{tier_budget_limits, BudgetDecision};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct SettledVolume(PgPool);

#[derive(sqlx::FromRow)]
struct Snapshot {
    enabled: bool,
    is_internal: bool,
    tier: String,
    status: String,
    org_cap: Option<i32>,
    key_cap: Option<i32>,
    served: i64,
    billable: i64,
    key_billable: i64,
}

// One primary snapshot, including overrides. Missing org, broken schema or a
// disabled trigger are not equivalent to zero usage. No cached volume reads.
const SNAPSHOT: &str = "
WITH clock AS (SELECT date_trunc('month', statement_timestamp() AT TIME ZONE 'UTC')::date AS month)
SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_trigger
               WHERE tgrelid = 'public.request_logs'::regclass
               AND tgname = 'tt_settled_volume_v1' AND tgenabled IN ('O', 'A')
               AND tgfoid = 'public.tt_settled_volume_v1()'::regprocedure) AS enabled,
       o.is_internal, COALESCE(s.tier, 'free') AS tier, COALESCE(s.status, '') AS status,
       oc.monthly_request_cap AS org_cap, kc.monthly_request_cap AS key_cap,
       COALESCE(v.served, 0) AS served, COALESCE(v.billable, 0) AS billable,
       COALESCE(k.billable, 0) AS key_billable
FROM public.orgs o CROSS JOIN clock
LEFT JOIN public.subscriptions s ON s.org_id = o.id
LEFT JOIN public.org_budget_caps oc ON oc.org_id = o.id
LEFT JOIN public.api_key_budget_caps kc ON kc.org_id = o.id AND kc.api_key_id = $2
LEFT JOIN public.gateway_settled_volume v ON v.org_id = o.id AND v.utc_month = clock.month AND v.api_key_id IS NULL
LEFT JOIN public.gateway_settled_volume k ON k.org_id = o.id AND k.utc_month = clock.month AND k.api_key_id = $2
WHERE o.id = $1";

impl SettledVolume {
    /// Opt-in only. Never create billing-adjacent database objects at boot.
    pub async fn connect(pool: PgPool) -> Result<Self, sqlx::Error> {
        // Parse the actual query even on an empty database, then check trigger
        // state independently of whether any tenant has signed up yet.
        sqlx::query_as::<_, Snapshot>(SNAPSHOT)
            .bind(Uuid::nil())
            .bind(Option::<Uuid>::None)
            .fetch_optional(&pool)
            .await?;
        let enabled: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_trigger
             WHERE tgrelid = 'public.request_logs'::regclass AND tgname = 'tt_settled_volume_v1'
             AND tgfoid = 'public.tt_settled_volume_v1()'::regprocedure AND tgenabled IN ('O', 'A'))",
        )
        .fetch_one(&pool)
        .await?;
        if !enabled {
            return Err(sqlx::Error::Protocol(
                "shared volume trigger unavailable".into(),
            ));
        }
        Ok(Self(pool))
    }

    pub(crate) async fn check(
        &self,
        org: Uuid,
        key: Option<Uuid>,
    ) -> Result<Option<BudgetDecision>, sqlx::Error> {
        let s = sqlx::query_as::<_, Snapshot>(SNAPSHOT)
            .bind(org)
            .bind(key.filter(|id| !id.is_nil()))
            .fetch_one(&self.0)
            .await?;
        if !s.enabled || s.key_billable > s.billable {
            return Err(sqlx::Error::Protocol(
                "inconsistent shared request counts".into(),
            ));
        }
        if s.key_cap
            .is_some_and(|cap| s.key_billable >= i64::from(cap))
        {
            return Ok(Some(BudgetDecision::DenyKeyRequests));
        }
        if s.is_internal {
            return Ok(None);
        }
        let limits = tier_budget_limits(&s.tier, &s.status);
        if s.org_cap.is_some_and(|cap| s.billable >= i64::from(cap))
            || limits
                .monthly_request_cap
                .is_some_and(|cap| s.billable >= i64::from(cap))
        {
            return Ok(Some(BudgetDecision::DenyMonthlyRequests));
        }
        Ok(limits
            .monthly_served_cap
            .filter(|cap| s.served >= i64::from(*cap))
            .map(|_| BudgetDecision::DenyServed))
    }
}
