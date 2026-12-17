//! Collection endpoints and the pipeline every event goes through:
//! validate → classify traffic → enrich → resolve visitor and visit → queue.
//!
//! Two wire formats feed the same pipeline:
//! * `POST /api/send` takes one event per request, in the `{type, payload}`
//!   envelope many existing trackers already send.
//! * `POST /v1/events` is the native one: batched, richer, and usable from a
//!   backend with an API key.
//!
//! Anything that fails a check is written to `failed_events` with the stage
//! and the reason instead of disappearing.

use crate::{
    clock,
    config::{Config, Website},
    enrich::{self, clip},
    metrics::Metrics,
    session::Sessions,
    writer::{Line, Table, Writer},
};
use axum::{
    body::Bytes,
    extract::{ConnectInfo, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Map, Value};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::Arc,
};
use uuid::Uuid;

pub struct App {
    pub cfg: Config,
    pub registry: crate::registry::Registry,
    pub sessions: Sessions,
    pub limiter: crate::limit::RateLimiter,
    pub geo: Option<crate::geo::Geo>,
    pub hosting: Option<crate::hosting::Hosting>,
    pub clients: enrich::ClientCache,
    pub writer: Writer,
    pub metrics: Arc<Metrics>,
    pub ch: crate::clickhouse::Ch,
    /// One permit per read query in flight to ClickHouse.
    pub read_gate: tokio::sync::Semaphore,
}

pub const KINDS: &[&str] = &[
    "pageview", "custom", "click", "engagement", "rage_click", "dead_click", "error", "vitals",
    "identify", "http_log",
];

const MAX_BATCH: usize = 200;
const MAX_SINGLE_BATCH: usize = 500;
const MAX_PROPS: usize = 200;
const MAX_PROP_DEPTH: usize = 8;
const MAX_PROP_VALUE: usize = 500;
const MAX_REVENUE: f64 = 1e14;
/// 2015-01-01: nothing older is a plausible event.
const MIN_TS_MS: i64 = 1_420_070_400_000;
const DAY_MS: i64 = 86_400_000;

// ─────────────────────────── normalised input ───────────────────────────

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct El {
    pub tag: String,
    pub text: String,
    pub selector: String,
    pub href: String,
    pub x: i32,
    pub y: i32,
    /// Size of the page (web) or screen (app) that `x` and `y` refer to.
    pub w: i32,
    pub h: i32,
}

#[derive(Default, Clone, Copy)]
pub struct Vitals {
    pub lcp: Option<f64>,
    pub inp: Option<f64>,
    pub cls: Option<f64>,
    pub fcp: Option<f64>,
    pub ttfb: Option<f64>,
}

#[derive(Default)]
pub struct Input {
    pub website: String,
    pub kind: String,
    pub name: String,
    pub tag: String,
    pub hostname: String,
    pub url: String,
    pub referrer: String,
    pub title: String,
    pub screen: String,
    pub language: String,
    pub distinct_id: String,
    /// An id the client generated and keeps, e.g. per app installation.
    pub anonymous_id: String,
    pub ts_ms: Option<i64>,
    pub props: Option<Map<String, Value>>,
    pub el: El,
    pub active_ms: u32,
    pub scroll_pct: u8,
    pub vitals: Vitals,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
    /// The token a previous response handed out, if the client kept it.
    pub visit_token: String,
    /// Counted without the person's consent: no person id, the address cut
    /// to its network, a visitor hash that changes every day.
    pub anonymous: bool,
    /// The browser says it is driven by automation (`navigator.webdriver`).
    pub webdriver: bool,
    /// A trusted pointer, touch, wheel or key event happened on the page
    /// before this event was sent: someone is there.
    pub gesture: bool,
}

pub struct Reject {
    pub stage: &'static str,
    pub reason: String,
    pub status: StatusCode,
}

impl Reject {
    fn new(stage: &'static str, reason: impl Into<String>) -> Self {
        Self { stage, reason: reason.into(), status: StatusCode::BAD_REQUEST }
    }
}

pub enum Outcome {
    Stored { visitor: Uuid, visit: Uuid },
    /// Accepted but deliberately not stored (Do Not Track, dropped bot).
    Skipped,
    /// The queue to the writer is full.
    Busy,
}

/// What the request itself tells us, independent of the payload.
pub struct Ctx {
    pub endpoint: &'static str,
    pub ip: String,
    pub user_agent: String,
    pub origin_host: String,
    pub country: String,
    pub region: String,
    pub city: String,
    pub dnt: bool,
    /// Sent back by trackers of the `{type, payload}` protocol in a header
    /// named `x-<something>-cache`.
    pub visit_token: String,
    pub authed: bool,
    pub now_ms: i64,
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("").trim()
}

impl Ctx {
    pub(crate) fn new(app: &App, endpoint: &'static str, headers: &HeaderMap, peer: SocketAddr) -> Self {
        let mut ip = String::new();
        if app.cfg.ingest.trust_proxy_headers {
            for name in ["cf-connecting-ip", "x-real-ip", "x-forwarded-for"] {
                let v = header(headers, name).split(',').next().unwrap_or("").trim();
                if !v.is_empty() {
                    ip = v.to_string();
                    break;
                }
            }
        }
        if ip.is_empty() {
            ip = peer.ip().to_string();
        }
        let first = |names: &[&str]| -> String {
            names.iter().map(|n| header(headers, n)).find(|v| !v.is_empty() && *v != "XX").unwrap_or("").to_string()
        };
        let authed = header(headers, "authorization")
            .strip_prefix("Bearer ")
            .is_some_and(|k| app.registry.role(k).is_some());
        Ctx {
            endpoint,
            ip,
            user_agent: header(headers, "user-agent").to_string(),
            origin_host: enrich::split_url(header(headers, "origin")).host,
            country: first(&["cf-ipcountry", "x-vercel-ip-country", "x-country-code"]),
            region: first(&["x-vercel-ip-country-region", "cf-region-code", "x-region-code"]),
            city: first(&["x-vercel-ip-city", "cf-ipcity", "x-city"]),
            dnt: header(headers, "dnt") == "1",
            visit_token: headers
                .iter()
                .find(|(name, _)| name.as_str().starts_with("x-") && name.as_str().ends_with("-cache"))
                .and_then(|(_, v)| v.to_str().ok())
                .unwrap_or("")
                .to_string(),
            authed,
            now_ms: clock::now_ms(),
        }
    }
}

