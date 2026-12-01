//! Insightfy: self-hosted web and product analytics backend.
//!
//! One binary: it collects events over HTTP, enriches them, batches them
//! into ClickHouse and answers queries about them. It has no dashboard.

mod clickhouse;
mod clock;
mod config;
mod enrich;
mod ingest;
mod metrics;
mod query;
mod session;
mod writer;

use axum::{
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use ingest::App;
use metrics::Metrics;
use serde_json::json;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::watch;
use tower_http::cors::{Any, CorsLayer};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const TRACKER: &str = include_str!("../../../tracker/insightfy.js");

async fn tracker() -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("application/javascript; charset=utf-8")),
            (header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600")),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*")),
        ],
        TRACKER,
    )
        .into_response()
}

async fn health(State(app): State<Arc<App>>) -> Response {
    let clickhouse = app.ch.ping().await;
    let depth = app.writer.depth();
    let spooled = writer::spooled_batches(&app.metrics);
    let body = json!({
        "ok": clickhouse,
        "clickhouse": clickhouse,
        "queue_depth": depth,
        "queue_capacity": app.cfg.ingest.queue_capacity,
        "spooled_batches": spooled,
        "version": env!("CARGO_PKG_VERSION"),
    });
    // Collection keeps working while ClickHouse is down (batches are spooled),
    // but a monitor should hear about it.
    let status = if clickhouse { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (status, Json(body)).into_response()
}

async fn prometheus(State(app): State<Arc<App>>) -> String {
    app.metrics.render(app.writer.depth(), app.sessions.live())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    if let Err(e) = run().await {
        tracing::error!("{e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let cfg = config::Config::load()?;
    let ch = clickhouse::Ch::new(&cfg.clickhouse)?;

    // The schema is needed before the first batch. If ClickHouse is not up
    // yet, keep trying for a while instead of dying: collection can start
    // and spool in the meantime.
    let mut migrated = false;
    for attempt in 1..=30 {
        match ch.migrate().await {
            Ok(()) => {
                migrated = true;
                break;
            }
            Err(e) if attempt == 30 => tracing::error!("{e}; starting anyway, batches will be spooled"),
            Err(e) => {
                tracing::warn!(attempt, "clickhouse not ready: {e}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
    if migrated {
        tracing::info!(database = %cfg.clickhouse.database, "schema ready");
    }

    let metrics = Arc::new(Metrics::default());
    let (stop_tx, stop_rx) = watch::channel(false);
    let (writer, writer_task) =
        writer::spawn(&cfg.ingest, ch.clone(), metrics.clone(), stop_rx).map_err(|e| format!("spool directory: {e}"))?;

    let app = Arc::new(App {
        sites: cfg.website_index(),
        api_keys: cfg.api_keys.iter().cloned().collect(),
        sessions: session::Sessions::new(&cfg.secret, cfg.ingest.visit_timeout_secs),
        writer,
        metrics,
        ch,
        cfg,
    });
    for site in app.sites.values() {
        tracing::info!(id = %site.id, name = %site.name, domains = ?site.domains, "website");
    }
    if app.sites.is_empty() {
        tracing::warn!("no websites configured: every event will be rejected");
    }
    if app.api_keys.is_empty() {
        tracing::warn!("no api_keys configured: the query API will refuse every request");
    }

    // Forget finished visits once a minute.
    let sweeper = app.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            sweeper.sessions.evict(clock::now_ms());
        }
    });

    // Browsers post from the client's own origin, so collection is open to
    // any origin; the per-site domain list is what restricts it.
    let cors = CorsLayer::new().allow_origin(Any).allow_methods([Method::POST, Method::OPTIONS]).allow_headers(Any);
    let collect = Router::new()
        .route("/api/send", post(ingest::send_single))
        .route("/api/batch", post(ingest::send_many))
        .route("/v1/events", post(ingest::events_native))
        .layer(DefaultBodyLimit::max(512 * 1024))
        .layer(cors);
    let read = Router::new()
        .route("/v1/query", post(query::query))
        .route("/v1/reports/overview", post(query::overview))
        .route("/v1/reports/funnel", post(query::funnel))
        .route("/v1/reports/frustration", post(query::frustration))
        .route("/v1/reports/intent", post(query::intent))
        .route("/v1/reports/heatmap", post(query::heatmap))
        .layer(DefaultBodyLimit::max(64 * 1024));
    let router = Router::new()
        .merge(collect)
        .merge(read)
        .route("/t.js", get(tracker))
        .route("/health", get(health))
        .route("/metrics", get(prometheus))
        .with_state(app.clone());

    let listener = tokio::net::TcpListener::bind(&app.cfg.listen).await.map_err(|e| format!("cannot listen on {}: {e}", app.cfg.listen))?;
    tracing::info!(listen = %app.cfg.listen, websites = app.sites.len(), "insightfy is up");
    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| e.to_string())?;

    // No more requests: flush what is queued before leaving.
    tracing::info!("shutting down, flushing queued events");
    let _ = stop_tx.send(true);
    let _ = writer_task.await;
    Ok(())
}
