use axum::{
    extract::State,
    http::HeaderMap,
    response::{Html, IntoResponse, Redirect, Response},
};

use crate::{app::AppState, jobs::workers::integration_health_check};

use super::{
    layout::{escape, page},
    session::ui_context,
};

pub async fn integrations(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if ui_context(&state, &headers).await.is_err() {
        return Redirect::to("/ui/login").into_response();
    }
    let health = integration_health_check(
        &state.ecosystem.rag_platform,
        &state.ecosystem.notification_hub,
        &state.ecosystem.workflow_engine,
    );
    let mut rows = String::new();
    for entry in health {
        let checked = if entry.enabled { " checked" } else { "" };
        rows.push_str(&format!(
            r#"<label><input type="checkbox" disabled{}> {} ({}) — optional and non-blocking until configured</label>"#,
            checked,
            escape(entry.adapter),
            escape(entry.reason)
        ));
    }
    let body = format!(
        r#"<section data-testid="integration-controls">{rows}<p>Optional integrations are disabled by default and never block core classification, review, or audit export flows.</p></section>"#
    );
    Html(page("Integration settings", &body)).into_response()
}