// ───────────────────────────── stored rows ─────────────────────────────

// Empty and zero fields are left out of the row: ClickHouse fills the
// column default, and a typical event travels in a third of the bytes.
fn empty(s: &&str) -> bool { s.is_empty() }
fn zero_i32(v: &i32) -> bool { *v == 0 }
fn zero_u32(v: &u32) -> bool { *v == 0 }
fn zero_u8(v: &u8) -> bool { *v == 0 }
fn no_strings(m: &&BTreeMap<String, String>) -> bool { m.is_empty() }
fn no_numbers(m: &&BTreeMap<String, f64>) -> bool { m.is_empty() }

#[derive(Serialize)]
struct EventRow<'a> {
    website_id: Uuid,
    event_id: Uuid,
    visitor_id: Uuid,
    visit_id: Uuid,
    #[serde(skip_serializing_if = "empty")]
    distinct_id: &'a str,
    ts: String,
    received_at: String,
    kind: &'a str,
    #[serde(skip_serializing_if = "empty")]
    name: &'a str,
    #[serde(skip_serializing_if = "empty")]
    tag: &'a str,
    source: &'static str,
    hostname: &'a str,
    path: &'a str,
    #[serde(skip_serializing_if = "empty")]
    query: &'a str,
    #[serde(skip_serializing_if = "empty")]
    fragment: &'a str,
    #[serde(skip_serializing_if = "empty")]
    title: &'a str,
    #[serde(skip_serializing_if = "empty")]
    referrer_domain: &'a str,
    #[serde(skip_serializing_if = "empty")]
    referrer_path: &'a str,
    #[serde(skip_serializing_if = "empty")]
    utm_source: &'a str,
    #[serde(skip_serializing_if = "empty")]
    utm_medium: &'a str,
    #[serde(skip_serializing_if = "empty")]
    utm_campaign: &'a str,
    #[serde(skip_serializing_if = "empty")]
    utm_content: &'a str,
    #[serde(skip_serializing_if = "empty")]
    utm_term: &'a str,
    #[serde(skip_serializing_if = "empty")]
    click_id_type: &'static str,
    #[serde(skip_serializing_if = "empty")]
    click_id: &'a str,
    #[serde(skip_serializing_if = "empty")]
    browser: &'static str,
    #[serde(skip_serializing_if = "empty")]
    os: &'static str,
    #[serde(skip_serializing_if = "empty")]
    device: &'static str,
    #[serde(skip_serializing_if = "empty")]
    screen: &'a str,
    #[serde(skip_serializing_if = "empty")]
    language: &'a str,
    #[serde(skip_serializing_if = "empty")]
    country: &'a str,
    #[serde(skip_serializing_if = "empty")]
    region: &'a str,
    #[serde(skip_serializing_if = "empty")]
    city: &'a str,
    traffic_type: &'static str,
    #[serde(skip_serializing_if = "empty")]
    bot_reason: &'static str,
    #[serde(skip_serializing_if = "zero_u8")]
    gesture: u8,
    #[serde(skip_serializing_if = "empty")]
    el_tag: &'a str,
    #[serde(skip_serializing_if = "empty")]
    el_text: &'a str,
    #[serde(skip_serializing_if = "empty")]
    el_selector: &'a str,
    #[serde(skip_serializing_if = "empty")]
    el_href: &'a str,
    #[serde(skip_serializing_if = "zero_i32")]
    click_x: i32,
    #[serde(skip_serializing_if = "zero_i32")]
    click_y: i32,
    #[serde(skip_serializing_if = "zero_i32")]
    view_w: i32,
    #[serde(skip_serializing_if = "zero_i32")]
    view_h: i32,
    #[serde(skip_serializing_if = "zero_u32")]
    active_ms: u32,
    #[serde(skip_serializing_if = "zero_u8")]
    scroll_pct: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    lcp: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inp: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cls: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fcp: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttfb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revenue: Option<f64>,
    #[serde(skip_serializing_if = "empty")]
    currency: &'a str,
    #[serde(skip_serializing_if = "no_strings")]
    props_s: &'a BTreeMap<String, String>,
    #[serde(skip_serializing_if = "no_numbers")]
    props_n: &'a BTreeMap<String, f64>,
}

#[derive(Serialize)]
struct FailedRow<'a> {
    received_at: String,
    website_id: &'a str,
    endpoint: &'a str,
    stage: &'a str,
    reason: &'a str,
    payload: &'a str,
}

#[derive(Serialize)]
struct IdentityRow<'a> {
    website_id: Uuid,
    visitor_id: Uuid,
    distinct_id: &'a str,
    linked_at: String,
}

