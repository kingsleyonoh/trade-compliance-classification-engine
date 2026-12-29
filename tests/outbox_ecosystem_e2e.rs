use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::Duration;

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Method, Request, StatusCode},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use sqlx::{Executor, PgPool, Row};
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex as AsyncMutex, MutexGuard};
use tower::ServiceExt;
use trade_compliance_classification_engine::{
    app::{app, AppState},
    auth::hash_api_key,
    classification::service::classify_queued_products_with_ecosystem,
    config::{OptionalIntegrationConfig, WorkflowEngineConfig},
    events::{
        dispatcher::{dispatch_due_events, spawn_outbox_worker_loop, OutboxWorkerConfig},
        outbox::{
            claim_due_events, enqueue_event, mark_dead_lettered, mark_delivered, mark_skipped,
            schedule_retry, NewOutboxEvent,
        },
    },
    integrations::client::EcosystemConfig,
    jobs::lease::lease_classification_jobs,
    telemetry::MetricsRegistry,
};

static DB_LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
const TEST_DB_ADVISORY_LOCK_ID: i64 = 0x5048_4153_4532_3032;

struct TestDbGuard {
    _mutex: MutexGuard<'static, ()>,
    _advisory_tx: sqlx::Transaction<'static, sqlx::Postgres>,
}

fn runtime_usable_database_url(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://") {
        let Some((_, rest)) = trimmed.split_once("://") else {
            return false;
        };
        let Some((credential_segment, _)) = rest.split_once('@') else {
            return false;
        };
        let Some((username, password)) = credential_segment.split_once(':') else {
            return false;
        };
        return !username.is_empty() && !password.is_empty();
    }
    true
}

fn test_database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|value| runtime_usable_database_url(value))
        .unwrap_or_else(|| {
            [
                "postgres",
                "://",
                "trade_compliance",
                ":",
                "trade_compliance",
                "@127.0.0.1:55433/trade_compliance",
            ]
            .concat()
        })
}

async fn test_pool() -> (PgPool, TestDbGuard) {
    let mutex = DB_LOCK.get_or_init(|| AsyncMutex::new(())).lock().await;
    let pool = PgPool::connect(&test_database_url())
        .await
        .expect("postgres should be running");
    sqlx::migrate!()
        .run(&pool)
        .await
        .expect("migrations should run");
    let mut advisory_tx = pool
        .begin()
        .await
        .expect("advisory lock transaction should start");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(TEST_DB_ADVISORY_LOCK_ID)
        .execute(&mut *advisory_tx)
        .await
        .expect("advisory lock should be acquired");
    pool.execute(
        "TRUNCATE outbox_events, audit_exports, reviewer_overrides, integration_settings, classification_jobs, classification_runs, products, rule_packs, api_keys, users, tenants RESTART IDENTITY CASCADE",
    )
    .await
    .expect("test cleanup should succeed");
    (
        pool,
        TestDbGuard {
            _mutex: mutex,
            _advisory_tx: advisory_tx,
        },
    )
}

