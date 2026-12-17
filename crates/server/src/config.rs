//! Configuration: one TOML file, with the few values that change between
//! machines overridable from the environment.

use serde::Deserialize;
use std::{collections::HashMap, path::PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default = "d_listen")]
    pub listen: String,
    /// Keys the visitor hash and the visit token. Changing it makes every
    /// returning visitor look new.
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub clickhouse: Clickhouse,
    #[serde(default)]
    pub ingest: Ingest,
    /// Bearer keys for the query API and for server-side events.
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// Bearer keys that may also use the admin API (websites and keys).
    #[serde(default)]
    pub admin_keys: Vec<String>,
    #[serde(default)]
    pub websites: Vec<Website>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Clickhouse {
    #[serde(default = "d_ch_url")]
    pub url: String,
    #[serde(default = "d_ch_db")]
    pub database: String,
    #[serde(default = "d_ch_user")]
    pub user: String,
    #[serde(default)]
    pub password: String,
    /// Read queries sent to ClickHouse at once. The rest wait their turn:
    /// a page that asks for seventy numbers at the same time gets all of
    /// them, a little later, instead of errors past ClickHouse's own limit.
    #[serde(default = "d_ch_queries")]
    pub max_concurrent_queries: usize,
}

impl Default for Clickhouse {
    fn default() -> Self {
        Self { url: d_ch_url(), database: d_ch_db(), user: d_ch_user(), password: String::new(), max_concurrent_queries: d_ch_queries() }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Ingest {
    /// Flush a batch when it reaches this many rows...
    #[serde(default = "d_batch_rows")]
    pub batch_max_rows: usize,
    /// ...or this many bytes...
    #[serde(default = "d_batch_bytes")]
    pub batch_max_bytes: usize,
    /// ...or when this much time has passed, whichever comes first.
    #[serde(default = "d_flush_ms")]
    pub flush_interval_ms: u64,
    /// Batches sent to ClickHouse at the same time. More of them raise the
    /// sustained write rate, at the cost of ClickHouse CPU.
    #[serde(default = "d_flushes")]
    pub max_concurrent_flushes: usize,
    /// Rows waiting between the HTTP handlers and the writer. When it is
    /// full the endpoint answers 503 instead of growing without bound.
    #[serde(default = "d_queue")]
    pub queue_capacity: usize,
    /// Bytes those rows may add up to. The queue is full at whichever bound
    /// is reached first, so its memory has a ceiling whatever the size of
    /// the events.
    #[serde(default = "d_queue_bytes")]
    pub queue_max_bytes: usize,
    /// Batches ClickHouse would not take are written here and replayed.
    #[serde(default = "d_spool")]
    pub spool_dir: PathBuf,
    #[serde(default = "d_visit_timeout")]
    pub visit_timeout_secs: i64,
    /// Read the client address from X-Forwarded-For and friends. Leave it on
    /// behind a reverse proxy, turn it off when exposed directly.
    #[serde(default = "d_true")]
    pub trust_proxy_headers: bool,
    /// Events one address may send per minute before it is answered 429.
    /// Requests with an API key are not limited. 0 disables the limit.
    #[serde(default = "d_rate")]
    pub rate_limit_per_minute: u32,
    /// A GeoIP database: an `.mmdb` file, or the `.igeo` file Insightfy
    /// makes from one. When set, the country, region and city of each event
    /// come from it (unless a proxy header already says the country).
    #[serde(default)]
    pub geo_db: Option<PathBuf>,
    /// Address ranges of hosting providers and clouds (`<cidr> <provider>`
    /// per line). A browser visiting from one is labelled `suspicious`, and
    /// its session is never recorded.
    #[serde(default)]
    pub datacenters: Option<PathBuf>,
    /// Discard bot traffic instead of storing it labelled.
    #[serde(default)]
    pub drop_bots: bool,
    /// Honour the browser's Do Not Track header.
    #[serde(default)]
    pub respect_dnt: bool,
}

impl Default for Ingest {
    fn default() -> Self {
        Self {
            batch_max_rows: d_batch_rows(),
            batch_max_bytes: d_batch_bytes(),
            flush_interval_ms: d_flush_ms(),
            max_concurrent_flushes: d_flushes(),
            queue_capacity: d_queue(),
            queue_max_bytes: d_queue_bytes(),
            spool_dir: d_spool(),
            visit_timeout_secs: d_visit_timeout(),
            trust_proxy_headers: true,
            rate_limit_per_minute: d_rate(),
            geo_db: None,
            datacenters: None,
            drop_bots: false,
            respect_dnt: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Website {
    pub id: Uuid,
    #[serde(default)]
    pub name: String,
    /// Hostnames allowed to send events for this site. Empty = any.
    #[serde(default)]
    pub domains: Vec<String>,
}

fn d_listen() -> String { "127.0.0.1:7225".into() }
fn d_ch_url() -> String { "http://127.0.0.1:8123".into() }
fn d_ch_db() -> String { "insightfy".into() }
fn d_ch_user() -> String { "default".into() }
fn d_batch_rows() -> usize { 50_000 }
fn d_batch_bytes() -> usize { 32 * 1024 * 1024 }
fn d_flush_ms() -> u64 { 500 }
fn d_flushes() -> usize { 4 }
fn d_ch_queries() -> usize { 8 }
fn d_queue() -> usize { 500_000 }
fn d_queue_bytes() -> usize { 512 * 1024 * 1024 }
fn d_spool() -> PathBuf { PathBuf::from("./spool") }
fn d_visit_timeout() -> i64 { 1800 }
fn d_true() -> bool { true }
fn d_rate() -> u32 { 3000 }

impl Config {
    pub fn load() -> Result<Self, String> {
        // A path given in INSIGHTFY_CONFIG must exist. Without it the file
        // is `insightfy.toml` here, and it may be missing: everything a
        // container needs can come from the environment.
        let named = std::env::var("INSIGHTFY_CONFIG").ok().filter(|v| !v.is_empty());
        let path = named.clone().unwrap_or_else(|| "insightfy.toml".into());
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if named.is_none() && e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("cannot read {path}: {e}")),
        };
        let mut cfg: Config = toml::from_str(&text).map_err(|e| format!("{path}: {e}"))?;

        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if let Some(v) = env("INSIGHTFY_LISTEN") { cfg.listen = v; }
        if let Some(v) = env("INSIGHTFY_SECRET") { cfg.secret = v; }
        if let Some(v) = env("INSIGHTFY_CLICKHOUSE_URL") { cfg.clickhouse.url = v; }
        if let Some(v) = env("INSIGHTFY_CLICKHOUSE_DATABASE") { cfg.clickhouse.database = v; }
        if let Some(v) = env("INSIGHTFY_CLICKHOUSE_USER") { cfg.clickhouse.user = v; }
        if let Some(v) = env("INSIGHTFY_CLICKHOUSE_PASSWORD") { cfg.clickhouse.password = v; }
        if let Some(v) = env("INSIGHTFY_API_KEYS") {
            cfg.api_keys = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        }

        if let Some(v) = env("INSIGHTFY_GEO_DB") { cfg.ingest.geo_db = Some(PathBuf::from(v)); }
        if let Some(v) = env("INSIGHTFY_DATACENTERS") { cfg.ingest.datacenters = Some(PathBuf::from(v)); }
        if let Some(v) = env("INSIGHTFY_SPOOL_DIR") { cfg.ingest.spool_dir = PathBuf::from(v); }
        if let Some(v) = env("INSIGHTFY_ADMIN_KEYS") {
            cfg.admin_keys = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        }

        if cfg.secret.len() < 16 {
            return Err("`secret` must be at least 16 characters (openssl rand -hex 32), in the config file or in INSIGHTFY_SECRET".into());
        }
        if !cfg.clickhouse.database.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err("clickhouse.database may only contain letters, digits and _".into());
        }
        Ok(cfg)
    }

    pub fn website_index(&self) -> HashMap<Uuid, Website> {
        self.websites.iter().cloned().map(|w| (w.id, w)).collect()
    }
}
