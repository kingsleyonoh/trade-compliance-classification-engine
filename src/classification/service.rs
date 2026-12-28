use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Row};

use super::{
    jobs::{leased_jobs, mark_job_completed, mark_job_failed},
    outcome::{evaluate_pack, product_snapshot, terminal_status},
    persist::{insert_legacy_run, optional_rag, persist_run_outcome},
};
use crate::integrations::client::EcosystemConfig;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClassificationWorkerReport {
    pub completed: usize,
    pub failed: usize,
}

pub async fn classify_queued_products(
    pool: &PgPool,
    worker_id: &str,
    limit: i64,
) -> Result<ClassificationWorkerReport, sqlx::Error> {
    classify_queued_products_with_ecosystem(pool, worker_id, limit, &EcosystemConfig::disabled())
        .await
}

pub async fn classify_queued_products_with_ecosystem(
    pool: &PgPool,
    worker_id: &str,
    limit: i64,
    ecosystem: &EcosystemConfig,
) -> Result<ClassificationWorkerReport, sqlx::Error> {
    let mut completed = 0;
    let mut failed = 0;
    for job in leased_jobs(pool, worker_id, limit).await? {
        if classify_job(pool, job, ecosystem).await? {
            completed += 1;
        } else {
            failed += 1;
        }
    }
    Ok(ClassificationWorkerReport { completed, failed })
}

async fn classify_job(
    pool: &PgPool,
    job: sqlx::postgres::PgRow,
    ecosystem: &EcosystemConfig,
) -> Result<bool, sqlx::Error> {
    let job_id: uuid::Uuid = job.get("id");
    let tenant_id: uuid::Uuid = job.get("tenant_id");
    let product_id: uuid::Uuid = job.get("product_id");
    let run_id: Option<uuid::Uuid> = job.get("classification_run_id");
    let payload: Value = job.get("payload");
    match classify_one(pool, tenant_id, product_id, run_id, payload, ecosystem).await {
        Ok(()) => {
            mark_job_completed(pool, job_id).await?;
            Ok(true)
        }
        Err(error) => {
            mark_job_failed(pool, job_id, error).await?;
            Ok(false)
        }
    }
}

async fn classify_one(
    pool: &PgPool,
    tenant_id: uuid::Uuid,
    product_id: uuid::Uuid,
    classification_run_id: Option<uuid::Uuid>,
    payload: Value,
    ecosystem: &EcosystemConfig,
) -> Result<(), sqlx::Error> {
    if let Some(run_id) = classification_run_id {
        classify_existing_run(pool, tenant_id, product_id, run_id, payload, ecosystem).await
    } else {
        classify_legacy_product_job(pool, tenant_id, product_id, ecosystem).await
    }
}

async fn classify_existing_run(
    pool: &PgPool,
    tenant_id: uuid::Uuid,
    product_id: uuid::Uuid,
    run_id: uuid::Uuid,
    payload: Value,
    ecosystem: &EcosystemConfig,
) -> Result<(), sqlx::Error> {
    let run = fetch_run(pool, tenant_id, product_id, run_id).await?;
    if terminal_status(&run.get::<String, _>("status")) {
        return Ok(());
    }
    let input_snapshot = payload_snapshot(&payload, &run);
    let rule_pack_id = payload_rule_pack_id(&payload, &run);
    let pack = fetch_pack(pool, tenant_id, rule_pack_id).await?;
    let outcome = evaluate_pack(&pack.get::<Value, _>("payload"), &input_snapshot)?;
    let rag = optional_rag(ecosystem, &input_snapshot).await;
    persist_run_outcome(
        pool,
        tenant_id,
        product_id,
        run_id,
        pack,
        input_snapshot,
        outcome,
        rag,
    )
    .await
}

async fn classify_legacy_product_job(
    pool: &PgPool,
    tenant_id: uuid::Uuid,
    product_id: uuid::Uuid,
    ecosystem: &EcosystemConfig,
) -> Result<(), sqlx::Error> {
    if legacy_run_exists(pool, tenant_id, product_id).await? {
        return Ok(());
    }
    let product = fetch_legacy_product(pool, tenant_id, product_id).await?;
    let snapshot = product_snapshot(&product);
    let jurisdiction = product.get::<String, _>("jurisdiction");
    let pack = fetch_active_pack(pool, tenant_id, &jurisdiction).await?;
    let outcome = evaluate_pack(&pack.get::<Value, _>("payload"), &snapshot)?;
    let rag = optional_rag(ecosystem, &snapshot).await;
    insert_legacy_run(pool, tenant_id, product_id, pack, snapshot, outcome, rag).await
}

async fn fetch_run(
    pool: &PgPool,
    tenant_id: uuid::Uuid,
    product_id: uuid::Uuid,
    run_id: uuid::Uuid,
) -> Result<sqlx::postgres::PgRow, sqlx::Error> {
    sqlx::query("SELECT id, rule_pack_id, input_snapshot, status FROM classification_runs WHERE tenant_id=$1 AND id=$2 AND product_id=$3")
        .bind(tenant_id)
        .bind(run_id)
        .bind(product_id)
        .fetch_one(pool)
        .await
}

async fn fetch_pack(
    pool: &PgPool,
    tenant_id: uuid::Uuid,
    rule_pack_id: uuid::Uuid,
) -> Result<sqlx::postgres::PgRow, sqlx::Error> {
    sqlx::query("SELECT id, version, payload FROM rule_packs WHERE tenant_id=$1 AND id=$2")
        .bind(tenant_id)
        .bind(rule_pack_id)
        .fetch_one(pool)
        .await
}

async fn legacy_run_exists(
    pool: &PgPool,
    tenant_id: uuid::Uuid,
    product_id: uuid::Uuid,
) -> Result<bool, sqlx::Error> {
    let existing: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM classification_runs WHERE tenant_id=$1 AND product_id=$2 LIMIT 1",
    )
    .bind(tenant_id)
    .bind(product_id)
    .fetch_optional(pool)
    .await?;
    Ok(existing.is_some())
}

async fn fetch_legacy_product(
    pool: &PgPool,
    tenant_id: uuid::Uuid,
    product_id: uuid::Uuid,
) -> Result<sqlx::postgres::PgRow, sqlx::Error> {
    sqlx::query("SELECT id, sku, name, description, country_of_origin, jurisdiction, product_type, materials, intended_use, source_row FROM products WHERE tenant_id=$1 AND id=$2")
        .bind(tenant_id)
        .bind(product_id)
        .fetch_one(pool)
        .await
}

async fn fetch_active_pack(
    pool: &PgPool,
    tenant_id: uuid::Uuid,
    jurisdiction: &str,
) -> Result<sqlx::postgres::PgRow, sqlx::Error> {
    sqlx::query("SELECT id, version, payload FROM rule_packs WHERE tenant_id=$1 AND jurisdiction=$2 AND status='active' ORDER BY activated_at DESC LIMIT 1")
        .bind(tenant_id)
        .bind(jurisdiction)
        .fetch_one(pool)
        .await
}

fn payload_snapshot(payload: &Value, run: &sqlx::postgres::PgRow) -> Value {
    payload
        .get("input_snapshot")
        .cloned()
        .filter(|value| !value.is_null())
        .unwrap_or_else(|| run.get::<Value, _>("input_snapshot"))
}

fn payload_rule_pack_id(payload: &Value, run: &sqlx::postgres::PgRow) -> uuid::Uuid {
    payload
        .get("rule_pack_id")
        .and_then(Value::as_str)
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .unwrap_or_else(|| run.get::<uuid::Uuid, _>("rule_pack_id"))
}
