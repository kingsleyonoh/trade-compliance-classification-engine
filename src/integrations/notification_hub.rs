use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;

use super::client::{
    build_http_client, normalize_base_url, require_non_empty, truncate_body, IntegrationError,
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_REQUEST_TIMEOUT,
};
use crate::config::OptionalIntegrationConfig;

const ADAPTER_NAME: &str = "notification_hub";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationEvent {
    pub tenant_id: Uuid,
    pub event_type: String,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationDispatch {
    pub attempted: bool,
    pub delivered: bool,
    pub fire_and_forget: bool,
    pub failure_counter_increment: u64,
    pub status_code: Option<u16>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NotificationHubClient {
    config: OptionalIntegrationConfig,
    http: reqwest::Client,
}

impl NotificationHubClient {
    pub fn new(config: OptionalIntegrationConfig) -> Result<Self, IntegrationError> {
        Self::with_timeouts(config, DEFAULT_CONNECT_TIMEOUT, DEFAULT_REQUEST_TIMEOUT)
    }

    pub fn with_timeouts(
        config: OptionalIntegrationConfig,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Result<Self, IntegrationError> {
        let http = build_http_client(connect_timeout, request_timeout)?;
        Ok(Self { config, http })
    }

    pub async fn send_event(
        &self,
        event_id: Uuid,
        event: &NotificationEvent,
    ) -> Result<NotificationDispatch, IntegrationError> {
        let (base_url, api_key) = validate_config(&self.config)?;
        let endpoint = format!("{base_url}/api/events");
        let body = build_envelope(event_id, event);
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
        handle_response(response, &event.event_type).await
    }
}

pub async fn dispatch_event(
    config: &OptionalIntegrationConfig,
    event: &NotificationEvent,
) -> NotificationDispatch {
    if !config.enabled {
        return skipped_dispatch("notification_hub_disabled", 0);
    }
    let client = match NotificationHubClient::new(config.clone()) {
        Ok(client) => client,
        Err(error) => return skipped_dispatch(&error.reason_code(), 1),
    };
    match client.send_event(Uuid::new_v4(), event).await {
        Ok(dispatch) => dispatch,
        Err(error) => failed_dispatch(&error),
    }
}

fn validate_config(
    config: &OptionalIntegrationConfig,
) -> Result<(String, String), IntegrationError> {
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
    Ok((base_url, api_key))
}

fn build_envelope(event_id: Uuid, event: &NotificationEvent) -> Value {
    json!({
        "event_type": event.event_type,
        "event_id": event_id,
        "source": "trade-compliance-classification-engine",
        "tenant_id": event.tenant_id,
        "payload": event.payload
    })
}

async fn handle_response(
    response: reqwest::Response,
    event_type: &str,
) -> Result<NotificationDispatch, IntegrationError> {
    let status = response.status().as_u16();
    if response.status().is_success() {
        return Ok(NotificationDispatch {
            attempted: true,
            delivered: true,
            fire_and_forget: true,
            failure_counter_increment: 0,
            status_code: Some(status),
            reason: Some(format!("delivered:{event_type}")),
        });
    }
    let body = response.text().await.unwrap_or_default();
    Err(IntegrationError::HttpStatus {
        adapter: ADAPTER_NAME,
        status,
        body: truncate_body(&body),
    })
}

fn skipped_dispatch(reason: &str, failure_counter_increment: u64) -> NotificationDispatch {
    NotificationDispatch {
        attempted: false,
        delivered: false,
        fire_and_forget: true,
        failure_counter_increment,
        status_code: None,
        reason: Some(reason.to_owned()),
    }
}

fn failed_dispatch(error: &IntegrationError) -> NotificationDispatch {
    let (attempted, status_code) = match error {
        IntegrationError::HttpStatus { status, .. } => (true, Some(*status)),
        IntegrationError::Transport { .. } | IntegrationError::InvalidResponse { .. } => {
            (true, None)
        }
        IntegrationError::Disabled { .. }
        | IntegrationError::Misconfigured { .. }
        | IntegrationError::ClientBuild(_) => (false, None),
    };
    NotificationDispatch {
        attempted,
        delivered: false,
        fire_and_forget: true,
        failure_counter_increment: if error.is_disabled() { 0 } else { 1 },
        status_code,
        reason: Some(error.reason_code()),
    }
}
