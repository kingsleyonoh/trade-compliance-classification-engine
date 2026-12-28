pub use crate::classification::service::classify_queued_products;

use std::time::Duration;

use crate::classification::service::classify_queued_products_with_ecosystem;
use crate::config::{OptionalIntegrationConfig, WorkflowEngineConfig};
use crate::errors::ApiError;
use crate::integrations::client::EcosystemConfig;
use crate::integrations::health::{optional_health, workflow_health, AdapterHealth};
use crate::jobs::lease::lease_classification_jobs;
use crate::outputs::{export_audit_pack_from_snapshot, ExportFormat};
use sqlx::{PgPool, Row};
use tokio::{sync::watch, task::JoinHandle, time::MissedTickBehavior};

#[derive(Debug, Clone)]
pub struct ClassificationWorkerConfig {
    pub worker_id: String,
    pub batch_limit: i64,
    pub lease_for: Duration,
    pub interval: Duration,
    pub audit_export_limit: i64,
}

impl Default for ClassificationWorkerConfig {
    fn default() -> Self {
        Self {
            worker_id: "local-main-worker".to_owned(),
            batch_limit: 25,
            lease_for: Duration::from_secs(30),
            interval: Duration::from_secs(1),
            audit_export_limit: 10,
        }
    }
}

pub fn spawn_classification_worker_loop(
    pool: PgPool,
    config: ClassificationWorkerConfig,
) -> JoinHandle<()> {
    spawn_worker_inner(pool, config, EcosystemConfig::disabled(), None)
}

pub fn spawn_classification_worker_loop_with_shutdown(
    pool: PgPool,
    config: ClassificationWorkerConfig,
    ecosystem: EcosystemConfig,
    shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    spawn_worker_inner(pool, config, ecosystem, Some(shutdown_rx))
}

fn spawn_worker_inner(
    pool: PgPool,
    config: ClassificationWorkerConfig,
    ecosystem: EcosystemConfig,
    mut shutdown_rx: Option<watch::Receiver<bool>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(config.interval.max(Duration::from_millis(100)));
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => {
                    tracing::info!(worker_id = %config.worker_id, "classification worker shutting down cleanly");
                    break;
                }
                _ = interval.tick() => {
                    if let Err(error) = run_worker_tick(&pool, &config, &ecosystem).await {
                        tracing::warn!(error = ?error, worker_id = %config.worker_id, "classification worker tick failed");
                    }
                }
            }
        }
    })
}

async fn wait_for_shutdown(shutdown_rx: &mut Option<watch::Receiver<bool>>) {
    match shutdown_rx {
        Some(rx) => {
            let _ = rx.wait_for(|shutting_down| *shutting_down).await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn run_worker_tick(
    pool: &PgPool,
    config: &ClassificationWorkerConfig,
    ecosystem: &EcosystemConfig,
) -> Result<(), ApiError> {
    let leased = lease_classification_jobs(
        pool,
        &config.worker_id,
        config.batch_limit,
        config.lease_for,
    )
    .await
    .map_err(ApiError::from_sqlx)?;
    if !leased.is_empty() {
        let report = classify_queued_products_with_ecosystem(
            pool,
            &config.worker_id,
            config.batch_limit,
            ecosystem,
        )
        .await
        .map_err(ApiError::from_sqlx)?;
        tracing::info!(
            worker_id = %config.worker_id,
            leased = leased.len(),
            completed = report.completed,
            failed = report.failed,
            "processed queued classification jobs"
        );
    }
    let rendered_exports = export_audit_pack(pool, config.audit_export_limit).await?;
    if rendered_exports > 0 {
        tracing::info!(
            worker_id = %config.worker_id,
            rendered_exports,
            "processed queued audit exports"
        );
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleReviewAlert {
    pub classification_run_id: uuid::Uuid,
    pub tenant_id: uuid::Uuid,
}

pub async fn stale_review_alerts(
    pool: &PgPool,
    older_than_hours: i64,
    limit: i64,
) -> Result<Vec<StaleReviewAlert>, ApiError> {
    let rows = sqlx::query("SELECT id, tenant_id FROM classification_runs WHERE status='needs_review' AND created_at < now() - (($1::text || ' hours')::interval) ORDER BY created_at ASC, id ASC LIMIT $2")
        .bind(older_than_hours.clamp(1, 720))
        .bind(limit.clamp(1, 500))
        .fetch_all(pool)
        .await
        .map_err(ApiError::from_sqlx)?;
    Ok(rows
        .into_iter()
        .map(|row| StaleReviewAlert {
            classification_run_id: row.get("id"),
            tenant_id: row.get("tenant_id"),
        })
        .collect())
}

pub fn integration_health_check(
    rag: &OptionalIntegrationConfig,
    notification_hub: &OptionalIntegrationConfig,
    workflow: &WorkflowEngineConfig,
) -> Vec<AdapterHealth> {
    vec![
        optional_health("rag_platform", rag),
        optional_health("notification_hub", notification_hub),
        workflow_health(workflow),
    ]
}

pub async fn export_audit_pack(pool: &PgPool, worker_limit: i64) -> Result<usize, ApiError> {
    let rows = sqlx::query("SELECT id, tenant_id, format FROM audit_exports WHERE status IN ('queued','failed') ORDER BY created_at ASC, id ASC LIMIT $1")
        .bind(worker_limit.clamp(1, 100))
        .fetch_all(pool)
        .await
        .map_err(ApiError::from_sqlx)?;
    let mut rendered = 0;
    for row in rows {
        let export_id = row.get("id");
        let tenant_id = row.get("tenant_id");
        let format = ExportFormat::parse(&row.get::<String, _>("format"))?;
        sqlx::query("UPDATE audit_exports SET status='rendering', updated_at=now() WHERE tenant_id=$1 AND id=$2")
            .bind(tenant_id)
            .bind(export_id)
            .execute(pool)
            .await
            .map_err(ApiError::from_sqlx)?;
        match export_audit_pack_from_snapshot(pool, tenant_id, export_id, format).await {
            Ok(_) => rendered += 1,
            Err(error) => {
                sqlx::query("UPDATE audit_exports SET status='failed', failure_reason=$3, updated_at=now() WHERE tenant_id=$1 AND id=$2")
                    .bind(tenant_id)
                    .bind(export_id)
                    .bind(error.code())
                    .execute(pool)
                    .await
                    .map_err(ApiError::from_sqlx)?;
            }
        }
    }
    Ok(rendered)
}
