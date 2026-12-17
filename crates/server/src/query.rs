//! The read side. There is no dashboard: a client's own frontend asks for
//! numbers here and draws them however it wants.
//!
//! `/v1/query` is the general form (metrics × dimensions × filters × time).
//! `/v1/reports/*` are the questions that are not a plain aggregation.
//!
//! Names of metrics, dimensions and operators come from fixed tables; every
//! value supplied by the caller travels to ClickHouse as a bound parameter.

use crate::ingest::App;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

const METRICS: &[(&str, &str)] = &[
    ("events", "count()"),
    ("visitors", "uniq(visitor_id)"),
    ("visits", "uniq(visit_id)"),
    ("people", "uniqIf(distinct_id, distinct_id != '')"),
    ("pageviews", "countIf(kind = 'pageview')"),
    ("custom_events", "countIf(kind = 'custom')"),
    ("clicks", "countIf(kind = 'click')"),
    ("rage_clicks", "countIf(kind = 'rage_click')"),
    ("dead_clicks", "countIf(kind = 'dead_click')"),
    ("errors", "countIf(kind = 'error')"),
    ("active_seconds", "round(sum(active_ms) / 1000, 1)"),
    ("avg_active_seconds", "round(avgIf(active_ms, kind = 'engagement') / 1000, 1)"),
    ("avg_scroll_pct", "round(avgIf(scroll_pct, kind = 'engagement'), 1)"),
    ("revenue", "sum(revenue)"),
    ("lcp_p75", "round(quantileIf(0.75)(lcp, lcp IS NOT NULL), 1)"),
    ("inp_p75", "round(quantileIf(0.75)(inp, inp IS NOT NULL), 1)"),
    ("cls_p75", "round(quantileIf(0.75)(cls, cls IS NOT NULL), 4)"),
    ("fcp_p75", "round(quantileIf(0.75)(fcp, fcp IS NOT NULL), 1)"),
    ("ttfb_p75", "round(quantileIf(0.75)(ttfb, ttfb IS NOT NULL), 1)"),
    ("vitals", "countIf(kind = 'vitals')"),
];

const DIMENSIONS: &[&str] = &[
    "kind", "name", "tag", "source", "hostname", "path", "query", "fragment", "title", "referrer_domain",
    "referrer_path", "utm_source", "utm_medium", "utm_campaign", "utm_content", "utm_term",
    "click_id_type", "browser", "os", "device", "screen", "language", "country", "region", "city",
    "traffic_type", "bot_reason", "el_tag", "el_text", "el_selector", "el_href", "currency",
    "distinct_id",
];

/// What the hourly rollup can answer, and how. A query that asks only for
/// these, grouped and filtered only by the rollup's own columns, over whole
/// hours, is read from `events_hourly` instead of scanning `events`.
const ROLLUP_METRICS: &[(&str, &str)] = &[
    // The columns are read as `h.<column>`: a metric called `events` next to
    // a bare `sum(events)` makes ClickHouse resolve the inner name to the
    // alias, and it refuses the nested aggregate.
    ("events", "sum(h.events)"),
    ("visitors", "uniqMerge(h.visitors)"),
    ("visits", "uniqMerge(h.visits)"),
    ("pageviews", "sumIf(h.events, kind = 'pageview')"),
    ("custom_events", "sumIf(h.events, kind = 'custom')"),
    ("clicks", "sumIf(h.events, kind = 'click')"),
    ("rage_clicks", "sumIf(h.events, kind = 'rage_click')"),
    ("dead_clicks", "sumIf(h.events, kind = 'dead_click')"),
    ("errors", "sumIf(h.events, kind = 'error')"),
    ("active_seconds", "round(sum(h.active_ms) / 1000, 1)"),
];
const ROLLUP_FIELDS: &[&str] = &["kind", "traffic_type", "hostname", "path"];

/// Time zones whose offset is not a whole number of hours. An hour boundary
/// there falls in the middle of a rollup bucket, which is kept in UTC.
const FRACTIONAL_ZONES: &[&str] = &[
    "Asia/Kolkata", "Asia/Calcutta", "Asia/Colombo", "Asia/Kathmandu", "Asia/Katmandu", "Asia/Tehran",
    "Asia/Kabul", "Asia/Yangon", "Asia/Rangoon", "Asia/Pyongyang", "Indian/Cocos", "Australia/Adelaide",
    "Australia/Darwin", "Australia/Broken_Hill", "Australia/Eucla", "Australia/Lord_Howe",
    "America/St_Johns", "Canada/Newfoundland", "Pacific/Marquesas", "Pacific/Chatham", "Iran", "NZ-CHAT",
];

/// `YYYY-MM-DD`, `YYYY-MM-DD hh:00` or `YYYY-MM-DD hh:00:00`.
fn on_the_hour(when: &str) -> bool {
    let w = when.trim();
    let date_ok = w.len() >= 10 && w.as_bytes()[..10].iter().enumerate().all(|(i, b)| if i == 4 || i == 7 { *b == b'-' } else { b.is_ascii_digit() });
    date_ok && (w.len() == 10 || (w.len() == 16 && w.ends_with(":00")) || (w.len() == 19 && w.ends_with(":00:00")))
}

fn rollup_answers(req: &QueryReq) -> bool {
    let known = |f: &str| ROLLUP_FIELDS.contains(&f);
    !req.metrics.is_empty()
        && req.metrics.iter().all(|m| ROLLUP_METRICS.iter().any(|(name, _)| name == m))
        && req.dimensions.iter().all(|d| known(d))
        && req.scope.filters.iter().all(|f| known(&f.field))
        && on_the_hour(&req.scope.from)
        && on_the_hour(&req.scope.to)
        && !FRACTIONAL_ZONES.contains(&req.scope.timezone.as_str())
}

const NUMERIC: &[&str] = &["active_ms", "scroll_pct", "revenue", "click_x", "click_y", "view_w", "view_h", "lcp", "inp", "cls", "fcp", "ttfb"];

#[derive(Debug)]
pub struct Bad(pub String);

fn bad(msg: impl Into<String>) -> Bad {
    Bad(msg.into())
}

#[derive(Default)]
struct Params(Vec<(String, String)>);

