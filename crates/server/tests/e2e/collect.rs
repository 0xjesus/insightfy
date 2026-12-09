//! Collection: what each endpoint accepts, what it stores for it, and what
//! it refuses and why.

use crate::harness::{Opts, Stack, API_KEY, CHROME_ANDROID, CHROME_WIN, FIREFOX_LINUX, GOOGLEBOT, SAFARI_IOS, SHOP, SITE};
use serde_json::{json, Value};
use std::time::Duration;

const SOON: Duration = Duration::from_secs(30);

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("a clock").as_millis() as i64
}

/// A page view in the `{type, payload}` protocol.
fn view(website: &str, url: &str) -> Value {
    json!({"type": "event", "payload": {"website": website, "url": url, "screen": "1920x1080", "language": "en-US", "title": "A page"}})
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_page_view_is_stored_with_everything_derived_from_it() {
    let stack = Stack::start().await;
    let body = json!({"type": "event", "payload": {
        "website": SITE, "hostname": "www.Shop.example.com", "screen": "1920x1080", "language": "es-MX", "title": "Pricing",
        "url": "https://www.shop.example.com/pricing?utm_source=google&utm_medium=cpc&utm_campaign=fall&utm_content=hero&utm_term=boots&gclid=Cj0abc#plans",
        "referrer": "https://www.google.com/search?q=boots",
    }});
    let request = stack
        .http
        .post(stack.url("/api/send"))
        .header("user-agent", CHROME_WIN)
        .header("x-forwarded-for", "203.0.113.7, 10.0.0.1")
        .header("cf-ipcountry", "MX")
        .header("cf-region-code", "PUE")
        .header("cf-ipcity", "Puebla")
        .json(&body);
    let (status, reply) = stack.send(request).await;
    assert_eq!(status, 200, "{reply}");
    assert!(reply["cache"].as_str().is_some_and(|t| !t.is_empty()), "{reply}");

    stack.wait_count("events", "1", 1, SOON).await;
    let row = stack
        .row("SELECT toString(visitor_id) AS visitor, toString(visit_id) AS visit, kind, name, source, hostname, path, query, fragment, title, \
              referrer_domain, referrer_path, utm_source, utm_medium, utm_campaign, utm_content, utm_term, click_id_type, click_id, browser, os, device, \
              screen, language, country, region, city, traffic_type, bot_reason, distinct_id, \
              abs(dateDiff('second', ts, now())) < 30 AS recent, ts = received_at AS on_arrival FROM {db}.events")
        .await;
    let expected = json!({
        "visitor": reply["sessionId"], "visit": reply["visitId"], "kind": "pageview", "name": "", "source": "browser",
        "hostname": "www.shop.example.com", "path": "/pricing",
        "query": "utm_source=google&utm_medium=cpc&utm_campaign=fall&utm_content=hero&utm_term=boots&gclid=Cj0abc", "fragment": "plans",
        "title": "Pricing", "referrer_domain": "google.com", "referrer_path": "/search",
        "utm_source": "google", "utm_medium": "cpc", "utm_campaign": "fall", "utm_content": "hero", "utm_term": "boots",
        "click_id_type": "gclid", "click_id": "Cj0abc", "browser": "chrome", "os": "Windows", "device": "desktop",
        "screen": "1920x1080", "language": "es-MX", "country": "MX", "region": "PUE", "city": "Puebla",
        "traffic_type": "human", "bot_reason": "", "distinct_id": "", "recent": 1, "on_arrival": 1,
    });
    assert_eq!(row, expected);
    // The rollup that most reports read was fed by the same insert.
    let rolled = stack.row("SELECT sum(events) AS events FROM {db}.events_hourly WHERE kind = 'pageview' AND path = '/pricing'").await;
    assert_eq!(rolled["events"], 1);
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn each_type_of_the_send_protocol_is_stored_as_its_kind() {
    let stack = Stack::start().await;
    let ip = "203.0.113.20";
    let send = |body: Value| {
        let stack = &stack;
        async move {
            let (status, reply) = stack.browser("/api/send", ip, FIREFOX_LINUX, &body).await;
            assert_eq!(status, 200, "{body}: {reply}");
            reply
        }
    };
    let base = |extra: Value| {
        let mut payload = json!({"website": SITE, "url": "https://shop.example.com/checkout", "screen": "1366x768"});
        for (k, v) in extra.as_object().expect("an object") {
            payload[k] = v.clone();
        }
        payload
    };
    let first = send(json!({"type": "event", "payload": base(json!({}))})).await;
    send(json!({"type": "event", "payload": base(json!({"name": "purchase", "tag": "checkout", "data": {
        "plan": "pro", "seats": 3, "gift": true, "none": null, "cart": {"items": 2, "coupon": {"code": "FALL10"}}, "skus": ["a", 1],
        "revenue": 1299.5, "currency": "mxn",
    }}))}))
    .await;
    send(json!({"type": "identify", "payload": base(json!({"id": "user-77", "data": {"plan": "pro"}}))})).await;
    send(json!({"type": "performance", "payload": base(json!({"lcp": 2100.5, "inp": 180, "cls": 0.07, "fcp": 900, "ttfb": 120}))})).await;
    send(json!({"type": "error", "payload": base(json!({"name": "TypeError", "message": "cart is undefined", "stack": "at checkout.js:42:7", "handled": true,
        "release": "1.4.2", "environment": "production", "tags": {"feature": "cart"}, "timestamp": now_ms() - 5000}))}))
    .await;

    stack.wait_count("events", "1", 5, SOON).await;
    let kinds = stack.sql("SELECT kind, count() AS n FROM {db}.events GROUP BY kind ORDER BY kind").await;
    assert_eq!(json!(kinds), json!([{"kind": "custom", "n": 1}, {"kind": "error", "n": 1}, {"kind": "identify", "n": 1}, {"kind": "pageview", "n": 1}, {"kind": "vitals", "n": 1}]));
    // One person, one visit, on a laptop.
    let who = stack.row("SELECT uniqExact(visitor_id) AS visitors, uniqExact(visit_id) AS visits, any(toString(visitor_id)) AS visitor, groupUniqArray(device) AS devices, groupUniqArray(browser) AS browsers, groupUniqArray(os) AS systems FROM {db}.events").await;
    assert_eq!(who, json!({"visitors": 1, "visits": 1, "visitor": first["sessionId"], "devices": ["laptop"], "browsers": ["firefox"], "systems": ["Linux"]}));

    let custom = stack.row("SELECT name, tag, revenue, currency, props_s, props_n FROM {db}.events WHERE kind = 'custom'").await;
    assert_eq!(custom["name"], "purchase");
    assert_eq!(custom["tag"], "checkout");
    assert_eq!(custom["revenue"].as_f64(), Some(1299.5));
    assert_eq!(custom["currency"], "MXN");
    assert_eq!(custom["props_s"]["plan"], "pro");
    assert_eq!(custom["props_s"]["cart.coupon.code"], "FALL10");
    assert_eq!(custom["props_s"]["skus"], "[\"a\",1]");
    assert_eq!(custom["props_n"]["seats"].as_f64(), Some(3.0));
    assert_eq!(custom["props_n"]["cart.items"].as_f64(), Some(2.0));
    assert_eq!(custom["props_s"]["gift"], "true");
    assert!(custom["props_s"].get("none").is_none() && custom["props_n"].get("none").is_none(), "a null is no property: {custom}");

    let vitals = stack.row("SELECT lcp, inp, cls, fcp, ttfb FROM {db}.events WHERE kind = 'vitals'").await;
    assert_eq!((vitals["lcp"].as_f64(), vitals["inp"].as_f64(), vitals["fcp"].as_f64(), vitals["ttfb"].as_f64()), (Some(2100.5), Some(180.0), Some(900.0), Some(120.0)), "{vitals}");
    assert!((vitals["cls"].as_f64().expect("cls") - 0.07).abs() < 1e-6, "{vitals}");

    let error = stack.row("SELECT name, props_s, abs(dateDiff('second', ts, now()) - 5) <= 3 AS five_seconds_ago FROM {db}.events WHERE kind = 'error'").await;
    assert_eq!(error["name"], "TypeError");
    assert_eq!(error["props_s"]["message"], "cart is undefined");
    assert_eq!(error["props_s"]["stack"], "at checkout.js:42:7");
    assert_eq!(error["props_s"]["release"], "1.4.2");
    assert_eq!(error["props_s"]["environment"], "production");
    assert_eq!(error["props_s"]["feature"], "cart");
    assert_eq!(error["five_seconds_ago"], 1, "an error's timestamp is in milliseconds");

    // The identify ties the visitor to the person, once.
    let identified = stack.row("SELECT distinct_id FROM {db}.events WHERE kind = 'identify'").await;
    assert_eq!(identified["distinct_id"], "user-77");
    stack.wait_count("identity_links", "1", 1, SOON).await;
    let link = stack.row("SELECT toString(visitor_id) AS visitor, distinct_id FROM {db}.identity_links").await;
    assert_eq!(link, json!({"visitor": first["sessionId"], "distinct_id": "user-77"}));
    // The link is written once, however often the person is named again.
    send(json!({"type": "event", "payload": base(json!({"url": "https://shop.example.com/thanks", "id": "user-77"}))})).await;
    send(json!({"type": "event", "payload": base(json!({"url": "https://shop.example.com/thanks", "name": "revenue as text", "data": {"revenue": "12.50", "currency": "usd"}}))})).await;
    send(json!({"type": "event", "payload": base(json!({"url": "https://shop.example.com/thanks", "name": "revenue without currency", "data": {"revenue": 5}}))})).await;
    stack.wait_count("events", "path = '/thanks'", 3, SOON).await;
    assert_eq!(stack.count("events", "path = '/thanks' AND distinct_id = 'user-77'").await, 1);
    assert_eq!(stack.count("identity_links", "1").await, 1);
    let money = stack.sql("SELECT name, revenue, currency FROM {db}.events WHERE path = '/thanks' AND kind = 'custom' ORDER BY name").await;
    assert_eq!(json!(money), json!([{"name": "revenue as text", "revenue": 12.5, "currency": "USD"}, {"name": "revenue without currency", "revenue": null, "currency": ""}]));
    // What reports call people follows the link, not the column.
    let people = stack.read("/v1/query", &json!({"website": SITE, "from": "2020-01-01", "to": "2100-01-01", "metrics": ["people", "visitors"]})).await;
    assert_eq!((people["rows"][0]["people"].as_u64(), people["rows"][0]["visitors"].as_u64()), (Some(1), Some(1)), "{people}");
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn what_is_refused_is_kept_with_its_reason() {
    let stack = Stack::start().await;
    let wide: serde_json::Map<String, Value> = (0..201).map(|i| (format!("k{i}"), json!(i))).collect();
    let mut deep = json!("bottom");
    for _ in 0..9 {
        deep = json!({"d": deep});
    }
    let cases: Vec<(&str, Value, u16, &str, &str)> = vec![
        ("/api/send", json!({"type": "nope", "payload": {"website": SITE}}), 400, "schema", "unknown type"),
        ("/api/send", json!({"type": "event", "payload": {}}), 400, "schema", "payload.website is required"),
        ("/api/send", json!({"type": "event", "payload": {"website": "not-an-id"}}), 400, "website", "not a valid id"),
        ("/api/send", json!({"type": "event", "payload": {"website": "99999999-9999-4999-8999-999999999999"}}), 400, "website", "unknown website"),
        ("/api/send", json!({"type": "identify", "payload": {"website": SITE}}), 400, "schema", "identify needs an id"),
        ("/api/send", json!({"type": "performance", "payload": {"website": SITE, "lcp": 61000}}), 400, "schema", "lcp"),
        ("/api/send", json!({"type": "performance", "payload": {"website": SITE, "cls": -1}}), 400, "schema", "cls"),
        ("/api/send", json!({"type": "event", "payload": {"website": SITE, "timestamp": 1000}}), 400, "schema", "out of range"),
        ("/api/send", json!({"type": "event", "payload": {"website": SITE, "timestamp": now_ms() / 1000 + 3 * 86_400}}), 400, "schema", "out of range"),
        ("/api/send", json!({"type": "event", "payload": {"website": SITE, "name": "wide", "data": wide}}), 400, "schema", ""),
        ("/api/send", json!({"type": "event", "payload": {"website": SITE, "name": "deep", "data": deep}}), 400, "schema", ""),
        ("/api/send", json!({"type": "event", "payload": {"website": SITE, "name": "sale", "data": {"revenue": 1e15, "currency": "MXN"}}}), 400, "schema", "revenue is out of range"),
        ("/api/send", json!({"type": "event", "payload": {"website": SITE, "anonymousId": "short"}}), 400, "schema", "anonymous_id must be"),
        ("/api/send", json!({"type": "event", "payload": {"website": SITE, "anonymousId": "has spaces in it"}}), 400, "schema", "anonymous_id must be"),
    ];
    for (i, (path, body, status, stage, reason)) in cases.iter().enumerate() {
        let (got, reply) = stack.browser(path, &format!("203.0.113.{}", 30 + i), CHROME_WIN, body).await;
        assert_eq!(got, *status, "{body}: {reply}");
        assert_eq!(reply["stage"], *stage, "{body}: {reply}");
        assert!(reply["error"].as_str().unwrap_or("").contains(reason), "{body}: {reply}");
    }
    // A body that is not JSON at all.
    let (status, reply) = stack.send(stack.http.post(stack.url("/api/send")).header("user-agent", CHROME_WIN).body("{\"type\": \"event\", ")).await;
    assert_eq!((status, &reply["stage"]), (400, &json!("parse")), "{reply}");
    let (status, reply) = stack.send(stack.http.post(stack.url("/v1/events")).header("user-agent", CHROME_WIN).body("[1, 2, 3]")).await;
    assert_eq!((status, &reply["stage"]), (400, &json!("parse")), "{reply}");

    let refused = cases.len() as u64 + 2;
    stack.wait_count("failed_events", "1", refused, SOON).await;
    assert_eq!(stack.count("events", "1").await, 0, "nothing refused was stored as an event");
    assert_eq!(stack.metric("insightfy_events_rejected_total").await, refused);
    assert_eq!(stack.metric("insightfy_events_accepted_total").await, 0);
    let kept = stack.row("SELECT endpoint, stage, reason, payload, website_id FROM {db}.failed_events WHERE reason LIKE '%unknown type%'").await;
    assert_eq!(kept["endpoint"], "/api/send");
    assert_eq!(kept["stage"], "schema");
    assert_eq!(kept["reason"], "unknown type `nope`");
    assert_eq!(serde_json::from_str::<Value>(kept["payload"].as_str().expect("payload")).expect("the payload as it arrived"), cases[0].1);
    let stages = stack.sql("SELECT stage, count() AS n FROM {db}.failed_events GROUP BY stage ORDER BY stage").await;
    assert_eq!(json!(stages), json!([{"stage": "parse", "n": 2}, {"stage": "schema", "n": 12}, {"stage": "website", "n": 2}]));
    // Text where a number belongs is not a reason to lose the event: it is stored without revenue.
    let (status, _) = stack.browser("/api/send", "203.0.113.59", CHROME_WIN, &json!({"type": "event", "payload": {"website": SITE, "name": "sale", "data": {"revenue": "a lot", "currency": "MXN"}}})).await;
    assert_eq!(status, 200);
    stack.wait_count("events", "name = 'sale' AND revenue IS NULL AND props_s['revenue'] = 'a lot'", 1, SOON).await;
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_site_takes_events_only_from_its_domains() {
    let stack = Stack::start().await;
    let from = |hostname: &'static str, origin: &'static str| {
        let stack = &stack;
        async move {
            let mut payload = json!({"website": SHOP, "title": hostname});
            if !hostname.is_empty() {
                payload["hostname"] = json!(hostname);
            }
            let mut request = stack.http.post(stack.url("/api/send")).header("user-agent", CHROME_WIN).header("x-forwarded-for", "203.0.113.60");
            if !origin.is_empty() {
                request = request.header("origin", origin);
            }
            stack.send(request.json(&json!({"type": "event", "payload": payload}))).await
        }
    };
    for (hostname, origin) in [("shop.example.com", ""), ("www.shop.example.com", ""), ("SHOP.example.com", ""), ("eu.shop.example.com", ""), ("", "https://shop.example.com"), ("", "")] {
        let (status, reply) = from(hostname, origin).await;
        assert_eq!(status, 200, "{hostname} {origin}: {reply}");
    }
    for (hostname, origin) in [("evil.example", ""), ("notshop.example.com", ""), ("example.com", ""), ("shop.example.com.evil.example", ""), ("", "https://evil.example")] {
        let (status, reply) = from(hostname, origin).await;
        assert_eq!(status, 403, "{hostname} {origin}: {reply}");
        assert_eq!(reply["stage"], "domain", "{reply}");
    }
    // The URL's host counts when there is no hostname field.
    let (status, _) = stack.browser("/api/send", "203.0.113.61", CHROME_WIN, &view(SHOP, "https://evil.example/landing")).await;
    assert_eq!(status, 403);
    // A backend with a key is trusted about where the event happened.
    let (status, reply) = stack.post_key("/v1/events", &json!({"website": SHOP, "hostname": "evil.example", "events": [{"kind": "pageview", "url": "/x"}]})).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(1)), "{reply}");
    // The site without a domain list takes any.
    let (status, _) = stack.browser("/api/send", "203.0.113.62", CHROME_WIN, &view(SITE, "https://anything.example/")).await;
    assert_eq!(status, 200);

    stack.wait_count("events", "1", 8, SOON).await;
    stack.wait_count("failed_events", "stage = 'domain'", 6, SOON).await;
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn bots_are_stored_with_a_label_or_dropped_when_asked_to() {
    let keeps = Stack::start().await;
    for (i, agent) in [GOOGLEBOT, "curl/8.5.0", "", "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/131.0.0.0 Safari/537.36", CHROME_WIN].iter().enumerate() {
        let (status, reply) = keeps.browser("/api/send", &format!("203.0.113.{}", 70 + i), agent, &view(SITE, "https://shop.example.com/")).await;
        assert_eq!(status, 200, "{agent}: {reply}");
        assert!(reply["sessionId"].is_string(), "{agent}: {reply}");
    }
    keeps.wait_count("events", "1", 5, SOON).await;
    assert_eq!(keeps.count("events", "traffic_type = 'human' AND bot_reason = ''").await, 1);
    assert_eq!(keeps.count("events", "traffic_type != 'human' AND bot_reason != ''").await, 4);
    assert_eq!(keeps.row("SELECT traffic_type, bot_reason FROM {db}.events WHERE bot_reason = 'googlebot'").await, json!({"traffic_type": "bot", "bot_reason": "googlebot"}));
    assert_eq!(keeps.metric("insightfy_events_bot_total").await, 4);
    assert_eq!(keeps.metric("insightfy_events_dropped_bot_total").await, 0);
    // Reports leave them out unless asked.
    let today = json!({"website": SITE, "from": "2020-01-01", "to": "2100-01-01", "metrics": ["events"]});
    assert_eq!(keeps.read("/v1/query", &today).await["rows"][0]["events"], 1);
    let mut all = today.clone();
    all["include_bots"] = json!(true);
    assert_eq!(keeps.read("/v1/query", &all).await["rows"][0]["events"], 5);

    let drops = Stack::start_with(Opts { ingest: "drop_bots = true".into(), ..Opts::default() }).await;
    let (status, reply) = drops.browser("/api/send", "203.0.113.80", GOOGLEBOT, &view(SITE, "https://shop.example.com/")).await;
    assert_eq!((status, &reply), (200, &json!({"skipped": true})));
    let (status, reply) = drops.browser("/v1/events", "203.0.113.80", GOOGLEBOT, &json!({"website": SITE, "events": [{"kind": "pageview", "url": "/"}, {"kind": "click", "url": "/"}]})).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(0)), "{reply}");
    let (status, _) = drops.browser("/api/send", "203.0.113.81", CHROME_WIN, &view(SITE, "https://shop.example.com/")).await;
    assert_eq!(status, 200);
    drops.wait_count("events", "1", 1, SOON).await;
    assert_eq!(drops.metric("insightfy_events_dropped_bot_total").await, 3);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(drops.count("events", "traffic_type != 'human'").await, 0);
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn do_not_track_is_honoured_when_configured() {
    let respects = Stack::start_with(Opts { ingest: "respect_dnt = true".into(), ..Opts::default() }).await;
    let with_dnt = |stack: &Stack, path: &str, body: Value| stack.http.post(stack.url(path)).header("user-agent", SAFARI_IOS).header("x-forwarded-for", "203.0.113.90").header("dnt", "1").json(&body);
    let (status, reply) = respects.send(with_dnt(&respects, "/api/send", view(SITE, "https://shop.example.com/"))).await;
    assert_eq!((status, &reply), (200, &json!({"skipped": true})));
    let (status, reply) = respects.send(with_dnt(&respects, "/v1/events", json!({"website": SITE, "events": [{"kind": "pageview", "url": "/"}]}))).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(0)), "{reply}");
    // Someone who did not send the header is counted, and so is what a backend reports.
    let (status, _) = respects.browser("/api/send", "203.0.113.91", SAFARI_IOS, &view(SITE, "https://shop.example.com/")).await;
    assert_eq!(status, 200);
    let (status, reply) = respects.send(with_dnt(&respects, "/v1/events", json!({"website": SITE, "events": [{"kind": "custom", "name": "order_paid"}]})).bearer_auth(API_KEY)).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(1)), "{reply}");
    respects.wait_count("events", "1", 2, SOON).await;

    let ignores = Stack::start().await;
    let (status, reply) = ignores.send(with_dnt(&ignores, "/api/send", view(SITE, "https://shop.example.com/"))).await;
    assert_eq!(status, 200);
    assert!(reply["sessionId"].is_string(), "{reply}");
    ignores.wait_count("events", "1", 1, SOON).await;
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn without_consent_there_is_no_person() {
    let stack = Stack::start().await;
    let batch = |anonymous: bool, events: Value| json!({"website": SITE, "anonymous": anonymous, "id": "user-9", "screen": "390x844", "events": events});
    let pageview = json!([{"kind": "pageview", "url": "https://shop.example.com/"}]);
    let visitor = |ip: &'static str, anonymous: bool| {
        let stack = &stack;
        let body = batch(anonymous, pageview.clone());
        async move {
            let (status, reply) = stack.browser("/v1/events", ip, CHROME_ANDROID, &body).await;
            assert_eq!(status, 200, "{reply}");
            reply["visitor"].as_str().expect("a visitor").to_string()
        }
    };
    // Counted without consent: the address is cut to its network.
    let a = visitor("203.0.113.5", true).await;
    assert_eq!(a, visitor("203.0.113.250", true).await, "two addresses of one network are one anonymous visitor");
    assert_ne!(a, visitor("198.51.100.5", true).await, "another network is another visitor");
    assert_eq!(visitor("2001:db8:aa:1::1", true).await, visitor("2001:db8:aa:ffff::2", true).await, "IPv6 is cut to /48");
    // With consent each address is its own visitor, and none of them is the anonymous one.
    let b = visitor("203.0.113.5", false).await;
    assert_ne!(b, visitor("203.0.113.250", false).await);
    assert_ne!(a, b);
    // An identify is dropped, not refused, and no id is stored.
    let (status, reply) = stack.browser("/v1/events", "203.0.113.5", CHROME_ANDROID, &batch(true, json!([{"kind": "identify"}, {"kind": "click", "url": "/"}]))).await;
    assert_eq!((status, reply["accepted"].as_u64(), &reply["rejected"]), (200, Some(1), &json!([])), "{reply}");

    stack.wait_count("events", "1", 8, SOON).await;
    assert_eq!(stack.count("events", "source = 'anonymous' AND distinct_id = ''").await, 6);
    assert_eq!(stack.count("events", "source = 'browser' AND distinct_id = 'user-9'").await, 2);
    assert_eq!(stack.count("events", "kind = 'identify'").await, 0);
    stack.wait_count("identity_links", "1", 2, SOON).await;
    assert_eq!(stack.count("identity_links", "distinct_id != 'user-9'").await, 0);
    // A backend with a key is never anonymous.
    let (status, reply) = stack.post_key("/v1/events", &batch(true, pageview.clone())).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(1)), "{reply}");
    stack.wait_count("events", "source = 'server' AND distinct_id = 'user-9'", 1, SOON).await;
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn an_installation_is_one_visitor_wherever_it_connects_from() {
    let stack = Stack::start().await;
    let from = |ip: &'static str, agent: &'static str, website: &'static str, installation: &'static str| {
        let stack = &stack;
        async move {
            let (status, reply) = stack.browser("/v1/events", ip, agent, &json!({"website": website, "anonymous_id": installation, "events": [{"kind": "pageview", "url": "/home"}]})).await;
            assert_eq!(status, 200, "{reply}");
            reply["visitor"].as_str().expect("a visitor").to_string()
        }
    };
    let home = from("203.0.113.100", CHROME_ANDROID, SITE, "install-0001-abcd").await;
    assert_eq!(home, from("198.51.100.7", SAFARI_IOS, SITE, "install-0001-abcd").await, "the id decides, not the address or the browser");
    assert_ne!(home, from("203.0.113.100", CHROME_ANDROID, SITE, "install-0002-abcd").await);
    assert_ne!(home, from("203.0.113.100", CHROME_ANDROID, SHOP, "install-0001-abcd").await, "one site cannot follow a visitor into another");
    // The same id through the other protocol is the same visitor.
    let (status, reply) = stack.browser("/api/send", "192.0.2.9", FIREFOX_LINUX, &json!({"type": "event", "payload": {"website": SITE, "anonymousId": "install-0001-abcd", "url": "/home"}})).await;
    assert_eq!((status, reply["sessionId"].as_str()), (200, Some(home.as_str())), "{reply}");
    // An id that is not one is refused inside the batch.
    let (status, reply) = stack.browser("/v1/events", "192.0.2.9", FIREFOX_LINUX, &json!({"website": SITE, "anonymous_id": "x", "events": [{"kind": "pageview", "url": "/"}]})).await;
    assert_eq!((status, reply["accepted"].as_u64(), reply["rejected"][0]["stage"].as_str()), (200, Some(0), Some("schema")), "{reply}");
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_visit_continues_until_it_times_out() {
    let stack = Stack::start_with(Opts { ingest: "visit_timeout_secs = 2".into(), ..Opts::default() }).await;
    let step = |url: &'static str| {
        let stack = &stack;
        async move {
            let (status, reply) = stack.browser("/api/send", "203.0.113.110", CHROME_WIN, &view(SITE, url)).await;
            assert_eq!(status, 200, "{reply}");
            (reply["sessionId"].as_str().expect("visitor").to_string(), reply["visitId"].as_str().expect("visit").to_string())
        }
    };
    let (visitor, visit) = step("https://shop.example.com/").await;
    assert_eq!(step("https://shop.example.com/pricing").await, (visitor.clone(), visit.clone()));
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(step("https://shop.example.com/signup").await, (visitor.clone(), visit.clone()), "activity keeps the visit open");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(step("https://shop.example.com/checkout").await, (visitor.clone(), visit.clone()), "the timeout counts from the last event");
    tokio::time::sleep(Duration::from_millis(2600)).await;
    let (later_visitor, later_visit) = step("https://shop.example.com/").await;
    assert_eq!(later_visitor, visitor, "the same person");
    assert_ne!(later_visit, visit, "on a new visit");
    // Someone else at the same moment has their own.
    let (status, other) = stack.browser("/api/send", "203.0.113.111", CHROME_WIN, &view(SITE, "https://shop.example.com/")).await;
    assert_eq!(status, 200);
    assert_ne!(other["sessionId"], json!(visitor));
    assert_ne!(other["visitId"], json!(later_visit));
    stack.wait_count("events", "1", 6, SOON).await;
    let visits = stack.row("SELECT uniqExact(visit_id) AS visits, uniqExact(visitor_id) AS visitors FROM {db}.events").await;
    assert_eq!(visits, json!({"visits": 3, "visitors": 2}));
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn one_address_cannot_flood_the_endpoint() {
    let stack = Stack::start_with(Opts { ingest: "rate_limit_per_minute = 5".into(), ..Opts::default() }).await;
    let body = view(SITE, "https://shop.example.com/");
    for n in 1..=5 {
        let (status, reply) = stack.browser("/api/send", "203.0.113.120", CHROME_WIN, &body).await;
        assert_eq!(status, 200, "request {n}: {reply}");
    }
    let limited = stack.raw(stack.http.post(stack.url("/api/send")).header("user-agent", CHROME_WIN).header("x-forwarded-for", "203.0.113.120").json(&body)).await;
    assert_eq!(limited.status().as_u16(), 429);
    assert_eq!(limited.headers().get("retry-after").and_then(|v| v.to_str().ok()), Some("30"));
    // A batch counts by its events, and is refused whole.
    let six: Vec<Value> = (0..6).map(|_| json!({"kind": "click", "url": "/"})).collect();
    let (status, _) = stack.browser("/v1/events", "203.0.113.121", CHROME_WIN, &json!({"website": SITE, "events": six})).await;
    assert_eq!(status, 429);
    let (status, _) = stack.browser("/api/batch", "203.0.113.122", CHROME_WIN, &json!([body, body, body, body, body, body])).await;
    assert_eq!(status, 429);
    // Another address is not affected, and neither is a backend with a key.
    let (status, _) = stack.browser("/api/send", "203.0.113.123", CHROME_WIN, &body).await;
    assert_eq!(status, 200);
    for _ in 0..3 {
        let (status, reply) = stack.send(stack.http.post(stack.url("/v1/events")).bearer_auth(API_KEY).header("x-forwarded-for", "203.0.113.120").json(&json!({"website": SITE, "events": six}))).await;
        assert_eq!((status, reply["accepted"].as_u64()), (200, Some(6)), "{reply}");
    }
    assert_eq!(stack.metric("insightfy_rate_limited_total").await, 3);
    stack.wait_count("events", "1", 5 + 1 + 18, SOON).await;
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_batch_is_checked_event_by_event_and_bounded() {
    let stack = Stack::start().await;
    // The native endpoint: the good ones are stored, the bad ones named.
    let request = stack.http.post(stack.url("/v1/events")).header("user-agent", CHROME_WIN).header("x-forwarded-for", "203.0.113.130").header("content-type", "application/json").body(
        format!(r##"{{"website": "{SITE}", "screen": "1920x1080", "language": "en-US", "events": [
            {{"kind": "pageview", "url": "https://shop.example.com/a"}},
            {{"kind": "teleport", "url": "/"}},
            {{"kind": "click", "url": "/a", "el": {{"tag": "button", "text": "Buy", "selector": "#buy", "x": 10, "y": 20, "w": 1920, "h": 3000}}}},
            "not an event",
            {{"kind": "custom"}},
            {{"kind": "engagement", "url": "/a", "active_ms": 4200, "scroll_pct": 250}},
            {{"kind": "http_log", "url": "/api/orders"}},
            {{"kind": "pageview", "url": "/override", "screen": "390x844", "language": "fr-FR", "hostname": "m.shop.example.com"}}
        ]}}"##),
    );
    let (status, reply) = stack.send(request).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["accepted"], 4, "{reply}");
    let rejected: Vec<(u64, &str)> = reply["rejected"].as_array().expect("rejected").iter().map(|r| (r["index"].as_u64().unwrap_or(99), r["stage"].as_str().unwrap_or(""))).collect();
    assert_eq!(rejected, [(1, "schema"), (3, "parse"), (4, "schema"), (6, "auth")], "{reply}");
    assert!(reply["visit_token"].is_string() && reply["visitor"].is_string() && reply["visit"].is_string(), "{reply}");
    stack.wait_count("events", "1", 4, SOON).await;
    stack.wait_count("failed_events", "endpoint = '/v1/events'", 4, SOON).await;
    let click = stack.row("SELECT el_tag, el_text, el_selector, click_x, click_y, view_w, view_h, screen, language FROM {db}.events WHERE kind = 'click'").await;
    assert_eq!(click, json!({"el_tag": "button", "el_text": "Buy", "el_selector": "#buy", "click_x": 10, "click_y": 20, "view_w": 1920, "view_h": 3000, "screen": "1920x1080", "language": "en-US"}));
    let engagement = stack.row("SELECT active_ms, scroll_pct FROM {db}.events WHERE kind = 'engagement'").await;
    assert_eq!(engagement, json!({"active_ms": 4200, "scroll_pct": 100}), "a scroll past 100% is 100%");
    let own = stack.row("SELECT screen, language, hostname, device FROM {db}.events WHERE path = '/override'").await;
    assert_eq!(own, json!({"screen": "390x844", "language": "fr-FR", "hostname": "m.shop.example.com", "device": "mobile"}), "an event's own fields win over the batch's");

    // The same through the {type, payload} array.
    let (status, reply) = stack.browser("/api/batch", "203.0.113.131", CHROME_WIN, &json!([
        view(SITE, "https://shop.example.com/b"),
        {"type": "nope", "payload": {"website": SITE}},
        {"type": "event", "payload": {"website": SITE, "name": "signup", "url": "/b"}},
        7,
    ])).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!((reply["size"].as_u64(), reply["processed"].as_u64(), reply["errors"].as_u64()), (Some(4), Some(2), Some(2)), "{reply}");
    assert_eq!(reply["details"][0]["index"], 1);
    assert_eq!(reply["details"][1]["index"], 3);
    assert!(reply["cache"].is_string(), "{reply}");
    stack.wait_count("events", "path = '/b'", 2, SOON).await;

    // Bounds: events per request, and bytes per request.
    let many: Vec<Value> = (0..201).map(|_| json!({"kind": "click", "url": "/"})).collect();
    let (status, reply) = stack.post_key("/v1/events", &json!({"website": SITE, "events": many})).await;
    assert_eq!(status, 413, "{reply}");
    let (status, reply) = stack.post_key("/v1/events", &json!({"website": SITE, "events": many[..200]})).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(200)), "{reply}");
    let many: Vec<Value> = (0..501).map(|_| json!({"type": "event", "payload": {"website": SITE, "url": "/c"}})).collect();
    let (status, reply) = stack.send(stack.http.post(stack.url("/api/batch")).bearer_auth(API_KEY).json(&many)).await;
    assert_eq!(status, 413, "{reply}");
    let (status, reply) = stack.send(stack.http.post(stack.url("/api/batch")).bearer_auth(API_KEY).json(&many[..500])).await;
    assert_eq!((status, reply["processed"].as_u64()), (200, Some(500)), "{reply}");
    let heavy = json!({"website": SITE, "events": [{"kind": "custom", "name": "big", "props": {"blob": "x".repeat(600 * 1024)}}]});
    let (status, _) = stack.post_key("/v1/events", &heavy).await;
    assert_eq!(status, 413, "a body over 512 KB is not read");
    stack.wait_count("events", "1", 4 + 2 + 200 + 500, SOON).await;
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_device_clock_is_translated_and_a_backend_clock_is_trusted() {
    let stack = Stack::start().await;
    // A phone whose clock is two days behind sends what it queued a minute and ten seconds ago.
    let device_now = now_ms() - 2 * 86_400_000;
    let (status, reply) = stack.browser("/v1/events", "203.0.113.140", CHROME_ANDROID, &json!({"website": SITE, "sent_at": device_now, "events": [
        {"kind": "pageview", "url": "/queued", "ts": device_now - 70_000},
        {"kind": "click", "url": "/queued-later", "ts": device_now - 10_000},
        {"kind": "click", "url": "/too-old", "ts": device_now - 2 * 3_600_000},
        {"kind": "click", "url": "/from-the-future", "ts": device_now + 5_000},
    ]})).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(4)), "{reply}");
    // Without `sent_at` a browser's own timestamp is not believed.
    let (status, reply) = stack.browser("/v1/events", "203.0.113.141", CHROME_ANDROID, &json!({"website": SITE, "events": [{"kind": "pageview", "url": "/no-sent-at", "ts": 1_600_000_000_000i64}]})).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(1)), "{reply}");
    // A backend says when it happened, to the millisecond.
    let (status, reply) = stack.post_key("/v1/events", &json!({"website": SITE, "events": [
        {"kind": "custom", "name": "order_paid", "ts": 1_793_577_600_123i64},
        {"kind": "custom", "name": "from_2010", "ts": 1_262_304_000_000i64},
        {"kind": "custom", "name": "next_week", "ts": now_ms() + 7 * 86_400_000},
    ]})).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(1)), "{reply}");
    assert_eq!(reply["rejected"].as_array().map(Vec::len), Some(2), "{reply}");

    stack.wait_count("events", "1", 6, SOON).await;
    let ago = stack.sql("SELECT path, dateDiff('second', ts, received_at) AS seconds_before_arrival FROM {db}.events WHERE source = 'browser' ORDER BY path").await;
    let seconds = |path: &str| ago.iter().find(|r| r["path"] == path).map(|r| r["seconds_before_arrival"].as_i64().unwrap_or(-1)).unwrap_or(-2);
    assert_eq!((seconds("/queued"), seconds("/queued-later")), (70, 10), "{ago:?}");
    assert_eq!(seconds("/too-old"), 0, "more than an hour queued is not placed: it counts as now");
    assert_eq!(seconds("/from-the-future"), 0);
    assert_eq!(seconds("/no-sent-at"), 0);
    let exact = stack.row("SELECT toUnixTimestamp64Milli(ts) AS ms FROM {db}.events WHERE name = 'order_paid'").await;
    assert_eq!(exact["ms"], 1_793_577_600_123i64);
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_backend_speaks_for_its_visitor() {
    let stack = Stack::start().await;
    let (status, browser) = stack.browser("/api/send", "203.0.113.150", SAFARI_IOS, &view(SITE, "https://shop.example.com/cart")).await;
    assert_eq!(status, 200);
    // The shop's server reports the payment for the person at that address.
    let (status, reply) = stack.post_key("/v1/events", &json!({"website": SITE, "events": [
        {"kind": "custom", "name": "order_paid", "ip": "203.0.113.150", "user_agent": SAFARI_IOS, "props": {"revenue": 499, "currency": "MXN", "x": 120, "y": 480, "w": 390, "h": 844}},
        {"kind": "http_log", "name": "POST /api/orders", "url": "/api/orders", "props": {"status": 201, "ms": 34.5}},
    ]})).await;
    assert_eq!((status, reply["accepted"].as_u64()), (200, Some(2)), "{reply}");
    // Without a key, `ip` and `user_agent` in the body are not believed.
    let (status, reply) = stack.browser("/v1/events", "203.0.113.151", CHROME_WIN, &json!({"website": SITE, "events": [{"kind": "click", "url": "/", "ip": "203.0.113.150", "user_agent": SAFARI_IOS}]})).await;
    assert_eq!(status, 200);
    assert_ne!(reply["visitor"], browser["sessionId"], "{reply}");

    stack.wait_count("events", "1", 4, SOON).await;
    let paid = stack.row("SELECT toString(visitor_id) AS visitor, toString(visit_id) AS visit, source, browser, os, device, revenue, currency, click_x, click_y, view_w, view_h FROM {db}.events WHERE name = 'order_paid'").await;
    assert_eq!(paid, json!({"visitor": browser["sessionId"], "visit": browser["visitId"], "source": "server", "browser": "safari", "os": "iOS", "device": "mobile",
        "revenue": 499, "currency": "MXN", "click_x": 120, "click_y": 480, "view_w": 390, "view_h": 844}));
    let log = stack.row("SELECT kind, name, path, props_n FROM {db}.events WHERE kind = 'http_log'").await;
    assert_eq!((log["props_n"]["status"].as_f64(), log["props_n"]["ms"].as_f64()), (Some(201.0), Some(34.5)), "{log}");
    let spoofed = stack.row("SELECT browser, os FROM {db}.events WHERE kind = 'click'").await;
    assert_eq!(spoofed, json!({"browser": "chrome", "os": "Windows"}));
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn where_a_visitor_is_comes_from_the_proxy_headers() {
    let stack = Stack::start().await;
    let from = |ip: &'static str, headers: &'static [(&'static str, &'static str)]| {
        let stack = &stack;
        async move {
            let mut request = stack.http.post(stack.url("/api/send")).header("user-agent", CHROME_WIN).header("x-real-ip", ip);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let (status, reply) = stack.send(request.json(&view(SITE, &format!("https://shop.example.com/{ip}")))).await;
            assert_eq!(status, 200, "{reply}");
        }
    };
    from("203.0.113.160", &[("cf-ipcountry", "MX"), ("cf-region-code", "PUE"), ("cf-ipcity", "Puebla")]).await;
    from("203.0.113.161", &[("x-vercel-ip-country", "ES"), ("x-vercel-ip-country-region", "MD"), ("x-vercel-ip-city", "Madrid")]).await;
    from("203.0.113.162", &[("x-country-code", "AR"), ("x-region-code", "B"), ("x-city", "La Plata")]).await;
    from("203.0.113.163", &[("cf-ipcountry", "XX")]).await;
    stack.wait_count("events", "1", 4, SOON).await;
    let places = stack.sql("SELECT path, country, region, city FROM {db}.events ORDER BY path").await;
    assert_eq!(json!(places), json!([
        {"path": "/203.0.113.160", "country": "MX", "region": "PUE", "city": "Puebla"},
        {"path": "/203.0.113.161", "country": "ES", "region": "MD", "city": "Madrid"},
        {"path": "/203.0.113.162", "country": "AR", "region": "B", "city": "La Plata"},
        {"path": "/203.0.113.163", "country": "", "region": "", "city": ""},
    ]));
    assert_eq!(stack.row("SELECT uniqExact(visitor_id) AS visitors FROM {db}.events").await["visitors"], 4, "x-real-ip is the visitor's address");
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_browser_on_any_origin_may_send_and_only_send() {
    let stack = Stack::start().await;
    for path in ["/api/send", "/api/batch", "/v1/events", "/v1/replay"] {
        let preflight = stack
            .raw(stack.http.request(reqwest::Method::OPTIONS, stack.url(path)).header("origin", "https://shop.example.com").header("access-control-request-method", "POST").header("access-control-request-headers", "content-type,x-insightfy-cache"))
            .await;
        assert_eq!(preflight.status().as_u16(), 200, "{path}");
        let header = |name: &str| preflight.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
        assert_eq!(header("access-control-allow-origin"), "*", "{path}");
        assert!(header("access-control-allow-methods").contains("post"), "{path}");
        assert!(!header("access-control-allow-headers").is_empty(), "{path}");
    }
    let sent = stack.raw(stack.http.post(stack.url("/api/send")).header("origin", "https://shop.example.com").header("user-agent", CHROME_WIN).json(&view(SITE, "https://shop.example.com/"))).await;
    assert_eq!(sent.status().as_u16(), 200);
    assert_eq!(sent.headers().get("access-control-allow-origin").and_then(|v| v.to_str().ok()), Some("*"));
    // What `navigator.sendBeacon` sends: the same JSON, labelled as plain text.
    let beacon = stack.raw(stack.http.post(stack.url("/v1/events")).header("origin", "https://shop.example.com").header("user-agent", CHROME_WIN).header("content-type", "text/plain;charset=UTF-8").body(json!({"website": SITE, "events": [{"kind": "pageview", "url": "/beacon"}]}).to_string())).await;
    assert_eq!(beacon.status().as_u16(), 200);
    stack.wait_count("events", "1", 2, SOON).await;
    // Reading is for backends: no page on another origin is told it may.
    let read = stack.raw(stack.http.post(stack.url("/v1/query")).header("origin", "https://shop.example.com").bearer_auth(API_KEY).json(&json!({"website": SITE, "from": "2026-01-01", "to": "2026-01-02", "metrics": ["events"]}))).await;
    assert_eq!(read.status().as_u16(), 200);
    assert!(read.headers().get("access-control-allow-origin").is_none());
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn the_visit_token_of_the_send_protocol_travels_in_a_header() {
    // Two instances with the same secret, as behind a load balancer: the
    // second has never seen the visitor, the token tells it which visit this is.
    let first = Stack::start().await;
    let second = Stack::start().await;
    let (status, opened) = first.browser("/api/send", "203.0.113.170", CHROME_WIN, &view(SITE, "https://shop.example.com/")).await;
    assert_eq!(status, 200);
    let token = opened["cache"].as_str().expect("a token");
    let next = |header: Option<&'static str>, token: String| {
        let second = &second;
        async move {
            let mut request = second.http.post(second.url("/api/send")).header("user-agent", CHROME_WIN).header("x-forwarded-for", "203.0.113.170");
            if let Some(name) = header {
                request = request.header(name, token);
            }
            let (status, reply) = second.send(request.json(&view(SITE, "https://shop.example.com/pricing"))).await;
            assert_eq!(status, 200, "{reply}");
            reply
        }
    };
    let continued = next(Some("x-umami-cache"), token.to_string()).await;
    assert_eq!((&continued["sessionId"], &continued["visitId"]), (&opened["sessionId"], &opened["visitId"]));
    // A token that was tampered with opens a visit of its own instead.
    let third = Stack::start().await;
    let mut forged = token.to_string();
    forged.replace_range(forged.len() - 2.., if forged.ends_with("AA") { "BB" } else { "AA" });
    let (status, reply) = third.send(third.http.post(third.url("/api/send")).header("user-agent", CHROME_WIN).header("x-forwarded-for", "203.0.113.170").header("x-umami-cache", forged).json(&view(SITE, "https://shop.example.com/"))).await;
    assert_eq!(status, 200);
    assert_eq!(reply["sessionId"], opened["sessionId"]);
    assert_ne!(reply["visitId"], opened["visitId"]);
    // The native endpoint takes the token in the body.
    let fourth = Stack::start().await;
    let (status, reply) = fourth.browser("/v1/events", "203.0.113.170", CHROME_WIN, &json!({"website": SITE, "visit_token": token, "events": [{"kind": "click", "url": "/"}]})).await;
    assert_eq!((status, &reply["visit"]), (200, &opened["visitId"]), "{reply}");
    // Someone else cannot continue it.
    let (status, reply) = fourth.browser("/v1/events", "203.0.113.171", CHROME_WIN, &json!({"website": SITE, "visit_token": token, "events": [{"kind": "click", "url": "/"}]})).await;
    assert_eq!(status, 200);
    assert_ne!(reply["visit"], opened["visitId"]);
}
