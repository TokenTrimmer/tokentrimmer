use super::AppState;
use crate::budget::{BudgetDecision, SpendSink};
use uuid::Uuid;

impl AppState {
    /// The same local enforcer that the auth pre-flight reads.
    pub fn spend_sink(&self) -> SpendSink {
        if self.tier_resolver.is_some() {
            SpendSink::Dynamic(self.dynamic_budget.clone())
        } else if let Some(b) = self.budget.as_ref() {
            SpendSink::Global(b.clone())
        } else {
            SpendSink::None
        }
    }

    /// A fresh shared decision can only tighten an existing local decision.
    pub(crate) async fn check_shared_volume(
        &self,
        org: Uuid,
        key: Option<Uuid>,
        local: BudgetDecision,
    ) -> Result<BudgetDecision, sqlx::Error> {
        if let Some(guard) = &self.settled_volume {
            if matches!(local, BudgetDecision::Allow { .. }) {
                if let Some(denied) = guard.check(org, key).await? {
                    return Ok(denied);
                }
            }
        }
        Ok(local)
    }
}
