//! What surrounds collection and reading: health, metrics, the scripts the
//! server hands out, and the admin API.

use crate::harness::{Stack, ADMIN_KEY, API_KEY, CHROME_WIN, SITE};
use serde_json::{json, Value};
use std::time::Duration;

const SOON: Duration = Duration::from_secs(30);

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn health_and_metrics_tell_what_happened() {
    let stack = Stack::start().await;
    let (status, health) = stack.health().await;
    assert_eq!(status, 200, "{health}");
    assert_eq!((&health["ok"], &health["clickhouse"], &health["queue_depth"], &health["spooled_batches"]), (&json!(true), &json!(true), &json!(0), &json!(0)), "{health}");
    assert_eq!(health["queue_capacity"], 500_000, "{health}");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));

    let events: Vec<Value> = (0..25).map(|i| json!({"kind": "click", "url": format!("/p{i}")})).collect();
    let (status, _) = stack.browser("/v1/events", "203.0.113.200", CHROME_WIN, &json!({"website": SITE, "events": events})).await;
    assert_eq!(status, 200);
    let (status, _) = stack.browser("/api/send", "203.0.113.200", CHROME_WIN, &json!({"type": "nope", "payload": {"website": SITE}})).await;
    assert_eq!(status, 400);
    let (status, _) = stack.browser("/api/send", "203.0.113.201", "curl/8.5.0", &json!({"type": "event", "payload": {"website": SITE, "url": "/"}})).await;
    assert_eq!(status, 200);
    stack.wait_count("events", "1", 26, SOON).await;
    stack.wait_count("failed_events", "1", 1, SOON).await;
    stack.until("the written rows are counted", SOON, || async { stack.metric("insightfy_rows_written_total").await == 27 }).await;

    let text = stack.raw(stack.http.get(stack.url("/metrics"))).await.text().await.expect("metrics");
    let value = |name: &str| -> u64 {
        text.lines().find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix(' ')).and_then(|r| r.trim().parse().ok())).unwrap_or_else(|| panic!("no {name} in:\n{text}"))
    };
    assert_eq!(value("insightfy_requests_total"), 3);
    assert_eq!(value("insightfy_events_accepted_total"), 26);
    assert_eq!(value("insightfy_events_rejected_total"), 1);
    assert_eq!(value("insightfy_events_bot_total"), 1);
    assert_eq!(value("insightfy_events_dropped_bot_total"), 0);
    assert_eq!(value("insightfy_queue_full_total"), 0);
    assert_eq!(value("insightfy_rate_limited_total"), 0);
    assert_eq!(value("insightfy_flush_errors_total"), 0);
    assert_eq!(value("insightfy_batches_spooled_total"), 0);
    assert_eq!(value("insightfy_batches_replayed_total"), 0);
    assert_eq!(value("insightfy_queue_depth"), 0);
    assert_eq!(value("insightfy_live_visits"), 2);
    assert!(value("insightfy_batches_written_total") >= 2, "{text}");
    assert!(value("insightfy_flush_microseconds_total") > 0, "{text}");
    // Every sample is announced with its type, which is what a Prometheus scrape expects.
    for line in text.lines().filter(|l| !l.starts_with('#')) {
        let name = line.split(' ').next().unwrap_or("");
        assert!(text.contains(&format!("# TYPE {name} counter")) || text.contains(&format!("# TYPE {name} gauge")), "{name} has no type line");
    }
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn the_scripts_are_served_ready_to_cache() {
    let stack = Stack::start().await;
    for (path, marker) in [("/t.js", "/v1/events"), ("/r.js", "/v1/replay"), ("/heatmap.js", "heatmap")] {
        let reply = stack.raw(stack.http.get(stack.url(path))).await;
        assert_eq!(reply.status().as_u16(), 200, "{path}");
        let header = |name: &str| reply.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        assert!(header("content-type").contains("javascript"), "{path}: {}", header("content-type"));
        assert!(header("cache-control").contains("max-age"), "{path}: {}", header("cache-control"));
        let body = reply.text().await.expect("the script");
        assert!(body.len() > 500 && body.contains(marker), "{path} is {} bytes", body.len());
        let again = stack.raw(stack.http.get(stack.url(path))).await.text().await.expect("the script");
        assert_eq!(body, again);
    }
    assert_eq!(stack.raw(stack.http.get(stack.url("/nothing-here"))).await.status().as_u16(), 404);
    assert_eq!(stack.raw(stack.http.get(stack.url("/api/send"))).await.status().as_u16(), 405);
    assert_eq!(stack.raw(stack.http.post(stack.url("/health"))).await.status().as_u16(), 405);
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn websites_and_keys_are_managed_through_the_admin_api() {
    let stack = Stack::start().await;
    let admin = |method: reqwest::Method, path: &str, key: Option<&str>, body: Option<Value>| {
        let mut request = stack.http.request(method, stack.url(path));
        if let Some(key) = key {
            request = request.bearer_auth(key);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        stack.send(request)
    };
    use reqwest::Method as M;
    // Who may: nobody without a key, nobody with a reader key.
    for (method, path, body) in [
        (M::GET, "/v1/admin/websites", None),
        (M::POST, "/v1/admin/websites", Some(json!({"name": "x"}))),
        (M::DELETE, "/v1/admin/websites/11111111-2222-4333-8444-555555555555", None),
        (M::GET, "/v1/admin/keys", None),
        (M::POST, "/v1/admin/keys", Some(json!({"name": "x"}))),
        (M::DELETE, "/v1/admin/keys/0123456789ab", None),
    ] {
        let (status, reply) = admin(method.clone(), path, None, body.clone()).await;
        assert_eq!(status, 401, "{method} {path} without a key: {reply}");
        let (status, reply) = admin(method.clone(), path, Some("not-a-key"), body.clone()).await;
        assert_eq!(status, 401, "{method} {path} with a wrong key: {reply}");
        let (status, reply) = admin(method.clone(), path, Some(API_KEY), body.clone()).await;
        assert_eq!(status, 403, "{method} {path} with a reader key: {reply}");
    }

    // Websites: the two of the config file are listed and cannot be changed here.
    let (status, listed) = admin(M::GET, "/v1/admin/websites", Some(ADMIN_KEY), None).await;
    assert_eq!(status, 200, "{listed}");
    let sites = listed["websites"].as_array().expect("websites");
    assert_eq!(sites.len(), 2, "{listed}");
    assert!(sites.iter().all(|s| s["source"] == "config"), "{listed}");
    let (status, _) = admin(M::POST, "/v1/admin/websites", Some(ADMIN_KEY), Some(json!({"id": SITE, "name": "Renamed"}))).await;
    assert_eq!(status, 409);
    let (status, _) = admin(M::DELETE, &format!("/v1/admin/websites/{SITE}"), Some(ADMIN_KEY), None).await;
    assert_eq!(status, 409);

    // A new one takes events at once, from its domains only.
    let (status, made) = admin(M::POST, "/v1/admin/websites", Some(ADMIN_KEY), Some(json!({"name": "  Blog  ", "domains": [" Blog.Example.com ", ""]}))).await;
    assert_eq!(status, 200, "{made}");
    assert_eq!((&made["name"], &made["domains"]), (&json!("Blog"), &json!(["blog.example.com"])), "{made}");
    let blog = made["id"].as_str().expect("an id").to_string();
    let view = |hostname: &str| json!({"type": "event", "payload": {"website": blog, "hostname": hostname, "url": "/post"}});
    let (status, reply) = stack.browser("/api/send", "203.0.113.210", CHROME_WIN, &view("blog.example.com")).await;
    assert_eq!(status, 200, "{reply}");
    let (status, _) = stack.browser("/api/send", "203.0.113.210", CHROME_WIN, &view("evil.example")).await;
    assert_eq!(status, 403);
    let (_, listed) = admin(M::GET, "/v1/admin/websites", Some(ADMIN_KEY), None).await;
    let entry = listed["websites"].as_array().expect("websites").iter().find(|s| s["id"] == json!(blog)).expect("the new website").clone();
    assert_eq!(entry, json!({"id": blog, "name": "Blog", "domains": ["blog.example.com"], "source": "api"}));
    // Changed in place: same id, new domains.
    let (status, _) = admin(M::POST, "/v1/admin/websites", Some(ADMIN_KEY), Some(json!({"id": blog, "name": "Blog", "domains": []}))).await;
    assert_eq!(status, 200);
    let (status, _) = stack.browser("/api/send", "203.0.113.210", CHROME_WIN, &view("anywhere.example")).await;
    assert_eq!(status, 200);
    let query = json!({"website": blog, "from": "2020-01-01", "to": "2100-01-01", "metrics": ["events"]});
    stack.wait_count("events", &format!("website_id = '{blog}'"), 2, SOON).await;
    assert_eq!(stack.read("/v1/query", &query).await["rows"][0]["events"], 2);
    // Gone: it takes nothing more and answers no question.
    let (status, reply) = admin(M::DELETE, &format!("/v1/admin/websites/{blog}"), Some(ADMIN_KEY), None).await;
    assert_eq!((status, &reply["deleted"]), (200, &json!(blog)), "{reply}");
    let (status, reply) = stack.browser("/api/send", "203.0.113.210", CHROME_WIN, &view("blog.example.com")).await;
    assert_eq!((status, &reply["stage"]), (400, &json!("website")), "{reply}");
    let (status, _) = stack.post_key("/v1/query", &query).await;
    assert_eq!(status, 400);
    let (status, _) = admin(M::DELETE, &format!("/v1/admin/websites/{blog}"), Some(ADMIN_KEY), None).await;
    assert_eq!(status, 404);
    let (status, _) = admin(M::DELETE, "/v1/admin/websites/not-an-id", Some(ADMIN_KEY), None).await;
    assert_eq!(status, 400);

    // Keys: shown once, usable at once, and only their id is kept.
    let (status, reader) = admin(M::POST, "/v1/admin/keys", Some(ADMIN_KEY), Some(json!({"name": "dashboard"}))).await;
    assert_eq!(status, 200, "{reader}");
    let reader_key = reader["key"].as_str().expect("a key").to_string();
    assert!(reader_key.starts_with("ifk_") && reader_key.len() == 68, "{reader}");
    assert_eq!((&reader["name"], &reader["admin"], reader["id"].as_str().map(str::len)), (&json!("dashboard"), &json!(false), Some(12)));
    let (status, owner) = admin(M::POST, "/v1/admin/keys", Some(ADMIN_KEY), Some(json!({"name": "ops", "admin": true}))).await;
    assert_eq!(status, 200, "{owner}");
    let owner_key = owner["key"].as_str().expect("a key").to_string();
    let read = json!({"website": SITE, "from": "2020-01-01", "to": "2100-01-01", "metrics": ["events"]});
    let ask = |key: &str| stack.send(stack.http.post(stack.url("/v1/query")).bearer_auth(key).json(&read));
    assert_eq!(ask(&reader_key).await.0, 200);
    assert_eq!(admin(M::GET, "/v1/admin/keys", Some(&reader_key), None).await.0, 403, "a reader key reads, it does not administer");
    let (status, keys) = admin(M::GET, "/v1/admin/keys", Some(&owner_key), None).await;
    assert_eq!(status, 200, "{keys}");
    let listed = keys["keys"].as_array().expect("keys");
    assert_eq!(listed.len(), 2, "the keys of the config file are not listed: {keys}");
    assert!(!keys.to_string().contains(&reader_key[4..]) && !keys.to_string().contains(&owner_key[4..]), "a key is never shown again");
    assert!(listed.iter().any(|k| k["id"] == reader["id"] && k["name"] == "dashboard" && k["admin"] == 0), "{keys}");
    assert!(listed.iter().any(|k| k["id"] == owner["id"] && k["name"] == "ops" && k["admin"] == 1), "{keys}");
    // The key also lets a backend send.
    let (status, reply) = stack.send(stack.http.post(stack.url("/v1/events")).bearer_auth(&reader_key).json(&json!({"website": SITE, "events": [{"kind": "http_log", "url": "/api"}]}))).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(1)), "{reply}");
    // Revoked: it stops working at once.
    let id = reader["id"].as_str().expect("id");
    let (status, _) = admin(M::DELETE, &format!("/v1/admin/keys/{id}"), Some(&owner_key), None).await;
    assert_eq!(status, 200);
    assert_eq!(ask(&reader_key).await.0, 401);
    assert_eq!(ask(&owner_key).await.0, 200);
    assert_eq!(admin(M::DELETE, &format!("/v1/admin/keys/{id}"), Some(&owner_key), None).await.0, 404);
    assert_eq!(admin(M::DELETE, "/v1/admin/keys/short", Some(&owner_key), None).await.0, 400);
    let (_, keys) = admin(M::GET, "/v1/admin/keys", Some(ADMIN_KEY), None).await;
    assert_eq!(keys["keys"].as_array().map(Vec::len), Some(1), "{keys}");
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn what_the_admin_api_changed_is_there_after_a_restart_and_on_other_instances() {
    let mut stack = Stack::start().await;
    let (status, made) = stack.send(stack.http.post(stack.url("/v1/admin/websites")).bearer_auth(ADMIN_KEY).json(&json!({"name": "Docs"}))).await;
    assert_eq!(status, 200, "{made}");
    let (status, key) = stack.send(stack.http.post(stack.url("/v1/admin/keys")).bearer_auth(ADMIN_KEY).json(&json!({"name": "ci"}))).await;
    assert_eq!(status, 200, "{key}");
    assert_eq!(stack.stop().await, 0);
    stack.start_again().await;
    stack.wait_healthy().await;
    let docs = made["id"].as_str().expect("id");
    let (status, reply) = stack.browser("/api/send", "203.0.113.220", CHROME_WIN, &json!({"type": "event", "payload": {"website": docs, "url": "/"}})).await;
    assert_eq!(status, 200, "{reply}");
    let query = json!({"website": docs, "from": "2020-01-01", "to": "2100-01-01", "metrics": ["events"]});
    let (status, reply) = stack.send(stack.http.post(stack.url("/v1/query")).bearer_auth(key["key"].as_str().expect("key")).json(&query)).await;
    assert_eq!(status, 200, "{reply}");
}
