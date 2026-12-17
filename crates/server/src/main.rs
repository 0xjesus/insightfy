//! Insightfy: self-hosted web and product analytics backend.
//!
//! One binary: it collects events over HTTP, enriches them, batches them
//! into ClickHouse and answers queries about them. It has no dashboard.

mod clickhouse;
mod clock;
mod config;
mod enrich;
mod geo;
mod hosting;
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
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use ingest::App;
use metrics::Metrics;
use serde_json::json;
use std::{
    net::SocketAddr,
    sync::{Arc, LazyLock},
    time::Duration,
};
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

/// A script as it is served: the text, the same text gzipped once, and a
/// tag of its content so a browser that already has it is answered 304.
struct Script {
    plain: &'static str,
    gzip: bytes::Bytes,
    etag: HeaderValue,
}

impl Script {
    fn new(plain: &'static str) -> Self {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        let mut enc = flate2::write::GzEncoder::new(Vec::with_capacity(plain.len() / 3), flate2::Compression::best());
        // Writing to a Vec cannot fail.
        let _ = enc.write_all(plain.as_bytes());
        let gzip = bytes::Bytes::from(enc.finish().unwrap_or_default());
        let hash = Sha256::digest(plain.as_bytes());
        let tag: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
        // Weak: the same tag stands for the plain and the gzipped body.
        let etag = HeaderValue::from_str(&format!("W/\"{tag}\"")).unwrap_or(HeaderValue::from_static("W/\"0\""));
        Self { plain, gzip, etag }
    }

    fn serve(&self, headers: &HeaderMap) -> Response {
        let common = [
            (header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600")),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*")),
            (header::VARY, HeaderValue::from_static("Accept-Encoding")),
            (header::ETAG, self.etag.clone()),
        ];
        let tag = self.etag.to_str().unwrap_or("").trim_start_matches("W/");
        let has_it = headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').any(|t| t.trim() == "*" || t.trim().trim_start_matches("W/") == tag));
        if has_it {
            return (StatusCode::NOT_MODIFIED, common).into_response();
        }
        let kind = (header::CONTENT_TYPE, HeaderValue::from_static("application/javascript; charset=utf-8"));
        if accepts_gzip(headers) && !self.gzip.is_empty() {
            return (common, [kind, (header::CONTENT_ENCODING, HeaderValue::from_static("gzip"))], self.gzip.clone()).into_response();
        }
        (common, [kind], self.plain).into_response()
    }
}

/// Whether `Accept-Encoding` lists gzip (or `*`) without `q=0`.
fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).is_some_and(|v| {
        v.split(',').any(|part| {
            let mut fields = part.split(';').map(str::trim);
            let coding = fields.next().unwrap_or("");
            let refused = fields.any(|f| {
                f.strip_prefix("q=").and_then(|q| q.trim().parse::<f32>().ok()).is_some_and(|q| q == 0.0)
            });
            (coding.eq_ignore_ascii_case("gzip") || coding == "*") && !refused
        })
    })
}

static TRACKER_JS: LazyLock<Script> = LazyLock::new(|| Script::new(TRACKER));
static RECORDER_JS: LazyLock<Script> = LazyLock::new(|| Script::new(RECORDER));
static HEATMAP_JS: LazyLock<Script> = LazyLock::new(|| Script::new(HEATMAP));

async fn tracker(headers: HeaderMap) -> Response {
    TRACKER_JS.serve(&headers)
}

async fn recorder(headers: HeaderMap) -> Response {
    RECORDER_JS.serve(&headers)
}

async fn heatmap_helper(headers: HeaderMap) -> Response {
    HEATMAP_JS.serve(&headers)
}

