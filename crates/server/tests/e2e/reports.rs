//! The read side over the fixed week (`dataset.rs`): every metric, every
//! dimension, every operator, every report. The answers are compared with
//! the golden file, which was written by the release before these changes.

use crate::{
    dataset::{self, FROM, TO},
    harness::{any_order, without_stats, Golden, Stack, SITE},
};
use serde_json::{json, Value};

fn scope() -> Value {
    json!({"website": SITE, "from": FROM, "to": TO})
}

fn with(mut base: Value, extra: Value) -> Value {
    for (k, v) in extra.as_object().expect("an object") {
        base[k] = v.clone();
    }
    base
}

/// A `/v1/query` whose row order is fixed by the request (a time series, or
/// an explicit order over distinct values).
async fn ordered(stack: &Stack, golden: &mut Golden, key: &str, extra: Value) -> Value {
    let reply = without_stats(stack.read("/v1/query", &with(scope(), extra)).await);
    golden.add(key, reply.clone());
    reply
}

/// A `/v1/query` ordered by its first metric, where rows with the same
/// value may come in any order: compared as a set, and checked to be sorted.
async fn ranked(stack: &Stack, golden: &mut Golden, key: &str, extra: Value) -> Value {
    let reply = without_stats(stack.read("/v1/query", &with(scope(), extra.clone())).await);
    let metric = extra["metrics"][0].as_str().expect("a metric").to_string();
    let values: Vec<f64> = reply["rows"].as_array().expect("rows").iter().map(|r| r[&metric].as_f64().unwrap_or(f64::NEG_INFINITY)).collect();
    assert!(values.windows(2).all(|w| w[0] >= w[1]), "{key}: rows are not ordered by {metric} descending: {values:?}");
    golden.add(key, any_order(reply.clone()));
    reply
}

async fn report(stack: &Stack, golden: &mut Golden, key: &str, path: &str, extra: Value) -> Value {
    let reply = without_stats(stack.read(path, &with(scope(), extra)).await);
    golden.add(key, any_order(reply.clone()));
    reply
}

