//! What every end-to-end test stands on: a real Insightfy process, started
//! from the built binary, writing to its own database in a real ClickHouse.
//!
//! The ClickHouse to use comes from the environment (see `scripts/e2e.sh`,
//! which starts one and sets these):
//!   INSIGHTFY_E2E_CLICKHOUSE_URL       e.g. http://127.0.0.1:7391
//!   INSIGHTFY_E2E_CLICKHOUSE_USER      default `insightfy`
//!   INSIGHTFY_E2E_CLICKHOUSE_PASSWORD  default empty
//!   INSIGHTFY_E2E_BIN                  another binary to test, instead of this build's
//!   INSIGHTFY_E2E_BLESS=1              rewrite the golden files instead of comparing

use serde_json::Value;
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

pub const SITE: &str = "11111111-2222-4333-8444-555555555555";
/// A second site, limited to its own domain.
pub const SHOP: &str = "22222222-3333-4444-8555-666666666666";
pub const API_KEY: &str = "e2e-api-key";
pub const ADMIN_KEY: &str = "e2e-admin-key";
pub const SECRET: &str = "e2e-secret-0123456789abcdef0123456789";

pub const CHROME_WIN: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub const SAFARI_IOS: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1";
pub const CHROME_ANDROID: &str = "Mozilla/5.0 (Linux; Android 14; SM-A546B) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36";
pub const FIREFOX_LINUX: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0";
pub const GOOGLEBOT: &str = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";

#[derive(Clone)]
pub struct ClickHouse {
    pub url: String,
    pub user: String,
    pub password: String,
}

impl ClickHouse {
    pub fn from_env() -> Self {
        let url = std::env::var("INSIGHTFY_E2E_CLICKHOUSE_URL")
            .expect("these tests need a ClickHouse: run scripts/e2e.sh, or set INSIGHTFY_E2E_CLICKHOUSE_URL");
        Self {
            url: url.trim_end_matches('/').to_string(),
            user: std::env::var("INSIGHTFY_E2E_CLICKHOUSE_USER").unwrap_or_else(|_| "insightfy".into()),
            password: std::env::var("INSIGHTFY_E2E_CLICKHOUSE_PASSWORD").unwrap_or_default(),
        }
    }

    pub fn drop_database(&self, name: &str) {
        let _ = self.exec_blocking(&format!("DROP DATABASE IF EXISTS {name} SYNC"));
    }

    fn addr(&self) -> SocketAddr {
        let hostport = self.url.trim_start_matches("http://");
        std::net::ToSocketAddrs::to_socket_addrs(hostport).expect("clickhouse url").next().expect("clickhouse address")
    }

    /// One statement over a plain socket, for places that cannot await
    /// (`Drop`). Returns the response body.
    fn exec_blocking(&self, sql: &str) -> std::io::Result<String> {
        let mut s = TcpStream::connect_timeout(&self.addr(), Duration::from_secs(5))?;
        s.set_read_timeout(Some(Duration::from_secs(30)))?;
        write!(
            s,
            "POST / HTTP/1.0\r\nX-ClickHouse-User: {}\r\nX-ClickHouse-Key: {}\r\nContent-Length: {}\r\n\r\n{}",
            self.user,
            self.password,
            sql.len(),
            sql
        )?;
        let mut out = String::new();
        s.read_to_string(&mut out)?;
        Ok(out.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or(out))
    }
}

/// What the relay in front of ClickHouse does with a connection.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Link {
    Up,
    /// Connections are closed as soon as they are accepted.
    Down,
    /// The request reaches ClickHouse and is carried out; the reply never
    /// comes back. This is the outage that tempts a sender to insert twice.
    LoseReplies,
}

/// A TCP relay in front of ClickHouse that a test can switch, which is how
/// an outage is produced without touching the real ClickHouse.
pub struct Proxy {
    pub port: u16,
    link: tokio::sync::watch::Sender<Link>,
}

