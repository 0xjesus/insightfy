//! Insightfy: self-hosted web and product analytics backend.
//!
//! One binary: it collects events over HTTP, enriches them, batches them
//! into ClickHouse and answers queries about them. It has no dashboard.

mod clickhouse;
mod clock;
mod config;
mod enrich;
mod geo;
mod admin;
mod ingest;
mod limit;
mod metrics;
mod query;
mod registry;
mod replay;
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
/// rrweb's record build followed by the recorder that drives it. The `;`
/// between them matters: without it the second file's opening parenthesis
/// is read as a call on the first.
const RECORDER: &str = concat!(include_str!("../../../tracker/vendor/rrweb-record.min.js"), "\n;\n", include_str!("../../../tracker/recorder.js"));
const HEATMAP: &str = include_str!("../../../tracker/heatmap.js");

async fn tracker() -> Response {
    script(TRACKER)
}

async fn recorder() -> Response {
    script(RECORDER)
}

async fn heatmap_helper() -> Response {
    script(HEATMAP)
}

fn script(source: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("application/javascript; charset=utf-8")),
            (header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600")),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*")),
        ],
        source,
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

/// Writes the live visits next to the spool, atomically.
async fn save_visits(app: &App, path: &std::path::Path) {
    let tmp = path.with_extension("tmp");
    let written = async {
        tokio::fs::write(&tmp, app.sessions.snapshot()).await?;
        tokio::fs::rename(&tmp, path).await
    };
    if let Err(e) = written.await {
        tracing::warn!("could not save live visits: {e}");
    }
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

    let geo = match &cfg.ingest.geo_db {
        Some(path) => {
            let geo = geo::Geo::open(path)?;
            tracing::info!(file = %path.display(), "geo database loaded");
            Some(geo)
        }
        None => None,
    };

    let app = Arc::new(App {
        registry: registry::Registry::new(&cfg),
        sessions: session::Sessions::new(&cfg.secret, cfg.ingest.visit_timeout_secs),
        limiter: limit::RateLimiter::new(cfg.ingest.rate_limit_per_minute),
        geo,
        clients: enrich::ClientCache::new(),
        read_gate: tokio::sync::Semaphore::new(cfg.clickhouse.max_concurrent_queries.max(1)),
        writer,
        metrics,
        ch,
        cfg,
    });
    if let Err(e) = app.registry.refresh(&app.ch).await {
        tracing::warn!("could not read websites and keys from clickhouse yet: {e}");
    }
    for site in app.registry.sites().values() {
        tracing::info!(id = %site.id, name = %site.name, domains = ?site.domains, "website");
    }
    if app.registry.sites().is_empty() {
        tracing::warn!("no websites yet: every event is rejected until one is added (config file or admin API)");
    }
    if app.registry.key_count() == 0 {
        tracing::warn!("no API keys: the query and admin APIs refuse every request");
    }

    // Pick up websites and keys added through the admin API, here or on
    // another instance.
    let reader = app.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        loop {
            tick.tick().await;
            if let Err(e) = reader.registry.refresh(&reader.ch).await {
                tracing::debug!("registry refresh failed: {e}");
            }
        }
    });

    // Visits that were live when the previous process stopped.
    let snapshot_path = app.cfg.ingest.spool_dir.join("visits.snapshot");
    if let Ok(text) = std::fs::read_to_string(&snapshot_path) {
        let restored = app.sessions.restore(&text, clock::now_ms());
        tracing::info!(restored, "visits restored from the last run");
    }

    // Every half minute: forget finished visits and save the live ones.
    let sweeper = app.clone();
    let sweeper_path = snapshot_path.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            sweeper.sessions.evict(clock::now_ms());
            sweeper.limiter.evict(clock::now_ms());
            save_visits(&sweeper, &sweeper_path).await;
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
        // A recording's first chunk holds the whole page.
        .route("/v1/replay", post(replay::ingest_chunk).layer(DefaultBodyLimit::max(8 * 1024 * 1024)))
        .layer(cors);
    let read = Router::new()
        .route("/v1/query", post(query::query))
        .route("/v1/reports/overview", post(query::overview))
        .route("/v1/reports/funnel", post(query::funnel))
        .route("/v1/reports/frustration", post(query::frustration))
        .route("/v1/reports/intent", post(query::intent))
        .route("/v1/reports/heatmap", post(query::heatmap))
        .route("/v1/reports/replays", post(query::replays))
        .route("/v1/reports/replay", post(query::replay))
        .route("/v1/reports/retention", post(query::retention))
        .route("/v1/reports/journeys", post(query::journeys))
        .route("/v1/reports/entry_exit", post(query::entry_exit))
        .route("/v1/reports/errors", post(query::errors))
        .route("/v1/reports/rows", post(query::rows))
        .route("/v1/admin/websites", get(admin::list_websites).post(admin::put_website))
        .route("/v1/admin/websites/{id}", axum::routing::delete(admin::delete_website))
        .route("/v1/admin/keys", get(admin::list_keys).post(admin::create_key))
        .route("/v1/admin/keys/{id}", axum::routing::delete(admin::delete_key))
        .layer(DefaultBodyLimit::max(64 * 1024));
    let router = Router::new()
        .merge(collect)
        .merge(read)
        .route("/t.js", get(tracker))
        .route("/r.js", get(recorder))
        .route("/heatmap.js", get(heatmap_helper))
        .route("/health", get(health))
        .route("/metrics", get(prometheus))
        .with_state(app.clone());

    let listener = tokio::net::TcpListener::bind(&app.cfg.listen).await.map_err(|e| format!("cannot listen on {}: {e}", app.cfg.listen))?;
    tracing::info!(listen = %app.cfg.listen, websites = app.registry.sites().len(), "insightfy is up");
    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| e.to_string())?;

    // No more requests: flush what is queued before leaving.
    tracing::info!("shutting down, flushing queued events");
    let _ = stop_tx.send(true);
    let _ = writer_task.await;
    save_visits(&app, &snapshot_path).await;
    Ok(())
}
