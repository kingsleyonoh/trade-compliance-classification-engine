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

pub const MAX_BACKTEST_CASES: usize = 500;
pub const MAX_BACKTEST_RULES: usize = 500;

#[derive(Debug, Default, Deserialize)]
pub struct RunBacktestRequest {
    pub rule_pack: Option<Value>,
    pub cases: Option<Vec<LabeledBacktestCase>>,
}

enum BacktestInput {
    Release,
    Custom {
        rule_pack: Value,
        cases: Vec<LabeledBacktestCase>,
    },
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
    let input = parse_backtest_input(request)?;
    let report = tokio::task::spawn_blocking(move || match input {
        BacktestInput::Release => evaluate_release_backtest(),
        BacktestInput::Custom { rule_pack, cases } => evaluate_backtest(&rule_pack, &cases),
    })
    .await
    .map_err(|_| ApiError::service_unavailable("backtest_worker_failed", "backtest task panicked"))?
    .map_err(|err| ApiError::bad_request("invalid_backtest_input", err.to_string()))?;
    let json = serde_json::to_value(report).map_err(|_| {
        ApiError::service_unavailable(
            "backtest_serialization_failed",
            "failed to serialize report",
        )
    })?;
    Ok(Json(json))
}

fn parse_backtest_input(request: RunBacktestRequest) -> Result<BacktestInput, ApiError> {
    match (request.rule_pack, request.cases) {
        (None, None) => Ok(BacktestInput::Release),
        (Some(rule_pack), Some(cases)) => {
            if cases.len() > MAX_BACKTEST_CASES {
                return Err(ApiError::bad_request(
                    "backtest_cases_limit_exceeded",
                    format!("at most {MAX_BACKTEST_CASES} backtest cases are allowed per request"),
                ));
            }
            if rule_pack
                .get("rules")
                .and_then(Value::as_array)
                .is_some_and(|rules| rules.len() > MAX_BACKTEST_RULES)
            {
                return Err(ApiError::bad_request(
                    "backtest_rules_limit_exceeded",
                    format!("at most {MAX_BACKTEST_RULES} rules are allowed per backtest request"),
                ));
            }
            Ok(BacktestInput::Custom { rule_pack, cases })
        }
        _ => Err(ApiError::bad_request(
            "incomplete_backtest_input",
            "provide both rule_pack and cases, or omit both to run the release suite",
        )),
    }
}
