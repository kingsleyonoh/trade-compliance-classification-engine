use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Executor, PgPool, Postgres, Row};
use uuid::Uuid;

pub use super::builders::classification_outcome_events;

pub const DEFAULT_MAX_ATTEMPTS: i32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxTarget {
    NotificationHub,
    WorkflowEngine,
}

impl OutboxTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotificationHub => "notification_hub",
            Self::WorkflowEngine => "workflow_engine",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "notification_hub" => Some(Self::NotificationHub),
            "workflow_engine" => Some(Self::WorkflowEngine),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEvent {
    pub tenant_id: Uuid,
    pub event_type: String,
    pub attempts: u32,
}

impl OutboxEvent {
    pub fn new(tenant_id: Uuid, event_type: impl Into<String>) -> Self {
        Self {
            tenant_id,
            event_type: event_type.into(),
            attempts: 0,
        }
    }

    pub fn mark_attempted(&mut self) {
        self.attempts += 1;
    }
}

#[derive(Debug, Clone)]
pub struct NewOutboxEvent {
    pub tenant_id: Uuid,
    pub target: OutboxTarget,
    pub event_type: String,
    pub aggregate_id: Option<Uuid>,
    pub payload: Value,
    pub max_attempts: i32,
}

impl NewOutboxEvent {
    pub fn notification(
        tenant_id: Uuid,
        event_type: impl Into<String>,
        aggregate_id: Option<Uuid>,
        payload: Value,
    ) -> Self {
        Self {
            tenant_id,
            target: OutboxTarget::NotificationHub,
            event_type: event_type.into(),
            aggregate_id,
            payload,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
        }
    }

    pub fn workflow(
        tenant_id: Uuid,
        event_type: impl Into<String>,
        aggregate_id: Uuid,
        payload: Value,
    ) -> Self {
        Self {
            tenant_id,
            target: OutboxTarget::WorkflowEngine,
            event_type: event_type.into(),
            aggregate_id: Some(aggregate_id),
            payload,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredOutboxEvent {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub target: OutboxTarget,
    pub event_type: String,
    pub aggregate_id: Option<Uuid>,
    pub payload: Value,
    pub status: String,
    pub attempts: i32,
    pub max_attempts: i32,
    pub last_error: Option<String>,
}

pub async fn enqueue_event<'e, E>(executor: E, event: &NewOutboxEvent) -> Result<Uuid, sqlx::Error>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query_scalar(
        "INSERT INTO outbox_events (tenant_id, target, event_type, aggregate_id, payload, max_attempts) VALUES ($1,$2,$3,$4,$5,$6) RETURNING id",
    )
    .bind(event.tenant_id)
    .bind(event.target.as_str())
    .bind(&event.event_type)
    .bind(event.aggregate_id)
    .bind(&event.payload)
    .bind(event.max_attempts.max(1))
    .fetch_one(executor)
    .await
}

pub async fn claim_due_events(
    pool: &PgPool,
    worker_id: &str,
    limit: i64,
    lease_for: Duration,
) -> Result<Vec<StoredOutboxEvent>, sqlx::Error> {
    let lease_secs = lease_for.as_secs().max(1) as i64;
    let rows = sqlx::query(
        "WITH picked AS (SELECT id FROM outbox_events WHERE (status = 'pending' AND next_attempt_at <= now()) OR (status = 'processing' AND locked_at < now() - ($3::text || ' seconds')::interval) ORDER BY next_attempt_at ASC, created_at ASC LIMIT $1 FOR UPDATE SKIP LOCKED) UPDATE outbox_events o SET status = 'processing', locked_at = now(), locked_by = $2, attempts = attempts + 1, updated_at = now() FROM picked WHERE o.id = picked.id RETURNING o.id, o.tenant_id, o.target, o.event_type, o.aggregate_id, o.payload, o.status, o.attempts, o.max_attempts, o.last_error",
    )
    .bind(limit.clamp(1, 100))
    .bind(worker_id)
    .bind(lease_secs.to_string())
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(row_to_stored_event).collect()
}

pub async fn mark_delivered(pool: &PgPool, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE outbox_events SET status = 'delivered', delivered_at = now(), locked_at = NULL, locked_by = NULL, last_error = NULL, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .map(|_| ())
}

pub async fn mark_skipped(pool: &PgPool, id: Uuid, reason: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE outbox_events SET status = 'skipped', locked_at = NULL, locked_by = NULL, last_error = $2, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(reason)
    .execute(pool)
    .await
    .map(|_| ())
}

pub async fn schedule_retry(
    pool: &PgPool,
    id: Uuid,
    backoff_secs: i64,
    error: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE outbox_events SET status = 'pending', next_attempt_at = now() + ($2::text || ' seconds')::interval, locked_at = NULL, locked_by = NULL, last_error = $3, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(backoff_secs.max(1).to_string())
    .bind(error)
    .execute(pool)
    .await
    .map(|_| ())
}

pub async fn mark_dead_lettered(pool: &PgPool, id: Uuid, error: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE outbox_events SET status = 'dead_lettered', locked_at = NULL, locked_by = NULL, last_error = $2, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(error)
    .execute(pool)
    .await
    .map(|_| ())
}

fn row_to_stored_event(row: sqlx::postgres::PgRow) -> Result<StoredOutboxEvent, sqlx::Error> {
    let raw_target: String = row.get("target");
    let target = OutboxTarget::parse(&raw_target)
        .ok_or_else(|| sqlx::Error::Protocol(format!("unknown outbox target: {raw_target}")))?;
    Ok(StoredOutboxEvent {
        id: row.get("id"),
        tenant_id: row.get("tenant_id"),
        target,
        event_type: row.get("event_type"),
        aggregate_id: row.get("aggregate_id"),
        payload: row.get("payload"),
        status: row.get("status"),
        attempts: row.get("attempts"),
        max_attempts: row.get("max_attempts"),
        last_error: row.get("last_error"),
    })
}
