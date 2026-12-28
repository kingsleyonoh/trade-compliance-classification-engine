use std::time::Duration;

use serde::Serialize;
use sqlx::PgPool;
use tokio::{sync::watch, task::JoinHandle, time::MissedTickBehavior};

use super::outbox::{
    claim_due_events, mark_dead_lettered, mark_delivered, mark_skipped, schedule_retry,
    OutboxTarget, StoredOutboxEvent,
};
use crate::integrations::{
    client::{EcosystemConfig, IntegrationError},
    notification_hub::{NotificationEvent, NotificationHubClient},
    workflow::WorkflowEngineClient,
};

#[derive(Debug, Clone)]
pub struct OutboxWorkerConfig {
    pub worker_id: String,
    pub batch_limit: i64,
    pub lease_for: Duration,
    pub interval: Duration,
    pub base_retry_delay_secs: i64,
    pub max_retry_delay_secs: i64,
}

impl Default for OutboxWorkerConfig {
    fn default() -> Self {
        Self {
            worker_id: "local-outbox-worker".to_owned(),
            batch_limit: 25,
            lease_for: Duration::from_secs(30),
            interval: Duration::from_secs(1),
            base_retry_delay_secs: 2,
            max_retry_delay_secs: 60,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct OutboxDispatchReport {
    pub claimed: usize,
    pub delivered: usize,
    pub skipped: usize,
    pub retried: usize,
    pub dead_lettered: usize,
}

pub fn spawn_outbox_worker_loop(
    pool: PgPool,
    config: OutboxWorkerConfig,
    ecosystem: EcosystemConfig,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(config.interval.max(Duration::from_millis(50)));
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => {
                    tracing::info!(worker_id = %config.worker_id, "outbox worker shutting down cleanly");
                    break;
                }
                _ = interval.tick() => {
                    run_outbox_tick(&pool, &config, &ecosystem).await;
                }
            }
        }
    })
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    let _ = shutdown_rx.wait_for(|shutting_down| *shutting_down).await;
}

async fn run_outbox_tick(pool: &PgPool, config: &OutboxWorkerConfig, ecosystem: &EcosystemConfig) {
    match dispatch_due_events(pool, config, ecosystem).await {
        Ok(report) if report.claimed > 0 => {
            tracing::info!(
                worker_id = %config.worker_id,
                claimed = report.claimed,
                delivered = report.delivered,
                skipped = report.skipped,
                retried = report.retried,
                dead_lettered = report.dead_lettered,
                "processed due outbox events"
            );
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(error = ?error, worker_id = %config.worker_id, "outbox worker tick failed");
        }
    }
}

pub async fn dispatch_due_events(
    pool: &PgPool,
    config: &OutboxWorkerConfig,
    ecosystem: &EcosystemConfig,
) -> Result<OutboxDispatchReport, sqlx::Error> {
    let due = claim_due_events(
        pool,
        &config.worker_id,
        config.batch_limit,
        config.lease_for,
    )
    .await?;
    let mut report = OutboxDispatchReport {
        claimed: due.len(),
        ..OutboxDispatchReport::default()
    };
    if due.is_empty() {
        return Ok(report);
    }
    let hub_client = build_hub_client(ecosystem);
    let workflow_client = build_workflow_client(ecosystem);
    for event in due {
        let outcome = dispatch_single(&event, &hub_client, &workflow_client).await;
        apply_outcome(pool, config, &event, outcome, &mut report).await?;
    }
    Ok(report)
}

fn build_hub_client(
    ecosystem: &EcosystemConfig,
) -> Result<NotificationHubClient, IntegrationError> {
    NotificationHubClient::with_timeouts(
        ecosystem.notification_hub.clone(),
        ecosystem.connect_timeout,
        ecosystem.request_timeout,
    )
}

fn build_workflow_client(
    ecosystem: &EcosystemConfig,
) -> Result<WorkflowEngineClient, IntegrationError> {
    WorkflowEngineClient::with_timeouts(
        ecosystem.workflow_engine.clone(),
        ecosystem.connect_timeout,
        ecosystem.request_timeout,
    )
}

async fn dispatch_single(
    event: &StoredOutboxEvent,
    hub_client: &Result<NotificationHubClient, IntegrationError>,
    workflow_client: &Result<WorkflowEngineClient, IntegrationError>,
) -> Result<(), IntegrationError> {
    match event.target {
        OutboxTarget::NotificationHub => {
            let client = hub_client.as_ref().map_err(Clone::clone)?;
            let notification = NotificationEvent {
                tenant_id: event.tenant_id,
                event_type: event.event_type.clone(),
                payload: event.payload.clone(),
            };
            client.send_event(event.id, &notification).await.map(|_| ())
        }
        OutboxTarget::WorkflowEngine => {
            let client = workflow_client.as_ref().map_err(Clone::clone)?;
            let run_id = event.aggregate_id.unwrap_or(event.id);
            client
                .trigger_high_risk_review(event.tenant_id, run_id, event.payload.clone())
                .await
                .map(|_| ())
        }
    }
}

async fn apply_outcome(
    pool: &PgPool,
    config: &OutboxWorkerConfig,
    event: &StoredOutboxEvent,
    outcome: Result<(), IntegrationError>,
    report: &mut OutboxDispatchReport,
) -> Result<(), sqlx::Error> {
    match outcome {
        Ok(()) => {
            mark_delivered(pool, event.id).await?;
            report.delivered += 1;
        }
        Err(error) if error.is_disabled() => {
            mark_skipped(pool, event.id, &error.reason_code()).await?;
            report.skipped += 1;
        }
        Err(error) if error.is_retryable() && event.attempts < event.max_attempts => {
            let backoff = compute_backoff_secs(config, event.attempts);
            schedule_retry(pool, event.id, backoff, &error.to_string()).await?;
            report.retried += 1;
        }
        Err(error) => {
            mark_dead_lettered(pool, event.id, &error.to_string()).await?;
            report.dead_lettered += 1;
        }
    }
    Ok(())
}

fn compute_backoff_secs(config: &OutboxWorkerConfig, attempts: i32) -> i64 {
    let shift = attempts.saturating_sub(1).clamp(0, 10) as u32;
    let base = config.base_retry_delay_secs.max(1);
    let max_delay = config.max_retry_delay_secs.max(base);
    base.saturating_mul(1_i64 << shift).min(max_delay)
}