impl Proxy {
    pub async fn start(target: SocketAddr, link: Link) -> Self {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("proxy port");
        let port = listener.local_addr().expect("proxy address").port();
        let (tx, rx) = tokio::sync::watch::channel(link);
        tokio::spawn(async move {
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else { return };
                let mut rx = rx.clone();
                tokio::spawn(async move {
                    let mode = *rx.borrow_and_update();
                    if mode == Link::Down {
                        return;
                    }
                    let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await else { return };
                    // Any switch cuts the connections that were open, kept-alive ones included.
                    let switched = async move {
                        let _ = rx.changed().await;
                    };
                    if mode == Link::Up {
                        tokio::select! {
                            _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
                            _ = switched => {}
                        }
                    } else {
                        let (mut from_client, _) = inbound.split();
                        let (mut from_server, mut to_server) = outbound.split();
                        let answered = async {
                            let mut byte = [0u8; 1];
                            let _ = from_server.read(&mut byte).await;
                        };
                        tokio::select! {
                            _ = tokio::io::copy(&mut from_client, &mut to_server) => {}
                            _ = answered => {}
                            _ = switched => {}
                        }
                    }
                });
            }
        });
        Self { port, link: tx }
    }

    pub fn set(&self, link: Link) {
        let _ = self.link.send(link);
    }
}

#[derive(Default)]
pub struct Opts {
    /// Extra lines for the `[ingest]` table.
    pub ingest: String,
    /// Put the switchable proxy between Insightfy and ClickHouse.
    pub proxy: bool,
    /// With `proxy`: start with ClickHouse unreachable.
    pub clickhouse_down: bool,
    /// Another secret than the usual one.
    pub secret: Option<&'static str>,
}

pub struct Stack {
    pub base: String,
    pub db: String,
    pub dir: PathBuf,
    pub http: reqwest::Client,
    pub ch: ClickHouse,
    pub proxy: Option<Proxy>,
    port: u16,
    child: Option<Child>,
    keep_data: bool,
}

static NEXT: AtomicU32 = AtomicU32::new(0);

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").expect("a free port").local_addr().expect("its address").port()
}

pub fn binary() -> PathBuf {
    std::env::var("INSIGHTFY_E2E_BIN").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(env!("CARGO_BIN_EXE_insightfy")))
}

impl Stack {
    pub async fn start() -> Stack {
        Self::start_with(Opts::default()).await
    }

    pub async fn start_with(opts: Opts) -> Stack {
        let ch = ClickHouse::from_env();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let unique = format!("{}_{}_{}", std::process::id(), n, Instant::now().elapsed().subsec_nanos());
        let db = format!("insightfy_e2e_{unique}");
        let dir = std::env::temp_dir().join(format!("insightfy-e2e-{unique}"));
        std::fs::create_dir_all(dir.join("spool")).expect("temp dir");

        let link = if opts.clickhouse_down { Link::Down } else { Link::Up };
        let proxy = if opts.proxy { Some(Proxy::start(ch.addr(), link).await) } else { None };
        let ch_url = match &proxy {
            Some(p) => format!("http://127.0.0.1:{}", p.port),
            None => ch.url.clone(),
        };
        let port = free_port();
        let config = format!(
            r#"listen = "127.0.0.1:{port}"
secret = "{secret}"
api_keys = ["{API_KEY}"]
admin_keys = ["{ADMIN_KEY}"]

[clickhouse]
url = "{ch_url}"
database = "{db}"
user = "{user}"
password = "{password}"

[ingest]
spool_dir = "{spool}"
{ingest}

[[websites]]
id = "{SITE}"
name = "Any host"
domains = []

[[websites]]
id = "{SHOP}"
name = "Shop"
domains = ["shop.example.com"]
"#,
            secret = opts.secret.unwrap_or(SECRET),
            user = ch.user,
            password = ch.password,
            spool = dir.join("spool").display(),
            ingest = opts.ingest,
        );
        std::fs::write(dir.join("insightfy.toml"), config).expect("config file");

        let http = reqwest::Client::builder().timeout(Duration::from_secs(40)).build().expect("http client");
        let mut stack = Stack { base: format!("http://127.0.0.1:{port}"), db, dir, http, ch, proxy, port, child: None, keep_data: false };
        stack.spawn();
        stack.wait_listening().await;
        if !opts.clickhouse_down {
            stack.wait_healthy().await;
        }
        stack
    }