async fn health(State(app): State<Arc<App>>) -> Response {
    let clickhouse = app.ch.ping().await;
    let depth = app.writer.depth();
    let spooled = writer::spooled_batches(&app.metrics);
    // ClickHouse answering is not enough: until the tables exist nothing
    // can be stored or read.
    let clickhouse = clickhouse && SCHEMA_READY.load(std::sync::atomic::Ordering::Relaxed);
    let body = json!({
        "ok": clickhouse,
        "clickhouse": clickhouse,
        "queue_depth": depth,
        "queue_capacity": app.cfg.ingest.queue_capacity,
        "queue_bytes": app.writer.queued_bytes(),
        "queue_max_bytes": app.cfg.ingest.queue_max_bytes,
        "spooled_batches": spooled,
        "refused_batches": app.metrics.batches_refused.load(std::sync::atomic::Ordering::Relaxed),
        "version": env!("CARGO_PKG_VERSION"),
    });
    // Collection keeps working while ClickHouse is down (batches are spooled),
    // but a monitor should hear about it.
    let status = if clickhouse { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (status, Json(body)).into_response()
}

async fn prometheus(State(app): State<Arc<App>>) -> String {
    app.metrics.render(app.writer.depth(), app.writer.queued_bytes(), app.sessions.live())
}

/// Writes the live visits next to the spool, atomically.
async fn save_visits(app: &App, path: &std::path::Path) {
    if let Err(e) = save_state(path, &app.sessions.snapshot()).await {
        tracing::warn!("could not save live visits: {e}");
    }
}

/// Hands freed memory back to the system. The allocator does it on its own
/// only while there is activity, so after a burst a quiet server would keep
/// what the burst needed.
fn release_memory() {
    // SAFETY: `mi_collect` may be called from any thread at any time.
    unsafe { libmimalloc_sys::mi_collect(true) };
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
        // Colours for a person at a terminal, plain text for a log file or a container's log.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()) && std::env::var_os("NO_COLOR").is_none())
        .init();

    // `insightfy geo-build <source.mmdb> [out.igeo]`: builds the compact geo
    // file ahead of time (on another machine, if the server is small).
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("geo-build") {
        let Some(source) = args.get(1).map(std::path::PathBuf::from) else {
            eprintln!("usage: insightfy geo-build <source.mmdb> [out.igeo]");
            std::process::exit(2);
        };
        let out = args.get(2).map(std::path::PathBuf::from).unwrap_or_else(|| geo::compact_path(&source));
        match geo::build_file(&source, &out) {
            Ok(summary) => println!("{}: {summary}", out.display()),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        return;
    }

    // `insightfy healthcheck`: exit 0 when the server on this machine
    // answers /health. For a container's HEALTHCHECK, where there is no
    // curl. While ClickHouse is away the server still collects (it spools),
    // so that counts as healthy: restarting it would help nobody. With
    // `--strict` only a 200 does, which is what a readiness probe wants.
    if args.first().map(String::as_str) == Some("healthcheck") {
        let strict = args.iter().any(|a| a == "--strict");
        std::process::exit(match healthcheck(strict).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e}");
                1
            }
        });
    }

    if let Err(e) = run().await {
        tracing::error!("{e}");
        std::process::exit(1);
    }
}

async fn healthcheck(strict: bool) -> Result<(), String> {
    let cfg = config::Config::load()?;
    let port = cfg.listen.rsplit(':').next().and_then(|p| p.parse::<u16>().ok()).ok_or_else(|| format!("no port in `{}`", cfg.listen))?;
    // Whatever address it listens on, from here it is the loopback one.
    let host = if cfg.listen.starts_with('[') { "[::1]" } else { "127.0.0.1" };
    let client = reqwest::Client::builder().timeout(Duration::from_secs(8)).build().map_err(|e| e.to_string())?;
    let resp = client.get(format!("http://{host}:{port}/health")).send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    if status.is_success() || (!strict && status == StatusCode::SERVICE_UNAVAILABLE) {
        Ok(())
    } else {
        Err(format!("/health answered {status}: {}", resp.text().await.unwrap_or_default()))
    }
}

/// Set once the database and its tables exist. Until then ClickHouse may
/// answer a ping and still be of no use, so /health does not say ok.
static SCHEMA_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Writes a small state file next to the spool, atomically.
async fn save_state(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    tokio::fs::write(&tmp, text).await?;
    tokio::fs::rename(&tmp, path).await
}

