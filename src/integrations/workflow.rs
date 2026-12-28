use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;

use super::client::{
    build_http_client, normalize_base_url, require_non_empty, truncate_body, IntegrationError,
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_REQUEST_TIMEOUT,
};
use crate::config::WorkflowEngineConfig;

const ADAPTER_NAME: &str = "workflow_engine";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowTrigger {
    pub attempted: bool,
    pub execution_id: Option<String>,
    pub status_code: Option<u16>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WorkflowEngineClient {
    config: WorkflowEngineConfig,
    http: reqwest::Client,
}

impl WorkflowEngineClient {
    pub fn new(config: WorkflowEngineConfig) -> Result<Self, IntegrationError> {
        Self::with_timeouts(config, DEFAULT_CONNECT_TIMEOUT, DEFAULT_REQUEST_TIMEOUT)
    }

    pub fn with_timeouts(
        config: WorkflowEngineConfig,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Result<Self, IntegrationError> {
        let http = build_http_client(connect_timeout, request_timeout)?;
        Ok(Self { config, http })
    }

    pub async fn trigger_high_risk_review(
        &self,
        tenant_id: Uuid,
        classification_run_id: Uuid,
        payload: Value,
    ) -> Result<WorkflowTrigger, IntegrationError> {
        let (base_url, api_key, workflow_id) = validate_config(&self.config)?;
        let endpoint = format!("{base_url}/api/workflows/{workflow_id}/execute");
        let body = json!({
            "trigger": "trade_compliance.high_risk_review",
            "input": {
                "tenant_id": tenant_id,
                "classification_run_id": classification_run_id,
                "payload": payload
            }
        });
        let response = self
            .http
            .post(&endpoint)
            .header("x-api-key", api_key)
            .json(&body)
            .send()
            .await
            .map_err(|error| IntegrationError::Transport {
                adapter: ADAPTER_NAME,
                detail: error.to_string(),
            })?;
        parse_workflow_response(response).await
    }
}

pub async fn trigger_high_risk_review(
    config: &WorkflowEngineConfig,
    tenant_id: Uuid,
    classification_run_id: Uuid,
    payload: Value,
) -> WorkflowTrigger {
    if !config.enabled {
        return failed_trigger(false, None, "workflow_engine_disabled");
    }
    let client = match WorkflowEngineClient::new(config.clone()) {
        Ok(client) => client,
        Err(error) => return failed_trigger(false, None, &error.reason_code()),
    };
    match client
        .trigger_high_risk_review(tenant_id, classification_run_id, payload)
        .await
    {
        Ok(trigger) => trigger,
        Err(error) => match &error {
            IntegrationError::HttpStatus { status, .. } => {
                failed_trigger(true, Some(*status), &error.reason_code())
            }
            IntegrationError::Transport { .. } | IntegrationError::InvalidResponse { .. } => {
                failed_trigger(true, None, &error.reason_code())
            }
            IntegrationError::Disabled { .. }
            | IntegrationError::Misconfigured { .. }
            | IntegrationError::ClientBuild(_) => failed_trigger(false, None, &error.reason_code()),
        },
    }
}

pub fn is_valid_workflow_id(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && !value.contains("..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn validate_config(
    config: &WorkflowEngineConfig,
) -> Result<(String, String, String), IntegrationError> {
    if !config.enabled {
        return Err(IntegrationError::Disabled {
            adapter: ADAPTER_NAME,
        });
    }
    let base_url = normalize_base_url(config.url.as_deref(), ADAPTER_NAME)?;
    let api_key = require_non_empty(
        config.api_key.as_deref(),
        ADAPTER_NAME,
        "API key is missing",
    )?;
    let workflow_id = require_non_empty(
        config.high_risk_review_id.as_deref(),
        ADAPTER_NAME,
        "high_risk_review_id is missing",
    )?;
    if !is_valid_workflow_id(&workflow_id) {
        return Err(IntegrationError::Misconfigured {
            adapter: ADAPTER_NAME,
            detail: "high_risk_review_id must match ASCII [A-Za-z0-9._-] without '..'",
        });
    }
    Ok((base_url, api_key, workflow_id))
}

async fn parse_workflow_response(
    response: reqwest::Response,
) -> Result<WorkflowTrigger, IntegrationError> {
    let status = response.status().as_u16();
    if !response.status().is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(IntegrationError::HttpStatus {
            adapter: ADAPTER_NAME,
            status,
            body: truncate_body(&body),
        });
    }
    let body: Value = response
        .json()
        .await
        .map_err(|error| IntegrationError::InvalidResponse {
            adapter: ADAPTER_NAME,
            detail: error.to_string(),
        })?;
    let execution_id =
        extract_execution_id(&body).ok_or_else(|| IntegrationError::InvalidResponse {
            adapter: ADAPTER_NAME,
            detail: "response JSON missing execution_id or id".to_owned(),
        })?;
    Ok(WorkflowTrigger {
        attempted: true,
        execution_id: Some(execution_id),
        status_code: Some(status),
        reason: None,
    })
}

fn extract_execution_id(body: &Value) -> Option<String> {
    for key in ["execution_id", "id"] {
        if let Some(value) = body
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(value.to_owned());
        }
    }
    None
}

fn failed_trigger(attempted: bool, status_code: Option<u16>, reason: &str) -> WorkflowTrigger {
    WorkflowTrigger {
        attempted,
        execution_id: None,
        status_code,
        reason: Some(reason.to_owned()),
    }
}
