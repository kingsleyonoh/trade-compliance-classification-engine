use super::outbox::{OutboxTarget, StoredOutboxEvent};
use crate::integrations::{
    client::{EcosystemConfig, IntegrationError},
    notification_hub::{NotificationEvent, NotificationHubClient},
    workflow::WorkflowEngineClient,
};

pub struct OutboxClients {
    hub: Result<NotificationHubClient, IntegrationError>,
    workflow: Result<WorkflowEngineClient, IntegrationError>,
}

impl OutboxClients {
    pub fn from_ecosystem(ecosystem: &EcosystemConfig) -> Self {
        Self {
            hub: build_hub_client(ecosystem),
            workflow: build_workflow_client(ecosystem),
        }
    }

    pub async fn dispatch(&self, event: &StoredOutboxEvent) -> Result<(), IntegrationError> {
        match event.target {
            OutboxTarget::NotificationHub => {
                let client = self.hub.as_ref().map_err(Clone::clone)?;
                let notification = NotificationEvent {
                    tenant_id: event.tenant_id,
                    event_type: event.event_type.clone(),
                    payload: event.payload.clone(),
                };
                client.send_event(event.id, &notification).await.map(|_| ())
            }
            OutboxTarget::WorkflowEngine => {
                let client = self.workflow.as_ref().map_err(Clone::clone)?;
                let run_id = event.aggregate_id.unwrap_or(event.id);
                client
                    .trigger_high_risk_review(event.tenant_id, run_id, event.payload.clone())
                    .await
                    .map(|_| ())
            }
        }
    }
}

fn build_hub_client(
    ecosystem: &EcosystemConfig,
) -> Result<NotificationHubClient, IntegrationError> {
    if !ecosystem.notification_hub.enabled {
        return Err(IntegrationError::Disabled {
            adapter: "notification_hub",
        });
    }
    NotificationHubClient::with_timeouts(
        ecosystem.notification_hub.clone(),
        ecosystem.connect_timeout,
        ecosystem.request_timeout,
    )
}

fn build_workflow_client(
    ecosystem: &EcosystemConfig,
) -> Result<WorkflowEngineClient, IntegrationError> {
    if !ecosystem.workflow_engine.enabled {
        return Err(IntegrationError::Disabled {
            adapter: "workflow_engine",
        });
    }
    WorkflowEngineClient::with_timeouts(
        ecosystem.workflow_engine.clone(),
        ecosystem.connect_timeout,
        ecosystem.request_timeout,
    )
}
