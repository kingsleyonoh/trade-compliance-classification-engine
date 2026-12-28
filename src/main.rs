use std::time::Duration;

use tokio::{sync::watch, task::JoinHandle};
use trade_compliance_classification_engine::{
    app::{app, AppState},
    config::AppConfig,
    db::{build_pool_options, DatabaseConfig},
    events::dispatcher::{spawn_outbox_worker_loop, OutboxWorkerConfig},
    integrations::client::EcosystemConfig,
    jobs::workers::{spawn_classification_worker_loop_with_shutdown, ClassificationWorkerConfig},
    telemetry::{init_tracing, MetricsRegistry},
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = AppConfig::from_env()?;
    init_tracing(&config.rust_log);
    let pool = connect_and_migrate(&config).await?;
    let ecosystem = EcosystemConfig::from_app_config(&config);
    let state = AppState::with_ecosystem(
        pool,
        config.self_registration_enabled,
        MetricsRegistry::default(),
        config.api_key_pepper,
        ecosystem.clone(),
    );
    let drain_timeout = ecosystem
        .request_timeout
        .saturating_add(Duration::from_secs(5))
        .max(Duration::from_secs(12));
    let (shutdown_tx, workers) = spawn_workers(&state.pool, ecosystem);
    let listener = tokio::net::TcpListener::bind(&config.bind_addr).await?;
    tracing::info!(addr = %config.bind_addr, "starting trade compliance server");
    axum::serve(listener, app(state))
        .with_graceful_shutdown(shutdown_signal(shutdown_tx.clone()))
        .await?;
    drain_workers(shutdown_tx, workers, drain_timeout).await;
    Ok(())
}

async fn connect_and_migrate(config: &AppConfig) -> anyhow::Result<sqlx::PgPool> {
    let db_config = DatabaseConfig::from_app_config(config)?;
    let pool = build_pool_options(&db_config)
        .connect(&db_config.url)
        .await?;
    sqlx::migrate!().run(&pool).await?;
    Ok(pool)
}

fn spawn_workers(
    pool: &sqlx::PgPool,
    ecosystem: EcosystemConfig,
) -> (watch::Sender<bool>, (JoinHandle<()>, JoinHandle<()>)) {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let classification_worker = spawn_classification_worker_loop_with_shutdown(
        pool.clone(),
        ClassificationWorkerConfig::default(),
        ecosystem.clone(),
        shutdown_rx.clone(),
    );
    let outbox_worker = spawn_outbox_worker_loop(
        pool.clone(),
        OutboxWorkerConfig::for_ecosystem(&ecosystem),
        ecosystem,
        shutdown_rx,
    );
    (shutdown_tx, (classification_worker, outbox_worker))
}

async fn drain_workers(
    shutdown_tx: watch::Sender<bool>,
    (classification_worker, outbox_worker): (JoinHandle<()>, JoinHandle<()>),
    drain_timeout: Duration,
) {
    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(drain_timeout, async {
        let _ = tokio::join!(classification_worker, outbox_worker);
    })
    .await;
}

async fn shutdown_signal(shutdown_tx: watch::Sender<bool>) {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutdown signal received; draining workers");
    let _ = shutdown_tx.send(true);
}
