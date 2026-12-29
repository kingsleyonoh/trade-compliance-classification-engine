use serde_json::Value;
use sqlx::{PgPool, Postgres, Row};
use uuid::Uuid;

use super::outcome::{
    build_explanation, candidate_codes, candidates_json, outcome_decision, snapshot_description,
    snapshot_jurisdiction, OutcomeDecision,
};
use crate::{
    events::outbox::{classification_outcome_events, enqueue_event},
    integrations::{
        client::EcosystemConfig,
        rag::{collect_evidence, RagEvidence, RagEvidenceRequest},
    },
    rules::wasm_runtime::RuntimeClassification,
};

pub(super) async fn optional_rag(
    ecosystem: &EcosystemConfig,
    snapshot: &Value,
) -> Option<RagEvidence> {
    if !ecosystem.rag_platform.enabled {
        return None;
    }
    let request = RagEvidenceRequest {
        product_description: snapshot_description(snapshot),
        jurisdiction: snapshot_jurisdiction(snapshot),
    };
    Some(collect_evidence(&ecosystem.rag_platform, request).await)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn insert_legacy_run(
    pool: &PgPool,
    tenant_id: Uuid,
    product_id: Uuid,
    pack: sqlx::postgres::PgRow,
    product_snapshot: Value,
    outcome: RuntimeClassification,
    rag: Option<RagEvidence>,
) -> Result<(), sqlx::Error> {
    let decision = outcome_decision(&outcome);
    let mut tx = pool.begin().await?;
    let run_id = exec_insert_legacy(
        &mut tx,
        tenant_id,
        product_id,
        &pack,
        product_snapshot,
        &outcome,
        &decision,
        rag.as_ref(),
    )
    .await?;
    enqueue_outcome(&mut tx, tenant_id, run_id, product_id, &outcome, &decision).await?;
    tx.commit().await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn persist_run_outcome(
    pool: &PgPool,
    tenant_id: Uuid,
    product_id: Uuid,
    run_id: Uuid,
    pack: sqlx::postgres::PgRow,
    input_snapshot: Value,
    outcome: RuntimeClassification,
    rag: Option<RagEvidence>,
) -> Result<(), sqlx::Error> {
    let decision = outcome_decision(&outcome);
    let mut tx = pool.begin().await?;
    let affected = exec_update_run(
        &mut tx,
        tenant_id,
        run_id,
        &pack,
        input_snapshot,
        &outcome,
        &decision,
        rag.as_ref(),
    )
    .await?;
    if affected > 0 {
        enqueue_outcome(&mut tx, tenant_id, run_id, product_id, &outcome, &decision).await?;
    }
    tx.commit().await
}

#[allow(clippy::too_many_arguments)]
async fn exec_insert_legacy(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    tenant_id: Uuid,
    product_id: Uuid,
    pack: &sqlx::postgres::PgRow,
    snapshot: Value,
    outcome: &RuntimeClassification,
    decision: &OutcomeDecision,
    rag: Option<&RagEvidence>,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO classification_runs (tenant_id, product_id, rule_pack_id, jurisdiction, product_snapshot, input_snapshot, rule_pack_version, candidates, candidate_codes, selected_code, confidence, risk_band, explanation, failure_reason, status, started_at, finished_at, updated_at) VALUES ($1,$2,$3,$4,$5,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,now(),now(),now()) RETURNING id",
    )
    .bind(tenant_id)
    .bind(product_id)
    .bind(pack.get::<Uuid, _>("id"))
    .bind(snapshot_jurisdiction(&snapshot))
    .bind(snapshot)
    .bind(pack.get::<String, _>("version"))
    .bind(candidates_json(outcome))
    .bind(candidate_codes(outcome))
    .bind(outcome.selected_code.as_deref())
    .bind(outcome.confidence)
    .bind(&outcome.risk_band)
    .bind(build_explanation(rag))
    .bind(decision.failure_reason)
    .bind(decision.status)
    .fetch_one(&mut **tx)
    .await
}

#[allow(clippy::too_many_arguments)]
async fn exec_update_run(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    tenant_id: Uuid,
    run_id: Uuid,
    pack: &sqlx::postgres::PgRow,
    snapshot: Value,
    outcome: &RuntimeClassification,
    decision: &OutcomeDecision,
    rag: Option<&RagEvidence>,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE classification_runs SET rule_pack_id=$1, jurisdiction=$2, product_snapshot=$3, input_snapshot=$3, rule_pack_version=$4, candidates=$5, candidate_codes=$6, selected_code=$7, confidence=$8, risk_band=$9, explanation=$10, failure_reason=$11, status=$12, started_at=COALESCE(started_at, now()), finished_at=now(), updated_at=now() WHERE tenant_id=$13 AND id=$14 AND status NOT IN ('classified','completed','needs_review','blocked','failed')",
    )
    .bind(pack.get::<Uuid, _>("id"))
    .bind(snapshot_jurisdiction(&snapshot))
    .bind(snapshot)
    .bind(pack.get::<String, _>("version"))
    .bind(candidates_json(outcome))
    .bind(candidate_codes(outcome))
    .bind(outcome.selected_code.as_deref())
    .bind(outcome.confidence)
    .bind(&outcome.risk_band)
    .bind(build_explanation(rag))
    .bind(decision.failure_reason)
    .bind(decision.status)
    .bind(tenant_id)
    .bind(run_id)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected())
}

async fn enqueue_outcome(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    tenant_id: Uuid,
    run_id: Uuid,
    product_id: Uuid,
    outcome: &RuntimeClassification,
    decision: &OutcomeDecision,
) -> Result<(), sqlx::Error> {
    for event in classification_outcome_events(
        tenant_id,
        run_id,
        product_id,
        decision.status,
        outcome.selected_code.as_deref(),
        &outcome.risk_band,
        decision.failure_reason,
    ) {
        enqueue_event(&mut **tx, &event).await?;
    }
    Ok(())
}
