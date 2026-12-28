use serde_json::json;
use uuid::Uuid;

use crate::{
    config::WorkflowEngineConfig,
    integrations::workflow::{trigger_high_risk_review, WorkflowTrigger},
};

pub async fn trigger_manual_high_risk_review(
    config: &WorkflowEngineConfig,
    tenant_id: Uuid,
    classification_run_id: Uuid,
) -> WorkflowTrigger {
    trigger_high_risk_review(
        config,
        tenant_id,
        classification_run_id,
        json!({"source": "manual_review_escalation"}),
    )
    .await
}
