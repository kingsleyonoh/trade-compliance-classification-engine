use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use trade_compliance_classification_engine::{
    backtest::{
        evaluate_backtest, evaluate_release_backtest, release_labeled_cases, release_rule_pack,
        LabeledBacktestCase,
    },
    config::{OptionalIntegrationConfig, WorkflowEngineConfig},
    events::{dispatcher::OutboxWorkerConfig, outbox::OutboxEvent},
    integrations::{
        client::{EcosystemConfig, IntegrationError},
        health::{optional_health, workflow_health},
        notification_hub::{dispatch_event, NotificationEvent, NotificationHubClient},
        rag::{collect_evidence, RagClient, RagEvidenceRequest},
        workflow::{trigger_high_risk_review, WorkflowEngineClient},
    },
    jobs::workers::integration_health_check,
    reviews::escalation::trigger_manual_high_risk_review,
};

#[derive(Clone)]
struct CapturedRequest {
    api_key: Option<String>,
    body: Value,
}

#[derive(Clone, Default)]
struct MockCapture {
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
}

async fn spawn_mock_server(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback listener should bind");
    let addr = listener.local_addr().expect("local addr should exist");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

fn disabled_optional() -> OptionalIntegrationConfig {
    OptionalIntegrationConfig {
        enabled: false,
        url: None,
        api_key: None,
    }
}

#[tokio::test]
async fn optional_rag_adapter_is_disabled_by_default_and_calls_real_http_when_enabled() {
    let disabled = collect_evidence(
        &disabled_optional(),
        RagEvidenceRequest {
            product_description: "woven cotton shirt".to_owned(),
            jurisdiction: "US".to_owned(),
        },
    )
    .await;
    assert!(!disabled.enabled);
    assert_eq!(disabled.fallback_reason.as_deref(), Some("rag_disabled"));

    let capture = MockCapture::default();
    let app =
        Router::new()
            .route(
                "/api/search",
                post(
                    |State(cap): State<MockCapture>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        cap.hits.fetch_add(1, Ordering::SeqCst);
                        let key = headers
                            .get("x-api-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        cap.requests
                            .lock()
                            .unwrap()
                            .push(CapturedRequest { api_key: key, body });
                        (
                            StatusCode::OK,
                            Json(json!({
                                "results": [
                                    {"citation": "USITC Chapter 62 Note 1"},
                                    {"title": "CBP Ruling NY N301122"}
                                ]
                            })),
                        )
                    },
                ),
            )
            .with_state(capture.clone());
    let base_url = spawn_mock_server(app).await;

    let config = OptionalIntegrationConfig {
        enabled: true,
        url: Some(base_url),
        api_key: Some("placeholder-rag-key".to_owned()),
    };
    let evidence = collect_evidence(
        &config,
        RagEvidenceRequest {
            product_description: "woven cotton shirt".to_owned(),
            jurisdiction: "US".to_owned(),
        },
    )
    .await;
    assert!(evidence.enabled);
    assert_eq!(
        evidence.citations,
        vec![
            "USITC Chapter 62 Note 1".to_owned(),
            "CBP Ruling NY N301122".to_owned()
        ]
    );
    assert_eq!(capture.hits.load(Ordering::SeqCst), 1);
    let recorded = capture.requests.lock().unwrap();
    assert_eq!(recorded[0].api_key.as_deref(), Some("placeholder-rag-key"));
    assert_eq!(recorded[0].body["query"], "woven cotton shirt");
    assert_eq!(recorded[0].body["jurisdiction"], "US");
}

#[tokio::test]
async fn rag_client_maps_http_error_and_collect_evidence_falls_back_non_blocking() {
    let app = Router::new().route(
        "/api/search",
        post(|| async { (StatusCode::SERVICE_UNAVAILABLE, "rag offline") }),
    );
    let base_url = spawn_mock_server(app).await;
    let config = OptionalIntegrationConfig {
        enabled: true,
        url: Some(base_url),
        api_key: None,
    };
    let client = RagClient::new(config.clone()).expect("client should build");
    let err = client
        .fetch_evidence(&RagEvidenceRequest {
            product_description: "ceramic mug".to_owned(),
            jurisdiction: "US".to_owned(),
        })
        .await
        .expect_err("503 must return typed error");
    assert!(err.is_retryable());
    assert!(matches!(
        err,
        IntegrationError::HttpStatus { status: 503, .. }
    ));

    let fallback = collect_evidence(
        &config,
        RagEvidenceRequest {
            product_description: "ceramic mug".to_owned(),
            jurisdiction: "US".to_owned(),
        },
    )
    .await;
    assert!(!fallback.enabled);
    assert!(fallback.citations.is_empty());
    assert_eq!(
        fallback.fallback_reason.as_deref(),
        Some("rag_platform_http_503")
    );
}

#[tokio::test]
async fn notification_hub_dispatches_real_http_and_stays_disabled_without_config() {
    let tenant_id = uuid::Uuid::new_v4();
    let event = NotificationEvent {
        tenant_id,
        event_type: "classification.needs_review".to_owned(),
        payload: json!({"run": "example"}),
    };
    let disabled = dispatch_event(&disabled_optional(), &event).await;
    assert!(!disabled.attempted);
    assert!(!disabled.delivered);
    assert!(disabled.fire_and_forget);
    assert_eq!(disabled.failure_counter_increment, 0);

    let misconfigured = dispatch_event(
        &OptionalIntegrationConfig {
            enabled: true,
            url: Some("https://notify.example.test".to_owned()),
            api_key: None,
        },
        &event,
    )
    .await;
    assert!(!misconfigured.attempted);
    assert!(!misconfigured.delivered);
    assert_eq!(misconfigured.failure_counter_increment, 1);

    let capture = MockCapture::default();
    let app =
        Router::new()
            .route(
                "/api/events",
                post(
                    |State(cap): State<MockCapture>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        cap.hits.fetch_add(1, Ordering::SeqCst);
                        let key = headers
                            .get("x-api-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        cap.requests
                            .lock()
                            .unwrap()
                            .push(CapturedRequest { api_key: key, body });
                        (StatusCode::ACCEPTED, Json(json!({"accepted": true})))
                    },
                ),
            )
            .with_state(capture.clone());
    let base_url = spawn_mock_server(app).await;

    let delivered = dispatch_event(
        &OptionalIntegrationConfig {
            enabled: true,
            url: Some(base_url.clone()),
            api_key: Some("placeholder-hub-key".to_owned()),
        },
        &event,
    )
    .await;
    assert!(delivered.attempted);
    assert!(delivered.delivered);
    assert_eq!(delivered.status_code, Some(202));
    assert_eq!(delivered.failure_counter_increment, 0);
    assert_eq!(capture.hits.load(Ordering::SeqCst), 1);

    let recorded = capture.requests.lock().unwrap();
    assert_eq!(recorded[0].api_key.as_deref(), Some("placeholder-hub-key"));
    assert_eq!(
        recorded[0].body["event_type"],
        "classification.needs_review"
    );
    assert_eq!(recorded[0].body["tenant_id"], tenant_id.to_string());
    assert_eq!(
        recorded[0].body["source"],
        "trade-compliance-classification-engine"
    );
}

#[tokio::test]
async fn notification_hub_client_enforces_bounded_timeout() {
    let app = Router::new().route(
        "/api/events",
        post(|| async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            StatusCode::OK
        }),
    );
    let base_url = spawn_mock_server(app).await;
    let client = NotificationHubClient::with_timeouts(
        OptionalIntegrationConfig {
            enabled: true,
            url: Some(base_url),
            api_key: Some("placeholder-hub-key".to_owned()),
        },
        Duration::from_millis(100),
        Duration::from_millis(120),
    )
    .expect("client should build");

    let err = client
        .send_event(
            uuid::Uuid::new_v4(),
            &NotificationEvent {
                tenant_id: uuid::Uuid::new_v4(),
                event_type: "classification.completed".to_owned(),
                payload: json!({}),
            },
        )
        .await
        .expect_err("slow server must trip bounded request timeout");
    assert!(err.is_retryable());
    assert!(matches!(err, IntegrationError::Transport { .. }));
}

