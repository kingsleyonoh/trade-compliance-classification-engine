use axum::{
    extract::{Path, State},
    http::HeaderMap,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::AppState;
use crate::{
    auth::{
        authenticate_api_key,
        policies::{can_scope, ResourceAction},
    },
    errors::ApiError,
    integrations::settings::{
        list_integration_settings, upsert_integration_setting, validate_integration_config,
        RUNTIME_CONFIG_NOTE,
    },
    jobs::workers::integration_health_check,
};

#[derive(Debug, Deserialize)]
pub struct UpdateIntegrationRequest {
    pub enabled: bool,
    #[serde(default = "default_empty_object")]
    pub config: Value,
    pub secret_ref: Option<String>,
}

fn default_empty_object() -> Value {
    json!({})
}

pub async fn list_integrations(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let context = authenticate_api_key(&state.pool, &headers, &state.api_key_pepper).await?;
    if !can_scope(context.scope, ResourceAction::SettingsManage) {
        return Err(ApiError::forbidden(
            "insufficient_scope",
            "API key scope cannot view integration settings",
        ));
    }
    let settings = list_integration_settings(&state.pool, context.tenant_id).await?;
    let health = integration_health_check(
        &state.ecosystem.rag_platform,
        &state.ecosystem.notification_hub,
        &state.ecosystem.workflow_engine,
    );
    let adapters: Vec<Value> = health
        .into_iter()
        .map(|entry| {
            json!({
                "adapter": entry.adapter,
                "enabled": entry.enabled,
                "healthy": entry.healthy,
                "non_blocking": entry.non_blocking,
                "reason": entry.reason
            })
        })
        .collect();
    Ok(Json(json!({
        "adapters": adapters,
        "settings": settings,
        "runtime_configuration": {
            "active_adapters_source": "operator_environment_variables",
            "tenant_settings_scope": "metadata_only",
            "note": RUNTIME_CONFIG_NOTE
        }
    })))
}

pub async fn update_integration(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(provider): Path<String>,
    Json(payload): Json<UpdateIntegrationRequest>,
) -> Result<Json<Value>, ApiError> {
    let context = authenticate_api_key(&state.pool, &headers, &state.api_key_pepper).await?;
    if !can_scope(context.scope, ResourceAction::SettingsManage) {
        return Err(ApiError::forbidden(
            "insufficient_scope",
            "API key scope cannot manage integration settings",
        ));
    }
    validate_provider(&provider)?;
    validate_integration_config(&payload.config)?;
    let secret_ref = payload
        .secret_ref
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let updated = upsert_integration_setting(
        &state.pool,
        context.tenant_id,
        provider.trim(),
        payload.enabled,
        payload.config,
        secret_ref,
    )
    .await?;
    Ok(Json(updated))
}

fn validate_provider(provider: &str) -> Result<(), ApiError> {
    match provider.trim() {
        "rag_platform" | "notification_hub" | "workflow_engine" => Ok(()),
        _ => Err(ApiError::bad_request(
            "invalid_integration_provider",
            "provider must be rag_platform, notification_hub, or workflow_engine",
        )),
    }
}