fn record_failure(app: &App, ctx: &Ctx, website: &str, reject: &Reject, payload: &[u8]) {
    Metrics::inc(&app.metrics.events_rejected);
    let payload = String::from_utf8_lossy(&payload[..payload.len().min(8192)]);
    let row = FailedRow {
        received_at: clock::fmt_ts(ctx.now_ms),
        website_id: clip(website, 64),
        endpoint: ctx.endpoint,
        stage: reject.stage,
        reason: clip(&reject.reason, 500),
        payload: &payload,
    };
    if let Ok(json) = serde_json::to_vec(&row) {
        let _ = app.writer.push(Line { table: Table::Failed, json });
    }
}

// ───────────────────────────── properties ─────────────────────────────

#[derive(Default, Debug, PartialEq)]
pub struct Props {
    pub strings: BTreeMap<String, String>,
    pub numbers: BTreeMap<String, f64>,
}

/// Flattens nested custom data into dotted keys: `{"a":{"b":1}}` → `a.b = 1`.
/// Arrays are kept as their JSON text. Fails rather than truncating when the
/// payload is deeper or wider than the limits.
pub fn flatten(data: &Map<String, Value>) -> Result<Props, String> {
    fn walk(prefix: &str, v: &Value, depth: usize, out: &mut Props) -> Result<(), String> {
        if out.strings.len() + out.numbers.len() >= MAX_PROPS {
            return Err(format!("more than {MAX_PROPS} properties"));
        }
        match v {
            Value::Null => {}
            Value::Bool(b) => {
                out.strings.insert(prefix.to_string(), b.to_string());
            }
            Value::Number(n) => match n.as_f64() {
                Some(f) if f.is_finite() => {
                    out.numbers.insert(prefix.to_string(), f);
                }
                _ => return Err(format!("`{prefix}` is not a finite number")),
            },
            Value::String(s) => {
                out.strings.insert(prefix.to_string(), clip(s, MAX_PROP_VALUE).to_string());
            }
            Value::Array(_) => {
                let text = v.to_string();
                out.strings.insert(prefix.to_string(), clip(&text, MAX_PROP_VALUE).to_string());
            }
            Value::Object(o) => {
                if depth >= MAX_PROP_DEPTH {
                    return Err(format!("properties nested more than {MAX_PROP_DEPTH} levels"));
                }
                for (k, child) in o {
                    let key = if prefix.is_empty() { clip(k, 100).to_string() } else { format!("{prefix}.{}", clip(k, 100)) };
                    walk(&key, child, depth + 1, out)?;
                }
            }
        }
        Ok(())
    }
    let mut out = Props::default();
    for (k, v) in data {
        walk(clip(k, 100), v, 1, &mut out)?;
    }
    Ok(out)
}

fn revenue_of(data: &Map<String, Value>) -> Result<Option<(f64, String)>, String> {
    let amount = match data.get("revenue") {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    let currency = data.get("currency").and_then(Value::as_str).map(str::trim).unwrap_or("");
    match amount {
        Some(a) if !currency.is_empty() => {
            if !a.is_finite() || a.abs() >= MAX_REVENUE {
                return Err("revenue is out of range".into());
            }
            Ok(Some((a, clip(currency, 8).to_ascii_uppercase())))
        }
        _ => Ok(None),
    }
}

pub(crate) fn domain_allowed(site: &Website, host: &str) -> bool {
    if site.domains.is_empty() || host.is_empty() {
        return true;
    }
    let host = enrich::strip_www(host);
    site.domains.iter().any(|d| {
        let d = enrich::strip_www(d.trim());
        host.eq_ignore_ascii_case(d)
            || (host.len() > d.len()
                && host[host.len() - d.len()..].eq_ignore_ascii_case(d)
                && host.as_bytes()[host.len() - d.len() - 1] == b'.')
    })
}

/// Who sent this: the id the client keeps, when it sends one, or else the
/// hash of address and browser.
/// The network part of an address: the first three bytes of IPv4, the first
/// 48 bits of IPv6. What is left is shared by everyone on that network.
pub(crate) fn anonymize_ip(ip: &str) -> String {
    match ip.trim().parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => {
            let [a, b, c, _] = v4.octets();
            std::net::Ipv4Addr::new(a, b, c, 0).to_string()
        }
        Ok(std::net::IpAddr::V6(v6)) => {
            let s = v6.segments();
            std::net::Ipv6Addr::new(s[0], s[1], s[2], 0, 0, 0, 0, 0).to_string()
        }
        Err(_) => String::new(),
    }
}

pub(crate) fn visitor_of(app: &App, website: &Uuid, ip: &str, user_agent: &str, anonymous_id: &str, ts_ms: i64) -> Result<Uuid, Reject> {
    let anonymous_id = anonymous_id.trim();
    if anonymous_id.is_empty() {
        return Ok(app.sessions.visitor(website, ip, user_agent, ts_ms));
    }
    let valid = (8..=64).contains(&anonymous_id.len()) && anonymous_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        return Err(Reject::new("schema", "anonymous_id must be 8 to 64 letters, digits, - or _"));
    }
    Ok(app.sessions.visitor_from_id(website, anonymous_id))
}

// ───────────────────────────── the pipeline ─────────────────────────────

/// Where an accepted row goes: straight to the queue, or into room that
/// was reserved beforehand for a whole batch.
pub enum Slot<'a> {
    Queue(&'a Writer),
    Reserved(crate::writer::Reserved<'a>),
}

impl Slot<'_> {
    fn push(&mut self, line: Line) -> Result<(), ()> {
        match self {
            Slot::Queue(writer) => writer.push(line),
            Slot::Reserved(room) => room.push(line),
        }
    }
}