async fn run() -> Result<(), String> {
    let cfg = config::Config::load()?;
    let ch = clickhouse::Ch::new(&cfg.clickhouse)?;

    // The schema is needed before the first batch reaches ClickHouse, not
    // before the first request: while ClickHouse is away collection runs
    // and batches are spooled. So one attempt now, and if it fails the
    // server starts anyway and keeps trying for as long as it takes.
    match ch.migrate().await {
        Ok(()) => {
            SCHEMA_READY.store(true, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(database = %cfg.clickhouse.database, "schema ready");
        }
        Err(e) => {
            tracing::warn!("clickhouse not ready: {e}; collecting anyway, batches are spooled until it is");
            let ch = ch.clone();
            tokio::spawn(async move {
                let mut wait = Duration::from_secs(1);
                loop {
                    tokio::time::sleep(wait).await;
                    match ch.migrate().await {
                        Ok(()) => {
                            SCHEMA_READY.store(true, std::sync::atomic::Ordering::Relaxed);
                            tracing::info!(database = %ch.db, "schema ready");
                            break;
                        }
                        Err(e) => {
                            tracing::warn!("clickhouse not ready: {e}");
                            wait = (wait * 2).min(Duration::from_secs(30));
                        }
                    }
                }
            });
        }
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

    let hosting = match &cfg.ingest.datacenters {
        Some(path) => {
            let hosting = hosting::Hosting::open(path)?;
            tracing::info!(file = %path.display(), ranges = hosting.ranges(), "hosting ranges loaded");
            Some(hosting)
        }
        None => None,
    };

    let app = Arc::new(App {
        registry: registry::Registry::new(&cfg),
        sessions: session::Sessions::new(&cfg.secret, cfg.ingest.visit_timeout_secs),
        limiter: limit::RateLimiter::new(cfg.ingest.rate_limit_per_minute),
        geo,
        hosting,
        clients: enrich::ClientCache::new(),
        read_gate: tokio::sync::Semaphore::new(cfg.clickhouse.max_concurrent_queries.max(1)),
        writer,
        metrics,
        ch,
        cfg,
    });
    // Websites and keys added through the admin API live in ClickHouse. A
    // copy is kept next to the spool, so that a start before ClickHouse is
    // up (a reboot starts both, and this one is the faster) knows them.
    let registry_path = app.cfg.ingest.spool_dir.join("registry.snapshot");
    let mut loaded = match app.registry.refresh(&app.ch).await {
        Ok(()) => true,
        Err(e) => {
            let restored = std::fs::read_to_string(&registry_path).ok().and_then(|text| app.registry.restore(&text));
            match restored {
                Some((websites, keys)) => tracing::warn!(websites, keys, "could not read websites and keys from clickhouse yet ({e}); using the copy on disk"),
                None => tracing::warn!("could not read websites and keys from clickhouse yet: {e}"),
            }
            false
        }
    };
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
    // another instance: every ten seconds, and every second until the
    // first time ClickHouse answers.
    let reader = app.clone();
    tokio::spawn(async move {
        let mut saved = String::new();
        loop {
            if loaded {
                let now = reader.registry.snapshot();
                if now != saved {
                    match save_state(&registry_path, &now).await {
                        Ok(()) => saved = now,
                        Err(e) => tracing::warn!("could not save websites and keys: {e}"),
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(if loaded { 10 } else { 1 })).await;
            match reader.registry.refresh(&reader.ch).await {
                Ok(()) => loaded = true,
                Err(e) => tracing::debug!("registry refresh failed: {e}"),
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
            release_memory();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn with(name: header::HeaderName, value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(name, HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn gzip_is_sent_only_to_who_accepts_it() {
        for accepts in ["gzip", "GZIP", "gzip, deflate, br", "br;q=1.0, gzip;q=0.8", "*", "deflate, gzip;q=0.001"] {
            assert!(accepts_gzip(&with(header::ACCEPT_ENCODING, accepts)), "{accepts}");
        }
        for refuses in ["", "identity", "br", "deflate", "gzip;q=0", "gzip; q=0.0, br", "*;q=0", "xgzip"] {
            assert!(!accepts_gzip(&with(header::ACCEPT_ENCODING, refuses)), "{refuses}");
        }
        assert!(!accepts_gzip(&HeaderMap::new()));
    }

    #[test]
    fn a_script_is_the_same_plain_or_compressed_and_is_not_sent_to_who_has_it() {
        use std::io::Read;
        static SOURCE: &str = "function track(event) { return fetch('/v1/events', { method: 'POST', body: JSON.stringify(event) }); }";
        let script = Script::new(SOURCE);
        let mut unpacked = String::new();
        flate2::read::GzDecoder::new(&script.gzip[..]).read_to_string(&mut unpacked).expect("valid gzip");
        assert_eq!(unpacked, SOURCE);
        assert_eq!(script.etag, Script::new(SOURCE).etag, "the tag depends on the content alone");
        assert_ne!(script.etag, Script::new("another script").etag);

        let tag = script.etag.to_str().expect("ascii").to_string();
        let status = |headers: HeaderMap| script.serve(&headers).status();
        assert_eq!(status(HeaderMap::new()), StatusCode::OK);
        assert_eq!(status(with(header::IF_NONE_MATCH, "W/\"something-else\"")), StatusCode::OK);
        let mut has_it = HeaderMap::new();
        has_it.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&tag).expect("a header"));
        assert_eq!(status(has_it), StatusCode::NOT_MODIFIED);
        assert_eq!(status(with(header::IF_NONE_MATCH, "*")), StatusCode::NOT_MODIFIED);
        let packed = script.serve(&with(header::ACCEPT_ENCODING, "gzip"));
        assert_eq!(packed.headers().get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()), Some("gzip"));
        assert_eq!(packed.headers().get(header::ETAG), Some(&script.etag));
        assert!(script.serve(&HeaderMap::new()).headers().get(header::CONTENT_ENCODING).is_none());
    }
}