impl Params {
    /// Binds a value and returns its placeholder, e.g. `{p3:String}`.
    fn bind(&mut self, ty: &str, value: impl Into<String>) -> String {
        let name = format!("p{}", self.0.len());
        self.0.push((name.clone(), value.into()));
        format!("{{{name}:{ty}}}")
    }
}

/// Dimensions read off the clock in the caller's time zone: `weekday`
/// (1 = Monday to 7 = Sunday) and `hour` (0 to 23). Group only, no filter.
fn clock_part(field: &str) -> Option<&'static str> {
    match field {
        "weekday" => Some("toDayOfWeek"),
        "hour" => Some("toHour"),
        _ => None,
    }
}

/// A column a caller may group or filter by: a fixed column, or a custom
/// property written `prop:<key>` (string) / `num:<key>` (number).
fn column(field: &str, params: &mut Params) -> Result<(String, bool), Bad> {
    if DIMENSIONS.contains(&field) {
        return Ok((field.to_string(), false));
    }
    if NUMERIC.contains(&field) {
        return Ok((field.to_string(), true));
    }
    if let Some(key) = field.strip_prefix("prop:").filter(|k| !k.is_empty()) {
        return Ok((format!("props_s[{}]", params.bind("String", key)), false));
    }
    if let Some(key) = field.strip_prefix("num:").filter(|k| !k.is_empty()) {
        return Ok((format!("props_n[{}]", params.bind("String", key)), true));
    }
    Err(bad(format!("unknown field `{field}`")))
}

#[derive(Deserialize)]
pub struct Filter {
    field: String,
    #[serde(default = "eq")]
    op: String,
    value: Value,
}

fn eq() -> String {
    "eq".into()
}

fn scalar(v: &Value) -> Result<String, Bad> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        _ => Err(bad("a filter value must be a string, a number or a boolean")),
    }
}

fn filter_sql(f: &Filter, params: &mut Params) -> Result<String, Bad> {
    let (col, numeric) = column(&f.field, params)?;
    let ty = if numeric { "Float64" } else { "String" };
    let one = |params: &mut Params, v: &Value| -> Result<String, Bad> { Ok(params.bind(ty, scalar(v)?)) };
    Ok(match (f.op.as_str(), numeric) {
        ("eq", _) => format!("{col} = {}", one(params, &f.value)?),
        ("neq", _) => format!("{col} != {}", one(params, &f.value)?),
        ("in" | "not_in", _) => {
            let list = f.value.as_array().filter(|a| !a.is_empty() && a.len() <= 200).ok_or_else(|| bad("`in` needs a list of 1 to 200 values"))?;
            let parts = list.iter().map(|v| Ok(format!("{col} = {}", one(params, v)?))).collect::<Result<Vec<_>, Bad>>()?;
            let any = format!("({})", parts.join(" OR "));
            if f.op == "in" { any } else { format!("NOT {any}") }
        }
        ("contains", false) => format!("positionCaseInsensitiveUTF8({col}, {}) > 0", one(params, &f.value)?),
        ("starts_with", false) => format!("startsWith({col}, {})", one(params, &f.value)?),
        ("gt", true) => format!("{col} > {}", one(params, &f.value)?),
        ("gte", true) => format!("{col} >= {}", one(params, &f.value)?),
        ("lt", true) => format!("{col} < {}", one(params, &f.value)?),
        ("lte", true) => format!("{col} <= {}", one(params, &f.value)?),
        (op, _) => return Err(bad(format!("operator `{op}` does not apply to `{}`", f.field))),
    })
}

/// The part every query shares: one site, a time range, humans only unless
/// asked otherwise, plus the caller's filters.
#[derive(Deserialize)]
pub struct Scope {
    website: Uuid,
    /// `YYYY-MM-DD` or `YYYY-MM-DD hh:mm:ss`, read in `timezone`. `to` is exclusive.
    from: String,
    to: String,
    #[serde(default = "utc")]
    timezone: String,
    #[serde(default)]
    filters: Vec<Filter>,
    #[serde(default)]
    include_bots: bool,
}

fn utc() -> String {
    "UTC".into()
}

struct Built {
    conditions: String,
    tz: String,
}

fn scope_sql(app: &App, scope: &Scope, params: &mut Params) -> Result<Built, Bad> {
    scope_on(app, scope, params, "ts")
}

/// `time` is the column the range applies to: `ts` in `events`, `hour` in
/// the rollup.
fn scope_on(app: &App, scope: &Scope, params: &mut Params, time: &str) -> Result<Built, Bad> {
    if !app.registry.has_site(&scope.website) {
        return Err(bad("unknown website"));
    }
    let tz = params.bind("String", scope.timezone.as_str());
    let mut conditions = vec![
        format!("website_id = {}", params.bind("UUID", scope.website.to_string())),
        format!("{time} >= parseDateTimeBestEffort({}, {tz})", params.bind("String", scope.from.as_str())),
        format!("{time} < parseDateTimeBestEffort({}, {tz})", params.bind("String", scope.to.as_str())),
    ];
    if !scope.include_bots {
        conditions.push("traffic_type = 'human'".into());
    }
    for f in &scope.filters {
        conditions.push(filter_sql(f, params)?);
    }
    Ok(Built { conditions: conditions.join(" AND "), tz })
}

// ───────────────────────────── /v1/query ─────────────────────────────

#[derive(Deserialize)]
pub struct QueryReq {
    #[serde(flatten)]
    scope: Scope,
    metrics: Vec<String>,
    #[serde(default)]
    dimensions: Vec<String>,
    /// hour | day | week | month. Adds a leading time column `t`.
    granularity: Option<String>,
    order_by: Option<String>,
    #[serde(default)]
    ascending: bool,
    limit: Option<u32>,
}

