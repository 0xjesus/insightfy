//! Session recordings. The recorder in the browser sends what happened on
//! the page in chunks (rrweb events); each chunk is stored as it arrived,
//! tied to the visit, and the read side hands them back in order for a
//! player to replay.

use crate::{
    clock, enrich,
    ingest::{self, App, Ctx},
    metrics::Metrics,
    writer::{Line, Table},
};
use axum::{
    body::Bytes,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};
use std::{net::SocketAddr, sync::Arc};
use uuid::Uuid;

const MAX_EVENTS: usize = 5000;
/// What a compressed chunk may expand to. Past it the request is refused
/// instead of filling memory.
const MAX_INFLATED: u64 = 32 * 1024 * 1024;
/// rrweb's event type for a full snapshot of the page. A recording can only
/// be played from one.
const FULL_SNAPSHOT: u8 = 2;

#[derive(Deserialize)]
struct Chunk {
    website: String,
    #[serde(default)]
    hostname: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    anonymous_id: String,
    #[serde(default)]
    visit_token: String,
    /// 1 when `navigator.webdriver` is set: an automated browser.
    #[serde(default)]
    wd: u8,
    events: Vec<Box<RawValue>>,
}

/// The two fields of an rrweb event the server reads; the rest is opaque.
#[derive(Deserialize)]
struct Head {
    #[serde(rename = "type")]
    kind: u8,
    timestamp: i64,
}

#[derive(Serialize)]
struct Row<'a> {
    website_id: Uuid,
    visit_id: Uuid,
    visitor_id: Uuid,
    received_at: String,
    ts_start: String,
    ts_end: String,
    events: u32,
    has_snapshot: u8,
    size: u32,
    path: &'a str,
    data: &'a str,
}

fn inflate(gzip: &[u8]) -> Result<Vec<u8>, &'static str> {
    use std::io::Read;
    let mut plain = Vec::with_capacity(gzip.len() * 6);
    let mut reader = flate2::read::GzDecoder::new(gzip).take(MAX_INFLATED + 1);
    reader.read_to_end(&mut plain).map_err(|_| "the compressed body is not valid gzip")?;
    if plain.len() as u64 > MAX_INFLATED {
        return Err("the compressed body expands to more than 32 MB");
    }
    Ok(plain)
}

fn refuse(status: StatusCode, reason: &str) -> Response {
    (status, Json(json!({"error": reason}))).into_response()
}