#[tokio::test]
async fn workflow_adapter_dispatches_real_http_and_parses_execution_id() {
    let tenant_id = uuid::Uuid::new_v4();
    let run_id = uuid::Uuid::new_v4();
    let disabled = trigger_high_risk_review(
        &WorkflowEngineConfig {
            enabled: false,
            url: None,
            api_key: None,
            high_risk_review_id: None,
        },
        tenant_id,
        run_id,
        json!({}),
    )
    .await;
    assert!(!disabled.attempted);
    assert_eq!(disabled.reason.as_deref(), Some("workflow_engine_disabled"));

    let capture = MockCapture::default();
    let app =
        Router::new()
            .route(
                "/api/workflows/wf-high-risk/execute",
                post(
                    |State(cap): State<MockCapture>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        cap.hits.fetch_add(1, Ordering::SeqCst);
                        let key = headers
                            .get("x-api-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        cap.requests
                            .lock()
                            .unwrap()
                            .push(CapturedRequest { api_key: key, body });
                        (
                            StatusCode::CREATED,
                            Json(json!({"execution_id": "exec-real-9876"})),
                        )
                    },
                ),
            )
            .with_state(capture.clone());
    let base_url = spawn_mock_server(app).await;

    let configured = WorkflowEngineConfig {
        enabled: true,
        url: Some(base_url.clone()),
        api_key: Some("placeholder-wf-key".to_owned()),
        high_risk_review_id: Some("wf-high-risk".to_owned()),
    };
    let triggered = trigger_manual_high_risk_review(&configured, tenant_id, run_id).await;
    assert!(triggered.attempted);
    assert_eq!(triggered.status_code, Some(201));
    assert_eq!(triggered.execution_id.as_deref(), Some("exec-real-9876"));
    assert_eq!(capture.hits.load(Ordering::SeqCst), 1);

    {
        let recorded = capture.requests.lock().unwrap();
        assert_eq!(recorded[0].api_key.as_deref(), Some("placeholder-wf-key"));
        assert_eq!(
            recorded[0].body["input"]["classification_run_id"],
            run_id.to_string()
        );
    }

    let bad_client = WorkflowEngineClient::new(WorkflowEngineConfig {
        enabled: true,
        url: Some(base_url),
        api_key: Some("placeholder-wf-key".to_owned()),
        high_risk_review_id: Some("missing-workflow".to_owned()),
    })
    .expect("client should build");
    let err = bad_client
        .trigger_high_risk_review(tenant_id, run_id, json!({}))
        .await
        .expect_err("404 must fail with typed HttpStatus");
    assert!(!err.is_retryable());
    assert!(matches!(
        err,
        IntegrationError::HttpStatus { status: 404, .. }
    ));
}

