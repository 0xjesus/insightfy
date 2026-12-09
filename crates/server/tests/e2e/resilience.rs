//! What happens when things go wrong: ClickHouse away, replies lost, the
//! process stopped or killed, the queue full. Nothing accepted may be lost
//! or stored twice.

use crate::harness::{Link, Opts, Stack, API_KEY, CHROME_WIN, SITE};
use serde_json::{json, Value};
use std::time::Duration;

const SOON: Duration = Duration::from_secs(30);
/// Spooled batches are retried every 15 s.
pub const AFTER_A_REPLAY: Duration = Duration::from_secs(50);

fn clicks(n: usize, label: &str) -> Value {
    let events: Vec<Value> = (0..n).map(|i| json!({"kind": "click", "url": format!("/{label}/{i}"), "props": {"n": i}})).collect();
    json!({"website": SITE, "events": events})
}

pub async fn send_clicks(stack: &Stack, n: usize, label: &str) {
    let (status, reply) = stack.post_key("/v1/events", &clicks(n, label)).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(n as u64)), "{reply}");
}

/// Every row once: as many rows as distinct event ids, in the events and in the rollup.
pub async fn assert_exactly(stack: &Stack, n: u64) {
    stack.wait_count("events", "1", n, AFTER_A_REPLAY).await;
    let stored = stack.row("SELECT count() AS n, uniqExact(event_id) AS ids FROM {db}.events").await;
    assert_eq!(stored, json!({"n": n, "ids": n}));
    let rolled = stack.row("SELECT sum(events) AS n FROM {db}.events_hourly").await;
    assert_eq!(rolled["n"], n, "the hourly rollup counted every event once");
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_clickhouse_outage_loses_nothing_and_duplicates_nothing() {
    let stack = Stack::start_with(Opts { proxy: true, ..Opts::default() }).await;
    send_clicks(&stack, 120, "before").await;
    stack.wait_count("events", "1", 120, SOON).await;
    // ClickHouse has the rows; wait until Insightfy has heard so, or the
    // outage would start with a reply in flight (that case has its own test).
    stack.until("the batch is acknowledged", SOON, || async { stack.metric("insightfy_rows_written_total").await == 120 }).await;

    stack.link(Link::Down);
    stack.until("health reports the outage", SOON, || async { stack.health().await.0 == 503 }).await;
    // Collection goes on as if nothing had happened.
    send_clicks(&stack, 200, "during").await;
    let (status, reply) = stack.browser("/api/send", "203.0.113.230", CHROME_WIN, &json!({"type": "event", "payload": {"website": SITE, "url": "/during"}})).await;
    assert_eq!(status, 200, "{reply}");
    let (status, _) = stack.browser("/api/send", "203.0.113.230", CHROME_WIN, &json!({"type": "nope", "payload": {"website": SITE}})).await;
    assert_eq!(status, 400);
    // Reading cannot: it says so instead of hanging.
    let (status, reply) = stack.post_key("/v1/query", &json!({"website": SITE, "from": "2020-01-01", "to": "2100-01-01", "metrics": ["events"]})).await;
    assert!(status >= 500, "a query during the outage answered {status}: {reply}");
    stack.until("the batches are on disk", SOON, || async { stack.spooled_files().len() >= 2 }).await;
    let (status, health) = stack.health().await;
    assert_eq!(status, 503);
    assert_eq!((&health["ok"], &health["clickhouse"]), (&json!(false), &json!(false)), "{health}");
    assert!(health["spooled_batches"].as_u64().unwrap_or(0) >= 2, "{health}");
    assert!(stack.metric("insightfy_flush_errors_total").await >= 2);
    assert_eq!(stack.count("events", "1").await, 120, "nothing reached ClickHouse meanwhile");

    stack.link(Link::Up);
    assert_exactly(&stack, 321).await;
    stack.wait_count("failed_events", "1", 1, AFTER_A_REPLAY).await;
    stack.until("the spool is empty", SOON, || async { stack.spooled_files().is_empty() }).await;
    let (status, health) = stack.health().await;
    assert_eq!((status, &health["spooled_batches"]), (200, &json!(0)), "{health}");
    assert_eq!(stack.metric("insightfy_batches_spooled_total").await, stack.metric("insightfy_batches_replayed_total").await);
    // And it keeps working afterwards.
    send_clicks(&stack, 30, "after").await;
    assert_exactly(&stack, 351).await;
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn stopping_stores_what_was_accepted() {
    // A flush every minute: at the moment of stopping everything is still in memory.
    let mut stack = Stack::start_with(Opts { ingest: "flush_interval_ms = 60000".into(), ..Opts::default() }).await;
    for part in 0..10 {
        send_clicks(&stack, 150, &format!("s{part}")).await;
    }
    let (status, _) = stack.browser("/api/send", "203.0.113.240", CHROME_WIN, &json!({"type": "nope", "payload": {"website": SITE}})).await;
    assert_eq!(status, 400);
    assert_eq!(stack.count("events", "1").await, 0, "nothing was flushed yet");
    assert_eq!(stack.stop().await, 0, "a clean exit");
    assert_eq!(stack.count("events", "1").await, 1500);
    assert_eq!(stack.count("failed_events", "1").await, 1);
    assert!(stack.spooled_files().is_empty());
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn stopping_during_an_outage_leaves_the_events_on_disk_for_the_next_start() {
    let mut stack = Stack::start_with(Opts { proxy: true, ingest: "flush_interval_ms = 60000".into(), ..Opts::default() }).await;
    send_clicks(&stack, 180, "kept").await;
    stack.link(Link::Down);
    assert_eq!(stack.stop().await, 0);
    assert_eq!(stack.spooled_files().len(), 1, "{:?}", stack.spooled_files());
    assert_eq!(stack.count("events", "1").await, 0);
    stack.link(Link::Up);
    stack.start_again().await;
    assert_exactly(&stack, 180).await;
    stack.until("the spool is empty", SOON, || async { stack.spooled_files().is_empty() }).await;
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_visit_survives_a_restart() {
    let mut stack = Stack::start().await;
    let view = json!({"type": "event", "payload": {"website": SITE, "url": "https://shop.example.com/cart"}});
    let (status, before) = stack.browser("/api/send", "203.0.113.250", CHROME_WIN, &view).await;
    assert_eq!(status, 200);
    assert_eq!(stack.metric("insightfy_live_visits").await, 1);
    assert_eq!(stack.stop().await, 0);
    assert!(stack.dir.join("spool/visits.snapshot").exists());
    stack.start_again().await;
    stack.wait_healthy().await;
    assert_eq!(stack.metric("insightfy_live_visits").await, 1, "the visit was restored");
    // No token: the server itself remembers.
    let (status, after) = stack.browser("/api/send", "203.0.113.250", CHROME_WIN, &view).await;
    assert_eq!(status, 200);
    assert_eq!((&after["sessionId"], &after["visitId"]), (&before["sessionId"], &before["visitId"]));
    stack.wait_count("events", "1", 2, SOON).await;
    assert_eq!(stack.row("SELECT uniqExact(visit_id) AS visits FROM {db}.events").await["visits"], 1);
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_killed_process_comes_back_with_what_it_had_flushed() {
    let mut stack = Stack::start().await;
    send_clicks(&stack, 90, "flushed").await;
    stack.wait_count("events", "1", 90, SOON).await;
    let view = json!({"type": "event", "payload": {"website": SITE, "url": "/"}});
    let (_, before) = stack.browser("/api/send", "203.0.113.251", CHROME_WIN, &view).await;
    stack.wait_count("events", "1", 91, SOON).await;
    stack.kill();
    // A half-written snapshot or spool file from the kill must not stop the next start.
    std::fs::write(stack.dir.join("spool/visits.tmp"), "half a snapsh").expect("write");
    std::fs::write(stack.dir.join("spool/events-0123.tmp"), "{\"half\": ").expect("write");
    stack.start_again().await;
    stack.wait_healthy().await;
    send_clicks(&stack, 10, "after").await;
    assert_exactly(&stack, 101).await;
    // The visitor is the same person; with the token the visit continues too.
    let request = stack.http.post(stack.url("/api/send")).header("user-agent", CHROME_WIN).header("x-forwarded-for", "203.0.113.251").header("x-insightfy-cache", before["cache"].as_str().expect("token")).json(&view);
    let (status, after) = stack.send(request).await;
    assert_eq!(status, 200);
    assert_eq!((&after["sessionId"], &after["visitId"]), (&before["sessionId"], &before["visitId"]));
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_full_queue_says_retry_and_keeps_what_it_took() {
    // ClickHouse away, one flush at a time, one row per batch, room for five
    // rows: the writer is stuck on its second batch and the queue fills.
    let stack = Stack::start_with(Opts { proxy: true, ingest: "queue_capacity = 5\nbatch_max_rows = 1\nmax_concurrent_flushes = 1\nflush_interval_ms = 60000".into(), ..Opts::default() }).await;
    stack.link(Link::Down);
    let mut taken = 0u64;
    let mut refused = None;
    for n in 0..12 {
        let request = stack.http.post(stack.url("/api/send")).bearer_auth(API_KEY).json(&json!({"type": "event", "payload": {"website": SITE, "url": format!("/q/{n}")}}));
        let reply = stack.raw(request).await;
        match reply.status().as_u16() {
            200 => taken += 1,
            503 => {
                refused = Some(reply.headers().get("retry-after").and_then(|v| v.to_str().ok()).unwrap_or("").to_string());
                break;
            }
            other => panic!("request {n} answered {other}"),
        }
    }
    assert_eq!(refused.as_deref(), Some("2"), "a full queue answers 503 with Retry-After, after {taken} events");
    assert!((5..=7).contains(&taken), "{taken} events fit: five in the queue, up to two with the writer");
    // A batch is admitted whole or not at all.
    let (status, reply) = stack.post_key("/v1/events", &clicks(3, "batch")).await;
    assert_eq!(status, 503, "{reply}");
    assert!(stack.metric("insightfy_queue_full_total").await >= 2);
    assert_eq!(stack.health().await.1["queue_depth"], 5);

    stack.link(Link::Up);
    assert_exactly(&stack, taken).await;
    assert_eq!(stack.count("events", "startsWith(path, '/batch')").await, 0);
    stack.until("the queue is empty again", SOON, || async { stack.health().await.1["queue_depth"] == 0 }).await;
    let (status, _) = stack.post_key("/v1/events", &clicks(2, "batch")).await;
    assert_eq!(status, 200, "and it takes events again");
    assert_exactly(&stack, taken + 2).await;
}
