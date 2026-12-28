use std::net::IpAddr;

use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::workflow::is_valid_workflow_id;
use crate::errors::ApiError;

pub const RUNTIME_CONFIG_NOTE: &str = "Database integration settings store tenant-scoped metadata only; active runtime adapters and credentials are configured via operator environment variables.";

const ALLOWED_CONFIG_KEYS: &[&str] = &[
    "base_url",
    "url",
    "workflow_id",
    "timeout_ms",
    "notes",
    "channel",
    "namespace",
];

pub fn validate_integration_config(config: &Value) -> Result<(), ApiError> {
    let Some(map) = config.as_object() else {
        return Err(ApiError::bad_request(
            "invalid_integration_config",
            "integration config must be a JSON object",
        ));
    };
    for (key, value) in map {
        validate_config_entry(key, value)?;
    }
    Ok(())
}

fn validate_config_entry(key: &str, value: &Value) -> Result<(), ApiError> {
    if is_forbidden_secret_key(key) {
        return Err(ApiError::bad_request(
            "secret_in_integration_config",
            "raw secrets are not permitted in integration config; configure credentials via operator environment variables",
        ));
    }
    if !ALLOWED_CONFIG_KEYS.contains(&key) {
        return Err(ApiError::bad_request(
            "unsupported_integration_config_key",
            format!("unsupported integration config key: {key}"),
        ));
    }
    validate_config_value(key, value)
}

fn is_forbidden_secret_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "api_key" | "apikey" | "token" | "secret" | "password" | "authorization"
    ) || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("secret")
        || lower.contains("token")
        || lower.contains("password")
        || lower.contains("authorization")
}

fn validate_config_value(key: &str, value: &Value) -> Result<(), ApiError> {
    match key {
        "url" | "base_url" => {
            let raw = value.as_str().ok_or_else(|| {
                ApiError::bad_request("invalid_integration_url", format!("{key} must be a string"))
            })?;
            validate_metadata_url(raw)
        }
        "workflow_id" => {
            let raw = value.as_str().map(str::trim).unwrap_or("");
            if !is_valid_workflow_id(raw) {
                return Err(ApiError::bad_request(
                    "invalid_workflow_id",
                    "workflow_id must use ASCII [A-Za-z0-9._-] without '..'",
                ));
            }
            Ok(())
        }
        "timeout_ms" => match value.as_u64() {
            Some(ms) if (50..=120_000).contains(&ms) => Ok(()),
            _ => Err(ApiError::bad_request(
                "invalid_timeout_ms",
                "timeout_ms must be an integer between 50 and 120000",
            )),
        },
        _ => match value.as_str() {
            Some(text) if text.len() <= 512 => Ok(()),
            _ => Err(ApiError::bad_request(
                "invalid_integration_config_value",
                format!("{key} must be a string up to 512 characters"),
            )),
        },
    }
}

fn validate_metadata_url(raw: &str) -> Result<(), ApiError> {
    let trimmed = raw.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(ApiError::bad_request(
            "invalid_integration_url",
            "integration URL must start with http:// or https://",
        ));
    }
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err(ApiError::bad_request(
            "invalid_integration_url",
            "integration URL must not contain embedded credentials",
        ));
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| {
        ApiError::bad_request("invalid_integration_url", "integration URL is malformed")
    })?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(ApiError::bad_request(
            "invalid_integration_url",
            "integration URL must use http:// or https:// without userinfo",
        ));
    }
    let host = parsed.host_str().ok_or_else(|| {
        ApiError::bad_request(
            "invalid_integration_url",
            "integration URL must include a host",
        )
    })?;
    reject_disallowed_host(host)
}

fn reject_disallowed_host(host: &str) -> Result<(), ApiError> {
    let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        let blocked = match ip {
            IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified(),
            IpAddr::V6(v6) => {
                (v6.segments()[0] & 0xffc0) == 0xfe80
                    || v6.is_unspecified()
                    || v6
                        .to_ipv4_mapped()
                        .is_some_and(|v4| v4.is_link_local() || v4.is_unspecified())
            }
        };
        if blocked {
            return Err(ApiError::bad_request(
                "disallowed_integration_host",
                "link-local and cloud metadata hosts are not allowed",
            ));
        }
        return Ok(());
    }
    let domain = host.trim_end_matches('.').to_ascii_lowercase();
    if domain == "metadata.google.internal"
        || domain.ends_with(".metadata.google.internal")
        || domain == "metadata.goog"
        || domain == "metadata"
    {
        return Err(ApiError::bad_request(
            "disallowed_integration_host",
            "cloud metadata hosts are not allowed",
        ));
    }
    Ok(())
}

pub async fn upsert_integration_setting(
    pool: &PgPool,
    tenant_id: Uuid,
    provider: &str,
    enabled: bool,
    config: Value,
    secret_ref: Option<&str>,
) -> Result<Value, ApiError> {
    let row = sqlx::query("INSERT INTO integration_settings (tenant_id, provider, enabled, config, secret_ref, last_status, updated_at) VALUES ($1,$2,$3,$4,$5,'unknown',now()) ON CONFLICT (tenant_id, provider) DO UPDATE SET enabled=EXCLUDED.enabled, config=EXCLUDED.config, secret_ref=EXCLUDED.secret_ref, updated_at=now() RETURNING id, tenant_id, provider, enabled, config, secret_ref, last_checked_at::text AS last_checked_at, last_status, created_at::text AS created_at, updated_at::text AS updated_at")
        .bind(tenant_id)
        .bind(provider)
        .bind(enabled)
        .bind(config)
        .bind(secret_ref)
        .fetch_one(pool)
        .await
        .map_err(ApiError::from_sqlx)?;
    Ok(setting_json(row))
}

pub async fn list_integration_settings(
    pool: &PgPool,
    tenant_id: Uuid,
) -> Result<Vec<Value>, ApiError> {
    let rows = sqlx::query("SELECT id, tenant_id, provider, enabled, config, secret_ref, last_checked_at::text AS last_checked_at, last_status, created_at::text AS created_at, updated_at::text AS updated_at FROM integration_settings WHERE tenant_id=$1 ORDER BY provider")
        .bind(tenant_id)
        .fetch_all(pool)
        .await
        .map_err(ApiError::from_sqlx)?;
    Ok(rows.into_iter().map(setting_json).collect())
}

fn setting_json(row: sqlx::postgres::PgRow) -> Value {
    let secret_ref: Option<String> = row.get("secret_ref");
    let secret_ref_configured = secret_ref
        .as_deref()
        .map(str::trim)
        .is_some_and(|v| !v.is_empty());
    json!({
        "id": row.get::<Uuid, _>("id"),
        "tenant_id": row.get::<Uuid, _>("tenant_id"),
        "provider": row.get::<String, _>("provider"),
        "enabled": row.get::<bool, _>("enabled"),
        "config": row.get::<Value, _>("config"),
        "secret_ref_configured": secret_ref_configured,
        "last_checked_at": row.get::<Option<String>, _>("last_checked_at"),
        "last_status": row.get::<Option<String>, _>("last_status"),
        "created_at": row.get::<String, _>("created_at"),
        "updated_at": row.get::<String, _>("updated_at"),
        "runtime_configuration_note": RUNTIME_CONFIG_NOTE
    })
}