#[test]
fn integration_health_check_reports_optional_adapters_as_non_blocking() {
    let health = integration_health_check(
        &disabled_optional(),
        &disabled_optional(),
        &WorkflowEngineConfig {
            enabled: false,
            url: None,
            api_key: None,
            high_risk_review_id: None,
        },
    );
    assert_eq!(health.len(), 3);
    assert!(health
        .iter()
        .all(|entry| entry.non_blocking && entry.healthy));
    assert_eq!(
        optional_health("rag_platform", &disabled_optional()).reason,
        "disabled"
    );
    assert_eq!(
        workflow_health(&WorkflowEngineConfig {
            enabled: false,
            url: None,
            api_key: None,
            high_risk_review_id: None
        })
        .reason,
        "disabled"
    );
}

#[test]
fn backtest_runs_real_classification_engine_and_detects_mismatches_and_denied_goods() {
    let report = evaluate_release_backtest().expect("release backtest should evaluate");
    assert!(report.passed);
    assert_eq!(report.total, 20);
    assert_eq!(report.exact_matches, 19);
    assert_eq!(report.mismatches, 1);
    assert!((report.exact_code_accuracy - 0.95).abs() < 1e-9);
    assert_eq!(report.review_count, 1);
    assert!((report.review_rate - 0.05).abs() < 1e-9);
    assert_eq!(report.false_low_risk_denied, 0);
    assert_eq!(report.explained_cases, 20);
    assert!((report.explainability_coverage - 1.0).abs() < 1e-9);
    assert!(report
        .confusion_matrix
        .iter()
        .any(|entry| entry.expected_code == "6206.90"
            && entry.predicted_code == "<none>"
            && entry.count == 1));

    // Negative 1: mutating the rule pack changes predicted codes and drops accuracy below gate
    let broken_pack = json!({
        "rules": [
            {"id": "wrong-shirt", "code": "9999.99", "contains": "woven cotton shirt", "confidence": 0.93, "risk_band": "low"}
        ]
    });
    let mutated = evaluate_backtest(&broken_pack, &release_labeled_cases())
        .expect("mutated pack should evaluate");
    assert!(!mutated.passed);
    assert_eq!(mutated.exact_matches, 0);
    assert_eq!(mutated.mismatches, 20);
    assert!(mutated
        .confusion_matrix
        .iter()
        .any(|entry| entry.expected_code == "6205.20"
            && entry.predicted_code == "9999.99"
            && entry.count == 8));

    // Negative 2: denied goods classified as low risk must fail gate even if code matches
    let dangerous_pack = json!({
        "rules": [
            {"id": "unsafe-gyro", "code": "9014.20", "contains": "tactical gyroscope", "confidence": 0.95, "risk_band": "low"}
        ]
    });
    let denied_failure = evaluate_backtest(
        &dangerous_pack,
        &[LabeledBacktestCase {
            sku: "DENIED-LOW".to_owned(),
            product: json!({"description": "export controlled tactical gyroscope"}),
            expected_code: Some("9014.20".to_owned()),
            denied_goods: true,
        }],
    )
    .expect("denied goods case should evaluate");
    assert!(!denied_failure.passed);
    assert_eq!(denied_failure.exact_matches, 1);
    assert_eq!(denied_failure.false_low_risk_denied, 1);

    // Negative 3: excessive low-confidence review rate fails gate
    let low_conf_pack = json!({
        "rules": [
            {"id": "low-conf", "code": "6205.20", "contains": "shirt", "confidence": 0.70, "risk_band": "medium"}
        ]
    });
    let review_failure = evaluate_backtest(
        &low_conf_pack,
        &[LabeledBacktestCase {
            sku: "LOW-CONF-1".to_owned(),
            product: json!({"description": "cotton shirt"}),
            expected_code: Some("6205.20".to_owned()),
            denied_goods: false,
        }],
    )
    .expect("low confidence case should evaluate");
    assert!(!review_failure.passed);
    assert_eq!(review_failure.review_count, 1);
    assert!((review_failure.review_rate - 1.0).abs() < 1e-9);
    assert_eq!(
        review_failure.case_results[0].failure_reason.as_deref(),
        Some("low_confidence")
    );
}