const ALL_METRICS: &[&str] = &[
    "events", "visitors", "visits", "people", "pageviews", "custom_events", "clicks", "rage_clicks", "dead_clicks", "errors",
    "active_seconds", "avg_active_seconds", "avg_scroll_pct", "revenue", "lcp_p75", "inp_p75", "cls_p75", "fcp_p75", "ttfb_p75", "vitals",
];

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn the_fixed_week_reads_the_same_as_ever() {
    let stack = Stack::start().await;
    let counted = dataset::load(&stack).await;
    let mut golden = Golden::new("week");
    let g = &mut golden;

    // ── Totals, against what the generator counted itself.
    let totals = ordered(&stack, g, "totals", json!({"metrics": ALL_METRICS})).await;
    let row = &totals["rows"][0];
    assert_eq!(row["events"].as_u64(), Some(counted.human_events), "{row}");
    assert_eq!(row["pageviews"].as_u64(), Some(counted.human_pageviews), "{row}");
    assert_eq!(row["visitors"].as_u64(), Some(counted.human_visitors), "{row}");
    assert_eq!(row["people"].as_u64(), Some(counted.people), "{row}");
    assert_eq!(row["errors"].as_u64(), Some(counted.human_errors), "{row}");
    assert_eq!(totals["source"], "events");
    let with_bots = ordered(&stack, g, "totals_with_bots", json!({"metrics": ["events", "visitors"], "include_bots": true})).await;
    assert_eq!(with_bots["rows"][0]["events"].as_u64(), Some(counted.events));
    assert_eq!(with_bots["rows"][0]["visitors"].as_u64(), Some(counted.human_visitors + 3));
    let money = ranked(&stack, g, "revenue_by_currency", json!({"metrics": ["revenue", "custom_events"], "dimensions": ["currency"], "filters": [{"field": "name", "value": "purchase"}]})).await;
    let revenue = |currency: &str| money["rows"].as_array().expect("rows").iter().find(|r| r["d0"] == currency).map(|r| r["revenue"].as_f64().unwrap_or(0.0)).unwrap_or(0.0);
    assert_eq!(revenue("MXN"), counted.revenue_mxn);
    assert_eq!(revenue("USD"), counted.revenue_usd);
    let purchases: u64 = money["rows"].as_array().expect("rows").iter().map(|r| r["custom_events"].as_u64().unwrap_or(0)).sum();
    assert_eq!(purchases, counted.human_purchases);

    // ── The hourly rollup and the raw events answer the same question alike.
    let rollup = ordered(&stack, g, "by_day_rollup", json!({"metrics": ["events", "visitors", "visits", "pageviews", "custom_events", "clicks", "rage_clicks", "dead_clicks", "errors", "active_seconds"], "granularity": "day"})).await;
    assert_eq!(rollup["source"], "events_hourly");
    // `people` is not in the rollup, so the same request plus it reads raw events.
    let raw = ordered(&stack, g, "by_day_raw", json!({"metrics": ["events", "visitors", "visits", "pageviews", "custom_events", "clicks", "rage_clicks", "dead_clicks", "errors", "active_seconds", "people"], "granularity": "day"})).await;
    assert_eq!(raw["source"], "events");
    for (a, b) in rollup["rows"].as_array().expect("rows").iter().zip(raw["rows"].as_array().expect("rows")) {
        for (name, value) in a.as_object().expect("a row") {
            assert_eq!(value, &b[name], "rollup and raw events differ on {name} of {}", a["t"]);
        }
    }
    assert_eq!(rollup["rows"].as_array().map(Vec::len), raw["rows"].as_array().map(Vec::len));

    // ── Time: every granularity, three kinds of time zone.
    for unit in ["hour", "day", "week", "month"] {
        ordered(&stack, g, &format!("series_{unit}_utc"), json!({"metrics": ["events", "visitors", "people"], "granularity": unit})).await;
    }
    let mx = ordered(&stack, g, "series_day_mexico_rollup", json!({"metrics": ["pageviews", "visits"], "granularity": "day", "timezone": "America/Mexico_City"})).await;
    assert_eq!(mx["source"], "events_hourly");
    let india = ordered(&stack, g, "series_day_kolkata_raw", json!({"metrics": ["pageviews", "visits"], "granularity": "day", "timezone": "Asia/Kolkata"})).await;
    assert_eq!(india["source"], "events", "a half-hour offset cannot be answered from hourly buckets");
    ordered(&stack, g, "series_hour_one_page", json!({"metrics": ["pageviews"], "granularity": "hour", "filters": [{"field": "path", "value": "/pricing"}], "from": "2026-11-03 06:00:00", "to": "2026-11-05 18:00:00"})).await;
    ordered(&stack, g, "partial_range_raw", json!({"metrics": ["events", "visitors"], "from": "2026-11-03 06:30:00", "to": "2026-11-05 18:45:10"})).await;
    ordered(&stack, g, "weekday_mexico", json!({"metrics": ["events"], "dimensions": ["weekday"], "timezone": "America/Mexico_City", "order_by": "weekday", "ascending": true})).await;
    ordered(&stack, g, "hour_of_day_mexico", json!({"metrics": ["events"], "dimensions": ["hour"], "timezone": "America/Mexico_City", "order_by": "hour", "ascending": true})).await;
    let day_and_kind = json!({"metrics": ["events"], "dimensions": ["kind"], "granularity": "day", "order_by": "kind", "ascending": true, "limit": 10000});
    let by_kind = ordered(&stack, g, "day_and_kind", day_and_kind.clone()).await;
    // Days of one kind tie on the order column: they follow in time order,
    // and a shorter limit cuts the same list instead of picking other rows.
    let rows = by_kind["rows"].as_array().expect("rows");
    let keys: Vec<(&str, &str)> = rows.iter().map(|r| (r["d0"].as_str().expect("a kind"), r["t"].as_str().expect("a day"))).collect();
    assert!(keys.windows(2).all(|w| w[0] < w[1]), "rows are not ordered by kind and then by day: {keys:?}");
    let first = stack.read("/v1/query", &with(scope(), with(day_and_kind, json!({"limit": 9})))).await;
    assert_eq!(first["rows"].as_array().expect("rows")[..], rows[..9], "a limit of 9 is not the first 9 rows");

    // ── Every dimension on its own.
    for dimension in [
        "kind", "name", "tag", "source", "hostname", "path", "query", "fragment", "title", "referrer_domain", "referrer_path",
        "utm_source", "utm_medium", "utm_campaign", "utm_content", "utm_term", "click_id_type", "browser", "os", "device",
        "screen", "language", "country", "region", "city", "traffic_type", "bot_reason", "el_tag", "el_text", "el_selector",
        "el_href", "currency", "distinct_id",
    ] {
        ranked(&stack, g, &format!("by_{dimension}"), json!({"metrics": ["events", "visitors", "visits"], "dimensions": [dimension], "include_bots": true})).await;
    }
    ranked(&stack, g, "by_path_and_device", json!({"metrics": ["pageviews", "visitors", "avg_active_seconds", "avg_scroll_pct"], "dimensions": ["path", "device"]})).await;
    ranked(&stack, g, "by_plan_property", json!({"metrics": ["events", "visitors"], "dimensions": ["prop:plan", "prop:form.variant"], "filters": [{"field": "name", "value": "signup"}]})).await;
    ranked(&stack, g, "by_items_number", json!({"metrics": ["events", "revenue"], "dimensions": ["num:items"], "filters": [{"field": "name", "value": "purchase"}]})).await;
    ranked(&stack, g, "vitals_by_path", json!({"metrics": ["vitals", "lcp_p75", "inp_p75", "cls_p75", "fcp_p75", "ttfb_p75"], "dimensions": ["path"]})).await;
    ordered(&stack, g, "top_three_paths", json!({"metrics": ["events"], "dimensions": ["path"], "order_by": "path", "ascending": false, "limit": 3})).await;

    // ── Every operator.
    for (key, filters) in [
        ("op_eq", json!([{"field": "kind", "op": "eq", "value": "click"}])),
        ("op_default_is_eq", json!([{"field": "kind", "value": "click"}])),
        ("op_neq", json!([{"field": "kind", "op": "neq", "value": "click"}])),
        ("op_in", json!([{"field": "country", "op": "in", "value": ["MX", "ES"]}])),
        ("op_not_in", json!([{"field": "country", "op": "not_in", "value": ["MX", "ES"]}])),
        ("op_contains", json!([{"field": "path", "op": "contains", "value": "PRODUCTS"}])),
        ("op_starts_with", json!([{"field": "path", "op": "starts_with", "value": "/blog"}])),
        ("op_gt", json!([{"field": "active_ms", "op": "gt", "value": 30000}])),
        ("op_gte", json!([{"field": "scroll_pct", "op": "gte", "value": 50}])),
        ("op_lt", json!([{"field": "lcp", "op": "lt", "value": 2500}])),
        ("op_lte", json!([{"field": "num:items", "op": "lte", "value": 2}])),
        ("op_prop_eq", json!([{"field": "prop:plan", "value": "pro"}])),
        ("op_prop_bool", json!([{"field": "prop:newsletter", "value": true}])),
        ("op_two_filters", json!([{"field": "device", "value": "mobile"}, {"field": "utm_source", "op": "neq", "value": ""}])),
        ("op_click_position", json!([{"field": "click_x", "op": "lt", "value": 200}, {"field": "view_w", "op": "gte", "value": 1000}])),
        ("op_revenue", json!([{"field": "revenue", "op": "gte", "value": 100}])),
    ] {
        ordered(&stack, g, key, json!({"metrics": ["events", "visitors", "visits"], "filters": filters})).await;
    }
    let eq = stack.read("/v1/query", &with(scope(), json!({"metrics": ["events"], "filters": [{"field": "kind", "op": "eq", "value": "click"}]}))).await;
    let neq = stack.read("/v1/query", &with(scope(), json!({"metrics": ["events"], "filters": [{"field": "kind", "op": "neq", "value": "click"}]}))).await;
    assert_eq!(eq["rows"][0]["events"].as_u64().unwrap_or(0) + neq["rows"][0]["events"].as_u64().unwrap_or(0), counted.human_events, "eq and neq split the events");

    // ── Reports.
    let overview = report(&stack, g, "overview", "/v1/reports/overview", json!({})).await;
    assert_eq!(overview["rows"][0]["pageviews"].as_u64(), Some(counted.human_pageviews));
    assert_eq!(overview["rows"][0]["visitors"].as_u64(), Some(counted.human_visitors));
    report(&stack, g, "overview_mexico_mobile", "/v1/reports/overview", json!({"timezone": "America/Mexico_City", "filters": [{"field": "device", "value": "mobile"}]})).await;
    report(&stack, g, "overview_with_bots", "/v1/reports/overview", json!({"include_bots": true})).await;
    let funnel = report(&stack, g, "funnel_to_purchase", "/v1/reports/funnel", json!({"steps": [{"kind": "pageview"}, {"kind": "pageview", "path": "/checkout"}, {"name": "purchase"}]})).await;
    let reached: Vec<u64> = funnel["steps"].as_array().expect("steps").iter().map(|s| s["visitors"].as_u64().unwrap_or(0)).collect();
    assert_eq!(reached[0], counted.human_visitors, "everyone saw a page");
    assert!(reached.windows(2).all(|w| w[0] >= w[1]), "a funnel only narrows: {reached:?}");
    let bought = report(&stack, g, "funnel_sandals_to_purchase", "/v1/reports/funnel", json!({"steps": [{"kind": "pageview"}, {"kind": "pageview", "path": "/products/sandals"}, {"name": "purchase"}]})).await;
    assert!(bought["steps"].as_array().expect("steps").iter().all(|s| s["visitors"].as_u64().unwrap_or(0) > 0), "someone bought after the sandals: {bought}");
    report(&stack, g, "funnel_short_window", "/v1/reports/funnel", json!({"window_seconds": 60, "steps": [{"path": "/"}, {"kind": "click"}, {"kind": "engagement"}]})).await;
    report(&stack, g, "frustration", "/v1/reports/frustration", json!({})).await;
    let intent = report(&stack, g, "intent", "/v1/reports/intent", json!({})).await;
    let visits: u64 = intent["rows"].as_array().expect("rows").iter().map(|r| r["visits"].as_u64().unwrap_or(0)).sum();
    assert_eq!(Some(visits), overview["rows"][0]["visits"].as_u64(), "every visit has one intent");
    for (key, path, grid) in [("heatmap_home", "/", 100), ("heatmap_pricing_coarse", "/pricing", 10), ("heatmap_boots_fine", "/products/boots", 400)] {
        let heat = report(&stack, g, key, "/v1/reports/heatmap", json!({"path": path, "grid": grid, "filters": [{"field": "kind", "value": "click"}]})).await;
        let clicks: u64 = heat["points"].as_array().expect("points").iter().map(|p| p["n"].as_u64().unwrap_or(0)).sum();
        assert_eq!(Some(clicks), heat["clicks"].as_u64(), "{key}: the points add up to the clicks");
        assert!(heat["points"].as_array().expect("points").iter().all(|p| (0.0..=1.0).contains(&p["x"].as_f64().unwrap_or(-1.0)) && (0.0..=1.0).contains(&p["y"].as_f64().unwrap_or(-1.0))), "{key}: positions are fractions");
    }
    let retention = report(&stack, g, "retention", "/v1/reports/retention", json!({})).await;
    assert!(retention["rows"].as_array().expect("rows").iter().filter(|r| r["day"] == 0).all(|r| r["percentage"].as_f64() == Some(100.0)), "day 0 is the whole group");
    report(&stack, g, "retention_mexico", "/v1/reports/retention", json!({"timezone": "America/Mexico_City"})).await;
    for steps in [2, 4, 6] {
        let journeys = report(&stack, g, &format!("journeys_{steps}"), "/v1/reports/journeys", json!({"steps": steps, "limit": 1000})).await;
        assert!(journeys["rows"].as_array().expect("rows").iter().all(|r| r["items"].as_array().map(Vec::len) == Some(steps)), "every journey is {steps} long");
    }
    let edges = report(&stack, g, "entry_exit", "/v1/reports/entry_exit", json!({"limit": 1000})).await;
    let sum = |side: &str| -> u64 { edges[side].as_array().expect("pages").iter().map(|p| p["visits"].as_u64().unwrap_or(0)).sum() };
    assert_eq!(sum("entry"), sum("exit"), "every visit that entered also left");
    let errors = report(&stack, g, "errors", "/v1/reports/errors", json!({"limit": 1000})).await;
    assert_eq!(errors["occurrences"].as_u64(), Some(counted.human_errors));

    // ── The events themselves.
    let first = report(&stack, g, "rows_default_first_50", "/v1/reports/rows", json!({"order": "asc", "limit": 50})).await;
    assert_eq!(first["rows"].as_array().map(Vec::len), Some(50));
    assert_eq!(first["capped"], true);
    assert_eq!(first["rows"][0].as_object().map(|o| o.len()), Some(6), "ts, kind, name, path, visitor_id, visit_id");
    let everything = report(&stack, g, "rows_every_column_with_props", "/v1/reports/rows", json!({
        "columns": ["ts", "kind", "name", "path", "title", "hostname", "visitor_id", "visit_id", "distinct_id", "country", "region", "city", "browser", "os", "device", "screen", "language", "referrer_domain", "utm_source", "utm_medium", "utm_campaign", "el_tag", "el_text", "el_selector", "el_href", "click_x", "click_y", "view_w", "view_h", "active_ms", "scroll_pct"],
        "props": true, "limit": 50000, "include_bots": true,
    })).await;
    assert_eq!(everything["rows"].as_array().map(Vec::len), Some(counted.events as usize));
    assert_eq!(everything["capped"], false);
    report(&stack, g, "rows_purchases", "/v1/reports/rows", json!({"columns": ["ts", "name", "path", "distinct_id"], "props": true, "filters": [{"field": "name", "value": "purchase"}]})).await;

    golden.check();
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn a_wrong_question_is_refused_with_its_reason() {
    let stack = Stack::start().await;
    let ask = |path: &'static str, extra: Value| {
        let stack = &stack;
        async move { stack.post_key(path, &with(scope(), extra)).await }
    };
    for (path, extra, reason) in [
        ("/v1/query", json!({"metrics": []}), "at least one metric"),
        ("/v1/query", json!({"metrics": ["nope"]}), "unknown metric"),
        ("/v1/query", json!({"metrics": ["events"], "dimensions": ["nope"]}), "unknown field"),
        ("/v1/query", json!({"metrics": ["events"], "granularity": "minute"}), "unknown granularity"),
        ("/v1/query", json!({"metrics": ["events"], "order_by": "nope"}), "cannot order by"),
        ("/v1/query", json!({"metrics": ["events"], "filters": [{"field": "path", "op": "gt", "value": 1}]}), "does not apply"),
        ("/v1/query", json!({"metrics": ["events"], "filters": [{"field": "active_ms", "op": "contains", "value": "1"}]}), "does not apply"),
        ("/v1/query", json!({"metrics": ["events"], "filters": [{"field": "path", "op": "in", "value": []}]}), "1 to 200 values"),
        ("/v1/query", json!({"metrics": ["events"], "filters": [{"field": "path", "value": {"a": 1}}]}), "must be a string"),
        ("/v1/query", json!({"metrics": ["events"], "website": "99999999-9999-4999-8999-999999999999"}), "unknown website"),
        ("/v1/reports/funnel", json!({"steps": [{"kind": "pageview"}]}), "between 2 and 12"),
        ("/v1/reports/funnel", json!({"steps": [{"kind": "pageview"}, {}]}), "needs a kind, a name or a path"),
    ] {
        let (status, reply) = ask(path, extra.clone()).await;
        assert_eq!(status, 400, "{path} {extra}: {reply}");
        assert!(reply["error"].as_str().unwrap_or("").contains(reason), "{path} {extra}: {reply}");
    }
    // A value that looks like SQL is a value: it travels as a parameter.
    let (status, reply) = ask("/v1/query", json!({"metrics": ["events"], "filters": [{"field": "path", "value": "' OR 1=1 --"}], "dimensions": ["prop:x') OR ('1'='1"]})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["rows"], json!([]));
}

