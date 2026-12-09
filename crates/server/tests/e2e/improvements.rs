//! What this version does that the one before it did not: bugs it fixes
//! and behaviour it adds. Everything else in this suite passes on the
//! previous release too; these tests are the difference.

use crate::{
    harness::{binary, free_port, ClickHouse, Link, Opts, Stack, ADMIN_KEY, API_KEY, CHROME_WIN, SECRET, SITE},
    resilience::{assert_exactly, send_clicks, AFTER_A_REPLAY},
};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const SOON: Duration = Duration::from_secs(30);

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("a clock").as_millis() as i64
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn an_insert_whose_reply_was_lost_is_not_stored_twice() {
    // One batch of 40,000 rows, which ClickHouse takes in several blocks.
    let stack = Stack::start_with(Opts { proxy: true, ingest: "flush_interval_ms = 4000".into(), ..Opts::default() }).await;
    stack.link(Link::LoseReplies);
    for part in 0..200 {
        send_clicks(&stack, 200, &format!("lost-{part}")).await;
    }
    // ClickHouse did store it; Insightfy never heard so, retried, and spooled it.
    stack.wait_count("events", "1", 40_000, SOON).await;
    stack.until("the batch is spooled", SOON, || async { !stack.spooled_files().is_empty() }).await;
    assert!(stack.metric("insightfy_flush_errors_total").await >= 1);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(stack.count("events", "1").await, 40_000, "four attempts, one copy");

    stack.link(Link::Up);
    stack.until("the spooled batch is replayed", AFTER_A_REPLAY, || async { stack.spooled_files().is_empty() }).await;
    assert_exactly(&stack, 40_000).await;
    send_clicks(&stack, 10, "after").await;
    assert_exactly(&stack, 40_010).await;
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_recording_chunk_whose_reply_was_lost_is_not_stored_twice() {
    let stack = Stack::start_with(Opts { proxy: true, ..Opts::default() }).await;
    stack.link(Link::LoseReplies);
    let t = now_ms();
    let (status, reply) = stack.browser("/v1/replay", "203.0.113.31", CHROME_WIN, &json!({"website": SITE, "events": [{"type": 2, "timestamp": t}, {"type": 3, "timestamp": t + 10}]})).await;
    assert_eq!(status, 200, "{reply}");
    let (status, _) = stack.browser("/api/send", "203.0.113.31", CHROME_WIN, &json!({"type": "nope", "payload": {"website": SITE}})).await;
    assert_eq!(status, 400);
    stack.until("both batches are spooled", SOON, || async { stack.spooled_files().len() == 2 }).await;
    stack.link(Link::Up);
    stack.until("the spool is replayed", AFTER_A_REPLAY, || async { stack.spooled_files().is_empty() }).await;
    assert_eq!(stack.count("replay_chunks", "1").await, 1);
    assert_eq!(stack.count("failed_events", "1").await, 1);
    let mut ask = json!({"website": SITE, "visit": reply["visit"]});
    ask["from"] = json!("2020-01-01");
    let played = stack.read("/v1/reports/replay", &ask).await;
    assert_eq!(played["events"].as_array().map(Vec::len), Some(2), "{played}");
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn an_installation_from_before_gets_the_deduplication_windows_on_start() {
    let mut stack = Stack::start().await;
    let window = |table: &'static str| {
        let stack = &stack;
        async move { stack.row(&format!("SELECT create_table_query LIKE '%non_replicated_deduplication_window = 1000%' AS has FROM system.tables WHERE database = '{}' AND name = '{table}'", stack.db)).await["has"] == 1 }
    };
    for table in ["events", "events_hourly", "replay_chunks", "failed_events"] {
        assert!(window(table).await, "{table} has no deduplication window");
    }
    // As the previous release left them.
    assert_eq!(stack.stop().await, 0);
    for table in ["events_hourly", "replay_chunks", "failed_events"] {
        stack.sql_exec(&format!("ALTER TABLE {{db}}.{table} RESET SETTING non_replicated_deduplication_window")).await;
    }
    send_nothing_and_restart(&mut stack).await;
    for table in ["events_hourly", "replay_chunks", "failed_events"] {
        let has = stack.row(&format!("SELECT create_table_query LIKE '%non_replicated_deduplication_window = 1000%' AS has FROM system.tables WHERE database = '{}' AND name = '{table}'", stack.db)).await["has"] == 1;
        assert!(has, "{table} did not get its deduplication window back");
    }
    // And what was there is still there.
    send_clicks(&stack, 5, "after").await;
    assert_exactly(&stack, 5).await;
}

async fn send_nothing_and_restart(stack: &mut Stack) {
    stack.start_again().await;
    stack.wait_healthy().await;
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn it_starts_and_collects_while_clickhouse_is_down() {
    let started = Instant::now();
    let stack = Stack::start_with(Opts { proxy: true, clickhouse_down: true, ..Opts::default() }).await;
    assert!(started.elapsed() < Duration::from_secs(10), "listening took {:?}", started.elapsed());
    let (status, health) = stack.health().await;
    assert_eq!((status, &health["clickhouse"]), (503, &json!(false)), "{health}");
    // The websites of the config file are known without ClickHouse.
    send_clicks(&stack, 150, "early").await;
    let (status, reply) = stack.browser("/api/send", "203.0.113.41", CHROME_WIN, &json!({"type": "event", "payload": {"website": SITE, "url": "/early"}})).await;
    assert_eq!(status, 200, "{reply}");
    stack.until("the batches are on disk", SOON, || async { !stack.spooled_files().is_empty() }).await;

    stack.link(Link::Up);
    // The schema is created as soon as ClickHouse answers, and the spool follows.
    stack.until("health turns good", SOON, || async { stack.health().await.0 == 200 }).await;
    assert_exactly(&stack, 151).await;
    stack.until("the spool is empty", SOON, || async { stack.spooled_files().is_empty() }).await;
    assert!(stack.log().contains("schema ready"), "{}", stack.log());
    // The admin API works from then on.
    let (status, made) = stack.send(stack.http.post(stack.url("/v1/admin/websites")).bearer_auth(ADMIN_KEY).json(&json!({"name": "Late"}))).await;
    assert_eq!(status, 200, "{made}");
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn the_queue_is_bounded_in_bytes_too() {
    // Room for half a million rows, and for 4,000 bytes of them.
    let stack = Stack::start_with(Opts { proxy: true, ingest: "queue_max_bytes = 4000\nbatch_max_rows = 1\nmax_concurrent_flushes = 1\nflush_interval_ms = 60000".into(), ..Opts::default() }).await;
    let (_, health) = stack.health().await;
    assert_eq!((&health["queue_bytes"], &health["queue_max_bytes"]), (&json!(0), &json!(4000)), "{health}");
    stack.link(Link::Down);
    let padding = "p".repeat(300);
    let mut taken = 0u64;
    let mut refused = false;
    for n in 0..40 {
        let request = stack.http.post(stack.url("/api/send")).bearer_auth(API_KEY).json(&json!({"type": "event", "payload": {"website": SITE, "url": format!("/bytes/{n}"), "name": "padded", "data": {"padding": padding}}}));
        match stack.raw(request).await.status().as_u16() {
            200 => taken += 1,
            503 => {
                refused = true;
                break;
            }
            other => panic!("request {n} answered {other}"),
        }
    }
    assert!(refused, "40 events of 500 bytes fit in a queue of 4,000 bytes");
    assert!((6..=14).contains(&taken), "{taken} events were taken");
    let (_, health) = stack.health().await;
    assert!(health["queue_bytes"].as_u64().unwrap_or(0) >= 4000, "{health}");
    assert!(health["queue_depth"].as_u64().unwrap_or(u64::MAX) < 20, "the row bound is nowhere near: {health}");
    assert!(stack.metric("insightfy_queue_bytes").await >= 4000);
    // A batch is refused whole, as with the row bound.
    let (status, _) = stack.post_key("/v1/events", &json!({"website": SITE, "events": [{"kind": "click", "url": "/bytes/batch"}]})).await;
    assert_eq!(status, 503);

    stack.link(Link::Up);
    assert_exactly(&stack, taken).await;
    stack.until("the queue is counted empty", SOON, || async { stack.health().await.1["queue_bytes"] == 0 }).await;
    assert_eq!(stack.metric("insightfy_queue_bytes").await, 0);
    send_clicks(&stack, 20, "after").await;
    assert_exactly(&stack, taken + 20).await;
    assert_eq!(stack.health().await.1["queue_bytes"], 0, "the count returns to zero, it does not drift");
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn the_scripts_travel_compressed_and_are_not_sent_twice() {
    let stack = Stack::start().await;
    for path in ["/t.js", "/r.js", "/heatmap.js"] {
        let plain = stack.raw(stack.http.get(stack.url(path))).await;
        let etag = plain.headers().get("etag").and_then(|v| v.to_str().ok()).expect("an ETag").to_string();
        assert!(etag.starts_with("W/\"") && etag.len() == 20, "{etag}");
        assert_eq!(plain.headers().get("vary").and_then(|v| v.to_str().ok()), Some("Accept-Encoding"));
        assert!(plain.headers().get("content-encoding").is_none());
        let script = plain.bytes().await.expect("the script");

        let packed = stack.raw(stack.http.get(stack.url(path)).header("accept-encoding", "br, gzip;q=0.8, deflate")).await;
        assert_eq!(packed.status().as_u16(), 200);
        assert_eq!(packed.headers().get("content-encoding").and_then(|v| v.to_str().ok()), Some("gzip"), "{path}");
        assert_eq!(packed.headers().get("etag").and_then(|v| v.to_str().ok()), Some(etag.as_str()));
        assert!(packed.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").contains("javascript"));
        let compressed = packed.bytes().await.expect("the compressed script");
        assert!(compressed.len() * 2 < script.len(), "{path}: {} bytes compressed, {} plain", compressed.len(), script.len());
        let mut unpacked = Vec::new();
        flate2::read::GzDecoder::new(&compressed[..]).read_to_end(&mut unpacked).expect("valid gzip");
        assert_eq!(unpacked, script, "{path}: the same script either way");

        for refuses in ["identity", "gzip;q=0", "br"] {
            let reply = stack.raw(stack.http.get(stack.url(path)).header("accept-encoding", refuses)).await;
            assert!(reply.headers().get("content-encoding").is_none(), "{path} with Accept-Encoding: {refuses}");
            assert_eq!(reply.bytes().await.expect("the script"), script);
        }
        for known in [etag.clone(), etag.trim_start_matches("W/").to_string(), format!("\"other\", {etag}"), "*".to_string()] {
            let reply = stack.raw(stack.http.get(stack.url(path)).header("if-none-match", &known).header("accept-encoding", "gzip")).await;
            assert_eq!(reply.status().as_u16(), 304, "{path} with If-None-Match: {known}");
            assert_eq!(reply.headers().get("etag").and_then(|v| v.to_str().ok()), Some(etag.as_str()));
            assert!(reply.bytes().await.expect("no body").is_empty());
        }
        let reply = stack.raw(stack.http.get(stack.url(path)).header("if-none-match", "W/\"0000000000000000\"")).await;
        assert_eq!(reply.status().as_u16(), 200, "another version is sent whole");
    }
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn the_health_check_command_tells_alive_from_ready() {
    let mut stack = Stack::start_with(Opts { proxy: true, ..Opts::default() }).await;
    assert_eq!(stack.run(&["healthcheck"]).await.status.code(), Some(0));
    let ready = stack.run(&["healthcheck", "--strict"]).await;
    assert_eq!(ready.status.code(), Some(0), "{}", String::from_utf8_lossy(&ready.stderr));
    stack.link(Link::Down);
    stack.until("health reports the outage", SOON, || async { stack.health().await.0 == 503 }).await;
    assert_eq!(stack.run(&["healthcheck"]).await.status.code(), Some(0), "collecting without ClickHouse is alive");
    let strict = stack.run(&["healthcheck", "--strict"]).await;
    assert_eq!(strict.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&strict.stderr).contains("503"), "{}", String::from_utf8_lossy(&strict.stderr));
    stack.link(Link::Up);
    assert_eq!(stack.stop().await, 0);
    assert_eq!(stack.run(&["healthcheck"]).await.status.code(), Some(1), "nothing listening is not alive");
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_spooled_batch_clickhouse_refuses_does_not_hold_back_the_others() {
    let mut stack = Stack::start_with(Opts { proxy: true, ingest: "flush_interval_ms = 100".into(), ..Opts::default() }).await;
    stack.link(Link::Down);
    for part in 0..6 {
        send_clicks(&stack, 20, &format!("part{part}")).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(stack.stop().await, 0);
    let good = stack.spooled_files();
    assert!(good.len() >= 4, "{good:?}");
    // Batches ClickHouse will never take, named so that some sort first and some last.
    for name in ["events-00000000000000000000000000000000.jsonl", "events-ffffffffffffffffffffffffffffffff.jsonl"] {
        std::fs::write(stack.dir.join("spool").join(name), "{\"website_id\": \"not-a-uuid\", \"ts\": \"never\"}\n").expect("write");
    }
    std::fs::write(stack.dir.join("spool/notes.txt"), "not a batch").expect("write");
    stack.link(Link::Up);
    stack.start_again().await;
    assert_exactly(&stack, 120).await;
    stack.until("only the refused batches are left", AFTER_A_REPLAY, || async { stack.spooled_files().len() == 2 }).await;
    assert!(stack.log().contains("spooled batch refused"), "{}", stack.log());
    // It is not silent: health and metrics count what is stuck.
    let (status, health) = stack.health().await;
    assert_eq!((status, &health["refused_batches"]), (200, &json!(2)), "{health}");
    assert_eq!(stack.metric("insightfy_batches_refused").await, 2);
    // Each was tried once and waits: not sent again every round.
    tokio::time::sleep(Duration::from_secs(17)).await;
    assert_eq!(stack.log().matches("spooled batch refused").count(), 2, "{}", stack.log());
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn it_idles_in_a_few_megabytes_and_gives_memory_back_after_a_burst() {
    let stack = Stack::start().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let idle = stack.anon_kib();
    assert!(idle < 6 * 1024, "idle: {idle} KiB of private memory");
    // 60,000 events with a kilobyte of properties each, as fast as they go in.
    let padding = "m".repeat(900);
    let events: Vec<Value> = (0..200).map(|i| json!({"kind": "custom", "name": "burst", "url": format!("/b/{i}"), "props": {"padding": padding}})).collect();
    let body = json!({"website": SITE, "events": events});
    let mut peak = 0;
    for round in 0..15 {
        let sends = (0..20).map(|_| stack.post_key("/v1/events", &body));
        for (status, reply) in futures_all(sends).await {
            assert_eq!(status, 200, "round {round}: {reply}");
        }
        peak = peak.max(stack.anon_kib());
    }
    stack.wait_count("events", "1", 60_000, Duration::from_secs(60)).await;
    // The sweep that hands memory back runs every 30 s; each pass returns more.
    let mut settled = stack.anon_kib();
    let deadline = Instant::now() + Duration::from_secs(100);
    while (settled >= 32 * 1024 || settled * 3 >= peak) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(5)).await;
        settled = stack.anon_kib();
    }
    eprintln!("private memory: idle {idle} KiB, peak during the burst {peak} KiB, afterwards {settled} KiB");
    assert!(settled < 32 * 1024 && settled * 3 < peak, "100 s after the burst: {settled} KiB (peak {peak} KiB)");
    assert_eq!(stack.health().await.1["queue_bytes"], 0);
}

async fn futures_all<F: std::future::Future>(futures: impl Iterator<Item = F>) -> Vec<F::Output> {
    let mut set = Vec::new();
    for f in futures {
        set.push(Box::pin(f));
    }
    let mut out = Vec::new();
    for f in set {
        out.push(f.await);
    }
    out
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn it_runs_from_the_environment_alone() {
    let ch = ClickHouse::from_env();
    let dir = std::env::temp_dir().join(format!("insightfy-e2e-env-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = format!("insightfy_e2e_env_{}", std::process::id());
    let port = free_port();
    let run = |envs: &[(&str, String)]| {
        let mut command = Command::new(binary());
        command.current_dir(&dir).env_remove("INSIGHTFY_CONFIG").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        for (k, v) in envs {
            command.env(k, v);
        }
        command.spawn().expect("start insightfy")
    };
    let wait_out = |child: std::process::Child| {
        let out = child.wait_with_output().expect("output");
        (out.status.code(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
    };
    // A config file that was asked for and is not there is an error, not an empty config.
    let (code, said) = wait_out(run(&[("INSIGHTFY_CONFIG", "/nonexistent/insightfy.toml".into()), ("INSIGHTFY_SECRET", SECRET.into())]));
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("/nonexistent/insightfy.toml"), "{said}");
    // No file and no secret: it says which variable.
    let (code, said) = wait_out(run(&[]));
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("INSIGHTFY_SECRET"), "{said}");

    let mut child = run(&[
        ("INSIGHTFY_LISTEN", format!("127.0.0.1:{port}")),
        ("INSIGHTFY_SECRET", SECRET.into()),
        ("INSIGHTFY_CLICKHOUSE_URL", ch.url.clone()),
        ("INSIGHTFY_CLICKHOUSE_USER", ch.user.clone()),
        ("INSIGHTFY_CLICKHOUSE_PASSWORD", ch.password.clone()),
        ("INSIGHTFY_CLICKHOUSE_DATABASE", db.clone()),
        ("INSIGHTFY_API_KEYS", "env-reader".into()),
        ("INSIGHTFY_ADMIN_KEYS", "env-admin".into()),
        ("INSIGHTFY_SPOOL_DIR", dir.join("data/spool").display().to_string()),
    ]);
    let http = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");
    let outcome = async {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(r) = http.get(format!("{base}/health")).send().await {
                if r.status().is_success() {
                    break;
                }
            }
            if Instant::now() > deadline {
                return Err("not healthy within 30 s".to_string());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let made: Value = http.post(format!("{base}/v1/admin/websites")).bearer_auth("env-admin").json(&json!({"name": "From the environment"})).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
        let site = made["id"].as_str().ok_or(format!("no id in {made}"))?.to_string();
        let sent = http.post(format!("{base}/v1/events")).bearer_auth("env-reader").json(&json!({"website": site, "events": [{"kind": "pageview", "url": "/", "user_agent": CHROME_WIN}]})).send().await.map_err(|e| e.to_string())?;
        if sent.status().as_u16() != 200 {
            return Err(format!("sending answered {}", sent.status()));
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let reply: Value = http.post(format!("{base}/v1/query")).bearer_auth("env-reader").json(&json!({"website": site, "from": "2020-01-01", "to": "2100-01-01", "metrics": ["events"]})).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
            if reply["rows"][0]["events"] == 1 {
                break;
            }
            if Instant::now() > deadline {
                return Err(format!("the event was not readable within 30 s: {reply}"));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        if !dir.join("data/spool").is_dir() {
            return Err("INSIGHTFY_SPOOL_DIR was not used".into());
        }
        Ok(())
    }
    .await;
    let _ = child.kill();
    let mut said = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut said);
    }
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut said);
    }
    let _ = child.wait();
    ch.drop_database(&db);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::io::stderr().flush();
    assert_eq!(outcome, Ok(()), "{said}");
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn websites_and_keys_made_through_the_api_are_known_before_clickhouse_is_back() {
    let mut stack = Stack::start_with(Opts { proxy: true, ..Opts::default() }).await;
    let (status, made) = stack.send(stack.http.post(stack.url("/v1/admin/websites")).bearer_auth(ADMIN_KEY).json(&json!({"name": "Blog", "domains": ["blog.example.com"]}))).await;
    assert_eq!(status, 200, "{made}");
    let blog = made["id"].as_str().expect("an id").to_string();
    let (status, key) = stack.send(stack.http.post(stack.url("/v1/admin/keys")).bearer_auth(ADMIN_KEY).json(&json!({"name": "backend"}))).await;
    assert_eq!(status, 200, "{key}");
    let key = key["key"].as_str().expect("a key").to_string();
    let saved = stack.dir.join("spool/registry.snapshot");
    stack.until("the copy is on disk", SOON, || async { std::fs::read_to_string(&saved).is_ok_and(|t| t.contains(&blog)) }).await;
    assert!(!std::fs::read_to_string(&saved).expect("the copy").contains(&key), "the key itself is not on disk");

    // A reboot: Insightfy is back first, ClickHouse is not there yet.
    assert_eq!(stack.stop().await, 0);
    stack.link(Link::Down);
    stack.start_again().await;
    assert_eq!(stack.health().await.0, 503);
    let view = |hostname: &str| json!({"type": "event", "payload": {"website": blog, "hostname": hostname, "url": "/post"}});
    let (status, reply) = stack.browser("/api/send", "203.0.113.51", CHROME_WIN, &view("blog.example.com")).await;
    assert_eq!(status, 200, "the website is known: {reply}");
    let (status, _) = stack.browser("/api/send", "203.0.113.51", CHROME_WIN, &view("evil.example")).await;
    assert_eq!(status, 403, "and so are its domains");
    let (status, reply) = stack.send(stack.http.post(stack.url("/v1/events")).bearer_auth(&key).json(&json!({"website": blog, "events": [{"kind": "http_log", "url": "/api", "user_agent": CHROME_WIN}]}))).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(1)), "the key is known: {reply}");

    stack.link(Link::Up);
    stack.until("health turns good", SOON, || async { stack.health().await.0 == 200 }).await;
    stack.wait_count("events", &format!("website_id = '{blog}'"), 2, AFTER_A_REPLAY).await;
    // What was deleted meanwhile, on another instance say, is gone once ClickHouse answers.
    stack.sql_exec(&format!("INSERT INTO {{db}}.websites (id, name, domains, deleted, updated_at) VALUES ('{blog}', '', [], 1, now64(3))")).await;
    stack.until("the deleted website is refused", SOON, || async { stack.browser("/api/send", "203.0.113.51", CHROME_WIN, &view("blog.example.com")).await.0 == 400 }).await;
}
