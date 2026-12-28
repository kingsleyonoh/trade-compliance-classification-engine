use std::time::Duration;

use thiserror::Error;

use crate::config::{AppConfig, OptionalIntegrationConfig, WorkflowEngineConfig};

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcosystemConfig {
    pub rag_platform: OptionalIntegrationConfig,
    pub notification_hub: OptionalIntegrationConfig,
    pub workflow_engine: WorkflowEngineConfig,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
}

impl EcosystemConfig {
    pub fn disabled() -> Self {
        Self {
            rag_platform: OptionalIntegrationConfig {
                enabled: false,
                url: None,
                api_key: None,
            },
            notification_hub: OptionalIntegrationConfig {
                enabled: false,
                url: None,
                api_key: None,
            },
            workflow_engine: WorkflowEngineConfig {
                enabled: false,
                url: None,
                api_key: None,
                high_risk_review_id: None,
            },
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }

    pub fn from_app_config(config: &AppConfig) -> Self {
        Self {
            rag_platform: config.rag_platform.clone(),
            notification_hub: config.notification_hub.clone(),
            workflow_engine: config.workflow_engine.clone(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }
}

impl Default for EcosystemConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum IntegrationError {
    #[error("{adapter} integration is disabled")]
    Disabled { adapter: &'static str },
    #[error("{adapter} integration is misconfigured: {detail}")]
    Misconfigured {
        adapter: &'static str,
        detail: &'static str,
    },
    #[error("failed to construct HTTP client: {0}")]
    ClientBuild(String),
    #[error("{adapter} HTTP transport error: {detail}")]
    Transport {
        adapter: &'static str,
        detail: String,
    },
    #[error("{adapter} returned HTTP {status}: {body}")]
    HttpStatus {
        adapter: &'static str,
        status: u16,
        body: String,
    },
    #[error("{adapter} returned invalid response: {detail}")]
    InvalidResponse {
        adapter: &'static str,
        detail: String,
    },
}

impl IntegrationError {
    pub fn is_disabled(&self) -> bool {
        matches!(self, Self::Disabled { .. })
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Transport { .. } => true,
            Self::HttpStatus { status, .. } => *status == 429 || *status >= 500,
            Self::Disabled { .. }
            | Self::Misconfigured { .. }
            | Self::ClientBuild(_)
            | Self::InvalidResponse { .. } => false,
        }
    }

    pub fn reason_code(&self) -> String {
        match self {
            Self::Disabled { adapter } => format!("{adapter}_disabled"),
            Self::Misconfigured { adapter, .. } => format!("{adapter}_misconfigured"),
            Self::ClientBuild(_) => "http_client_build_failed".to_owned(),
            Self::Transport { adapter, .. } => format!("{adapter}_transport_error"),
            Self::HttpStatus {
                adapter, status, ..
            } => format!("{adapter}_http_{status}"),
            Self::InvalidResponse { adapter, .. } => format!("{adapter}_invalid_response"),
        }
    }
}

pub fn build_http_client(
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<reqwest::Client, IntegrationError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout.max(Duration::from_millis(50)))
        .timeout(request_timeout.max(Duration::from_millis(100)))
        .build()
        .map_err(|error| IntegrationError::ClientBuild(error.to_string()))
}

pub fn normalize_base_url(
    raw: Option<&str>,
    adapter: &'static str,
) -> Result<String, IntegrationError> {
    let trimmed = raw.unwrap_or("").trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(IntegrationError::Misconfigured {
            adapter,
            detail: "base URL is missing",
        });
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(IntegrationError::Misconfigured {
            adapter,
            detail: "base URL must start with http:// or https://",
        });
    }
    Ok(trimmed.to_owned())
}

pub fn require_non_empty(
    raw: Option<&str>,
    adapter: &'static str,
    detail: &'static str,
) -> Result<String, IntegrationError> {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.is_empty() {
        return Err(IntegrationError::Misconfigured { adapter, detail });
    }
    Ok(trimmed.to_owned())
}

pub fn truncate_body(body: &str) -> String {
    const MAX_LEN: usize = 240;
    if body.len() <= MAX_LEN {
        body.to_owned()
    } else {
        let end = body
            .char_indices()
            .take_while(|(idx, _)| *idx < MAX_LEN)
            .last()
            .map(|(idx, ch)| idx + ch.len_utf8())
            .unwrap_or(0);
        format!("{}...", &body[..end])
    }
}
