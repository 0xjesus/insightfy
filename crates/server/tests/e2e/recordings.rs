//! Session recordings: chunks in, the same events out, in order.

use crate::harness::{Opts, Stack, CHROME_WIN, GOOGLEBOT, SHOP, SITE};
use serde_json::{json, Value};
use std::{io::Write, time::Duration};

const SOON: Duration = Duration::from_secs(30);

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("a clock").as_millis() as i64
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).expect("gzip");
    encoder.finish().expect("gzip")
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_recording_is_played_back_as_it_was_sent() {
    let stack = Stack::start().await;
    let ip = "203.0.113.180";
    let (status, opened) = stack.browser("/v1/events", ip, CHROME_WIN, &json!({"website": SITE, "screen": "1920x1080", "events": [{"kind": "pageview", "url": "https://shop.example.com/pricing"}]})).await;
    assert_eq!(status, 200, "{opened}");
    let t = now_ms();
    // What rrweb produces: a meta event, a full snapshot, then what changed.
    // Whatever is inside an event is opaque to the server, odd characters included.
    let first = vec![
        json!({"type": 4, "timestamp": t, "data": {"href": "https://shop.example.com/pricing", "width": 1920, "height": 1080}}),
        json!({"type": 2, "timestamp": t + 5, "data": {"node": {"type": 0, "childNodes": [{"type": 2, "tagName": "html", "attributes": {"lang": "es"}, "childNodes": []}]}, "initialOffset": {"left": 0, "top": 0}}}),
        json!({"type": 3, "timestamp": t + 900, "data": {"source": 2, "type": 2, "id": 41, "x": 512.5, "y": 300}}),
    ];
    let second = vec![
        json!({"type": 3, "timestamp": t + 1500, "data": {"source": 5, "text": "Señor \"O'Brien\" <b>\u{1F600}</b> \\ \n", "id": 77}}),
        json!({"type": 3, "timestamp": t + 2600, "data": {"source": 3, "id": 1, "x": 0, "y": 840}}),
    ];
    let chunk = |events: &[Value], url: &str| json!({"website": SITE, "hostname": "shop.example.com", "url": url, "visit_token": opened["visit_token"], "events": events});
    let (status, reply) = stack.browser("/v1/replay", ip, CHROME_WIN, &chunk(&first, "https://shop.example.com/pricing")).await;
    assert_eq!((status, reply["stored"].as_u64(), &reply["visit"]), (200, Some(3), &opened["visit"]), "{reply}");
    // The second chunk compressed, as the recorder sends it when the browser can.
    let compressed = gzip(chunk(&second, "https://shop.example.com/signup").to_string().as_bytes());
    let request = stack.http.post(stack.url("/v1/replay")).header("user-agent", CHROME_WIN).header("x-forwarded-for", ip).header("content-type", "text/plain").body(compressed);
    let (status, reply) = stack.send(request).await;
    assert_eq!((status, reply["stored"].as_u64(), &reply["visit"]), (200, Some(2), &opened["visit"]), "{reply}");

    stack.wait_count("replay_chunks", "1", 2, SOON).await;
    stack.wait_count("events", "1", 1, SOON).await;
    let scope = json!({"website": SITE, "from": "2020-01-01", "to": "2100-01-01"});
    let list = stack.read("/v1/reports/replays", &scope).await;
    assert_eq!(list["rows"].as_array().map(Vec::len), Some(1), "{list}");
    let recording = &list["rows"][0];
    assert_eq!(recording["visit"], opened["visit"]);
    assert_eq!((recording["events"].as_u64(), recording["playable"].as_u64(), recording["pageviews"].as_u64()), (Some(5), Some(1), Some(1)), "{recording}");
    // 2.6 s of recording, counted in whole seconds crossed.
    assert!(matches!(recording["seconds"].as_u64(), Some(2 | 3)), "{recording}");
    assert_eq!((&recording["browser"], &recording["os"], &recording["device"], &recording["pages"]), (&json!("chrome"), &json!("Windows"), &json!("desktop"), &json!(["/pricing"])), "{recording}");

    let mut ask = scope.clone();
    ask["visit"] = opened["visit"].clone();
    let played = stack.read("/v1/reports/replay", &ask).await;
    assert_eq!((played["chunks"].as_u64(), played["playable"].as_bool(), &played["visit"]), (Some(2), Some(true), &opened["visit"]));
    let sent: Vec<Value> = first.iter().chain(second.iter()).cloned().collect();
    assert_eq!(played["events"], json!(sent), "every event, in order, unchanged");

    // A recording that never got its full snapshot is listed as not playable.
    let (status, other) = stack.browser("/v1/replay", "203.0.113.181", CHROME_WIN, &json!({"website": SITE, "url": "/blog", "events": [{"type": 3, "timestamp": t, "data": {}}]})).await;
    assert_eq!(status, 200, "{other}");
    stack.wait_count("replay_chunks", "1", 3, SOON).await;
    let list = stack.read("/v1/reports/replays", &scope).await;
    let partial = list["rows"].as_array().expect("rows").iter().find(|r| r["visit"] == other["visit"]).expect("the second recording");
    assert_eq!((partial["playable"].as_u64(), &partial["pages"]), (Some(0), &json!(["/blog"])), "{partial}");
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_chunk_that_cannot_be_played_is_refused() {
    let stack = Stack::start().await;
    let t = now_ms();
    let event = json!({"type": 3, "timestamp": t, "data": {}});
    let send = |agent: &'static str, body: Value| {
        let stack = &stack;
        async move { stack.browser("/v1/replay", "203.0.113.190", agent, &body).await }
    };
    for (body, status, reason) in [
        (json!({"website": SITE, "events": []}), 400, "between 1 and 5000"),
        (json!({"website": SITE, "events": [{"timestamp": t}]}), 400, "numeric type and timestamp"),
        (json!({"website": SITE, "events": [{"type": "x", "timestamp": t}]}), 400, "numeric type and timestamp"),
        (json!({"website": SITE, "events": [{"type": 3, "timestamp": t - 8 * 86_400_000}]}), 400, "out of range"),
        (json!({"website": "nope", "events": [event]}), 400, "not a valid id"),
        (json!({"website": "99999999-9999-4999-8999-999999999999", "events": [event]}), 400, "unknown website"),
        (json!({"website": SITE, "anonymous_id": "x", "events": [event]}), 400, "anonymous_id"),
        (json!({"website": SHOP, "hostname": "evil.example", "events": [event]}), 403, "not a domain"),
        (json!({"events": [event]}), 400, "website"),
    ] {
        let (got, reply) = send(CHROME_WIN, body.clone()).await;
        assert_eq!(got, status, "{body}: {reply}");
        assert!(reply["error"].as_str().unwrap_or("").contains(reason), "{body}: {reply}");
    }
    // Bytes that start like gzip and are not; and a small body that expands past the limit.
    let request = |body: Vec<u8>| stack.http.post(stack.url("/v1/replay")).header("user-agent", CHROME_WIN).body(body);
    let (status, reply) = stack.send(request(vec![0x1f, 0x8b, 1, 2, 3, 4])).await;
    assert_eq!(status, 400, "{reply}");
    let bomb = gzip(&vec![b' '; 40 * 1024 * 1024]);
    assert!(bomb.len() < 1024 * 1024);
    let (status, reply) = stack.send(request(bomb)).await;
    assert_eq!(status, 400, "{reply}");
    assert!(reply["error"].as_str().unwrap_or("").contains("32 MB"), "{reply}");
    // A body over 8 MB is not read: the server answers 413, or has already
    // hung up by the time the client finishes sending.
    // (On a connection of its own: the server closes it.)
    let oversized = reqwest::Client::new().post(stack.url("/v1/replay")).header("user-agent", CHROME_WIN).body(vec![b'x'; 9 * 1024 * 1024]);
    match oversized.send().await {
        Ok(reply) => assert_eq!(reply.status().as_u16(), 413),
        Err(e) => assert!(e.is_request() || e.is_body() || e.is_connect(), "{e}"),
    }
    // A bot is not recorded, and is not told off either.
    let (status, reply) = send(GOOGLEBOT, json!({"website": SITE, "events": [event]})).await;
    assert_eq!((status, &reply), (200, &json!({"skipped": true})));
    // The largest chunk allowed is taken.
    let most: Vec<Value> = (0..5000).map(|i| json!({"type": 3, "timestamp": t + i})).collect();
    let (status, reply) = send(CHROME_WIN, json!({"website": SITE, "events": most})).await;
    assert_eq!((status, reply["stored"].as_u64()), (200, Some(5000)), "{reply}");
    let more: Vec<Value> = (0..5001).map(|i| json!({"type": 3, "timestamp": t + i})).collect();
    let (status, _) = send(CHROME_WIN, json!({"website": SITE, "events": more})).await;
    assert_eq!(status, 400);

    stack.wait_count("replay_chunks", "1", 1, SOON).await;
    assert_eq!(stack.row("SELECT events, has_snapshot FROM {db}.replay_chunks").await, json!({"events": 5000, "has_snapshot": 0}));
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_browser_that_is_not_a_person_is_labelled_and_never_recorded() {
    // 192.0.2.0/24 plays a cloud provider's range.
    let ranges = std::env::temp_dir().join(format!("insightfy-e2e-dc-{}.txt", std::process::id()));
    std::fs::write(&ranges, "# test\n192.0.2.0/24 testcloud\n").expect("range list");
    let stack = Stack::start_with(Opts { ingest: format!("datacenters = \"{}\"", ranges.display()), ..Opts::default() }).await;
    let t = now_ms();
    let snapshot = |t: i64| vec![
        json!({"type": 4, "timestamp": t, "data": {"href": "https://shop.example.com/", "width": 1920, "height": 1080}}),
        json!({"type": 2, "timestamp": t + 5, "data": {"node": {"type": 0, "childNodes": []}, "initialOffset": {"left": 0, "top": 0}}}),
        json!({"type": 3, "timestamp": t + 50, "data": {"source": 1, "positions": [{"x": 3, "y": 4, "id": 1, "timeOffset": 0}]}}),
    ];
    let page = |screen: &str, extra: Value| {
        let mut b = json!({"website": SITE, "screen": screen, "events": [{"kind": "pageview", "url": "https://shop.example.com/"}]});
        b.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        b
    };

    // An ordinary Chrome, from a cloud address: suspicious, and its recording is refused.
    let (status, cloud) = stack.browser("/v1/events", "192.0.2.10", CHROME_WIN, &page("1920x1080", json!({"g": 1}))).await;
    assert_eq!(status, 200, "{cloud}");
    let (status, reply) = stack.browser("/v1/replay", "192.0.2.10", CHROME_WIN, &json!({"website": SITE, "url": "/", "visit_token": cloud["visit_token"], "events": snapshot(t)})).await;
    assert_eq!((status, &reply), (200, &json!({"skipped": true})));
    // An automated browser that says so.
    let (status, reply) = stack.browser("/v1/events", "198.51.100.20", CHROME_WIN, &page("1920x1080", json!({"wd": 1}))).await;
    assert_eq!(status, 200, "{reply}");
    let (status, reply) = stack.browser("/v1/replay", "198.51.100.20", CHROME_WIN, &json!({"website": SITE, "url": "/", "wd": 1, "events": snapshot(t)})).await;
    assert_eq!((status, &reply), (200, &json!({"skipped": true})));
    // A screen no device has. Its recording arrives, but the visit is not a person's.
    let (status, odd) = stack.browser("/v1/events", "198.51.100.21", CHROME_WIN, &page("2000x2000", json!({"g": 1}))).await;
    assert_eq!(status, 200, "{odd}");
    let (status, reply) = stack.browser("/v1/replay", "198.51.100.21", CHROME_WIN, &json!({"website": SITE, "url": "/", "visit_token": odd["visit_token"], "events": snapshot(t)})).await;
    assert_eq!(status, 200, "{reply}");
    // A person: home address, real screen, a gesture.
    let (status, person) = stack.browser("/v1/events", "198.51.100.30", CHROME_WIN, &page("1920x1080", json!({"g": 1}))).await;
    assert_eq!(status, 200, "{person}");
    let (status, reply) = stack.browser("/v1/replay", "198.51.100.30", CHROME_WIN, &json!({"website": SITE, "url": "/", "visit_token": person["visit_token"], "events": snapshot(t)})).await;
    assert_eq!((status, reply["stored"].as_u64()), (200, Some(3)), "{reply}");

    stack.wait_count("events", "1", 4, SOON).await;
    stack.wait_count("replay_chunks", "1", 2, SOON).await;
    assert_eq!(
        stack.row("SELECT groupArray(r) AS reasons FROM (SELECT bot_reason AS r FROM {db}.events WHERE traffic_type = 'suspicious' ORDER BY r)").await,
        json!({"reasons": ["datacenter:testcloud", "headless_screen", "webdriver"]})
    );
    assert_eq!(stack.count("events", "traffic_type = 'human' AND gesture = 1").await, 1);
    assert_eq!(stack.metric("insightfy_replay_bot_skipped_total").await, 2);
    // Reports count the person only; the recordings list shows only the person.
    let scope = json!({"website": SITE, "from": "2020-01-01", "to": "2100-01-01"});
    let mut q = scope.clone();
    q["metrics"] = json!(["visits"]);
    assert_eq!(stack.read("/v1/query", &q).await["rows"][0]["visits"], 1);
    let list = stack.read("/v1/reports/replays", &scope).await;
    let visits: Vec<&Value> = list["rows"].as_array().expect("rows").iter().map(|r| &r["visit"]).collect();
    assert_eq!(visits, vec![&person["visit"]], "{list}");
    let _ = std::fs::remove_file(&ranges);
}