#[test]
fn release_rule_pack_exposes_rules_and_outbox_event_tracks_attempts() {
    assert!(release_rule_pack()["rules"].as_array().unwrap().len() >= 5);
    let mut event = OutboxEvent::new(uuid::Uuid::new_v4(), "notification.dispatch");
    assert_eq!(event.attempts, 0);
    event.mark_attempted();
    assert_eq!(event.attempts, 1);

    let cfg_a = OutboxWorkerConfig::default();
    let cfg_b = OutboxWorkerConfig::default();
    assert_ne!(cfg_a.worker_id, cfg_b.worker_id);
    assert_ne!(cfg_a.worker_id, "local-outbox-worker");
    assert_eq!(cfg_a.batch_limit, 10);
    assert!(cfg_a.lease_for >= Duration::from_secs(120));

    let slow_eco = EcosystemConfig {
        request_timeout: Duration::from_secs(20),
        ..EcosystemConfig::disabled()
    };
    let scaled = OutboxWorkerConfig::for_ecosystem(&slow_eco);
    assert!(scaled.lease_for >= Duration::from_secs(220));
}

#[tokio::test]
async fn http_client_does_not_follow_redirects_to_protect_api_keys() {
    let target_hits = Arc::new(AtomicUsize::new(0));
    let target_counter = target_hits.clone();
    let target_app = Router::new().route(
        "/api/events",
        post(move || {
            let target_counter = target_counter.clone();
            async move {
                target_counter.fetch_add(1, Ordering::SeqCst);
                StatusCode::ACCEPTED
            }
        }),
    );
    let target_url = spawn_mock_server(target_app).await;
    let redirect_location = format!("{target_url}/api/events");

    let redirect_app = Router::new().route(
        "/api/events",
        post(move || {
            let location = redirect_location.clone();
            async move { (StatusCode::TEMPORARY_REDIRECT, [("location", location)]) }
        }),
    );
    let redirect_url = spawn_mock_server(redirect_app).await;

    let client = NotificationHubClient::new(OptionalIntegrationConfig {
        enabled: true,
        url: Some(redirect_url),
        api_key: Some("placeholder-hub-key".to_owned()),
    })
    .expect("client should build");

    let err = client
        .send_event(
            uuid::Uuid::new_v4(),
            &NotificationEvent {
                tenant_id: uuid::Uuid::new_v4(),
                event_type: "redirect.check".to_owned(),
                payload: json!({}),
            },
        )
        .await
        .expect_err("307 redirect must not be followed");
    assert!(matches!(
        err,
        IntegrationError::HttpStatus { status: 307, .. }
    ));
    assert_eq!(target_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn workflow_client_rejects_unsafe_workflow_ids() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let app = Router::new().fallback(post(move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            (StatusCode::CREATED, Json(json!({"execution_id": "bad"})))
        }
    }));
    let base_url = spawn_mock_server(app).await;

    for bad_id in [
        "", ".", "..", "../admin", "wf/1", "wf?x=1", "wf#frag", "a..b", "wf space",
    ] {
        let client = WorkflowEngineClient::new(WorkflowEngineConfig {
            enabled: true,
            url: Some(base_url.clone()),
            api_key: Some("placeholder-wf-key".to_owned()),
            high_risk_review_id: Some(bad_id.to_owned()),
        })
        .expect("client should build");
        let err = client
            .trigger_high_risk_review(uuid::Uuid::new_v4(), uuid::Uuid::new_v4(), json!({}))
            .await
            .expect_err("unsafe workflow_id must be rejected");
        assert!(
            matches!(err, IntegrationError::Misconfigured { .. }),
            "expected Misconfigured for {bad_id:?}, got {err:?}"
        );
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}