pub fn process(app: &App, ctx: &Ctx, inp: Input, slot: &mut Slot) -> Result<Outcome, Reject> {
    // 1. Which site.
    let website: Uuid = inp.website.parse().map_err(|_| Reject::new("website", "website is not a valid id"))?;
    let sites = app.registry.sites();
    let site = sites.get(&website).ok_or_else(|| Reject::new("website", "unknown website"))?;

    // 2. Shape.
    let kind = inp.kind.as_str();
    if !KINDS.contains(&kind) {
        return Err(Reject::new("schema", format!("unknown kind `{}`", clip(kind, 40))));
    }
    if kind == "custom" && inp.name.trim().is_empty() {
        return Err(Reject::new("schema", "a custom event needs a name"));
    }
    if kind == "http_log" && !ctx.authed {
        return Err(Reject { stage: "auth", reason: "http_log needs an API key".into(), status: StatusCode::UNAUTHORIZED });
    }
    // Without consent there is no person: an identify is dropped, ids are ignored.
    let anonymous = inp.anonymous && !ctx.authed;
    if anonymous && kind == "identify" {
        return Ok(Outcome::Skipped);
    }
    if kind == "identify" && inp.distinct_id.is_empty() {
        return Err(Reject::new("schema", "identify needs an id"));
    }
    let ts_ms = match inp.ts_ms {
        Some(ts) if ts < MIN_TS_MS || ts > ctx.now_ms + DAY_MS => {
            return Err(Reject::new("schema", format!("timestamp {ts} is out of range")));
        }
        Some(ts) => ts,
        None => ctx.now_ms,
    };
    let (props, revenue) = match &inp.props {
        Some(data) => (flatten(data).map_err(|e| Reject::new("schema", e))?, revenue_of(data).map_err(|e| Reject::new("schema", e))?),
        None => (Props::default(), None),
    };

    // 3. Where it happened.
    let url = enrich::split_url(&inp.url);
    let hostname = [inp.hostname.trim(), url.host.as_str(), ctx.origin_host.as_str()]
        .into_iter()
        .find(|h| !h.is_empty())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !ctx.authed && !domain_allowed(site, &hostname) {
        return Err(Reject { stage: "domain", reason: format!("`{}` is not a domain of this website", clip(&hostname, 100)), status: StatusCode::FORBIDDEN });
    }

    // 4. Who is asking. A backend holding an API key may speak for a visitor.
    let ip = inp.ip.as_deref().filter(|_| ctx.authed).unwrap_or(&ctx.ip);
    let network = if anonymous { anonymize_ip(ip) } else { String::new() };
    let ip = if anonymous { network.as_str() } else { ip };
    let user_agent = inp.user_agent.as_deref().filter(|_| ctx.authed).unwrap_or(&ctx.user_agent);
    let (traffic, client) = app.clients.get(user_agent, &inp.screen);
    // A backend with a key speaks for its visitors from its own server: only
    // what a browser sends itself is checked against hosting ranges.
    let traffic = if ctx.authed {
        traffic
    } else {
        enrich::refine(traffic, &enrich::Signals {
            hosting: app.hosting.as_ref().and_then(|h| h.reason(&ctx.ip)),
            webdriver: inp.webdriver,
            screen: &inp.screen,
        })
    };
    if !traffic.is_human() {
        Metrics::inc(&app.metrics.events_bot);
        if app.cfg.ingest.drop_bots {
            Metrics::inc(&app.metrics.events_dropped_bot);
            return Ok(Outcome::Skipped);
        }
    }
    if app.cfg.ingest.respect_dnt && ctx.dnt && !ctx.authed {
        return Ok(Outcome::Skipped);
    }

    // Where from: what a proxy header says, or else the local database.
    let located = if ctx.country.is_empty() { app.geo.as_ref().and_then(|g| g.locate(ip)) } else { None };
    let (country, region, city) = match located {
        Some(p) => (p.country, p.region, p.city),
        None => (ctx.country.as_str(), ctx.region.as_str(), ctx.city.as_str()),
    };

    let campaign = enrich::campaign(&url.query);
    let referrer = enrich::split_url(&inp.referrer);
    let internal = referrer.host.is_empty() || enrich::strip_www(&referrer.host) == enrich::strip_www(&hostname);
    let (referrer_domain, referrer_path) =
        if inp.referrer.trim().is_empty() || internal { ("", "") } else { (enrich::strip_www(&referrer.host), referrer.path.as_str()) };

    // 5. Visitor and visit.
    let distinct_id = if anonymous { "" } else { clip(inp.distinct_id.trim(), 100) };
    let visitor = if anonymous {
        app.sessions.visitor_daily(&website, ip, user_agent, ts_ms)
    } else {
        visitor_of(app, &website, ip, user_agent, &inp.anonymous_id, ts_ms)?
    };
    // Where it was clicked: from the element, or from numeric x, y, w, h
    // properties, which is how an app reports a tap.
    let point = if inp.el.w > 0 && inp.el.h > 0 {
        (inp.el.x, inp.el.y, inp.el.w, inp.el.h)
    } else {
        let n = |k: &str| props.numbers.get(k).copied().filter(|v| v.is_finite() && *v >= 0.0 && *v <= 1e6).map(|v| v.round() as i32);
        match (n("x"), n("y"), n("w"), n("h")) {
            (Some(x), Some(y), Some(w), Some(h)) if w > 0 && h > 0 => (x, y, w, h),
            _ => (inp.el.x, inp.el.y, 0, 0),
        }
    };
    let token = if inp.visit_token.is_empty() { ctx.visit_token.as_str() } else { inp.visit_token.as_str() };
    let known = if token.is_empty() { None } else { app.sessions.read_token(token, &visitor) };
    let resolved = app.sessions.resolve(visitor, ts_ms, ctx.now_ms, distinct_id, known);

    // 6. Queue.
    let now = clock::fmt_ts(ctx.now_ms);
    let row = EventRow {
        website_id: website,
        event_id: Uuid::now_v7(),
        visitor_id: visitor,
        visit_id: resolved.visit,
        distinct_id,
        ts: if ts_ms == ctx.now_ms { now.clone() } else { clock::fmt_ts(ts_ms) },
        received_at: now.clone(),
        kind,
        name: clip(inp.name.trim(), 100),
        tag: clip(inp.tag.trim(), 50),
        source: if ctx.authed { "server" } else if anonymous { "anonymous" } else { "browser" },
        hostname: clip(&hostname, 255),
        path: clip(&url.path, 1000),
        query: clip(&url.query, 1000),
        fragment: clip(&url.fragment, 500),
        title: clip(&inp.title, 500),
        referrer_domain: clip(referrer_domain, 255),
        referrer_path: clip(referrer_path, 1000),
        utm_source: clip(&campaign.utm_source, 255),
        utm_medium: clip(&campaign.utm_medium, 255),
        utm_campaign: clip(&campaign.utm_campaign, 255),
        utm_content: clip(&campaign.utm_content, 255),
        utm_term: clip(&campaign.utm_term, 255),
        click_id_type: campaign.click_id_type,
        click_id: clip(&campaign.click_id, 255),
        browser: client.browser,
        os: client.os,
        device: client.device,
        screen: clip(&inp.screen, 11),
        language: clip(&inp.language, 35),
        country: clip(country, 2),
        region: clip(region, 20),
        city: clip(city, 100),
        traffic_type: traffic.kind,
        bot_reason: traffic.reason,
        gesture: u8::from(inp.gesture),
        el_tag: clip(&inp.el.tag, 20),
        el_text: clip(&inp.el.text, 200),
        el_selector: clip(&inp.el.selector, 500),
        el_href: clip(&inp.el.href, 1000),
        click_x: point.0,
        click_y: point.1,
        view_w: point.2,
        view_h: point.3,
        active_ms: inp.active_ms.min(DAY_MS as u32),
        scroll_pct: inp.scroll_pct.min(100),
        lcp: inp.vitals.lcp,
        inp: inp.vitals.inp,
        cls: inp.vitals.cls,
        fcp: inp.vitals.fcp,
        ttfb: inp.vitals.ttfb,
        revenue: revenue.as_ref().map(|r| r.0),
        currency: revenue.as_ref().map(|r| r.1.as_str()).unwrap_or(""),
        props_s: &props.strings,
        props_n: &props.numbers,
    };
    let json = serde_json::to_vec(&row).map_err(|e| Reject::new("serialize", e.to_string()))?;
    if slot.push(Line { table: Table::Events, json }).is_err() {
        Metrics::inc(&app.metrics.queue_full);
        return Ok(Outcome::Busy);
    }
    if resolved.new_link {
        let link = IdentityRow { website_id: website, visitor_id: visitor, distinct_id, linked_at: now };
        if let Ok(json) = serde_json::to_vec(&link) {
            let _ = slot.push(Line { table: Table::Identity, json });
        }
    }
    Metrics::inc(&app.metrics.events_accepted);
    Ok(Outcome::Stored { visitor, visit: resolved.visit })
}

