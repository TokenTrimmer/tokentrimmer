use anyhow::Context;
use std::sync::Arc;
use tt_core::{settled_volume::SettledVolume, AppState, PostgresBudgetReservationStore};

/// Configure independent USD reservations and optional *settled* usage guards.
/// Do not silently start in process-only mode when the operator requires shared volume.
pub(crate) async fn configure(
    mut state: AppState,
    pool: Option<&sqlx::PgPool>,
) -> anyhow::Result<AppState> {
    match std::env::var("TT_EXPERIMENTAL_SETTLED_VOLUME") {
        Err(std::env::VarError::NotPresent) => {}
        Ok(v) if v == "0" => {}
        Ok(v) if v == "1" => {
            let pool = pool.context("shared request volume requires a hosted database")?;
            state.settled_volume = Some(
                SettledVolume::connect(pool.clone())
                    .await
                    .context("validate experimental shared volume schema")?,
            );
            tracing::info!(
                "shared settled request limits enabled; not a reservation or an invoice ceiling"
            );
        }
        _ => anyhow::bail!("TT_EXPERIMENTAL_SETTLED_VOLUME must be 0 or 1"),
    }
    if let Some(pool) = pool {
        match PostgresBudgetReservationStore::detect(pool.clone())
            .await
            .context("detect durable budget reservation schema")?
        {
            Some(store) => {
                state = state.with_budget_reservation_store(Arc::new(store));
                tracing::info!(
                    "durable cross-replica USD budget reservations enabled for capped callers"
                );
            }
            None => tracing::warn!(
                "cloud budget-cap tables are absent; durable USD reservations are disabled"
            ),
        }
    }
    Ok(state)
}
