//! A thin ClickHouse client over its HTTP interface: run a statement, insert
//! a JSONEachRow batch, run a parameterised query. Nothing else is needed.

use crate::config;
use bytes::Bytes;
use serde_json::Value;
use std::time::Duration;

#[derive(Clone)]
pub struct Ch {
    http: reqwest::Client,
    url: String,
    pub db: String,
    user: String,
    password: String,
}

const SCHEMA: &str = include_str!("../../../db/schema.ddl");

impl Ch {
    pub fn new(cfg: &config::Clickhouse) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(16)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            url: cfg.url.trim_end_matches('/').to_string(),
            db: cfg.database.clone(),
            user: cfg.user.clone(),
            password: cfg.password.clone(),
        })
    }

    fn post(&self) -> reqwest::RequestBuilder {
        let mut req = self.http.post(&self.url).header("X-ClickHouse-User", &self.user);
        if !self.password.is_empty() {
            req = req.header("X-ClickHouse-Key", &self.password);
        }
        req
    }

    async fn finish(resp: Result<reqwest::Response, reqwest::Error>) -> Result<String, String> {
        let resp = resp.map_err(|e| e.to_string())?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if status.is_success() {
            Ok(text)
        } else {
            Err(format!("clickhouse {status}: {}", text.chars().take(600).collect::<String>()))
        }
    }

    pub async fn exec(&self, sql: &str) -> Result<String, String> {
        Self::finish(self.post().body(sql.to_string()).send().await).await
    }

    /// Whether ClickHouse answers, within three seconds: one that accepts
    /// the connection and then says nothing is not up.
    pub async fn ping(&self) -> bool {
        match Self::finish(self.post().timeout(Duration::from_secs(3)).body("SELECT 1").send().await).await {
            Ok(_) => true,
            Err(e) => {
                tracing::debug!("clickhouse did not answer a ping: {e}");
                false
            }
        }
    }

    /// Creates the database, tables and rollup if they are missing.
    pub async fn migrate(&self) -> Result<(), String> {
        for stmt in SCHEMA.split("\n;;") {
            let stmt = stmt.replace("{db}", &self.db);
            if stmt.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with("--")) {
                continue;
            }
            self.exec(&stmt).await.map_err(|e| format!("migration failed: {e}"))?;
        }
        Ok(())
    }

    /// Inserts one batch. `token` identifies the batch: ClickHouse drops a
    /// repeat with the same token, in the table and in what is derived from
    /// it, so retrying after a timeout cannot duplicate rows.
    pub async fn insert(&self, table: &str, token: &str, body: Bytes) -> Result<(), String> {
        let sql = format!("INSERT INTO {}.{} FORMAT JSONEachRow", self.db, table);
        let req = self.post().query(&[
            ("query", sql.as_str()),
            ("insert_deduplication_token", token),
            // The rollup that the events feed drops a repeated batch too.
            ("deduplicate_blocks_in_dependent_materialized_views", "1"),
            ("input_format_skip_unknown_fields", "1"),
            ("input_format_null_as_default", "1"),
        ]);
        Self::finish(req.body(body).send().await).await.map(|_| ())
    }

    /// Runs a SELECT whose values travel as bound parameters (`{name:Type}`
    /// in the SQL), never spliced into the text.
    pub async fn query(&self, sql: &str, params: &[(String, String)]) -> Result<Value, String> {
        let mut q: Vec<(String, String)> = vec![
            ("default_format".into(), "JSON".into()),
            ("output_format_json_quote_64bit_integers".into(), "0".into()),
            ("max_execution_time".into(), "30".into()),
            ("readonly".into(), "2".into()),
        ];
        for (k, v) in params {
            q.push((format!("param_{k}"), v.clone()));
        }
        let text = Self::finish(self.post().query(&q).body(sql.to_string()).send().await).await?;
        serde_json::from_str(&text).map_err(|e| format!("unreadable clickhouse reply: {e}"))
    }
}