    fn spawn(&mut self) {
        let log = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("insightfy.log")).expect("log file");
        let child = Command::new(binary())
            .env("INSIGHTFY_CONFIG", self.dir.join("insightfy.toml"))
            .env("NO_COLOR", "1")
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().expect("log handle")))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("start insightfy");
        self.child = Some(child);
    }

    /// Runs a subcommand of the binary with this stack's configuration.
    /// Without blocking: the relay in front of ClickHouse lives on this runtime.
    pub async fn run(&self, args: &[&str]) -> std::process::Output {
        tokio::process::Command::new(binary()).args(args).env("INSIGHTFY_CONFIG", self.dir.join("insightfy.toml")).current_dir(&self.dir).output().await.expect("run insightfy")
    }

    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("running").id()
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("insightfy.log")).unwrap_or_default()
    }

    pub async fn wait_listening(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], self.port)), Duration::from_millis(200)).is_ok() {
                return;
            }
            if let Some(status) = self.child.as_mut().and_then(|c| c.try_wait().ok().flatten()) {
                panic!("insightfy exited at start ({status}):\n{}", self.log());
            }
            assert!(Instant::now() < deadline, "insightfy did not listen within 20 s:\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn wait_healthy(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(r) = self.http.get(format!("{}/health", self.base)).send().await {
                if r.status().is_success() {
                    return;
                }
            }
            assert!(Instant::now() < deadline, "insightfy was not healthy within 60 s:\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// SIGTERM, as a service manager would, and the exit code.
    pub async fn stop(&mut self) -> i32 {
        let mut child = self.child.take().expect("running");
        let _ = Command::new("kill").args(["-TERM", &child.id().to_string()]).status();
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                return status.code().unwrap_or(-1);
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("insightfy did not stop within 40 s of SIGTERM:\n{}", self.log());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Starts the same installation again: same config, spool and database.
    pub async fn start_again(&mut self) {
        self.spawn();
        self.wait_listening().await;
    }

    /// SIGKILL: the process gets no chance to tidy up.
    pub fn kill(&mut self) {
        let mut child = self.child.take().expect("running");
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Switches the relay in front of ClickHouse (the stack was started with `proxy`).
    pub fn link(&self, link: Link) {
        self.proxy.as_ref().expect("a stack started with `proxy`").set(link);
    }

    /// Files waiting in the spool directory.
    pub fn spooled_files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.join("spool"))
            .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".jsonl")).collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Waits until `check` holds, asking every 100 ms.
    pub async fn until<F, Fut>(&self, what: &str, within: Duration, mut check: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let deadline = Instant::now() + within;
        while !check().await {
            assert!(Instant::now() < deadline, "not within {within:?}: {what}\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// POST as a browser at `ip` would, through a reverse proxy.
    pub async fn browser(&self, path: &str, ip: &str, agent: &str, body: &Value) -> (u16, Value) {
        self.send(self.http.post(self.url(path)).header("user-agent", agent).header("x-forwarded-for", ip).json(body)).await
    }

    /// The first row of a SELECT run straight on ClickHouse.
    pub async fn row(&self, sql: &str) -> Value {
        self.sql(sql).await.into_iter().next().unwrap_or_else(|| panic!("no row for `{sql}`"))
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    /// POST without a key, as a browser does. Returns status and JSON body.
    pub async fn post(&self, path: &str, body: &Value) -> (u16, Value) {
        self.send(self.http.post(self.url(path)).header("user-agent", CHROME_WIN).json(body)).await
    }

    /// A request of any shape, for the tests that read response headers.
    pub async fn raw(&self, req: reqwest::RequestBuilder) -> reqwest::Response {
        req.send().await.unwrap_or_else(|e| panic!("request failed: {e}\n{}", self.log()))
    }

    /// POST with the reader API key.
    pub async fn post_key(&self, path: &str, body: &Value) -> (u16, Value) {
        self.send(self.http.post(self.url(path)).bearer_auth(API_KEY).json(body)).await
    }

    pub async fn send(&self, req: reqwest::RequestBuilder) -> (u16, Value) {
        let resp = req.send().await.unwrap_or_else(|e| panic!("request failed: {e}\n{}", self.log()));
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    /// A report or query, which must succeed.
    pub async fn read(&self, path: &str, body: &Value) -> Value {
        let (status, reply) = self.post_key(path, body).await;
        assert_eq!(status, 200, "{path} {body} answered {status}: {reply}");
        reply
    }

    /// Rows of a SELECT run straight on ClickHouse, in this stack's database
    /// (`{db}` in the SQL).
    pub async fn sql(&self, sql: &str) -> Vec<Value> {
        let sql = format!("{} FORMAT JSON", sql.replace("{db}", &self.db));
        let resp = self
            .http
            .post(&self.ch.url)
            .header("X-ClickHouse-User", &self.ch.user)
            .header("X-ClickHouse-Key", &self.ch.password)
            .query(&[("output_format_json_quote_64bit_integers", "0")])
            .body(sql.clone())
            .send()
            .await
            .expect("clickhouse reachable");
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        assert!(status.is_success(), "clickhouse refused `{sql}`: {text}");
        let mut reply: Value = serde_json::from_str(&text).expect("clickhouse json");
        reply["data"].take().as_array().cloned().unwrap_or_default()
    }

    /// A statement that returns nothing, run straight on ClickHouse.
    pub async fn sql_exec(&self, sql: &str) {
        let sql = sql.replace("{db}", &self.db);
        let resp = self.http.post(&self.ch.url).header("X-ClickHouse-User", &self.ch.user).header("X-ClickHouse-Key", &self.ch.password).body(sql.clone()).send().await.expect("clickhouse reachable");
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        assert!(status.is_success(), "clickhouse refused `{sql}`: {text}");
    }

    pub async fn count(&self, table: &str, condition: &str) -> u64 {
        let rows = self.sql(&format!("SELECT count() AS n FROM {{db}}.{table} WHERE {condition}")).await;
        rows[0]["n"].as_u64().expect("a count")
    }

    /// Waits until `table` holds exactly `n` rows matching `condition`; the
    /// writer flushes on a timer, so stored rows lag accepted ones.
    pub async fn wait_count(&self, table: &str, condition: &str, n: u64, within: Duration) {
        let deadline = Instant::now() + within;
        let mut last = u64::MAX;
        loop {
            // The table may not exist yet when ClickHouse has just come back.
            if let Ok(Some(got)) = tokio::time::timeout(Duration::from_secs(10), self.try_count(table, condition)).await {
                last = got;
                if got == n {
                    return;
                }
                assert!(got < n, "{table}: {got} rows where {n} were expected ({condition})");
            }
            assert!(Instant::now() < deadline, "{table}: {last} rows after {within:?}, expected {n} ({condition})\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn try_count(&self, table: &str, condition: &str) -> Option<u64> {
        let sql = format!("SELECT count() AS n FROM {}.{table} WHERE {condition} FORMAT JSON", self.db);
        let resp = self
            .http
            .post(&self.ch.url)
            .header("X-ClickHouse-User", &self.ch.user)
            .header("X-ClickHouse-Key", &self.ch.password)
            .query(&[("output_format_json_quote_64bit_integers", "0")])
            .body(sql)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let reply: Value = serde_json::from_str(&resp.text().await.ok()?).ok()?;
        reply["data"][0]["n"].as_u64()
    }

    pub async fn health(&self) -> (u16, Value) {
        self.send(self.http.get(self.url("/health"))).await
    }

    /// One counter or gauge of /metrics.
    pub async fn metric(&self, name: &str) -> u64 {
        let text = self.http.get(self.url("/metrics")).send().await.expect("metrics").text().await.expect("metrics text");
        text.lines()
            .find_map(|l| l.strip_prefix(name).and_then(|rest| rest.strip_prefix(' ')).and_then(|rest| rest.trim().parse::<u64>().ok()))
            .unwrap_or_else(|| panic!("no metric {name} in:\n{text}"))
    }

    /// Anonymous (private, not file-backed) memory of the process, in KiB.
    pub fn anon_kib(&self) -> u64 {
        let text = std::fs::read_to_string(format!("/proc/{}/smaps_rollup", self.pid())).expect("smaps_rollup");
        text.lines()
            .find_map(|l| l.strip_prefix("Pss_Anon:").and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok()))
            .expect("Pss_Anon")
    }

    /// Leaves the database and the temp dir in place when the stack is dropped.
    #[allow(dead_code)]
    pub fn keep(&mut self) {
        self.keep_data = true;
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if self.keep_data || std::thread::panicking() && std::env::var("INSIGHTFY_E2E_KEEP").is_ok() {
            eprintln!("kept: database {} and {}", self.db, self.dir.display());
            return;
        }
        let _ = self.ch.exec_blocking(&format!("DROP DATABASE IF EXISTS {} SYNC", self.db));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ───────────────────────────── golden files ─────────────────────────────

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/e2e/golden")
}

/// Removes what legitimately differs between two runs of the same query:
/// ClickHouse's timing figures.
pub fn without_stats(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.remove("stats");
    }
    v
}

/// Sorts every array of objects by its JSON text, for answers whose order
/// among equal rows ClickHouse does not promise.
pub fn any_order(v: Value) -> Value {
    match v {
        Value::Array(items) => {
            let mut items: Vec<Value> = items.into_iter().map(any_order).collect();
            if items.iter().all(|i| i.is_object() || i.is_string()) {
                items.sort_by_key(|i| i.to_string());
            }
            Value::Array(items)
        }
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, any_order(v))).collect()),
        other => other,
    }
}

/// All the answers of one run, compared with (or written to) one file.
pub struct Golden {
    name: &'static str,
    entries: serde_json::Map<String, Value>,
}

impl Golden {
    pub fn new(name: &'static str) -> Self {
        Self { name, entries: serde_json::Map::new() }
    }

    pub fn add(&mut self, key: &str, answer: Value) {
        assert!(self.entries.insert(key.to_string(), answer).is_none(), "two answers named {key}");
    }

    pub fn check(self) {
        let path = golden_dir().join(format!("{}.json", self.name));
        let actual = Value::Object(self.entries);
        if std::env::var("INSIGHTFY_E2E_BLESS").is_ok() {
            std::fs::write(&path, serde_json::to_string_pretty(&actual).expect("json") + "\n").expect("write golden");
            eprintln!("blessed {}", path.display());
            return;
        }
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}; bless it with INSIGHTFY_E2E_BLESS=1", path.display()));
        let expected: Value = serde_json::from_str(&text).expect("golden json");
        let (Some(expected), Some(actual)) = (expected.as_object(), actual.as_object()) else { panic!("golden is not an object") };
        let mut wrong = Vec::new();
        for (key, want) in expected {
            match actual.get(key) {
                Some(got) if got == want => {}
                Some(got) => wrong.push(format!("── {key}\n   expected: {want}\n   got:      {got}")),
                None => wrong.push(format!("── {key}: not asked in this run")),
            }
        }
        for key in actual.keys().filter(|k| !expected.contains_key(*k)) {
            wrong.push(format!("── {key}: not in the golden file (bless it)"));
        }
        assert!(wrong.is_empty(), "{} of {} answers differ from {}:\n{}", wrong.len(), expected.len(), path.display(), wrong.join("\n"));
    }
}