/// Returns the SQL, its parameters and whether it reads the hourly rollup.
pub fn build_query(app: &App, req: &QueryReq) -> Result<(String, Vec<(String, String)>, bool), Bad> {
    let rollup = rollup_answers(req);
    let (table, time, metric_exprs) = if rollup { ("events_hourly AS h", "hour", ROLLUP_METRICS) } else { ("events", "ts", METRICS) };
    let mut params = Params::default();
    let built = scope_on(app, &req.scope, &mut params, time)?;
    if req.metrics.is_empty() {
        return Err(bad("at least one metric is required"));
    }

    let mut select: Vec<String> = Vec::new();
    let mut group: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    if let Some(g) = &req.granularity {
        let unit = match g.as_str() {
            "hour" => "toStartOfHour",
            "day" => "toStartOfDay",
            "week" => "toStartOfWeek",
            "month" => "toStartOfMonth",
            other => return Err(bad(format!("unknown granularity `{other}`"))),
        };
        // Weeks start on Monday (mode 1).
        let week_mode = if g == "week" { ", 1" } else { "" };
        select.push(format!("toString({unit}(toTimeZone({time}, {}){week_mode})) AS t", built.tz));
        group.push("t".into());
        names.push("t".into());
    }
    for (i, d) in req.dimensions.iter().enumerate() {
        let col = match clock_part(d) {
            Some(part) => format!("{part}(toTimeZone({time}, {}))", built.tz),
            None => column(d, &mut params)?.0,
        };
        let alias = format!("d{i}");
        select.push(format!("{col} AS {alias}"));
        group.push(alias.clone());
        names.push(alias);
    }
    for m in &req.metrics {
        let expr = metric_exprs.iter().find(|(name, _)| name == m).map(|(_, e)| *e).ok_or_else(|| bad(format!("unknown metric `{m}`")))?;
        select.push(format!("{expr} AS {m}"));
        names.push(m.clone());
    }

    let (first, direction) = match &req.order_by {
        Some(o) if names.contains(o) || req.dimensions.contains(o) => {
            let col = req.dimensions.iter().position(|d| d == o).map(|i| format!("d{i}")).unwrap_or_else(|| o.clone());
            (col, if req.ascending { "ASC" } else { "DESC" })
        }
        Some(o) => return Err(bad(format!("cannot order by `{o}`"))),
        None if req.granularity.is_some() => ("t".to_string(), "ASC"),
        None => (req.metrics[0].clone(), "DESC"),
    };
    // Rows that tie on the requested column follow in time and dimension
    // order. The grouping columns identify a row, so the order is total: the
    // same request returns the same rows in the same order, also under LIMIT.
    let mut order = format!("{first} {direction}");
    for key in group.iter().filter(|key| **key != first) {
        order.push_str(&format!(", {key} ASC"));
    }
    let limit = req.limit.unwrap_or(1000).clamp(1, 10_000);
    let group_by = if group.is_empty() { String::new() } else { format!(" GROUP BY {}", group.join(", ")) };
    let sql = format!(
        "SELECT {} FROM {}.{table} WHERE {}{} ORDER BY {} LIMIT {}",
        select.join(", "),
        app.ch.db,
        built.conditions,
        group_by,
        order,
        limit
    );
    Ok((sql, params.0, rollup))
}

// ───────────────────────────── reports ─────────────────────────────

#[derive(Deserialize)]
pub struct ScopeReq {
    #[serde(flatten)]
    scope: Scope,
}

/// Headline numbers. Bounce and duration are properties of a visit, so they
/// are computed per visit first and averaged after.
fn overview_sql(app: &App, req: &ScopeReq) -> Result<(String, Vec<(String, String)>), Bad> {
    let mut params = Params::default();
    let built = scope_sql(app, &req.scope, &mut params)?;
    let sql = format!(
        "SELECT uniq(visitor_id) AS visitors, count() AS visits, sum(pv) AS pageviews, \
         round(countIf(pv <= 1 AND interactions = 0) / greatest(count(), 1), 4) AS bounce_rate, \
         round(avg(duration_s), 1) AS avg_visit_seconds, round(avg(active_s), 1) AS avg_active_seconds, \
         round(avg(max_scroll), 1) AS avg_max_scroll_pct \
         FROM (SELECT visit_id, any(visitor_id) AS visitor_id, countIf(kind = 'pageview') AS pv, \
         countIf(kind IN ('custom', 'click')) AS interactions, \
         dateDiff('second', min(ts), max(ts)) AS duration_s, sum(active_ms) / 1000 AS active_s, \
         max(scroll_pct) AS max_scroll FROM {}.events WHERE {} GROUP BY visit_id)",
        app.ch.db, built.conditions
    );
    Ok((sql, params.0))
}

#[derive(Deserialize)]
pub struct Step {
    kind: Option<String>,
    name: Option<String>,
    path: Option<String>,
}

#[derive(Deserialize)]
pub struct FunnelReq {
    #[serde(flatten)]
    scope: Scope,
    steps: Vec<Step>,
    /// Seconds a visitor has to get from the first step to the last.
    #[serde(default = "one_day")]
    window_seconds: u32,
}

fn one_day() -> u32 {
    86_400
}

fn funnel_sql(app: &App, req: &FunnelReq) -> Result<(String, Vec<(String, String)>), Bad> {
    if !(2..=12).contains(&req.steps.len()) {
        return Err(bad("a funnel has between 2 and 12 steps"));
    }
    let mut params = Params::default();
    let built = scope_sql(app, &req.scope, &mut params)?;
    let mut conds = Vec::new();
    for (i, s) in req.steps.iter().enumerate() {
        let mut parts = Vec::new();
        if let Some(k) = &s.kind {
            parts.push(format!("kind = {}", params.bind("String", k.as_str())));
        }
        if let Some(n) = &s.name {
            parts.push(format!("name = {}", params.bind("String", n.as_str())));
        }
        if let Some(p) = &s.path {
            parts.push(format!("path = {}", params.bind("String", p.as_str())));
        }
        if parts.is_empty() {
            return Err(bad(format!("step {} needs a kind, a name or a path", i + 1)));
        }
        conds.push(format!("({})", parts.join(" AND ")));
    }
    let sql = format!(
        "SELECT level, count() AS visitors FROM (SELECT visitor_id, windowFunnel({})(toDateTime(ts), {}) AS level \
         FROM {}.events WHERE {} GROUP BY visitor_id) GROUP BY level ORDER BY level",
        req.window_seconds.clamp(1, 90 * 86_400),
        conds.join(", "),
        app.ch.db,
        built.conditions
    );
    Ok((sql, params.0))
}