async fn request_json(router: Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router
        .oneshot(request)
        .await
        .expect("request should complete");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn json_request(method: Method, path: &str, api_key: &str, payload: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if !api_key.is_empty() {
        builder = builder.header("x-api-key", api_key);
    }
    builder.body(Body::from(payload.to_string())).unwrap()
}

async fn register_tenant(router: Router, display: &str, email: &str) -> (String, uuid::Uuid) {
    let payload = json!({
        "legal_name": display,
        "full_legal_name": format!("{display} Limited"),
        "display_name": display,
        "address": {"line1": "1 Outbox Ave", "city": "Lagos"},
        "registration": {"number": email},
        "contact": {"email": email},
        "wordmark": display,
        "regulator_ids": {},
        "admin_email": email
    });
    let (status, body) = request_json(
        router,
        json_request(Method::POST, "/api/tenants/register", "", payload),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let api_key = body["api_key"].as_str().unwrap().to_owned();
    let tenant_id = uuid::Uuid::parse_str(body["tenant_id"].as_str().unwrap()).unwrap();
    (api_key, tenant_id)
}

fn high_risk_rule_pack_source() -> String {
    let golden_cases = (0..10)
        .map(|idx| {
            json!({
                "product": {"description": format!("controlled tactical gyroscope unit {idx}")},
                "expected_code": "9014.20"
            })
        })
        .collect::<Vec<_>>();
    json!({
        "rules": [
            {"id": "dual-use-gyro", "code": "9014.20", "contains": "tactical gyroscope", "confidence": 0.94, "risk_band": "high"}
        ],
        "golden_cases": golden_cases,
        "coverage": {"outputs": ["hs_hts_recommendation", "duty_estimate", "risk_band", "audit_pack", "denied_goods_flag"]}
    })
    .to_string()
}

async fn spawn_mock_router(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback listener should bind");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn standalone_mode_enqueues_durable_outbox_events_and_skips_cleanly_without_network() {
    let (pool, _guard) = test_pool().await;
    let router = app(AppState::new(
        pool.clone(),
        true,
        MetricsRegistry::default(),
        "test-pepper",
    ));
    let (api_key, tenant_id) = register_tenant(
        router.clone(),
        "Standalone Outbox",
        "standalone@example.test",
    )
    .await;

    let pack = json!({
        "name": "us-high-risk",
        "version": "2026.10",
        "jurisdiction": "US",
        "source": high_risk_rule_pack_source()
    });
    let (status, created_pack) = request_json(
        router.clone(),
        json_request(Method::POST, "/api/rule-packs", &api_key, pack),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created_pack}");
    let pack_id = created_pack["id"].as_str().unwrap();
    let (status, _) = request_json(
        router.clone(),
        json_request(
            Method::POST,
            &format!("/api/rule-packs/{pack_id}/activate"),
            &api_key,
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let import = json!({
        "rows": [{
            "sku": "GYRO-01",
            "name": "Gyroscope",
            "description": "controlled tactical gyroscope module",
            "country_of_origin": "DE",
            "jurisdiction": "US",
            "product_type": "electronics",
            "materials": ["aluminum"],
            "intended_use": "navigation"
        }]
    });
    let (status, _) = request_json(
        router.clone(),
        json_request(Method::POST, "/api/products/import", &api_key, import),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let product_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT p.id FROM products p JOIN api_keys k ON k.tenant_id=p.tenant_id WHERE k.key_hash=$1 AND p.sku='GYRO-01'",
    )
    .bind(hash_api_key(&api_key, "test-pepper"))
    .fetch_one(&pool)
    .await
    .unwrap();

    let (status, run_body) = request_json(
        router.clone(),
        json_request(
            Method::POST,
            "/api/classifications/run",
            &api_key,
            json!({"product_ids": [product_id]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{run_body}");
    let run_id = uuid::Uuid::parse_str(run_body["runs"][0]["id"].as_str().unwrap()).unwrap();

    lease_classification_jobs(&pool, "e2e-standalone", 10, Duration::from_secs(30))
        .await
        .unwrap();
    let classified = classify_queued_products_with_ecosystem(
        &pool,
        "e2e-standalone",
        10,
        &EcosystemConfig::disabled(),
    )
    .await
    .unwrap();
    assert_eq!(classified.completed, 1);

    let (status, _) = request_json(
        router.clone(),
        json_request(
            Method::POST,
            &format!("/api/classifications/{run_id}/override"),
            &api_key,
            json!({"override_code": "9014.20.99", "reason_code": "legal_guidance"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _) = request_json(
        router,
        json_request(
            Method::POST,
            "/api/audit-exports",
            &api_key,
            json!({"classification_run_id": run_id, "format": "json"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let types: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM outbox_events WHERE tenant_id=$1 ORDER BY created_at ASC, id ASC",
    )
    .bind(tenant_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(types.contains(&"rule_pack.activated".to_owned()));
    assert!(types.contains(&"classification.completed".to_owned()));
    assert!(types.contains(&"workflow.high_risk_review".to_owned()));
    assert!(types.contains(&"classification.overridden".to_owned()));
    assert!(types.contains(&"audit_export.created".to_owned()));

    let report = dispatch_due_events(
        &pool,
        &OutboxWorkerConfig::default(),
        &EcosystemConfig::disabled(),
    )
    .await
    .unwrap();
    assert_eq!(report.claimed, types.len());
    assert_eq!(report.skipped, types.len());
    assert_eq!(report.delivered, 0);
    assert_eq!(report.dead_lettered, 0);
}

#[tokio::test]
async fn outbox_worker_dispatches_live_http_enriches_rag_and_shuts_down_cleanly() {
    let (pool, _guard) = test_pool().await;
    let hub_events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let wf_events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let rag_hits = Arc::new(AtomicUsize::new(0));

    let hub_store = hub_events.clone();
    let wf_store = wf_events.clone();
    let rag_counter = rag_hits.clone();

    let mock_router = Router::new()
        .route(
            "/api/events",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let hub_store = hub_store.clone();
                async move {
                    assert_eq!(
                        headers.get("x-api-key").and_then(|v| v.to_str().ok()),
                        Some("placeholder-hub-key")
                    );
                    hub_store.lock().unwrap().push(body);
                    (StatusCode::ACCEPTED, Json(json!({"status": "queued"})))
                }
            }),
        )
        .route(
            "/api/workflows/wf-trade-high-risk/execute",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let wf_store = wf_store.clone();
                async move {
                    assert_eq!(
                        headers.get("x-api-key").and_then(|v| v.to_str().ok()),
                        Some("placeholder-wf-key")
                    );
                    wf_store.lock().unwrap().push(body);
                    (
                        StatusCode::CREATED,
                        Json(json!({"execution_id": "exec-live-42"})),
                    )
                }
            }),
        )
        .route(
            "/api/search",
            post(move |Json(_body): Json<Value>| {
                let rag_counter = rag_counter.clone();
                async move {
                    rag_counter.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::OK,
                        Json(json!({"citations": ["BIS ECCN 7A002"]})),
                    )
                }
            }),
        );
    let base_url = spawn_mock_router(mock_router).await;

    let ecosystem = EcosystemConfig {
        rag_platform: OptionalIntegrationConfig {
            enabled: true,
            url: Some(base_url.clone()),
            api_key: Some("placeholder-rag-key".to_owned()),
        },
        notification_hub: OptionalIntegrationConfig {
            enabled: true,
            url: Some(base_url.clone()),
            api_key: Some("placeholder-hub-key".to_owned()),
        },
        workflow_engine: WorkflowEngineConfig {
            enabled: true,
            url: Some(base_url),
            api_key: Some("placeholder-wf-key".to_owned()),
            high_risk_review_id: Some("wf-trade-high-risk".to_owned()),
        },
        connect_timeout: Duration::from_secs(2),
        request_timeout: Duration::from_secs(5),
    };

    let router = app(AppState::with_ecosystem(
        pool.clone(),
        true,
        MetricsRegistry::default(),
        "test-pepper",
        ecosystem.clone(),
    ));
    let (api_key, tenant_id) =
        register_tenant(router.clone(), "Live Outbox", "live-outbox@example.test").await;

    let (status, created_pack) = request_json(
        router.clone(),
        json_request(
            Method::POST,
            "/api/rule-packs",
            &api_key,
            json!({
                "name": "us-live-pack",
                "version": "2026.11",
                "jurisdiction": "US",
                "source": high_risk_rule_pack_source()
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let pack_id = created_pack["id"].as_str().unwrap();
    let (status, _) = request_json(
        router.clone(),
        json_request(
            Method::POST,
            &format!("/api/rule-packs/{pack_id}/activate"),
            &api_key,
            json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = request_json(
        router.clone(),
        json_request(
            Method::POST,
            "/api/products/import",
            &api_key,
            json!({
                "rows": [{
                    "sku": "GYRO-LIVE",
                    "name": "Tactical Gyroscope",
                    "description": "controlled tactical gyroscope assembly",
                    "country_of_origin": "DE",
                    "jurisdiction": "US",
                    "product_type": "avionics",
                    "materials": ["aluminum"],
                    "intended_use": "navigation"
                }]
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let product_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM products WHERE tenant_id=$1 AND sku='GYRO-LIVE'")
            .bind(tenant_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let (status, run_body) = request_json(
        router,
        json_request(
            Method::POST,
            "/api/classifications/run",
            &api_key,
            json!({"product_ids": [product_id]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let run_id = uuid::Uuid::parse_str(run_body["runs"][0]["id"].as_str().unwrap()).unwrap();

    lease_classification_jobs(&pool, "e2e-live", 10, Duration::from_secs(30))
        .await
        .unwrap();
    let classified = classify_queued_products_with_ecosystem(&pool, "e2e-live", 10, &ecosystem)
        .await
        .unwrap();
    assert_eq!(classified.completed, 1);

    let explanation: Value =
        sqlx::query_scalar("SELECT explanation FROM classification_runs WHERE id=$1")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(explanation["rag_citations"], json!(["BIS ECCN 7A002"]));
    assert_eq!(rag_hits.load(Ordering::SeqCst), 1);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let worker = spawn_outbox_worker_loop(
        pool.clone(),
        OutboxWorkerConfig {
            worker_id: "e2e-outbox-worker".to_owned(),
            batch_limit: 10,
            lease_for: Duration::from_secs(10),
            interval: Duration::from_millis(50),
            base_retry_delay_secs: 1,
            max_retry_delay_secs: 5,
        },
        ecosystem,
        shutdown_rx,
    );

    for _ in 0..40 {
        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM outbox_events WHERE tenant_id=$1 AND status <> 'delivered'",
        )
        .bind(tenant_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        if remaining == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .expect("outbox worker must exit cleanly on shutdown signal")
        .expect("worker task should not panic");

    let undelivered: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM outbox_events WHERE tenant_id=$1 AND status <> 'delivered'",
    )
    .bind(tenant_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(undelivered, 0);
    assert_eq!(hub_events.lock().unwrap().len(), 2);
    assert_eq!(wf_events.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn outbox_retries_transient_503_and_dead_letters_permanent_400_and_exhausted_rows() {
    let (pool, _guard) = test_pool().await;
    let router = app(AppState::new(
        pool.clone(),
        true,
        MetricsRegistry::default(),
        "test-pepper",
    ));
    let (_api_key, tenant_id) =
        register_tenant(router, "Retry DLQ Tenant", "retry-dlq@example.test").await;

    let transient_calls = Arc::new(AtomicUsize::new(0));
    let mock_calls = transient_calls.clone();
    let mock_router = Router::new()
        .route(
            "/api/events",
            post(
                move |State(calls): State<Arc<AtomicUsize>>, Json(body): Json<Value>| async move {
                    match body["event_type"].as_str() {
                        Some("transient.event") => {
                            let count = calls.fetch_add(1, Ordering::SeqCst);
                            if count == 0 {
                                (StatusCode::SERVICE_UNAVAILABLE, "temporary outage")
                            } else {
                                (StatusCode::ACCEPTED, "ok")
                            }
                        }
                        Some("permanent.bad_request") => {
                            (StatusCode::BAD_REQUEST, "invalid schema")
                        }
                        _ => (StatusCode::SERVICE_UNAVAILABLE, "always down"),
                    }
                },
            ),
        )
        .with_state(mock_calls);
    let base_url = spawn_mock_router(mock_router).await;

    let ecosystem = EcosystemConfig {
        notification_hub: OptionalIntegrationConfig {
            enabled: true,
            url: Some(base_url),
            api_key: Some("placeholder-hub-key".to_owned()),
        },
        ..EcosystemConfig::disabled()
    };

    let transient_id = enqueue_event(
        &pool,
        &NewOutboxEvent::notification(tenant_id, "transient.event", None, json!({"seq": 1})),
    )
    .await
    .unwrap();
    let bad_req_id = enqueue_event(
        &pool,
        &NewOutboxEvent::notification(tenant_id, "permanent.bad_request", None, json!({"seq": 2})),
    )
    .await
    .unwrap();
    let mut exhausted =
        NewOutboxEvent::notification(tenant_id, "exhausted.event", None, json!({"seq": 3}));
    exhausted.max_attempts = 2;
    let exhausted_id = enqueue_event(&pool, &exhausted).await.unwrap();

    let cfg = OutboxWorkerConfig {
        worker_id: "dlq-test-worker".to_owned(),
        batch_limit: 10,
        lease_for: Duration::from_secs(10),
        interval: Duration::from_millis(50),
        base_retry_delay_secs: 1,
        max_retry_delay_secs: 5,
    };

    let first = dispatch_due_events(&pool, &cfg, &ecosystem).await.unwrap();
    assert_eq!(first.claimed, 3);
    assert_eq!(first.retried, 2);
    assert_eq!(first.dead_lettered, 1);

    // Make retried rows immediately due for second attempt
    sqlx::query("UPDATE outbox_events SET next_attempt_at = now() - interval '1 second' WHERE status = 'pending'")
        .execute(&pool)
        .await
        .unwrap();

    let second = dispatch_due_events(&pool, &cfg, &ecosystem).await.unwrap();
    assert_eq!(second.claimed, 2);
    assert_eq!(second.delivered, 1);
    assert_eq!(second.dead_lettered, 1);

    let rows = sqlx::query(
        "SELECT id, status, attempts, last_error FROM outbox_events WHERE tenant_id=$1",
    )
    .bind(tenant_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    for row in rows {
        let id: uuid::Uuid = row.get("id");
        let status: String = row.get("status");
        let attempts: i32 = row.get("attempts");
        let last_error: Option<String> = row.get("last_error");
        if id == transient_id {
            assert_eq!(status, "delivered");
            assert_eq!(attempts, 2);
            assert!(last_error.is_none());
        } else if id == bad_req_id {
            assert_eq!(status, "dead_lettered");
            assert_eq!(attempts, 1);
            assert!(last_error.unwrap_or_default().contains("400"));
        } else if id == exhausted_id {
            assert_eq!(status, "dead_lettered");
            assert_eq!(attempts, 2);
            assert!(last_error.unwrap_or_default().contains("503"));
        }
    }
}

#[tokio::test]
async fn integrations_and_backtest_api_endpoints_are_wired() {
    let (pool, _guard) = test_pool().await;
    let router = app(AppState::new(
        pool,
        true,
        MetricsRegistry::default(),
        "test-pepper",
    ));
    let (api_key, _) =
        register_tenant(router.clone(), "Ops API Tenant", "ops-api@example.test").await;

    let (status, list) = request_json(
        router.clone(),
        Request::builder()
            .uri("/api/integrations")
            .header("x-api-key", &api_key)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["adapters"].as_array().unwrap().len(), 3);

    let (status, updated) = request_json(
        router.clone(),
        json_request(
            Method::PUT,
            "/api/integrations/notification_hub",
            &api_key,
            json!({"enabled": false, "config": {"url": "https://notify.example.test"}}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["provider"], "notification_hub");

    let (status, release_bt) = request_json(
        router.clone(),
        json_request(Method::POST, "/api/backtests/run", &api_key, json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{release_bt}");
    assert_eq!(release_bt["passed"], true);
    assert_eq!(release_bt["total"], 20);

    let (status, failing_bt) = request_json(
        router,
        json_request(
            Method::POST,
            "/api/backtests/run",
            &api_key,
            json!({
                "rule_pack": {"rules": [{"id": "only-shirt", "code": "6205.20", "contains": "shirt", "confidence": 0.9, "risk_band": "low"}]},
                "cases": [{"sku": "MISMATCH-1", "product": {"description": "ceramic mug"}, "expected_code": "6912.00", "denied_goods": false}]
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{failing_bt}");
    assert_eq!(failing_bt["passed"], false);
    assert_eq!(failing_bt["mismatches"], 1);
}

#[tokio::test]
async fn outbox_fencing_blocks_stale_worker_from_clobbering_reclaimed_row() {
    let (pool, _guard) = test_pool().await;
    let router = app(AppState::new(
        pool.clone(),
        true,
        MetricsRegistry::default(),
        "test-pepper",
    ));
    let (_api_key, tenant_id) = register_tenant(router, "Fence Tenant", "fence@example.test").await;

    let event_id = enqueue_event(
        &pool,
        &NewOutboxEvent::notification(tenant_id, "fence.test", None, json!({"seq": 1})),
    )
    .await
    .unwrap();

    let first_claim = claim_due_events(&pool, "worker-a-lease-1", 10, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(first_claim.len(), 1);
    assert_eq!(first_claim[0].id, event_id);
    assert_eq!(first_claim[0].attempts, 1);
    assert_eq!(
        first_claim[0].locked_by.as_deref(),
        Some("worker-a-lease-1")
    );

    // Expire worker A's lease so worker B reclaims the row.
    sqlx::query("UPDATE outbox_events SET locked_at = now() - interval '60 seconds' WHERE id = $1")
        .bind(event_id)
        .execute(&pool)
        .await
        .unwrap();

    let second_claim = claim_due_events(&pool, "worker-b-lease-2", 10, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(second_claim.len(), 1);
    assert_eq!(second_claim[0].id, event_id);
    assert_eq!(second_claim[0].attempts, 2);
    assert_eq!(
        second_claim[0].locked_by.as_deref(),
        Some("worker-b-lease-2")
    );

    // Stale worker A (wrong locked_by and stale attempts) must be rejected on all 4 transitions.
    assert!(!mark_delivered(&pool, event_id, "worker-a-lease-1", 1)
        .await
        .unwrap());
    assert!(
        !mark_skipped(&pool, event_id, "worker-a-lease-1", 1, "disabled")
            .await
            .unwrap()
    );
    assert!(
        !schedule_retry(&pool, event_id, "worker-a-lease-1", 1, 5, "transient")
            .await
            .unwrap()
    );
    assert!(
        !mark_dead_lettered(&pool, event_id, "worker-a-lease-1", 1, "permanent")
            .await
            .unwrap()
    );
    // Mismatched attempts with current worker token or mismatched worker with current attempts must also fail.
    assert!(!mark_delivered(&pool, event_id, "worker-b-lease-2", 1)
        .await
        .unwrap());
    assert!(!mark_delivered(&pool, event_id, "worker-a-lease-1", 2)
        .await
        .unwrap());

    let row = sqlx::query("SELECT status, locked_by, attempts FROM outbox_events WHERE id = $1")
        .bind(event_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("status"), "processing");
    assert_eq!(
        row.get::<Option<String>, _>("locked_by").as_deref(),
        Some("worker-b-lease-2")
    );
    assert_eq!(row.get::<i32, _>("attempts"), 2);

    // Active owner with matching locked_by and attempts succeeds.
    assert!(mark_delivered(&pool, event_id, "worker-b-lease-2", 2)
        .await
        .unwrap());
    let final_status: String = sqlx::query_scalar("SELECT status FROM outbox_events WHERE id = $1")
        .bind(event_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(final_status, "delivered");
}

#[tokio::test]
async fn outbox_dead_letters_expired_processing_row_at_max_attempts_without_reclaiming() {
    let (pool, _guard) = test_pool().await;
    let router = app(AppState::new(
        pool.clone(),
        true,
        MetricsRegistry::default(),
        "test-pepper",
    ));
    let (_api_key, tenant_id) =
        register_tenant(router, "Poison Pill Tenant", "poison@example.test").await;

    let mut poison =
        NewOutboxEvent::notification(tenant_id, "poison.crash", None, json!({"seq": 99}));
    poison.max_attempts = 2;
    let event_id = enqueue_event(&pool, &poison).await.unwrap();

    // First claim -> attempts = 1, simulate crash & lease expiry.
    let c1 = claim_due_events(&pool, "crash-worker-1", 10, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(c1.len(), 1);
    assert_eq!(c1[0].attempts, 1);
    sqlx::query("UPDATE outbox_events SET locked_at = now() - interval '90 seconds' WHERE id = $1")
        .bind(event_id)
        .execute(&pool)
        .await
        .unwrap();

    // Second claim -> attempts = 2 == max_attempts, simulate crash & lease expiry.
    let c2 = claim_due_events(&pool, "crash-worker-2", 10, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(c2.len(), 1);
    assert_eq!(c2[0].attempts, 2);
    sqlx::query("UPDATE outbox_events SET locked_at = now() - interval '90 seconds' WHERE id = $1")
        .bind(event_id)
        .execute(&pool)
        .await
        .unwrap();

    let hits = Arc::new(AtomicUsize::new(0));
    let mock_hits = hits.clone();
    let mock_router = Router::new().route(
        "/api/events",
        post(move || {
            let mock_hits = mock_hits.clone();
            async move {
                mock_hits.fetch_add(1, Ordering::SeqCst);
                StatusCode::ACCEPTED
            }
        }),
    );
    let base_url = spawn_mock_router(mock_router).await;
    let ecosystem = EcosystemConfig {
        notification_hub: OptionalIntegrationConfig {
            enabled: true,
            url: Some(base_url),
            api_key: Some("placeholder-hub-key".to_owned()),
        },
        ..EcosystemConfig::disabled()
    };
    let cfg = OutboxWorkerConfig {
        lease_for: Duration::from_secs(30),
        ..OutboxWorkerConfig::default()
    };

    let report = dispatch_due_events(&pool, &cfg, &ecosystem).await.unwrap();
    assert_eq!(report.claimed, 0);
    assert_eq!(report.dead_lettered, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let row = sqlx::query(
        "SELECT status, attempts, locked_by, locked_at, last_error FROM outbox_events WHERE id = $1",
    )
    .bind(event_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.get::<String, _>("status"), "dead_lettered");
    assert_eq!(row.get::<i32, _>("attempts"), 2);
    assert!(row.get::<Option<String>, _>("locked_by").is_none());
    assert!(row
        .get::<Option<String>, _>("last_error")
        .unwrap_or_default()
        .contains("lease expired after max attempts"));
}

#[tokio::test]
async fn integrations_enforce_admin_rbac_mask_secret_ref_and_validate_config() {
    let (pool, _guard) = test_pool().await;
    let router = app(AppState::new(
        pool.clone(),
        true,
        MetricsRegistry::default(),
        "test-pepper",
    ));
    let (admin_key, tenant_id) =
        register_tenant(router.clone(), "RBAC Integrator", "rbac-int@example.test").await;

    // Create a non-admin auditor API key in the same tenant.
    let auditor_user_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO users (tenant_id, email, scope) VALUES ($1, 'auditor@example.test', 'auditor') RETURNING id",
    )
    .bind(tenant_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let auditor_key = "placeholder-auditor-api-key";
    sqlx::query(
        "INSERT INTO api_keys (tenant_id, user_id, key_hash, key_prefix) VALUES ($1, $2, $3, 'tcce_aud')",
    )
    .bind(tenant_id)
    .bind(auditor_user_id)
    .bind(hash_api_key(auditor_key, "test-pepper"))
    .execute(&pool)
    .await
    .unwrap();

    // Non-admin must receive 403 on GET and PUT /api/integrations.
    let (status, denied_get) = request_json(
        router.clone(),
        Request::builder()
            .uri("/api/integrations")
            .header("x-api-key", auditor_key)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied_get}");
    assert_eq!(denied_get["error"]["code"], "insufficient_scope");

    let (status, denied_put) = request_json(
        router.clone(),
        json_request(
            Method::PUT,
            "/api/integrations/notification_hub",
            auditor_key,
            json!({"enabled": false, "config": {}}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied_put}");

    // PUT must reject raw secret keys, non-object configs, unsupported keys, userinfo URLs, and metadata/link-local URLs.
    let invalid_payloads = [
        json!({"enabled": false, "config": ["not-an-object"]}),
        json!({"enabled": false, "config": null}),
        json!({"enabled": false, "config": {"api_key": "placeholder-raw"}}),
        json!({"enabled": false, "config": {"API_KEY": "placeholder-raw"}}),
        json!({"enabled": false, "config": {"Authorization": "Bearer placeholder"}}),
        json!({"enabled": false, "config": {"unknown_key": "value"}}),
        json!({"enabled": false, "config": {"url": "https://user:pass@notify.example.test"}}),
        json!({"enabled": false, "config": {"url": "http://169.254.169.254/latest/meta-data"}}),
        json!({"enabled": false, "config": {"base_url": "http://metadata.google.internal/computeMetadata/v1/"}}),
        json!({"enabled": false, "config": {"url": "http://[fe80::1]/status"}}),
        json!({"enabled": false, "config": {"url": "http://[::ffff:169.254.169.254]/"}}),
        json!({"enabled": false, "config": {"workflow_id": "../admin"}}),
    ];
    for payload in invalid_payloads {
        let (status, err_body) = request_json(
            router.clone(),
            json_request(
                Method::PUT,
                "/api/integrations/notification_hub",
                &admin_key,
                payload.clone(),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "expected 400 for {payload}, got {err_body}"
        );
    }

    // Valid metadata update with secret_ref must not echo raw secret_ref on PUT or GET.
    let raw_secret_ref = "vault-ref-never-echo-me";
    let (status, updated) = request_json(
        router.clone(),
        json_request(
            Method::PUT,
            "/api/integrations/notification_hub",
            &admin_key,
            json!({
                "enabled": false,
                "config": {
                    "url": "https://notify.example.test",
                    "timeout_ms": 5000,
                    "notes": "metadata only"
                },
                "secret_ref": raw_secret_ref
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["secret_ref_configured"], true);
    assert!(updated.get("secret_ref").is_none());
    assert!(!updated.to_string().contains(raw_secret_ref));

    let (status, listed) = request_json(
        router,
        Request::builder()
            .uri("/api/integrations")
            .header("x-api-key", &admin_key)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(
        listed["runtime_configuration"]["active_adapters_source"],
        "operator_environment_variables"
    );
    assert_eq!(listed["settings"][0]["secret_ref_configured"], true);
    assert!(listed["settings"][0].get("secret_ref").is_none());
    assert!(!listed.to_string().contains(raw_secret_ref));
}

#[tokio::test]
async fn backtest_endpoint_enforces_case_and_rule_bounds() {
    let (pool, _guard) = test_pool().await;
    let router = app(AppState::new(
        pool,
        true,
        MetricsRegistry::default(),
        "test-pepper",
    ));
    let (api_key, _) =
        register_tenant(router.clone(), "Bounds Tenant", "bounds@example.test").await;

    let too_many_cases: Vec<Value> = (0..501)
        .map(|idx| {
            json!({
                "sku": format!("SKU-{idx}"),
                "product": {"description": "cotton shirt"},
                "expected_code": "6205.20",
                "denied_goods": false
            })
        })
        .collect();
    let (status, err_cases) = request_json(
        router.clone(),
        json_request(
            Method::POST,
            "/api/backtests/run",
            &api_key,
            json!({
                "rule_pack": {"rules": [{"id": "r1", "code": "6205.20", "contains": "shirt", "confidence": 0.9, "risk_band": "low"}]},
                "cases": too_many_cases
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err_cases}");
    assert_eq!(err_cases["error"]["code"], "backtest_cases_limit_exceeded");

    let too_many_rules: Vec<Value> = (0..501)
        .map(|idx| {
            json!({
                "id": format!("rule-{idx}"),
                "code": "6205.20",
                "contains": "shirt",
                "confidence": 0.9,
                "risk_band": "low"
            })
        })
        .collect();
    let (status, err_rules) = request_json(
        router,
        json_request(
            Method::POST,
            "/api/backtests/run",
            &api_key,
            json!({
                "rule_pack": {"rules": too_many_rules},
                "cases": [{"sku": "SKU-1", "product": {"description": "cotton shirt"}, "expected_code": "6205.20", "denied_goods": false}]
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err_rules}");
    assert_eq!(err_rules["error"]["code"], "backtest_rules_limit_exceeded");
}
