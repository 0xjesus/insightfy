//! The admin API: add and remove websites and API keys while the server
//! runs. It needs a key listed under `admin_keys` in the config, or one
//! created through this API with `"admin": true`.

use crate::{
    clock,
    ingest::App,
    registry::{key_hash, Role},
};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn admin(app: &App, headers: &HeaderMap) -> Result<(), Response> {
    let key = headers.get("authorization").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    match key.and_then(|k| app.registry.role(k)) {
        Some(Role::Admin) => Ok(()),
        Some(Role::Reader) => Err(reply(StatusCode::FORBIDDEN, json!({"error": "this key cannot use the admin API"}))),
        None => Err(reply(StatusCode::UNAUTHORIZED, json!({"error": "a valid admin key is required"}))),
    }
}

async fn write(app: &App, table: &str, row: Value) -> Result<(), Response> {
    let token = Uuid::now_v7().simple().to_string();
    app.ch
        .insert(table, &token, Bytes::from(row.to_string()))
        .await
        .map_err(|e| reply(StatusCode::BAD_GATEWAY, json!({"error": e})))?;
    // Make the change visible now instead of at the next periodic refresh.
    app.registry.refresh(&app.ch).await.map_err(|e| reply(StatusCode::BAD_GATEWAY, json!({"error": e})))
}

pub async fn list_websites(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if let Err(r) = admin(&app, &headers) {
        return r;
    }
    let mut sites: Vec<Value> = app
        .registry
        .sites()
        .values()
        .map(|s| json!({"id": s.id, "name": s.name, "domains": s.domains, "source": if app.registry.in_config(&s.id) { "config" } else { "api" }}))
        .collect();
    sites.sort_by_key(|s| s["name"].as_str().unwrap_or("").to_string());
    Json(json!({"websites": sites})).into_response()
}

#[derive(Deserialize)]
pub struct WebsiteBody {
    id: Option<Uuid>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    domains: Vec<String>,
}

pub async fn put_website(State(app): State<Arc<App>>, headers: HeaderMap, Json(body): Json<WebsiteBody>) -> Response {
    if let Err(r) = admin(&app, &headers) {
        return r;
    }
    let id = body.id.unwrap_or_else(Uuid::new_v4);
    if app.registry.in_config(&id) {
        return reply(StatusCode::CONFLICT, json!({"error": "this website is defined in the config file; change it there"}));
    }
    let domains: Vec<String> = body.domains.iter().map(|d| d.trim().to_ascii_lowercase()).filter(|d| !d.is_empty()).collect();
    let row = json!({"id": id, "name": body.name.trim(), "domains": domains, "deleted": 0, "updated_at": clock::fmt_ts(clock::now_ms())});
    match write(&app, "websites", row).await {
        Ok(()) => Json(json!({"id": id, "name": body.name.trim(), "domains": domains})).into_response(),
        Err(r) => r,
    }
}

pub async fn delete_website(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<Uuid>) -> Response {
    if let Err(r) = admin(&app, &headers) {
        return r;
    }
    if app.registry.in_config(&id) {
        return reply(StatusCode::CONFLICT, json!({"error": "this website is defined in the config file; remove it there"}));
    }
    if !app.registry.has_site(&id) {
        return reply(StatusCode::NOT_FOUND, json!({"error": "unknown website"}));
    }
    // Its events stay; only collection and queries for it stop.
    let row = json!({"id": id, "name": "", "domains": [], "deleted": 1, "updated_at": clock::fmt_ts(clock::now_ms())});
    match write(&app, "websites", row).await {
        Ok(()) => Json(json!({"deleted": id})).into_response(),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
pub struct KeyBody {
    #[serde(default)]
    name: String,
    #[serde(default)]
    admin: bool,
}

pub async fn create_key(State(app): State<Arc<App>>, headers: HeaderMap, Json(body): Json<KeyBody>) -> Response {
    if let Err(r) = admin(&app, &headers) {
        return r;
    }
    // 256 random bits. It is shown once, here; only its hash is stored.
    let key = format!("ifk_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let hash = key_hash(&key);
    let row = json!({"key_hash": hash, "name": body.name.trim(), "admin": u8::from(body.admin), "deleted": 0, "updated_at": clock::fmt_ts(clock::now_ms())});
    match write(&app, "api_keys", row).await {
        Ok(()) => Json(json!({"key": key, "id": &hash[..12], "name": body.name.trim(), "admin": body.admin})).into_response(),
        Err(r) => r,
    }
}

pub async fn list_keys(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if let Err(r) = admin(&app, &headers) {
        return r;
    }
    let sql = format!("SELECT substring(key_hash, 1, 12) AS id, name, admin, toString(updated_at) AS created FROM {}.api_keys FINAL WHERE deleted = 0 ORDER BY updated_at", app.ch.db);
    match app.ch.query(&sql, &[]).await {
        Ok(v) => Json(json!({"keys": v["data"]})).into_response(),
        Err(e) => reply(StatusCode::BAD_GATEWAY, json!({"error": e})),
    }
}

/// `id` is the 12-character id that `create_key` and `list_keys` return.
pub async fn delete_key(State(app): State<Arc<App>>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(r) = admin(&app, &headers) {
        return r;
    }
    if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return reply(StatusCode::BAD_REQUEST, json!({"error": "the key id is the 12 characters returned when it was created"}));
    }
    let sql = format!("SELECT key_hash, name, admin FROM {}.api_keys FINAL WHERE deleted = 0 AND startsWith(key_hash, {{p0:String}})", app.ch.db);
    let found = match app.ch.query(&sql, &[("p0".to_string(), id.clone())]).await {
        Ok(v) => v,
        Err(e) => return reply(StatusCode::BAD_GATEWAY, json!({"error": e})),
    };
    let Some(row) = found["data"].as_array().and_then(|a| a.first()) else {
        return reply(StatusCode::NOT_FOUND, json!({"error": "no key with that id"}));
    };
    let gone = json!({"key_hash": row["key_hash"], "name": row["name"], "admin": row["admin"], "deleted": 1, "updated_at": clock::fmt_ts(clock::now_ms())});
    match write(&app, "api_keys", gone).await {
        Ok(()) => Json(json!({"deleted": id})).into_response(),
        Err(r) => r,
    }
}