/// Where people get stuck: the elements that collect rage and dead clicks,
/// and how many visits were frustrating. A visit counts as frustrated only
/// when signals add up (rage and errors weigh 2, dead clicks 1, threshold 3),
/// so one stray double click does not flag it.
fn frustration_sql(app: &App, req: &ScopeReq) -> Result<[(String, Vec<(String, String)>); 2], Bad> {
    let mut p1 = Params::default();
    let b1 = scope_sql(app, &req.scope, &mut p1)?;
    let elements = format!(
        "SELECT path, el_selector, any(el_text) AS el_text, countIf(kind = 'rage_click') AS rage_clicks, \
         countIf(kind = 'dead_click') AS dead_clicks, uniq(visit_id) AS visits FROM {}.events \
         WHERE {} AND kind IN ('rage_click', 'dead_click') GROUP BY path, el_selector \
         ORDER BY rage_clicks * 2 + dead_clicks DESC LIMIT 50",
        app.ch.db, b1.conditions
    );
    let mut p2 = Params::default();
    let b2 = scope_sql(app, &req.scope, &mut p2)?;
    let visits = format!(
        "SELECT count() AS visits, countIf(score >= 3) AS frustrated_visits, \
         round(countIf(score >= 3) / greatest(count(), 1), 4) AS frustrated_share FROM \
         (SELECT visit_id, countIf(kind = 'rage_click') * 2 + countIf(kind = 'error') * 2 + countIf(kind = 'dead_click') AS score \
         FROM {}.events WHERE {} GROUP BY visit_id)",
        app.ch.db, b2.conditions
    );
    Ok([(elements, p1.0), (visits, p2.0)])
}

/// How serious each visit was. Low: gone within five active seconds or
/// without touching anything. High: several interactions plus a named event
/// or three pages. Medium: the rest.
fn intent_sql(app: &App, req: &ScopeReq) -> Result<(String, Vec<(String, String)>), Bad> {
    let mut params = Params::default();
    let built = scope_sql(app, &req.scope, &mut params)?;
    let sql = format!(
        "SELECT multiIf(active_s < 5 OR interactions = 0, 'low', interactions >= 2 AND (named > 0 OR pv >= 3), 'high', 'medium') AS intent, \
         count() AS visits, round(avg(active_s), 1) AS avg_active_seconds FROM \
         (SELECT visit_id, countIf(kind = 'pageview') AS pv, countIf(kind IN ('click', 'custom')) AS interactions, \
         countIf(kind = 'custom') AS named, greatest(sum(active_ms) / 1000, toFloat64(dateDiff('second', min(ts), max(ts)))) AS active_s \
         FROM {}.events WHERE {} GROUP BY visit_id) GROUP BY intent ORDER BY intent",
        app.ch.db, built.conditions
    );
    Ok((sql, params.0))
}

#[derive(Deserialize)]
pub struct HeatmapReq {
    #[serde(flatten)]
    scope: Scope,
    /// The page, or the screen of an app, to draw.
    path: String,
    /// Cells per side. 100 means positions are rounded to 1% of the surface.
    #[serde(default = "hundred")]
    grid: u32,
}

fn hundred() -> u32 {
    100
}

/// Where people click on one page or screen. Positions are fractions of
/// the surface (0 to 1 on each axis), so clicks from devices of different
/// sizes fall on the same spot of one picture.
fn heatmap_sql(app: &App, req: &HeatmapReq) -> Result<[(String, Vec<(String, String)>); 2], Bad> {
    let grid = req.grid.clamp(10, 400);
    let mut out = Vec::new();
    for points in [true, false] {
        let mut params = Params::default();
        let built = scope_sql(app, &req.scope, &mut params)?;
        let path = params.bind("String", req.path.as_str());
        let from = format!(
            "FROM {}.events WHERE {} AND path = {path} AND view_w > 0 AND view_h > 0 AND click_x <= view_w AND click_y <= view_h",
            app.ch.db, built.conditions
        );
        let sql = if points {
            format!(
                "SELECT round(click_x / view_w * {grid}) / {grid} AS x, round(click_y / view_h * {grid}) / {grid} AS y, count() AS n \
                 {from} GROUP BY x, y ORDER BY n DESC LIMIT 5000"
            )
        } else {
            format!("SELECT count() AS clicks, uniq(visit_id) AS visits, topK(3)(concat(toString(view_w), 'x', toString(view_h))) AS sizes {from}")
        };
        out.push((sql, params.0));
    }
    let second = out.pop().expect("two queries");
    let first = out.pop().expect("two queries");
    Ok([first, second])
}

// ───────────────────────────── handlers ─────────────────────────────

fn authorised(app: &App, headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|k| app.registry.role(k).is_some())
}

fn deny() -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({"error": "a valid API key is required"}))).into_response()
}

fn invalid(e: Bad) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": e.0}))).into_response()
}

async fn run(app: &App, sql: String, params: Vec<(String, String)>) -> Result<Value, Response> {
    // Queries wait here for a free slot rather than pile onto ClickHouse.
    // The semaphore is never closed, so the permit is always granted.
    let _slot = app.read_gate.acquire().await;
    app.ch.query(&sql, &params).await.map_err(|e| {
        tracing::warn!(error = %e, "query failed");
        (StatusCode::BAD_GATEWAY, Json(json!({"error": e}))).into_response()
    })
}

fn shape(mut reply: Value) -> Value {
    json!({
        "rows": reply.get_mut("data").map(Value::take).unwrap_or(json!([])),
        "stats": reply.get_mut("statistics").map(Value::take).unwrap_or(Value::Null),
    })
}

