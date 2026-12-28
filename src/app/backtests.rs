use axum::{extract::State, http::HeaderMap, Json};
use serde::Deserialize;
use serde_json::Value;

use super::AppState;
use crate::{
    auth::{
        authenticate_api_key,
        policies::{can_scope, ResourceAction},
    },
    backtest::{evaluate_backtest, evaluate_release_backtest, LabeledBacktestCase},
    errors::ApiError,
};

#[derive(Debug, Default, Deserialize)]
pub struct RunBacktestRequest {
    pub rule_pack: Option<Value>,
    pub cases: Option<Vec<LabeledBacktestCase>>,
}

pub async fn run_backtest_endpoint(
    State(state): State<AppState>,
    headers: HeaderMap,
    payload: Option<Json<RunBacktestRequest>>,
) -> Result<Json<Value>, ApiError> {
    let context = authenticate_api_key(&state.pool, &headers, &state.api_key_pepper).await?;
    if !can_scope(context.scope, ResourceAction::ClassificationsRead) {
        return Err(ApiError::forbidden(
            "insufficient_scope",
            "API key scope cannot execute backtest evaluation",
        ));
    }
    let request = payload.map(|Json(req)| req).unwrap_or_default();
    let report = match (request.rule_pack, request.cases) {
        (Some(rule_pack), Some(cases)) => evaluate_backtest(&rule_pack, &cases)
            .map_err(|err| ApiError::bad_request("invalid_backtest_input", err.to_string()))?,
        (None, None) => evaluate_release_backtest()
            .map_err(|err| ApiError::bad_request("backtest_failed", err.to_string()))?,
        _ => {
            return Err(ApiError::bad_request(
                "incomplete_backtest_input",
                "provide both rule_pack and cases, or omit both to run the release suite",
            ))
        }
    };
    let json = serde_json::to_value(report).map_err(|_| {
        ApiError::service_unavailable(
            "backtest_serialization_failed",
            "failed to serialize report",
        )
    })?;
    Ok(Json(json))
}
