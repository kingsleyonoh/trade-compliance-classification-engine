use std::time::Duration;

use serde_json::{json, Value};

use super::client::{
    build_http_client, normalize_base_url, truncate_body, IntegrationError,
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_REQUEST_TIMEOUT,
};
use crate::config::OptionalIntegrationConfig;

const ADAPTER_NAME: &str = "rag_platform";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RagEvidenceRequest {
    pub product_description: String,
    pub jurisdiction: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RagEvidence {
    pub enabled: bool,
    pub citations: Vec<String>,
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RagClient {
    config: OptionalIntegrationConfig,
    http: reqwest::Client,
}

impl RagClient {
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

    pub async fn fetch_evidence(
        &self,
        request: &RagEvidenceRequest,
    ) -> Result<RagEvidence, IntegrationError> {
        let base_url = validate_rag_config(&self.config)?;
        let endpoint = format!("{base_url}/api/search");
        let mut req = self.http.post(&endpoint).json(&json!({
            "query": request.product_description,
            "jurisdiction": request.jurisdiction,
            "top_k": 5
        }));
        if let Some(key) = self
            .config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            req = req.header("x-api-key", key);
        }
        let response = req
            .send()
            .await
            .map_err(|error| IntegrationError::Transport {
                adapter: ADAPTER_NAME,
                detail: error.to_string(),
            })?;
        parse_rag_response(response).await
    }
}

pub async fn collect_evidence(
    config: &OptionalIntegrationConfig,
    request: RagEvidenceRequest,
) -> RagEvidence {
    if !config.enabled {
        return fallback_evidence("rag_disabled");
    }
    let client = match RagClient::new(config.clone()) {
        Ok(client) => client,
        Err(error) => return fallback_evidence(&error.reason_code()),
    };
    match client.fetch_evidence(&request).await {
        Ok(evidence) => evidence,
        Err(error) => fallback_evidence(&error.reason_code()),
    }
}

fn validate_rag_config(config: &OptionalIntegrationConfig) -> Result<String, IntegrationError> {
    if !config.enabled {
        return Err(IntegrationError::Disabled {
            adapter: ADAPTER_NAME,
        });
    }
    normalize_base_url(config.url.as_deref(), ADAPTER_NAME)
}

async fn parse_rag_response(response: reqwest::Response) -> Result<RagEvidence, IntegrationError> {
    let status = response.status().as_u16();
    if !response.status().is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(IntegrationError::HttpStatus {
            adapter: ADAPTER_NAME,
            status,
            body: truncate_body(&body),
        });
    }
    let payload: Value =
        response
            .json()
            .await
            .map_err(|error| IntegrationError::InvalidResponse {
                adapter: ADAPTER_NAME,
                detail: error.to_string(),
            })?;
    Ok(RagEvidence {
        enabled: true,
        citations: extract_citations(&payload),
        fallback_reason: None,
    })
}

fn extract_citations(payload: &Value) -> Vec<String> {
    if let Some(items) = payload.get("citations").and_then(Value::as_array) {
        return items.iter().filter_map(citation_text).collect();
    }
    for key in ["results", "documents"] {
        if let Some(items) = payload.get(key).and_then(Value::as_array) {
            return items.iter().filter_map(citation_text).collect();
        }
    }
    Vec::new()
}

fn citation_text(item: &Value) -> Option<String> {
    if let Some(text) = item.as_str().map(str::trim).filter(|v| !v.is_empty()) {
        return Some(text.to_owned());
    }
    for field in ["citation", "source", "title", "content", "snippet"] {
        if let Some(text) = item
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(text.to_owned());
        }
    }
    None
}

fn fallback_evidence(reason: &str) -> RagEvidence {
    RagEvidence {
        enabled: false,
        citations: Vec::new(),
        fallback_reason: Some(reason.to_owned()),
    }
}
