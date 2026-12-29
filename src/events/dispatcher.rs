use std::time::Duration;

use serde::Serialize;
use sqlx::PgPool;
use tokio::{sync::watch, task::JoinHandle, time::MissedTickBehavior};
use uuid::Uuid;

pub use super::clients::OutboxClients;
use super::outbox::{
    claim_due_events, dead_letter_expired_exhausted, mark_dead_lettered, mark_delivered,
    mark_skipped, schedule_retry, StoredOutboxEvent,
};
use crate::integrations::client::{EcosystemConfig, IntegrationError};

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
            worker_id: format!("outbox-worker-{}", Uuid::new_v4()),
            batch_limit: 10,
            lease_for: Duration::from_secs(120),
            interval: Duration::from_secs(1),
            base_retry_delay_secs: 2,
            max_retry_delay_secs: 60,
        }
    }
}

impl OutboxWorkerConfig {
    pub fn for_ecosystem(ecosystem: &EcosystemConfig) -> Self {
        let mut config = Self::default();
        let worst_case = ecosystem
            .request_timeout
            .saturating_mul(config.batch_limit.max(1) as u32);
        let safe_lease = worst_case.saturating_add(Duration::from_secs(20));
        config.lease_for = config.lease_for.max(safe_lease);
        config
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
        let clients = OutboxClients::from_ecosystem(&ecosystem);
        let mut interval = tokio::time::interval(config.interval.max(Duration::from_millis(50)));
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => {
                    tracing::info!(worker_id = %config.worker_id, "outbox worker shutting down cleanly");
                    break;
                }
                _ = interval.tick() => {
                    run_outbox_tick(&pool, &config, &clients).await;
                }
            }
        }
    })
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    let _ = shutdown_rx.wait_for(|shutting_down| *shutting_down).await;
}

async fn run_outbox_tick(pool: &PgPool, config: &OutboxWorkerConfig, clients: &OutboxClients) {
    match dispatch_due_events_with_clients(pool, config, clients).await {
        Ok(report) if report.claimed > 0 || report.dead_lettered > 0 => {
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
    let clients = OutboxClients::from_ecosystem(ecosystem);
    dispatch_due_events_with_clients(pool, config, &clients).await
}

pub async fn dispatch_due_events_with_clients(
    pool: &PgPool,
    config: &OutboxWorkerConfig,
    clients: &OutboxClients,
) -> Result<OutboxDispatchReport, sqlx::Error> {
    let expired_dlq = dead_letter_expired_exhausted(pool, config.lease_for).await?;
    let lease_token = format!("{}-{}", config.worker_id, Uuid::new_v4());
    let due = claim_due_events(pool, &lease_token, config.batch_limit, config.lease_for).await?;
    let mut report = OutboxDispatchReport {
        claimed: due.len(),
        dead_lettered: expired_dlq as usize,
        ..OutboxDispatchReport::default()
    };
    for event in due {
        let outcome = clients.dispatch(&event).await;
        apply_outcome(pool, config, &lease_token, &event, outcome, &mut report).await?;
    }
    Ok(report)
}

async fn apply_outcome(
    pool: &PgPool,
    config: &OutboxWorkerConfig,
    lease_token: &str,
    event: &StoredOutboxEvent,
    outcome: Result<(), IntegrationError>,
    report: &mut OutboxDispatchReport,
) -> Result<(), sqlx::Error> {
    let applied = match outcome {
        Ok(()) => record(
            mark_delivered(pool, event.id, lease_token, event.attempts).await?,
            &mut report.delivered,
        ),
        Err(error) => apply_error_outcome(pool, config, lease_token, event, error, report).await?,
    };
    if !applied {
        tracing::warn!(
            event_id = %event.id,
            lease_token,
            attempts = event.attempts,
            "outbox lease lost; ignoring stale write"
        );
    }
    Ok(())
}

async fn apply_error_outcome(
    pool: &PgPool,
    config: &OutboxWorkerConfig,
    lease_token: &str,
    event: &StoredOutboxEvent,
    error: IntegrationError,
    report: &mut OutboxDispatchReport,
) -> Result<bool, sqlx::Error> {
    if error.is_disabled() {
        let reason = error.reason_code();
        let ok = mark_skipped(pool, event.id, lease_token, event.attempts, &reason).await?;
        return Ok(record(ok, &mut report.skipped));
    }
    let message = error.to_string();
    if error.is_retryable() && event.attempts < event.max_attempts {
        let backoff = compute_backoff_secs(config, event.attempts);
        let ok = schedule_retry(
            pool,
            event.id,
            lease_token,
            event.attempts,
            backoff,
            &message,
        )
        .await?;
        return Ok(record(ok, &mut report.retried));
    }
    let ok = mark_dead_lettered(pool, event.id, lease_token, event.attempts, &message).await?;
    Ok(record(ok, &mut report.dead_lettered))
}

fn record(applied: bool, counter: &mut usize) -> bool {
    if applied {
        *counter += 1;
    }
    applied
}

fn compute_backoff_secs(config: &OutboxWorkerConfig, attempts: i32) -> i64 {
    let shift = attempts.saturating_sub(1).clamp(0, 10) as u32;
    let base = config.base_retry_delay_secs.max(1);
    let max_delay = config.max_retry_delay_secs.max(base);
    base.saturating_mul(1_i64 << shift).min(max_delay)
}