pub async fn query(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<QueryReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    let (sql, params, rollup) = match build_query(&app, &req) {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    match run(&app, sql, params).await {
        Ok(reply) => {
            let mut out = shape(reply);
            // Which table answered: the hourly rollup or the raw events.
            out["source"] = json!(if rollup { "events_hourly" } else { "events" });
            // Rows come back keyed d0, d1…; say which dimension each one is.
            out["dimensions"] = json!(req.dimensions);
            Json(out).into_response()
        }
        Err(r) => r,
    }
}

pub async fn overview(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<ScopeReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    let (sql, params) = match overview_sql(&app, &req) {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    match run(&app, sql, params).await {
        Ok(reply) => Json(shape(reply)).into_response(),
        Err(r) => r,
    }
}

pub async fn funnel(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<FunnelReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    let (sql, params) = match funnel_sql(&app, &req) {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    let reply = match run(&app, sql, params).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    // ClickHouse answers "how many stopped at level N"; a funnel wants "how
    // many reached step N", which is everyone at that level or beyond.
    let mut stopped = vec![0u64; req.steps.len() + 1];
    for row in reply["data"].as_array().into_iter().flatten() {
        let level = row["level"].as_u64().unwrap_or(0) as usize;
        if level < stopped.len() {
            stopped[level] = row["visitors"].as_u64().unwrap_or(0);
        }
    }
    let mut reached = vec![0u64; req.steps.len()];
    let mut running = 0u64;
    for i in (1..stopped.len()).rev() {
        running += stopped[i];
        reached[i - 1] = running;
    }
    let first = reached.first().copied().unwrap_or(0).max(1) as f64;
    let steps: Vec<Value> = reached
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let prev = if i == 0 { *n } else { reached[i - 1] };
            json!({
                "step": i + 1,
                "visitors": n,
                "share_of_first": (*n as f64 / first * 10_000.0).round() / 10_000.0,
                "dropped_from_previous": prev.saturating_sub(*n),
            })
        })
        .collect();
    Json(json!({"steps": steps, "stats": reply["statistics"]})).into_response()
}

pub async fn frustration(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<ScopeReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    let [(e_sql, e_params), (v_sql, v_params)] = match frustration_sql(&app, &req) {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    let (elements, visits) = tokio::join!(run(&app, e_sql, e_params), run(&app, v_sql, v_params));
    match (elements, visits) {
        (Ok(e), Ok(v)) => Json(json!({"elements": e["data"], "visits": v["data"][0]})).into_response(),
        (Err(r), _) | (_, Err(r)) => r,
    }
}

pub async fn intent(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<ScopeReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    let (sql, params) = match intent_sql(&app, &req) {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    match run(&app, sql, params).await {
        Ok(reply) => Json(shape(reply)).into_response(),
        Err(r) => r,
    }
}

pub async fn heatmap(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<HeatmapReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    let [(p_sql, p_params), (s_sql, s_params)] = match heatmap_sql(&app, &req) {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    let (points, summary) = tokio::join!(run(&app, p_sql, p_params), run(&app, s_sql, s_params));
    match (points, summary) {
        (Ok(p), Ok(s)) => Json(json!({
            "path": req.path,
            "points": p["data"],
            "clicks": s["data"][0]["clicks"],
            "visits": s["data"][0]["visits"],
            "sizes": s["data"][0]["sizes"],
        }))
        .into_response(),
        (Err(r), _) | (_, Err(r)) => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(v: Value) -> QueryReq {
        serde_json::from_value(v).unwrap()
    }

    fn base() -> Value {
        json!({"website": "11111111-2222-4333-8444-555555555555", "from": "2026-11-01", "to": "2026-12-01", "metrics": ["pageviews", "visitors"], "dimensions": ["path"]})
    }

    #[test]
    fn whole_hours_only() {
        for ok in ["2026-11-01", "2026-11-01 08:00", "2026-11-01 08:00:00"] {
            assert!(on_the_hour(ok), "{ok}");
        }
        for no in ["2026-11-01 08:30", "2026-11-01 08:00:01", "2026-11-01T08:00:00Z", "yesterday", "2026/11/01", ""] {
            assert!(!on_the_hour(no), "{no}");
        }
    }

    #[test]
    fn rollup_metrics_never_read_their_own_alias() {
        // `sum(events) AS events` beside `sumIf(events, …)` was a nested
        // aggregate for ClickHouse: every column is read through the table.
        for (name, expr) in ROLLUP_METRICS {
            for column in ["events", "visitors", "visits", "active_ms"] {
                let bare = expr.replace(&format!("h.{column}"), "");
                assert!(!bare.contains(&format!("({column}")), "{name}: `{expr}` reads `{column}` without the table");
            }
        }
    }

    #[test]
    fn the_rollup_answers_only_what_it_holds() {
        assert!(rollup_answers(&req(base())));
        let with = |k: &str, v: Value| {
            let mut b = base();
            b[k] = v;
            req(b)
        };
        // A filter or a group on one of its own columns is fine.
        assert!(rollup_answers(&with("filters", json!([{"field": "kind", "value": "pageview"}, {"field": "hostname", "op": "in", "value": ["a", "b"]}]))));
        assert!(rollup_answers(&with("dimensions", json!(["kind", "traffic_type", "hostname"]))));
        assert!(rollup_answers(&with("timezone", json!("America/Mexico_City"))));
        // Anything it does not hold goes to the raw events.
        assert!(!rollup_answers(&with("metrics", json!(["pageviews", "revenue"]))));
        assert!(!rollup_answers(&with("dimensions", json!(["country"]))));
        assert!(!rollup_answers(&with("filters", json!([{"field": "prop:plan", "value": "pro"}]))));
        assert!(!rollup_answers(&with("from", json!("2026-11-01 08:30"))));
        assert!(!rollup_answers(&with("timezone", json!("Asia/Kolkata"))));
    }
}

// ───────────────────────────── recordings ─────────────────────────────

#[derive(Deserialize)]
pub struct ReplaysReq {
    website: Uuid,
    from: String,
    to: String,
    #[serde(default = "utc")]
    timezone: String,
    limit: Option<u32>,
}

/// The recorded visits of a period, newest first, each with what is known
/// about the visitor's device from its events. `pages` are the pages of the
/// visit in the order they were seen (up to 20, without immediate repeats);
/// when the visit has no pageview events, the pages the recorder saw, in no
/// particular order. A visit any of whose events came from a bot or a
/// suspicious browser is left out: it is not a person.
pub async fn replays(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<ReplaysReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    if !app.registry.has_site(&req.website) {
        return invalid(bad("unknown website"));
    }
    let mut p = Params::default();
    let site = p.bind("UUID", req.website.to_string());
    let tz = p.bind("String", req.timezone.as_str());
    let from = format!("parseDateTimeBestEffort({}, {tz})", p.bind("String", req.from.as_str()));
    let to = format!("parseDateTimeBestEffort({}, {tz})", p.bind("String", req.to.as_str()));
    let db = &app.ch.db;
    let sql = format!(
        "SELECT toString(r.visit_id) AS visit, toString(r.started) AS started, r.seconds AS seconds, r.events AS events, r.bytes AS bytes, \
         r.playable AS playable, if(empty(e.visited), r.pages, e.visited) AS pages, e.browser AS browser, e.os AS os, e.device AS device, e.country AS country, e.city AS city, \
         e.pageviews AS pageviews \
         FROM (SELECT visit_id, min(ts_start) AS started, dateDiff('second', min(ts_start), max(ts_end)) AS seconds, sum(events) AS events, \
         sum(size) AS bytes, max(has_snapshot) AS playable, groupUniqArray(10)(path) AS pages FROM {db}.replay_chunks \
         WHERE website_id = {site} AND received_at >= {from} AND received_at < {to} GROUP BY visit_id) AS r \
         LEFT JOIN (SELECT visit_id, any(browser) AS browser, any(os) AS os, any(device) AS device, any(country) AS country, anyIf(city, city != '') AS city, \
         arraySlice(arrayCompact(arrayMap(x -> x.2, arraySort(groupArrayIf(500)((ts, path), kind = 'pageview')))), 1, 20) AS visited, \
         countIf(kind = 'pageview') AS pageviews, countIf(traffic_type != 'human') AS machine FROM {db}.events WHERE website_id = {site} AND ts >= {from} - INTERVAL 1 DAY AND ts < {to} + INTERVAL 1 DAY \
         GROUP BY visit_id) AS e ON e.visit_id = r.visit_id WHERE e.machine = 0 ORDER BY r.started DESC LIMIT {}",
        req.limit.unwrap_or(100).clamp(1, 1000)
    );
    match run(&app, sql, p.0).await {
        Ok(reply) => Json(shape(reply)).into_response(),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
pub struct ReplayReq {
    website: Uuid,
    visit: Uuid,
}

/// One recording: every rrweb event of the visit, in order, ready to hand
/// to a player.
pub async fn replay(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<ReplayReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    if !app.registry.has_site(&req.website) {
        return invalid(bad("unknown website"));
    }
    let mut p = Params::default();
    let sql = format!(
        "SELECT data, has_snapshot FROM {}.replay_chunks WHERE website_id = {} AND visit_id = {} ORDER BY ts_start, received_at LIMIT 2000",
        app.ch.db,
        p.bind("UUID", req.website.to_string()),
        p.bind("UUID", req.visit.to_string())
    );
    let reply = match run(&app, sql, p.0).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let chunks = reply["data"].as_array().cloned().unwrap_or_default();
    if chunks.is_empty() {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "no recording for that visit"}))).into_response();
    }
    // Each chunk is already a JSON array of events: join them into one
    // array without parsing what is inside.
    let playable = chunks.iter().any(|c| c["has_snapshot"].as_u64() == Some(1));
    let mut body = format!("{{\"visit\":\"{}\",\"chunks\":{},\"playable\":{playable},\"events\":[", req.visit, chunks.len());
    let mut first = true;
    for chunk in &chunks {
        let inner = chunk["data"].as_str().unwrap_or("[]").trim();
        let inner = inner.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or("");
        if inner.is_empty() {
            continue;
        }
        if !first {
            body.push(',');
        }
        body.push_str(inner);
        first = false;
    }
    body.push_str("]}");
    ([(axum::http::header::CONTENT_TYPE, "application/json")], body).into_response()
}

// ─────────────────── retention, journeys, entry and exit ───────────────────

/// One row per first day and day offset: how many of the visitors first
/// seen on `first_day` were active `day` days later. Day 0 is everyone.
fn retention_sql(app: &App, req: &ScopeReq) -> Result<(String, Vec<(String, String)>), Bad> {
    let mut params = Params::default();
    let built = scope_sql(app, &req.scope, &mut params)?;
    let sql = format!(
        "SELECT toString(first_day) AS date, dateDiff('day', first_day, d) AS day, count() AS returned FROM \
         (SELECT visitor_id, groupUniqArray(toDate(toTimeZone(ts, {tz}))) AS days, arrayMin(days) AS first_day \
         FROM {db}.events WHERE {cond} GROUP BY visitor_id) ARRAY JOIN days AS d \
         GROUP BY first_day, day ORDER BY first_day, day",
        tz = built.tz,
        db = app.ch.db,
        cond = built.conditions
    );
    Ok((sql, params.0))
}

/// Adds to each row the size of its group and the share that came back.
fn retention_rows(data: &[Value]) -> Vec<Value> {
    let size = |date: &str| data.iter().find(|r| r["date"] == date && r["day"].as_u64() == Some(0)).and_then(|r| r["returned"].as_u64()).unwrap_or(0);
    data.iter()
        .map(|r| {
            let cohort = size(r["date"].as_str().unwrap_or(""));
            let returned = r["returned"].as_u64().unwrap_or(0);
            let pct = if cohort == 0 { 0.0 } else { (returned as f64 / cohort as f64 * 1000.0).round() / 10.0 };
            json!({"date": r["date"], "day": r["day"], "visitors": cohort, "returned": returned, "percentage": pct})
        })
        .collect()
}

pub async fn retention(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<ScopeReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    let (sql, params) = match retention_sql(&app, &req) {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    match run(&app, sql, params).await {
        Ok(reply) => {
            let rows = retention_rows(reply["data"].as_array().map(Vec::as_slice).unwrap_or(&[]));
            Json(json!({"rows": rows, "stats": reply["statistics"]})).into_response()
        }
        Err(r) => r,
    }
}

#[derive(Deserialize)]
pub struct JourneysReq {
    #[serde(flatten)]
    scope: Scope,
    /// Pages per journey, 2 to 6.
    #[serde(default = "four")]
    steps: u32,
    limit: Option<u32>,
}

fn four() -> u32 {
    4
}

/// The first pages of each visit, in order and without immediate repeats.
/// A visit with a single page is not a journey and is left out.
fn journeys_sql(app: &App, req: &JourneysReq) -> Result<(String, Vec<(String, String)>), Bad> {
    if !(2..=6).contains(&req.steps) {
        return Err(bad("a journey has between 2 and 6 steps"));
    }
    let mut params = Params::default();
    let built = scope_sql(app, &req.scope, &mut params)?;
    let sql = format!(
        "SELECT items, count() AS count FROM (SELECT visit_id, \
         arraySlice(arrayCompact(arrayMap(x -> x.2, arraySort(groupArray(500)((ts, path))))), 1, {steps}) AS items \
         FROM {db}.events WHERE {cond} AND kind = 'pageview' GROUP BY visit_id HAVING length(items) >= 2) \
         GROUP BY items ORDER BY count DESC, items ASC LIMIT {limit}",
        steps = req.steps,
        db = app.ch.db,
        cond = built.conditions,
        limit = req.limit.unwrap_or(50).clamp(1, 1000)
    );
    Ok((sql, params.0))
}

/// Every journey has the same length: what a visit did not reach is null.
fn pad_journeys(data: &[Value], steps: usize) -> Vec<Value> {
    data.iter()
        .map(|r| {
            let mut items: Vec<Value> = r["items"].as_array().cloned().unwrap_or_default();
            items.resize(steps, Value::Null);
            json!({"items": items, "count": r["count"]})
        })
        .collect()
}

pub async fn journeys(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<JourneysReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    let (sql, params) = match journeys_sql(&app, &req) {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    match run(&app, sql, params).await {
        Ok(reply) => {
            let rows = pad_journeys(reply["data"].as_array().map(Vec::as_slice).unwrap_or(&[]), req.steps as usize);
            Json(json!({"rows": rows, "stats": reply["statistics"]})).into_response()
        }
        Err(r) => r,
    }
}

#[derive(Deserialize)]
pub struct TopReq {
    #[serde(flatten)]
    scope: Scope,
    limit: Option<u32>,
}

/// The page each visit started on (`first`) or ended on.
fn edge_sql(app: &App, req: &TopReq, first: bool) -> Result<(String, Vec<(String, String)>), Bad> {
    let mut params = Params::default();
    let built = scope_sql(app, &req.scope, &mut params)?;
    let sql = format!(
        "SELECT p AS path, count() AS visits FROM (SELECT visit_id, {pick}(path, ts) AS p FROM {db}.events \
         WHERE {cond} AND kind = 'pageview' GROUP BY visit_id) GROUP BY p ORDER BY visits DESC, p ASC LIMIT {limit}",
        pick = if first { "argMin" } else { "argMax" },
        db = app.ch.db,
        cond = built.conditions,
        limit = req.limit.unwrap_or(25).clamp(1, 1000)
    );
    Ok((sql, params.0))
}

pub async fn entry_exit(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<TopReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    let ((e_sql, e_params), (x_sql, x_params)) = match (edge_sql(&app, &req, true), edge_sql(&app, &req, false)) {
        (Ok(e), Ok(x)) => (e, x),
        (Err(e), _) | (_, Err(e)) => return invalid(e),
    };
    let (entry, exit) = tokio::join!(run(&app, e_sql, e_params), run(&app, x_sql, x_params));
    match (entry, exit) {
        (Ok(e), Ok(x)) => Json(json!({"entry": e["data"], "exit": x["data"]})).into_response(),
        (Err(r), _) | (_, Err(r)) => r,
    }
}

// ───────────────────────────── errors ─────────────────────────────

/// Errors grouped into issues: one per name and message.
fn errors_sql(app: &App, req: &TopReq) -> Result<[(String, Vec<(String, String)>); 2], Bad> {
    let mut p1 = Params::default();
    let b1 = scope_sql(app, &req.scope, &mut p1)?;
    let list = format!(
        "SELECT lower(hex(sipHash64(name, props_s['message']))) AS id, name, props_s['message'] AS message, count() AS occurrences, \
         uniq(visit_id) AS visits, concat(replaceOne(toString(min(ts)), ' ', 'T'), 'Z') AS first_seen, \
         concat(replaceOne(toString(max(ts)), ' ', 'T'), 'Z') AS last_seen FROM {db}.events WHERE {cond} AND kind = 'error' \
         GROUP BY name, message ORDER BY occurrences DESC, last_seen DESC LIMIT {limit}",
        db = app.ch.db,
        cond = b1.conditions,
        limit = req.limit.unwrap_or(20).clamp(1, 1000)
    );
    let mut p2 = Params::default();
    let b2 = scope_sql(app, &req.scope, &mut p2)?;
    let totals = format!(
        "SELECT count() AS occurrences, uniq(visit_id) AS visits, uniq(name, props_s['message']) AS issues FROM {}.events WHERE {} AND kind = 'error'",
        app.ch.db, b2.conditions
    );
    Ok([(list, p1.0), (totals, p2.0)])
}

pub async fn errors(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<TopReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    let [(l_sql, l_params), (t_sql, t_params)] = match errors_sql(&app, &req) {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    let (list, totals) = tokio::join!(run(&app, l_sql, l_params), run(&app, t_sql, t_params));
    match (list, totals) {
        (Ok(l), Ok(t)) => Json(json!({
            "occurrences": t["data"][0]["occurrences"],
            "visits": t["data"][0]["visits"],
            "issues": t["data"][0]["issues"],
            "rows": l["data"],
        }))
        .into_response(),
        (Err(r), _) | (_, Err(r)) => r,
    }
}

// ───────────────────────────── raw rows ─────────────────────────────

/// What `/v1/reports/rows` may return of an event.
const ROW_COLUMNS: &[&str] = &[
    "ts", "kind", "name", "path", "title", "hostname", "visitor_id", "visit_id", "distinct_id", "country", "region", "city",
    "browser", "os", "device", "screen", "language", "referrer_domain", "utm_source", "utm_medium", "utm_campaign", "el_tag",
    "el_text", "el_selector", "el_href", "click_x", "click_y", "view_w", "view_h", "active_ms", "scroll_pct",
];
const ROW_DEFAULT: &[&str] = &["ts", "kind", "name", "path", "visitor_id", "visit_id"];
const ROWS_MAX: u32 = 50_000;

#[derive(Deserialize)]
pub struct RowsReq {
    #[serde(flatten)]
    scope: Scope,
    #[serde(default)]
    columns: Vec<String>,
    /// Adds `props`: the custom properties of each event as one object.
    #[serde(default)]
    props: bool,
    /// `desc` (newest first, the default) or `asc`.
    order: Option<String>,
    limit: Option<u32>,
}

/// Returns the SQL, its parameters and the limit asked for. The query asks
/// for one row more than the limit, which is how the caller learns that
/// there was more.
fn rows_sql(app: &App, req: &RowsReq) -> Result<(String, Vec<(String, String)>, usize), Bad> {
    let mut params = Params::default();
    let built = scope_sql(app, &req.scope, &mut params)?;
    let columns: Vec<&str> = if req.columns.is_empty() { ROW_DEFAULT.to_vec() } else { req.columns.iter().map(String::as_str).collect() };
    let mut select = Vec::new();
    for c in &columns {
        if !ROW_COLUMNS.contains(c) {
            return Err(bad(format!("unknown column `{c}`")));
        }
        // The time goes out under another name: an alias called `ts` would
        // replace the column in the WHERE clause.
        select.push(if *c == "ts" { "concat(replaceOne(toString(ts), ' ', 'T'), 'Z') AS ts_iso".to_string() } else { (*c).to_string() });
    }
    if req.props {
        select.push("props_s".into());
        select.push("props_n".into());
    }
    let order = match req.order.as_deref() {
        None | Some("desc") => "DESC",
        Some("asc") => "ASC",
        Some(other) => return Err(bad(format!("unknown order `{other}`"))),
    };
    let limit = req.limit.unwrap_or(1000).clamp(1, ROWS_MAX) as usize;
    let sql = format!("SELECT {} FROM {}.events WHERE {} ORDER BY ts {order} LIMIT {}", select.join(", "), app.ch.db, built.conditions, limit + 1);
    Ok((sql, params.0, limit))
}

/// Cuts the extra row, renames the time and folds the two property maps
/// into one object.
fn tidy_rows(mut data: Vec<Value>, limit: usize, props: bool) -> (Vec<Value>, bool) {
    let capped = data.len() > limit;
    data.truncate(limit);
    for row in &mut data {
        let Some(obj) = row.as_object_mut() else { continue };
        if let Some(ts) = obj.remove("ts_iso") {
            obj.insert("ts".into(), ts);
        }
        if props {
            let mut all = serde_json::Map::new();
            for key in ["props_s", "props_n"] {
                if let Some(Value::Object(map)) = obj.remove(key) {
                    all.extend(map);
                }
            }
            obj.insert("props".into(), Value::Object(all));
        }
    }
    (data, capped)
}

pub async fn rows(State(app): State<Arc<App>>, headers: HeaderMap, Json(req): Json<RowsReq>) -> Response {
    if !authorised(&app, &headers) {
        return deny();
    }
    let (sql, params, limit) = match rows_sql(&app, &req) {
        Ok(v) => v,
        Err(e) => return invalid(e),
    };
    match run(&app, sql, params).await {
        Ok(mut reply) => {
            let data = match reply.get_mut("data").map(Value::take) {
                Some(Value::Array(a)) => a,
                _ => Vec::new(),
            };
            let (rows, capped) = tidy_rows(data, limit, req.props);
            Json(json!({"rows": rows, "capped": capped, "stats": reply["statistics"]})).into_response()
        }
        Err(r) => r,
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;

    #[test]
    fn retention_adds_group_size_and_share() {
        let data = vec![
            json!({"date": "2026-11-25", "day": 0, "returned": 31}),
            json!({"date": "2026-11-25", "day": 1, "returned": 4}),
            json!({"date": "2026-11-26", "day": 0, "returned": 3}),
            json!({"date": "2026-11-26", "day": 2, "returned": 1}),
        ];
        let rows = retention_rows(&data);
        assert_eq!(rows[0], json!({"date": "2026-11-25", "day": 0, "visitors": 31, "returned": 31, "percentage": 100.0}));
        assert_eq!(rows[1], json!({"date": "2026-11-25", "day": 1, "visitors": 31, "returned": 4, "percentage": 12.9}));
        assert_eq!(rows[3], json!({"date": "2026-11-26", "day": 2, "visitors": 3, "returned": 1, "percentage": 33.3}));
    }

    #[test]
    fn journeys_all_have_the_same_length() {
        let data = vec![json!({"items": ["/", "/pricing"], "count": 9}), json!({"items": ["/", "/a", "/b", "/c"], "count": 2})];
        let rows = pad_journeys(&data, 4);
        assert_eq!(rows[0], json!({"items": ["/", "/pricing", null, null], "count": 9}));
        assert_eq!(rows[1], json!({"items": ["/", "/a", "/b", "/c"], "count": 2}));
    }

    #[test]
    fn rows_fold_properties_and_say_when_there_was_more() {
        let data = vec![
            json!({"ts_iso": "2026-11-30T18:01:09.123Z", "path": "/closet", "props_s": {"element": "Subir"}, "props_n": {"x": 120.0, "y": 640.0}}),
            json!({"ts_iso": "2026-11-30T18:01:08.000Z", "path": "/closet", "props_s": {}, "props_n": {}}),
            json!({"ts_iso": "2026-11-30T18:01:07.000Z", "path": "/", "props_s": {}, "props_n": {}}),
        ];
        let (rows, capped) = tidy_rows(data, 2, true);
        assert!(capped);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], json!({"ts": "2026-11-30T18:01:09.123Z", "path": "/closet", "props": {"element": "Subir", "x": 120.0, "y": 640.0}}));
        assert_eq!(rows[1]["props"], json!({}));

        let (rows, capped) = tidy_rows(vec![json!({"path": "/"})], 2, false);
        assert!(!capped);
        assert_eq!(rows[0], json!({"path": "/"}));
    }

    #[test]
    fn clock_dimensions_are_known() {
        assert_eq!(clock_part("weekday"), Some("toDayOfWeek"));
        assert_eq!(clock_part("hour"), Some("toHour"));
        assert_eq!(clock_part("path"), None);
    }

    #[test]
    fn every_default_row_column_is_allowed() {
        for c in ROW_DEFAULT {
            assert!(ROW_COLUMNS.contains(c), "{c}");
        }
    }
}