/// Refuses a request whose address has used up its minute's allowance.
pub(crate) fn over_limit(app: &App, ctx: &Ctx, events: usize) -> Option<Response> {
    if ctx.authed || app.limiter.allow(&ctx.ip, events.max(1), ctx.now_ms) {
        return None;
    }
    Metrics::inc(&app.metrics.rate_limited);
    Some((StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "30")], Json(json!({"error": "too many events from this address, slow down"}))).into_response())
}

fn busy() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "2")], Json(json!({"error": "ingest queue is full, retry"}))).into_response()
}

fn rejected(reject: &Reject) -> Response {
    (reject.status, Json(json!({"error": reject.reason, "stage": reject.stage}))).into_response()
}

fn check_vital(name: &str, v: Option<f64>, max: f64) -> Result<Option<f64>, Reject> {
    match v {
        Some(x) if !x.is_finite() || x < 0.0 || x > max => Err(Reject::new("schema", format!("{name} is out of range"))),
        other => Ok(other),
    }
}

// ───────────────────────── single-event endpoint ─────────────────────────

#[derive(Deserialize)]
struct SendBody {
    #[serde(rename = "type")]
    kind: String,
    payload: SendPayload,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SendPayload {
    website: Option<String>,
    hostname: String,
    language: String,
    referrer: String,
    screen: String,
    title: String,
    url: String,
    name: String,
    tag: String,
    id: String,
    /// Kept by the client, e.g. per app installation. Sent as `anonymousId`.
    anonymous_id: String,
    /// Counted without consent (see `Input::anonymous`).
    anonymous: bool,
    /// Unix seconds.
    timestamp: Option<f64>,
    data: Option<Map<String, Value>>,
    ip: Option<String>,
    user_agent: Option<String>,
    lcp: Option<f64>,
    inp: Option<f64>,
    cls: Option<f64>,
    fcp: Option<f64>,
    ttfb: Option<f64>,
    // type = error
    message: String,
    stack: String,
    handled: Option<bool>,
    release: String,
    environment: String,
    tags: Option<Map<String, Value>>,
}

fn single_to_input(body: SendBody) -> Result<Input, Reject> {
    let p = body.payload;
    let website = p.website.ok_or_else(|| Reject::new("schema", "payload.website is required"))?;
    let mut inp = Input {
        website,
        hostname: p.hostname,
        language: p.language,
        referrer: p.referrer,
        screen: p.screen,
        title: p.title,
        url: p.url,
        tag: p.tag,
        distinct_id: p.id,
        anonymous_id: p.anonymous_id,
        anonymous: p.anonymous,
        // Error payloads carry milliseconds, the rest seconds.
        ts_ms: p.timestamp.map(|t| if body.kind == "error" { t as i64 } else { (t * 1000.0) as i64 }),
        ip: p.ip,
        user_agent: p.user_agent,
        ..Input::default()
    };
    match body.kind.as_str() {
        "event" => {
            inp.kind = if p.name.trim().is_empty() { "pageview".into() } else { "custom".into() };
            inp.name = p.name;
            inp.props = p.data;
        }
        "identify" => {
            inp.kind = "identify".into();
            inp.props = p.data;
        }
        "performance" => {
            inp.kind = "vitals".into();
            inp.vitals = Vitals {
                lcp: check_vital("lcp", p.lcp, 60_000.0)?,
                inp: check_vital("inp", p.inp, 60_000.0)?,
                cls: check_vital("cls", p.cls, 100.0)?,
                fcp: check_vital("fcp", p.fcp, 60_000.0)?,
                ttfb: check_vital("ttfb", p.ttfb, 60_000.0)?,
            };
        }
        "error" => {
            inp.kind = "error".into();
            inp.name = p.name;
            let mut props = p.tags.unwrap_or_default();
            props.insert("message".into(), Value::String(clip(&p.message, 500).to_string()));
            props.insert("stack".into(), Value::String(clip(&p.stack, 500).to_string()));
            props.insert("handled".into(), Value::Bool(p.handled.unwrap_or(false)));
            if !p.release.is_empty() {
                props.insert("release".into(), Value::String(p.release));
            }
            if !p.environment.is_empty() {
                props.insert("environment".into(), Value::String(p.environment));
            }
            inp.props = Some(props);
        }
        other => return Err(Reject::new("schema", format!("unknown type `{}`", clip(other, 40)))),
    }
    Ok(inp)
}

pub async fn send_single(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    Metrics::inc(&app.metrics.requests);
    let ctx = Ctx::new(&app, "/api/send", &headers, peer);
    if let Some(refused) = over_limit(&app, &ctx, 1) {
        return refused;
    }
    let parsed = serde_json::from_slice::<SendBody>(&body)
        .map_err(|e| Reject::new("parse", e.to_string()))
        .and_then(single_to_input);
    let input = match parsed {
        Ok(input) => input,
        Err(reject) => {
            record_failure(&app, &ctx, "", &reject, &body);
            return rejected(&reject);
        }
    };
    let website = input.website.clone();
    match process(&app, &ctx, input, &mut Slot::Queue(&app.writer)) {
        Ok(Outcome::Stored { visitor, visit }) => {
            // Trackers of this protocol read `cache` and send it back with
            // the next request; it is the visit token.
            let token = app.sessions.token(&visitor, &visit, ctx.now_ms);
            Json(json!({"cache": token, "sessionId": visitor, "visitId": visit})).into_response()
        }
        Ok(Outcome::Skipped) => Json(json!({"skipped": true})).into_response(),
        Ok(Outcome::Busy) => busy(),
        Err(reject) => {
            record_failure(&app, &ctx, &website, &reject, &body);
            rejected(&reject)
        }
    }
}

/// `POST /api/batch`: a JSON array of the same `{type, payload}` events
/// `/api/send` takes one at a time. This is what an app that queues events
/// while offline sends. Each event is checked on its own; the request is
/// admitted whole or answered 503.
pub async fn send_many(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    Metrics::inc(&app.metrics.requests);
    let ctx = Ctx::new(&app, "/api/batch", &headers, peer);
    let items = match serde_json::from_slice::<Vec<Box<RawValue>>>(&body) {
        Ok(items) if items.len() <= MAX_SINGLE_BATCH => items,
        Ok(items) => {
            let reject = Reject { stage: "schema", reason: format!("{} events in one request, the limit is {MAX_SINGLE_BATCH}", items.len()), status: StatusCode::PAYLOAD_TOO_LARGE };
            record_failure(&app, &ctx, "", &reject, &body);
            return rejected(&reject);
        }
        Err(e) => {
            let reject = Reject::new("parse", e.to_string());
            record_failure(&app, &ctx, "", &reject, &body);
            return rejected(&reject);
        }
    };
    if let Some(refused) = over_limit(&app, &ctx, items.len()) {
        return refused;
    }
    let Some(permits) = app.writer.reserve(items.len() * 2) else {
        Metrics::inc(&app.metrics.queue_full);
        return busy();
    };
    let mut slot = Slot::Reserved(permits);
    let mut processed = 0usize;
    let mut last: Option<(Uuid, Uuid)> = None;
    let mut errors: Vec<Value> = Vec::new();
    for (index, raw) in items.iter().enumerate() {
        let mut website = String::new();
        let result = serde_json::from_str::<SendBody>(raw.get())
            .map_err(|e| Reject::new("parse", e.to_string()))
            .and_then(single_to_input)
            .and_then(|input| {
                website = input.website.clone();
                process(&app, &ctx, input, &mut slot)
            });
        match result {
            Ok(Outcome::Stored { visitor, visit }) => {
                processed += 1;
                last = Some((visitor, visit));
            }
            Ok(Outcome::Skipped) | Ok(Outcome::Busy) => processed += 1,
            Err(reject) => {
                record_failure(&app, &ctx, &website, &reject, raw.get().as_bytes());
                errors.push(json!({"index": index, "stage": reject.stage, "reason": reject.reason}));
            }
        }
    }
    // Signed once for the request, not once per event.
    let cache = last.map(|(visitor, visit)| app.sessions.token(&visitor, &visit, ctx.now_ms));
    Json(json!({"size": items.len(), "processed": processed, "errors": errors.len(), "details": errors, "cache": cache})).into_response()
}

// ───────────────────────────── native endpoint ─────────────────────────────

#[derive(Deserialize)]
struct Batch {
    website: String,
    #[serde(default)]
    hostname: String,
    #[serde(default)]
    screen: String,
    #[serde(default)]
    language: String,
    /// The person, once known. Applies to every event of the batch.
    #[serde(default)]
    id: String,
    /// An id the client generated and keeps (an app installation). When
    /// present it identifies the visitor instead of address and browser.
    #[serde(default)]
    anonymous_id: String,
    /// Counted without consent: no person id, the address cut to its
    /// network, a visitor that changes every day.
    #[serde(default)]
    anonymous: bool,
    /// The sender's clock when the batch left, in ms. With it the server
    /// places each event on its own clock, whatever the device's is set to.
    sent_at: Option<i64>,
    /// The `visit_token` of the previous response, to continue that visit.
    #[serde(default)]
    visit_token: String,
    /// 1 when `navigator.webdriver` is set: the browser is automated.
    #[serde(default)]
    wd: u8,
    /// 1 once a trusted gesture (pointer, touch, wheel, key) happened.
    #[serde(default)]
    g: u8,
    /// Kept as raw text and parsed one by one, so a malformed event is
    /// rejected (and stored as it arrived) without taking the batch with it.
    events: Vec<Box<RawValue>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct NativeEvent {
    kind: String,
    name: String,
    tag: String,
    url: String,
    referrer: String,
    title: String,
    hostname: String,
    screen: String,
    language: String,
    id: String,
    /// Milliseconds.
    ts: Option<i64>,
    props: Option<Map<String, Value>>,
    el: Option<El>,
    active_ms: u32,
    scroll_pct: u8,
    lcp: Option<f64>,
    inp: Option<f64>,
    cls: Option<f64>,
    fcp: Option<f64>,
    ttfb: Option<f64>,
    ip: Option<String>,
    user_agent: Option<String>,
}

/// Translates a device timestamp to server time using the batch's `sent_at`.
/// A backend with an API key is trusted to send real timestamps.
fn server_time(ts: Option<i64>, sent_at: Option<i64>, now_ms: i64, authed: bool) -> Option<i64> {
    if authed {
        return ts;
    }
    match (ts, sent_at) {
        (Some(ts), Some(sent)) if sent >= ts && sent - ts <= 3_600_000 => Some(now_ms - (sent - ts)),
        _ => None,
    }
}

pub async fn events_native(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    Metrics::inc(&app.metrics.requests);
    let ctx = Ctx::new(&app, "/v1/events", &headers, peer);
    let batch = match serde_json::from_slice::<Batch>(&body) {
        Ok(b) if b.events.len() <= MAX_BATCH => b,
        Ok(b) => {
            let reject = Reject { stage: "schema", reason: format!("{} events in one batch, the limit is {MAX_BATCH}", b.events.len()), status: StatusCode::PAYLOAD_TOO_LARGE };
            record_failure(&app, &ctx, &b.website, &reject, &body);
            return rejected(&reject);
        }
        Err(e) => {
            let reject = Reject::new("parse", e.to_string());
            record_failure(&app, &ctx, "", &reject, &body);
            return rejected(&reject);
        }
    };

    // All or nothing: room for every event (and its identity link) is taken
    // before the first one is processed, so a 503 means nothing was stored
    // and the sender can retry the batch as it is.
    if let Some(refused) = over_limit(&app, &ctx, batch.events.len()) {
        return refused;
    }
    let Some(permits) = app.writer.reserve(batch.events.len() * 2) else {
        Metrics::inc(&app.metrics.queue_full);
        return busy();
    };
    let mut slot = Slot::Reserved(permits);
    let (mut accepted, mut busy_count) = (0usize, 0usize);
    let mut failures: Vec<Value> = Vec::new();
    let mut who: Option<(Uuid, Uuid)> = None;
    for (index, raw) in batch.events.iter().enumerate() {
        let pick = |own: String, shared: &str| if own.is_empty() { shared.to_string() } else { own };
        let result = serde_json::from_str::<NativeEvent>(raw.get())
            .map_err(|e| Reject::new("parse", e.to_string()))
            .and_then(|ev| {
                let vitals = Vitals {
                    lcp: check_vital("lcp", ev.lcp, 60_000.0)?,
                    inp: check_vital("inp", ev.inp, 60_000.0)?,
                    cls: check_vital("cls", ev.cls, 100.0)?,
                    fcp: check_vital("fcp", ev.fcp, 60_000.0)?,
                    ttfb: check_vital("ttfb", ev.ttfb, 60_000.0)?,
                };
                process(&app, &ctx, Input {
                    website: batch.website.clone(),
                    kind: ev.kind,
                    name: ev.name,
                    tag: ev.tag,
                    hostname: pick(ev.hostname, &batch.hostname),
                    url: ev.url,
                    referrer: ev.referrer,
                    title: ev.title,
                    screen: pick(ev.screen, &batch.screen),
                    language: pick(ev.language, &batch.language),
                    distinct_id: pick(ev.id, &batch.id),
                    anonymous_id: batch.anonymous_id.clone(),
                    visit_token: batch.visit_token.clone(),
                    anonymous: batch.anonymous,
                    webdriver: batch.wd == 1,
                    gesture: batch.g == 1,
                    ts_ms: server_time(ev.ts, batch.sent_at, ctx.now_ms, ctx.authed),
                    props: ev.props,
                    el: ev.el.unwrap_or_default(),
                    active_ms: ev.active_ms,
                    scroll_pct: ev.scroll_pct,
                    vitals,
                    ip: ev.ip,
                    user_agent: ev.user_agent,
                }, &mut slot)
            });
        match result {
            Ok(Outcome::Stored { visitor, visit }) => {
                accepted += 1;
                who = Some((visitor, visit));
            }
            Ok(Outcome::Skipped) => {}
            Ok(Outcome::Busy) => busy_count += 1,
            Err(reject) => {
                record_failure(&app, &ctx, &batch.website, &reject, raw.get().as_bytes());
                failures.push(json!({"index": index, "stage": reject.stage, "reason": reject.reason}));
            }
        }
    }
    if busy_count > 0 {
        return busy();
    }
    Json(json!({
        "accepted": accepted,
        "rejected": failures,
        "visitor": who.map(|w| w.0),
        "visit": who.map(|w| w.1),
        "visit_token": who.map(|(visitor, visit)| app.sessions.token(&visitor, &visit, ctx.now_ms)),
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn flatten_splits_strings_and_numbers_with_dotted_keys() {
        let p = flatten(&obj(json!({"id": "home-cta", "pos": 3, "ok": true, "nil": null, "a": {"b": {"c": 1.5}}, "list": [1, "x"]}))).unwrap();
        assert_eq!(p.strings.get("id").unwrap(), "home-cta");
        assert_eq!(p.strings.get("ok").unwrap(), "true");
        assert_eq!(p.strings.get("list").unwrap(), "[1,\"x\"]");
        assert_eq!(p.numbers.get("pos"), Some(&3.0));
        assert_eq!(p.numbers.get("a.b.c"), Some(&1.5));
        assert!(!p.strings.contains_key("nil"));
    }

    #[test]
    fn flatten_refuses_what_it_would_have_to_truncate() {
        let mut deep = json!(1);
        for _ in 0..MAX_PROP_DEPTH + 1 {
            deep = json!({"k": deep});
        }
        assert!(flatten(&obj(deep)).is_err());
        let wide: Map<String, Value> = (0..MAX_PROPS + 1).map(|i| (format!("k{i}"), json!(i))).collect();
        assert!(flatten(&wide).is_err());
    }

    #[test]
    fn revenue_needs_an_amount_and_a_currency() {
        assert_eq!(revenue_of(&obj(json!({"revenue": 199.5, "currency": "mxn"}))).unwrap(), Some((199.5, "MXN".into())));
        assert_eq!(revenue_of(&obj(json!({"revenue": "49", "currency": "USD"}))).unwrap(), Some((49.0, "USD".into())));
        assert_eq!(revenue_of(&obj(json!({"revenue": 10}))).unwrap(), None);
        assert!(revenue_of(&obj(json!({"revenue": 1e15, "currency": "USD"}))).is_err());
    }

    #[test]
    fn an_anonymous_address_keeps_only_its_network() {
        assert_eq!(anonymize_ip("189.203.45.67"), "189.203.45.0");
        assert_eq!(anonymize_ip(" 2806:2f0:9021:4a1b:1:2:3:4 "), "2806:2f0:9021::");
        assert_eq!(anonymize_ip("not an address"), "");
    }

    #[test]
    fn domains_match_the_site_and_its_subdomains_only() {
        let site = Website { id: Uuid::nil(), name: String::new(), domains: vec!["example.com".into()] };
        assert!(domain_allowed(&site, "example.com"));
        assert!(domain_allowed(&site, "www.example.com"));
        assert!(domain_allowed(&site, "app.example.com"));
        assert!(!domain_allowed(&site, "notexample.com"));
        assert!(!domain_allowed(&site, "example.com.evil.io"));
        let any = Website { id: Uuid::nil(), name: String::new(), domains: vec![] };
        assert!(domain_allowed(&any, "localhost"));
    }

    #[test]
    fn device_clock_is_translated_to_server_time() {
        let now = 1_796_000_000_000;
        // The phone's clock is two hours ahead; the event happened 3 s before sending.
        let (sent, ts) = (now + 7_200_000, now + 7_200_000 - 3_000);
        assert_eq!(server_time(Some(ts), Some(sent), now, false), Some(now - 3_000));
        // No sent_at, or an event "after" it was sent: fall back to arrival time.
        assert_eq!(server_time(Some(ts), None, now, false), None);
        assert_eq!(server_time(Some(sent + 1), Some(sent), now, false), None);
        // A backend's timestamp is taken as is.
        assert_eq!(server_time(Some(123), None, now, true), Some(123));
    }

    #[test]
    fn a_single_event_without_a_name_is_a_pageview() {
        let body: SendBody = serde_json::from_value(json!({"type": "event", "payload": {"website": "11111111-2222-4333-8444-555555555555", "url": "/", "timestamp": 1796000000}})).unwrap();
        let inp = single_to_input(body).ok().unwrap();
        assert_eq!(inp.kind, "pageview");
        assert_eq!(inp.ts_ms, Some(1_796_000_000_000));
        let body: SendBody = serde_json::from_value(json!({"type": "event", "payload": {"website": "x", "name": "signup", "data": {"id": "cta"}}})).unwrap();
        assert_eq!(single_to_input(body).ok().unwrap().kind, "custom");
    }
}
