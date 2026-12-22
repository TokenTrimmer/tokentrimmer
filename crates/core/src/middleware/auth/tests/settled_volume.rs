use super::{build_router, live_bearer, seed_key, state_with_store, CountingKeyStore};
use crate::settled_volume::SettledVolume;
use axum::{http::StatusCode, Router};
use sqlx::PgPool;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

const TOKEN: &str = "tt_live_scoped_fixture";

async fn replica(pool: &PgPool, keys: Arc<CountingKeyStore>) -> Router {
    let mut state = state_with_store(keys);
    state.settled_volume = Some(SettledVolume::connect(pool.clone()).await.unwrap());
    build_router(state)
}

async fn admission(router: &Router, expected: StatusCode, kind: &str) {
    let response = router.clone().oneshot(live_bearer(TOKEN)).await.unwrap();
    assert_eq!(response.status(), expected);
    if !kind.is_empty() {
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"]["type"], kind);
    }
}

async fn settle(pool: &PgPool, org: Uuid, key: Uuid, cached: bool, id: i32, count: i32) {
    sqlx::query(
        "INSERT INTO public.request_logs SELECT gs,$1,$2,now(),$3
                 FROM generate_series($4::int,$4::int+$5::int-1) gs ON CONFLICT DO NOTHING",
    )
    .bind(org)
    .bind(key)
    .bind(cached)
    .bind(id)
    .bind(count)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires a fresh, disposable SETTLED_VOLUME_TEST_DATABASE_URL"]
async fn committed_volume_follows_both_replicas_through_restart_and_trigger_failure() {
    let url = std::env::var("SETTLED_VOLUME_TEST_DATABASE_URL").unwrap();
    let a = PgPool::connect(&url).await.unwrap();
    let b = PgPool::connect(&url).await.unwrap();
    // Exact columns used by the guard; refuse any pre-existing public schema.
    let empty: bool =
        sqlx::query_scalar("SELECT NOT EXISTS(SELECT FROM pg_tables WHERE schemaname='public')")
            .fetch_one(&a)
            .await
            .unwrap();
    assert!(empty, "empty disposable test DB only");
    sqlx::raw_sql("CREATE TABLE public.orgs(id uuid PRIMARY KEY, is_internal boolean NOT NULL DEFAULT false);
        CREATE TABLE public.subscriptions(org_id uuid PRIMARY KEY, tier text, status text);
        CREATE TABLE public.org_budget_caps(org_id uuid PRIMARY KEY, monthly_request_cap integer);
        CREATE TABLE public.api_key_budget_caps(org_id uuid, api_key_id uuid, monthly_request_cap integer);
        CREATE TABLE public.request_logs(id int PRIMARY KEY,org_id uuid NOT NULL,api_key_id uuid NOT NULL,ts timestamptz NOT NULL,cached boolean NOT NULL);")
        .execute(&a).await.unwrap();
    assert!(SettledVolume::connect(a.clone()).await.is_err());
    let org = Uuid::new_v4();
    let keys = CountingKeyStore::new();
    let key = seed_key(&keys, org, TOKEN).await.id;
    let sibling = Uuid::new_v4();
    sqlx::query("INSERT INTO orgs(id) VALUES ($1)")
        .bind(org)
        .execute(&a)
        .await
        .unwrap();
    // Mid-month installation must include prior completed usage exactly once.
    settle(&a, org, key, false, 1, 1).await;
    sqlx::raw_sql(include_str!("../../../../../../scripts/settled-volume.sql"))
        .execute(&a)
        .await
        .unwrap();
    let first = replica(&a, keys.clone()).await;
    let second = replica(&b, keys.clone()).await;
    sqlx::query("INSERT INTO api_key_budget_caps VALUES ($1,$2,2)")
        .bind(org)
        .bind(key)
        .execute(&a)
        .await
        .unwrap();
    settle(&a, org, key, false, 1, 1).await; // duplicate
    settle(&a, org, key, true, 2, 1).await;
    settle(&b, org, sibling, false, 3, 1).await;
    sqlx::query("INSERT INTO request_logs VALUES (-1,$1,$2,date_trunc('month',now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' - interval '1 second',false)")
        .bind(org).bind(key).execute(&b).await.unwrap();
    let mut tx = a.begin().await.unwrap();
    sqlx::query("INSERT INTO request_logs VALUES (-2,$1,$2,now(),false)")
        .bind(org)
        .bind(key)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    admission(&second, StatusCode::OK, "").await;
    settle(&a, org, key, false, 4, 1).await;
    admission(&second, StatusCode::TOO_MANY_REQUESTS, "key_quota_exceeded").await;
    sqlx::query("DELETE FROM api_key_budget_caps WHERE org_id=$1")
        .bind(org)
        .execute(&b)
        .await
        .unwrap();
    sqlx::query("INSERT INTO org_budget_caps VALUES ($1,3)")
        .bind(org)
        .execute(&b)
        .await
        .unwrap();
    admission(
        &first,
        StatusCode::TOO_MANY_REQUESTS,
        "monthly_quota_exceeded",
    )
    .await;
    sqlx::query("DELETE FROM org_budget_caps WHERE org_id=$1")
        .bind(org)
        .execute(&a)
        .await
        .unwrap();
    // Distinct writers racing an aggregate row must not lose increments.
    tokio::join!(
        settle(&a, org, key, true, 5, 124_998),
        settle(&b, org, sibling, true, 125_003, 124_997)
    );
    admission(&second, StatusCode::OK, "").await;
    settle(&b, org, key, true, 250_000, 1).await;
    admission(
        &first,
        StatusCode::TOO_MANY_REQUESTS,
        "served_quota_exceeded",
    )
    .await;
    a.close().await;
    let c = PgPool::connect(&url).await.unwrap();
    let restarted = replica(&c, keys).await;
    admission(
        &restarted,
        StatusCode::TOO_MANY_REQUESTS,
        "served_quota_exceeded",
    )
    .await;
    // A paid upgrade changes capacity, not the accumulated population.
    sqlx::query("INSERT INTO subscriptions VALUES ($1,'pro','active')")
        .bind(org)
        .execute(&b)
        .await
        .unwrap();
    admission(&restarted, StatusCode::OK, "").await;
    sqlx::query("ALTER TABLE request_logs DISABLE TRIGGER tt_settled_volume_v1")
        .execute(&b)
        .await
        .unwrap();
    admission(
        &restarted,
        StatusCode::SERVICE_UNAVAILABLE,
        "request_quota_unavailable",
    )
    .await;
    assert!(SettledVolume::connect(b.clone()).await.is_err());
    sqlx::query("DELETE FROM orgs WHERE id=$1")
        .bind(org)
        .execute(&b)
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM gateway_settled_volume")
        .fetch_one(&c)
        .await
        .unwrap();
    assert_eq!(left, 0);
}
