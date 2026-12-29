use std::time::Duration;

use sqlx::{Executor, PgPool, Postgres, Row};
use uuid::Uuid;

pub use super::builders::classification_outcome_events;
pub use super::types::{
    NewOutboxEvent, OutboxEvent, OutboxTarget, StoredOutboxEvent, DEFAULT_MAX_ATTEMPTS,
};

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

pub async fn dead_letter_expired_exhausted(
    pool: &PgPool,
    lease_for: Duration,
) -> Result<u64, sqlx::Error> {
    let lease_secs = lease_for.as_secs().max(1) as i64;
    let result = sqlx::query(
        "UPDATE outbox_events SET status = 'dead_lettered', locked_at = NULL, locked_by = NULL, last_error = COALESCE(last_error, 'lease expired after max attempts'), updated_at = now() WHERE status = 'processing' AND attempts >= max_attempts AND locked_at < now() - ($1::text || ' seconds')::interval",
    )
    .bind(lease_secs.to_string())
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

pub async fn claim_due_events(
    pool: &PgPool,
    worker_id: &str,
    limit: i64,
    lease_for: Duration,
) -> Result<Vec<StoredOutboxEvent>, sqlx::Error> {
    dead_letter_expired_exhausted(pool, lease_for).await?;
    let lease_secs = lease_for.as_secs().max(1) as i64;
    let rows = sqlx::query(
        "WITH picked AS (SELECT id FROM outbox_events WHERE (status = 'pending' AND next_attempt_at <= now()) OR (status = 'processing' AND attempts < max_attempts AND locked_at < now() - ($3::text || ' seconds')::interval) ORDER BY next_attempt_at ASC, created_at ASC LIMIT $1 FOR UPDATE SKIP LOCKED) UPDATE outbox_events o SET status = 'processing', locked_at = now(), locked_by = $2, attempts = attempts + 1, updated_at = now() FROM picked WHERE o.id = picked.id RETURNING o.id, o.tenant_id, o.target, o.event_type, o.aggregate_id, o.payload, o.status, o.attempts, o.max_attempts, o.locked_by, o.last_error",
    )
    .bind(limit.clamp(1, 100))
    .bind(worker_id)
    .bind(lease_secs.to_string())
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(row_to_stored_event).collect()
}

pub async fn mark_delivered(
    pool: &PgPool,
    id: Uuid,
    locked_by: &str,
    attempts: i32,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE outbox_events SET status = 'delivered', delivered_at = now(), locked_at = NULL, locked_by = NULL, last_error = NULL, updated_at = now() WHERE id = $1 AND status = 'processing' AND locked_by = $2 AND attempts = $3",
    )
    .bind(id)
    .bind(locked_by)
    .bind(attempts)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn mark_skipped(
    pool: &PgPool,
    id: Uuid,
    locked_by: &str,
    attempts: i32,
    reason: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE outbox_events SET status = 'skipped', locked_at = NULL, locked_by = NULL, last_error = $4, updated_at = now() WHERE id = $1 AND status = 'processing' AND locked_by = $2 AND attempts = $3",
    )
    .bind(id)
    .bind(locked_by)
    .bind(attempts)
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn schedule_retry(
    pool: &PgPool,
    id: Uuid,
    locked_by: &str,
    attempts: i32,
    backoff_secs: i64,
    error: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE outbox_events SET status = 'pending', next_attempt_at = now() + ($4::text || ' seconds')::interval, locked_at = NULL, locked_by = NULL, last_error = $5, updated_at = now() WHERE id = $1 AND status = 'processing' AND locked_by = $2 AND attempts = $3",
    )
    .bind(id)
    .bind(locked_by)
    .bind(attempts)
    .bind(backoff_secs.max(1).to_string())
    .bind(error)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn mark_dead_lettered(
    pool: &PgPool,
    id: Uuid,
    locked_by: &str,
    attempts: i32,
    error: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE outbox_events SET status = 'dead_lettered', locked_at = NULL, locked_by = NULL, last_error = $4, updated_at = now() WHERE id = $1 AND status = 'processing' AND locked_by = $2 AND attempts = $3",
    )
    .bind(id)
    .bind(locked_by)
    .bind(attempts)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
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
        locked_by: row.get("locked_by"),
        last_error: row.get("last_error"),
    })
}
