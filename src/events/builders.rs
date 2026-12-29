use serde_json::json;
use uuid::Uuid;

use super::outbox::NewOutboxEvent;

pub fn classification_outcome_events(
    tenant_id: Uuid,
    run_id: Uuid,
    product_id: Uuid,
    status: &str,
    selected_code: Option<&str>,
    risk_band: &str,
    failure_reason: Option<&str>,
) -> Vec<NewOutboxEvent> {
    let event_type = match status {
        "needs_review" => "classification.needs_review",
        "blocked" => "classification.blocked",
        _ => "classification.completed",
    };
    let payload = json!({
        "classification_run_id": run_id,
        "product_id": product_id,
        "status": status,
        "selected_code": selected_code,
        "risk_band": risk_band,
        "failure_reason": failure_reason
    });
    let mut events = vec![NewOutboxEvent::notification(
        tenant_id,
        event_type,
        Some(run_id),
        payload.clone(),
    )];
    if risk_band == "high" || status == "blocked" {
        events.push(NewOutboxEvent::workflow(
            tenant_id,
            "workflow.high_risk_review",
            run_id,
            payload,
        ));
    }
    events
}