#[tokio::test]
#[ignore = "needs ClickHouse: scripts/e2e.sh"]
async fn reading_needs_a_key() {
    let stack = Stack::start().await;
    for path in [
        "/v1/query", "/v1/reports/overview", "/v1/reports/funnel", "/v1/reports/frustration", "/v1/reports/intent", "/v1/reports/heatmap",
        "/v1/reports/replays", "/v1/reports/replay", "/v1/reports/retention", "/v1/reports/journeys", "/v1/reports/entry_exit",
        "/v1/reports/errors", "/v1/reports/rows",
    ] {
        let extra = match path {
            "/v1/query" => json!({"metrics": ["events"]}),
            "/v1/reports/funnel" => json!({"steps": [{"kind": "pageview"}, {"kind": "click"}]}),
            "/v1/reports/heatmap" => json!({"path": "/"}),
            "/v1/reports/replay" => json!({"visit": "11111111-2222-4333-8444-555555555555"}),
            _ => json!({}),
        };
        let body = with(scope(), extra);
        let (status, reply) = stack.post(path, &body).await;
        assert_eq!(status, 401, "{path} without a key: {reply}");
        let (status, reply) = stack.send(stack.http.post(stack.url(path)).bearer_auth("not-a-key").json(&body)).await;
        assert_eq!(status, 401, "{path} with a wrong key: {reply}");
        let (status, reply) = stack.post_key(path, &body).await;
        // The visit asked for has no recording: the key was accepted all the same.
        let expected = if path == "/v1/reports/replay" { 404 } else { 200 };
        assert_eq!(status, expected, "{path} with the key: {reply}");
    }
}