pub async fn ingest_chunk(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    Metrics::inc(&app.metrics.requests);
    let ctx = Ctx::new(&app, "/v1/replay", &headers, peer);
    if let Some(refused) = ingest::over_limit(&app, &ctx, 1) {
        return refused;
    }
    // The recorder gzips what it sends when the browser can; a gzip stream
    // starts with the bytes 1f 8b.
    let body = if body.starts_with(&[0x1f, 0x8b]) {
        match inflate(&body) {
            Ok(plain) => Bytes::from(plain),
            Err(reason) => return refuse(StatusCode::BAD_REQUEST, reason),
        }
    } else {
        body
    };
    let chunk = match serde_json::from_slice::<Chunk>(&body) {
        Ok(c) => c,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    let Ok(website) = chunk.website.parse::<Uuid>() else {
        return refuse(StatusCode::BAD_REQUEST, "website is not a valid id");
    };
    let sites = app.registry.sites();
    let Some(site) = sites.get(&website) else {
        return refuse(StatusCode::BAD_REQUEST, "unknown website");
    };
    let hostname = if chunk.hostname.trim().is_empty() { ctx.origin_host.clone() } else { chunk.hostname.trim().to_ascii_lowercase() };
    if !ctx.authed && !ingest::domain_allowed(site, &hostname) {
        return refuse(StatusCode::FORBIDDEN, "not a domain of this website");
    }
    if chunk.events.is_empty() || chunk.events.len() > MAX_EVENTS {
        return refuse(StatusCode::BAD_REQUEST, "a chunk holds between 1 and 5000 events");
    }
    // Recordings of bots are noise, and of people who asked not to be tracked,
    // off limits. A bot is what its user agent says, an automated browser, or
    // one visiting from a hosting provider's address.
    let traffic = enrich::refine(enrich::classify(&ctx.user_agent), &enrich::Signals {
        hosting: app.hosting.as_ref().and_then(|h| h.reason(&ctx.ip)),
        webdriver: chunk.wd == 1,
        screen: "",
    });
    if !traffic.is_human() || (app.cfg.ingest.respect_dnt && ctx.dnt) {
        Metrics::inc(&app.metrics.replay_bot_skipped);
        return Json(json!({"skipped": true})).into_response();
    }

    let (mut first, mut last, mut snapshot) = (i64::MAX, i64::MIN, false);
    for raw in &chunk.events {
        let Ok(head) = serde_json::from_str::<Head>(raw.get()) else {
            return refuse(StatusCode::BAD_REQUEST, "every event needs a numeric type and timestamp");
        };
        first = first.min(head.timestamp);
        last = last.max(head.timestamp);
        snapshot |= head.kind == FULL_SNAPSHOT;
    }
    // Device clocks drift; a recording far from now is a broken clock or a replayed request.
    if (first - ctx.now_ms).abs() > 86_400_000 || last < first {
        return refuse(StatusCode::BAD_REQUEST, "event timestamps are out of range");
    }

    let visitor = match ingest::visitor_of(&app, &website, &ctx.ip, &ctx.user_agent, &chunk.anonymous_id, ctx.now_ms) {
        Ok(v) => v,
        Err(reject) => return refuse(reject.status, &reject.reason),
    };
    let token = if chunk.visit_token.is_empty() { ctx.visit_token.as_str() } else { chunk.visit_token.as_str() };
    let known = if token.is_empty() { None } else { app.sessions.read_token(token, &visitor) };
    let visit = app.sessions.resolve(visitor, ctx.now_ms, ctx.now_ms, "", known).visit;

    let mut data = String::with_capacity(body.len());
    data.push('[');
    for (i, raw) in chunk.events.iter().enumerate() {
        if i > 0 {
            data.push(',');
        }
        data.push_str(raw.get());
    }
    data.push(']');
    let path = enrich::split_url(&chunk.url).path;
    let row = Row {
        website_id: website,
        visit_id: visit,
        visitor_id: visitor,
        received_at: clock::fmt_ts(ctx.now_ms),
        ts_start: clock::fmt_ts(first),
        ts_end: clock::fmt_ts(last),
        events: chunk.events.len() as u32,
        has_snapshot: u8::from(snapshot),
        size: data.len() as u32,
        path: enrich::clip(&path, 1000),
        data: &data,
    };
    let Ok(json) = serde_json::to_vec(&row) else {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, "could not store the chunk");
    };
    if app.writer.push(Line { table: Table::Replay, json }).is_err() {
        Metrics::inc(&app.metrics.queue_full);
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "ingest queue is full, retry");
    }
    Json(json!({"stored": chunk.events.len(), "visit": visit, "visit_token": app.sessions.token(&visitor, &visit, ctx.now_ms)})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn a_gzipped_chunk_is_read_back_as_sent() {
        let json = br#"{"website":"11111111-2222-4333-8444-555555555555","events":[{"type":4,"timestamp":1}]}"#;
        assert_eq!(inflate(&gzip(json)).unwrap(), json);
    }

    #[test]
    fn a_body_that_expands_past_the_limit_is_refused() {
        // 40 MB of zeros compress to well under one.
        let bomb = gzip(&vec![0u8; 40 * 1024 * 1024]);
        assert!(bomb.len() < 1024 * 1024);
        assert!(inflate(&bomb).is_err());
        assert!(inflate(&[0x1f, 0x8b, 1, 2, 3]).is_err());
    }
}
