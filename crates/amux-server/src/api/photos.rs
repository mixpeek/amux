//! The Photos tab's BYO Mixpeek connection (owner, 2026-11-08: "Implement
//! Bring Your Own Mixpeek ... connection scaffolding and onboarding UX").
//!
//! One namespace is one media library. The owner connects either or both of
//! two places it can live, and switches between them: **minipeek** on this
//! machine, and **Mixpeek** hosted. They answer the same API, so a connection
//! differs only in its address and key. amux checks that the key can read the
//! namespace before saving anything. The key lives only in
//! `photos/<provider>.json` under the amux home (a private file written
//! through the connector store) and is never sent back: reads answer
//! `key_set`.
//!
//! - `GET    /api/photos/connections`          both connections and which one is active
//! - `POST   /api/photos/active`               `{provider}`: read from this one
//! - `GET    /api/photos/{provider}`           the saved connection, no key (`?check=1` re-checks it live)
//! - `POST   /api/photos/{provider}`           `{endpoint, api_key?, namespace}`: check, save, make active
//! - `DELETE /api/photos/{provider}`           forget it
//! - `GET    /api/photos/library?provider=&offset=`   one page of items, newest first
//! - `GET    /api/photos/search?provider=&q=&tz=`     items for a plain-language search, and what it was read as
//! - `GET    /api/photos/similar?provider=&id=`       items that look like this document's picture, nearest first
//! - `GET    /api/photos/media?provider=&ref=`        a local library's picture or video, by range
use crate::api::AppState;
use crate::integrations::email::{urlencode, HttpTransport, ReqwestTransport};
use crate::integrations::mixpeek::{self, normalize_endpoint, valid_namespace, Check, MixpeekClient};
use axum::extract::{Extension, Json, Path, Query};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

pub struct PhotosCtx {
    pub home: PathBuf,
    pub http: Arc<dyn HttpTransport>,
}

pub fn routes() -> Router<AppState> {
    routes_with(Arc::new(PhotosCtx {
        home: crate::config::amux_home(),
        http: Arc::new(ReqwestTransport::new()),
    }))
}

pub fn routes_with(ctx: Arc<PhotosCtx>) -> Router<AppState> {
    Router::new()
        .route("/api/photos/connections", get(connections))
        .route("/api/photos/active", post(activate))
        .route("/api/photos/library", get(library))
        .route("/api/photos/search", get(search))
        .route("/api/photos/similar", get(similar))
        .route("/api/photos/media", get(media))
        .route("/api/photos/{provider}", get(view).post(connect).delete(disconnect))
        .merge(super::photos_import::routes())
        .layer(Extension(ctx))
}

/// The two places a library can live. The order is the order they are offered.
const PROVIDERS: [&str; 2] = ["minipeek", "mixpeek"];

fn known(p: &str) -> Option<&'static str> {
    PROVIDERS.into_iter().find(|x| *x == p)
}

fn label(p: &str) -> &'static str {
    if p == "minipeek" { "minipeek" } else { "Mixpeek" }
}

fn unknown_provider() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"status": "invalid", "field": "provider", "message": "A library is on minipeek or mixpeek."}))).into_response()
}

fn store(ctx: &PhotosCtx, provider: &str) -> PathBuf {
    ctx.home.join("photos").join(format!("{provider}.json"))
}

fn saved(ctx: &PhotosCtx, provider: &str) -> Result<Option<Value>, String> {
    crate::integrations::secure_store::read_json::<Value>(&store(ctx, provider))
        .map(|v| v.is_object().then_some(v).filter(|v| v["endpoint"].is_string()))
        .map_err(|e| e.to_string())
}

/// The library Photos reads: the one chosen, else the first that is connected.
fn active(ctx: &PhotosCtx) -> Option<&'static str> {
    let is_saved = |p: &&'static str| matches!(saved(ctx, p), Ok(Some(_)));
    crate::integrations::secure_store::read_json::<Value>(&store(ctx, "active")).ok()
        .and_then(|v| known(v["provider"].as_str().unwrap_or("")))
        .filter(is_saved)
        .or_else(|| PROVIDERS.into_iter().find(is_saved))
}

fn set_active(ctx: &PhotosCtx, provider: &str) -> Result<(), String> {
    crate::integrations::secure_store::write(&store(ctx, "active"), json!({"provider": provider}).to_string().as_bytes()).map_err(|e| e.to_string())
}

async fn connections(Extension(ctx): Extension<Arc<PhotosCtx>>) -> Response {
    let list: Vec<Value> = PROVIDERS.into_iter().map(|p| {
        let mut v = match saved(&ctx, p) {
            Ok(Some(v)) => public(&v, v["last_status"].as_str().unwrap_or("connected"), ""),
            Ok(None) => json!({"configured": false, "status": "disconnected"}),
            Err(e) => json!({"configured": false, "status": "error", "message": "The saved connection could not be read.", "why_unmeasured": e}),
        };
        v["provider"] = json!(p);
        v["label"] = json!(label(p));
        v
    }).collect();
    Json(json!({"active": active(&ctx), "connections": list})).into_response()
}

async fn activate(Extension(ctx): Extension<Arc<PhotosCtx>>, Json(body): Json<Value>) -> Response {
    let Some(p) = known(body["provider"].as_str().unwrap_or("")) else { return unknown_provider() };
    if !matches!(saved(&ctx, p), Ok(Some(_))) {
        return (StatusCode::CONFLICT, Json(json!({"status": "disconnected", "message": format!("Connect {} first.", label(p))}))).into_response();
    }
    match set_active(&ctx, p) {
        Ok(()) => Json(json!({"active": p})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"status": "error", "message": e}))).into_response(),
    }
}

/// The connection a read names, or the active one.
pub(super) fn reading(ctx: &PhotosCtx, q: &HashMap<String, String>) -> Result<(&'static str, MixpeekClient), Response> {
    let p = match q.get("provider") {
        Some(p) => known(p).ok_or_else(unknown_provider)?,
        None => active(ctx).unwrap_or(PROVIDERS[0]),
    };
    match saved(ctx, p) {
        Ok(Some(v)) => Ok((p, client_of(&v))),
        Ok(None) => Err((StatusCode::CONFLICT, Json(json!({"status": "disconnected", "message": format!("Connect {} first.", label(p))}))).into_response()),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"status": "error", "message": e}))).into_response()),
    }
}

/// Where the browser loads a document's file. Mixpeek hands out signed
/// addresses. minipeek names files on this machine, which come through amux so
/// a phone can open them too.
fn media_url(provider: &str, r: &str) -> String {
    if provider == "mixpeek" && r.starts_with("https://") {
        r.to_string()
    } else {
        format!("/api/photos/media?provider={provider}&ref={}", urlencode(r))
    }
}

/// A file imported from this machine opens as itself in the viewer; any other
/// opens as the picture its library holds.
fn with_originals(ctx: &PhotosCtx, provider: &str, namespace: &str, mut items: Vec<Value>) -> Vec<Value> {
    let here = super::photos_import::originals(ctx, provider, namespace);
    for i in &mut items {
        let id = i["photo_id"].as_str().unwrap_or("").to_string();
        let shows = here.get(&id).is_some_and(|p| super::photos_import::viewable(p).is_some());
        if shows {
            i["src"] = json!(format!("/api/photos/original/{}?provider={provider}", urlencode(&id)));
        } else if i["type"] == json!("video") && i["src"] == i["thumb"] {
            i["src"] = Value::Null;
        }
    }
    items
}

fn failed(provider: &str, message: String) -> Response {
    tracing::warn!(provider, error = %message, verdict = "photos_library_read_failed", "a photo library could not be read");
    (StatusCode::BAD_GATEWAY, Json(json!({"status": "error", "provider": provider, "message": message}))).into_response()
}

const PAGE: u64 = 500;

async fn library(Extension(ctx): Extension<Arc<PhotosCtx>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let (p, client) = match reading(&ctx, &q) { Ok(x) => x, Err(r) => return r };
    let offset = q.get("offset").and_then(|o| o.parse().ok()).unwrap_or(0u64);
    let docs = match client.page(ctx.http.as_ref(), offset, PAGE).await { Ok(d) => d, Err(e) => return failed(p, e) };
    let items: Vec<Value> = docs.iter().filter_map(|d| mixpeek::item(d, &|r| media_url(p, r))).collect();
    let skipped = docs.len() - items.len();
    let items = with_originals(&ctx, p, &client.namespace, items);
    if skipped > 0 {
        tracing::warn!(provider = p, skipped, n_considered = docs.len(), verdict = "photos_documents_without_a_picture", "documents with no picture were left out");
    }
    // A short page can still be followed by more when the instance caps pages
    // below PAGE, so only an empty one ends the library.
    Json(json!({"provider": p, "namespace": client.namespace, "items": items, "skipped": skipped,
        "next": (!docs.is_empty()).then_some(offset + docs.len() as u64)})).into_response()
}

async fn search(Extension(ctx): Extension<Arc<PhotosCtx>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let (p, client) = match reading(&ctx, &q) { Ok(x) => x, Err(r) => return r };
    let text = q.get("q").map(|s| s.trim()).unwrap_or("");
    if text.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"status": "invalid", "message": "Type what to look for."}))).into_response();
    }
    // The browser's zone, minutes ahead of UTC: "yesterday" is the person's.
    let offset = q.get("tz").and_then(|t| t.parse::<i32>().ok()).unwrap_or(0).clamp(-14 * 60, 14 * 60) * 60;
    let today = (chrono::Utc::now() + chrono::Duration::seconds(offset as i64)).date_naive();
    let mut read = super::photos_query::interpret(text, today, offset);
    for k in q.get("without").map(|w| w.split(',')).into_iter().flatten() {
        if let Some(o) = read.as_object_mut() {
            o.remove(k);
            if k == "when" { o.remove("from"); o.remove("to"); }
        }
    }
    let docs = match client.search(ctx.http.as_ref(), text).await { Ok(d) => d, Err(e) => return failed(p, e) };
    // A video can answer with several of its moments: keep its best.
    let mut seen = std::collections::HashSet::new();
    let items: Vec<Value> = docs.iter().filter_map(|d| mixpeek::item(d, &|r| media_url(p, r)))
        .filter(|i| super::photos_query::passes(i, &read))
        .filter(|i| seen.insert(i["photo_id"].as_str().or(i["id"].as_str()).unwrap_or("").to_string())).collect();
    let items = with_originals(&ctx, p, &client.namespace, items);
    tracing::info!(provider = p, n_considered = docs.len(), kept = items.len(), measured = true, verdict = "photos_searched", "photo search");
    Json(json!({"provider": p, "items": items, "read_as": read, "considered": docs.len()})).into_response()
}

async fn similar(Extension(ctx): Extension<Arc<PhotosCtx>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let (p, client) = match reading(&ctx, &q) { Ok(x) => x, Err(r) => return r };
    let Some(id) = q.get("id").filter(|i| !i.is_empty()) else { return StatusCode::BAD_REQUEST.into_response() };
    let docs = match client.similar(ctx.http.as_ref(), id).await { Ok(d) => d, Err(e) => return failed(p, e) };
    // The photo itself comes first, and a video by each of its moments: each
    // photo or video once, and never the one asked about.
    let own = docs.iter().find(|d| d["document_id"].as_str() == Some(id)).and_then(|d| d["photo_id"].as_str()).map(str::to_string);
    let mut seen: std::collections::HashSet<String> = own.into_iter().chain([id.clone()]).collect();
    let items: Vec<Value> = docs.iter().filter_map(|d| mixpeek::item(d, &|r| media_url(p, r)))
        .filter(|i| seen.insert(i["photo_id"].as_str().or(i["id"].as_str()).unwrap_or("").to_string())).collect();
    let items = with_originals(&ctx, p, &client.namespace, items);
    Json(json!({"provider": p, "items": items, "considered": docs.len()})).into_response()
}

/// At most this much of a file per answer. A player asks for the rest.
const CHUNK: u64 = 4 << 20;

/// `bytes=0-` means the whole file, which for a video is gigabytes held in
/// memory here: every open range is closed to one chunk.
pub(super) fn bounded(range: &str) -> Option<String> {
    let (a, b) = range.strip_prefix("bytes=")?.split_once('-')?;
    let a: u64 = a.parse().ok()?;
    let last = a.checked_add(CHUNK - 1)?;
    let b = if b.is_empty() { last } else { b.parse::<u64>().ok()?.min(last) };
    (a <= b).then(|| format!("bytes={a}-{b}"))
}

async fn media(Extension(ctx): Extension<Arc<PhotosCtx>>, Query(q): Query<HashMap<String, String>>, headers: HeaderMap) -> Response {
    let (p, client) = match reading(&ctx, &q) { Ok(x) => x, Err(r) => return r };
    let Some(r) = q.get("ref").filter(|r| !r.is_empty()) else { return StatusCode::BAD_REQUEST.into_response() };
    // The library's own instance answers, and only for a file one of its
    // documents names. amux never opens the path itself.
    let url = format!("{}/ui/media?ns={}&ref={}", client.endpoint, urlencode(&client.namespace), urlencode(r));
    let range = headers.get("range").and_then(|h| h.to_str().ok()).and_then(bounded);
    let got = match ctx.http.get_range(&url, range.as_deref()).await { Ok(g) => g, Err(e) => return failed(p, e) };
    let status = StatusCode::from_u16(got.status).unwrap_or(StatusCode::BAD_GATEWAY);
    // An error page is a page too, and can repeat the ref back: only its
    // number goes on, with the size a player needs after a range past the end.
    if !status.is_success() {
        let mut out = Response::builder().status(status);
        if let Some(cr) = got.content_range { out = out.header("content-range", cr); }
        return out.body(axum::body::Body::empty()).unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
    }
    // Only pictures and video: this address is on amux's own origin, where a
    // page or an SVG from a library would run as amux.
    let kind = got.content_type.unwrap_or_default();
    if !(kind.starts_with("image/") || kind.starts_with("video/")) || kind.contains("svg") {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let mut out = Response::builder().status(status).header("content-type", kind).header("accept-ranges", "bytes")
        .header("x-content-type-options", "nosniff").header("cache-control", "private, max-age=86400");
    if let Some(cr) = got.content_range { out = out.header("content-range", cr); }
    if let Some(n) = got.content_length { out = out.header("content-length", n); }
    out.body(got.body).unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

fn client_of(v: &Value) -> MixpeekClient {
    MixpeekClient {
        endpoint: v["endpoint"].as_str().unwrap_or("").to_string(),
        api_key: v["api_key"].as_str().filter(|k| !k.is_empty()).map(str::to_string),
        namespace: v["namespace"].as_str().unwrap_or("").to_string(),
    }
}

/// The connection as the browser may see it: never the key.
fn public(v: &Value, status: &str, message: &str) -> Value {
    json!({
        "configured": true,
        "endpoint": v["endpoint"],
        "namespace": v["namespace"],
        "namespace_name": v["namespace_name"],
        "key_set": v["api_key"].as_str().is_some_and(|k| !k.is_empty()),
        "status": status,
        "message": message,
        "checked_at": v["checked_at"],
        "connected_at": v["connected_at"],
        "measured": true,
        "n_considered": 1,
    })
}

async fn view(Extension(ctx): Extension<Arc<PhotosCtx>>, Path(provider): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(provider) = known(&provider) else { return unknown_provider() };
    let v = match saved(&ctx, provider) {
        Ok(Some(v)) => v,
        Ok(None) => {
            return Json(json!({"configured": false, "status": "disconnected", "measured": true, "n_considered": 0}))
                .into_response()
        }
        Err(e) => {
            tracing::warn!(error = %e, verdict = "photos_mixpeek_store_unreadable", "the saved Mixpeek connection could not be read");
            return (StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"configured": false, "status": "error", "message": "The saved connection could not be read.", "measured": false, "why_unmeasured": e})))
                .into_response();
        }
    };
    if !matches!(q.get("check").map(String::as_str), Some("1" | "true")) {
        let status = v["last_status"].as_str().unwrap_or("connected").to_string();
        return Json(public(&v, &status, "")).into_response();
    }
    let check = client_of(&v).check(ctx.http.as_ref()).await;
    let mut v = v;
    v["last_status"] = json!(check.status());
    v["checked_at"] = json!(crate::config::now_f64());
    // A failed write only loses the timestamp; the answer below is still live.
    if let Err(e) = crate::integrations::secure_store::write(&store(&ctx, provider), v.to_string().as_bytes()) {
        tracing::warn!(error = %e, verdict = "photos_mixpeek_check_not_saved", "the connection check result was not saved");
    }
    log_check(&v, &check);
    Json(public(&v, check.status(), &check.message())).into_response()
}

fn log_check(v: &Value, check: &Check) {
    tracing::info!(endpoint = v["endpoint"].as_str().unwrap_or(""), namespace = v["namespace"].as_str().unwrap_or(""),
        status = check.status(), measured = true, n_considered = 1, verdict = "photos_mixpeek_checked",
        "BYO Mixpeek connection checked");
}

async fn connect(Extension(ctx): Extension<Arc<PhotosCtx>>, Path(provider): Path<String>, Json(body): Json<Value>) -> Response {
    let bad = |field: &str, message: &str| {
        (StatusCode::BAD_REQUEST, Json(json!({"status": "invalid", "field": field, "message": message}))).into_response()
    };
    let Some(provider) = known(&provider) else { return unknown_provider() };
    let endpoint = match normalize_endpoint(body["endpoint"].as_str().unwrap_or("")) {
        Ok(e) => e,
        Err(m) => return bad("endpoint", &m),
    };
    let namespace = body["namespace"].as_str().unwrap_or("").trim().to_string();
    if !valid_namespace(&namespace) {
        return bad("namespace", "Enter the namespace ID (letters, digits, - _ .).");
    }
    // An empty key on a reconnect to the same instance keeps the saved one, so
    // re-checking does not mean pasting the key again.
    let previous = saved(&ctx, provider).ok().flatten();
    let typed = body["api_key"].as_str().map(str::trim).unwrap_or("").to_string();
    let api_key = if !typed.is_empty() {
        Some(typed)
    } else {
        previous
            .as_ref()
            .filter(|p| p["endpoint"].as_str() == Some(endpoint.as_str()))
            .and_then(|p| p["api_key"].as_str().filter(|k| !k.is_empty()).map(str::to_string))
    };
    let client = MixpeekClient { endpoint: endpoint.clone(), api_key: api_key.clone(), namespace: namespace.clone() };
    let check = client.check(ctx.http.as_ref()).await;
    let now = crate::config::now_f64();
    let v = json!({
        "endpoint": endpoint, "namespace": namespace, "api_key": api_key.unwrap_or_default(),
        "namespace_name": match &check { Check::Connected { namespace_name } => json!(namespace_name), _ => Value::Null },
        "last_status": check.status(), "checked_at": now, "connected_at": now,
    });
    log_check(&v, &check);
    if !matches!(check, Check::Connected { .. }) {
        // Nothing is saved: a connection that cannot read its namespace is not a connection.
        return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({
            "configured": previous.is_some(), "status": check.status(), "message": check.message(),
            "field": match check { Check::KeyRejected { .. } => "api_key", Check::NamespaceNotFound => "namespace", _ => "endpoint" },
        }))).into_response();
    }
    if let Err(e) = crate::integrations::secure_store::write(&store(&ctx, provider), v.to_string().as_bytes()) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"status": "error", "message": format!("Connected, but the connection could not be saved: {e}")}))).into_response();
    }
    // Connecting a library is choosing it.
    if let Err(e) = set_active(&ctx, provider) {
        tracing::warn!(error = %e, provider, verdict = "photos_active_not_saved", "connected, but the choice of library was not saved");
    }
    tracing::info!(provider, endpoint = %v["endpoint"], namespace = %v["namespace"], measured = true, n_considered = 1,
        verdict = "photos_mixpeek_connected", "BYO Mixpeek connection saved");
    Json(public(&v, check.status(), &check.message())).into_response()
}

async fn disconnect(Extension(ctx): Extension<Arc<PhotosCtx>>, Path(provider): Path<String>) -> Response {
    let Some(provider) = known(&provider) else { return unknown_provider() };
    match std::fs::remove_file(store(&ctx, provider)) {
        Ok(()) => {
            tracing::info!(measured = true, n_considered = 1, verdict = "photos_mixpeek_disconnected", "BYO Mixpeek connection removed");
            Json(json!({"configured": false, "status": "disconnected"})).into_response()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Json(json!({"configured": false, "status": "disconnected"})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"status": "error", "message": e.to_string()}))).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Mock(Mutex<Vec<(String, Option<String>)>>, u16, Value);
    #[async_trait::async_trait]
    impl HttpTransport for Mock {
        async fn get(&self, url: &str, bearer: Option<&str>) -> Result<(u16, Value), String> {
            self.0.lock().unwrap().push((url.into(), bearer.map(str::to_string)));
            if self.1 == 0 { return Err("connection refused".into()); }
            Ok((self.1, self.2.clone()))
        }
        async fn post_json(&self, _: &str, _: Option<&str>, _: &Value) -> Result<(u16, Value), String> { Err("unused".into()) }
        async fn post_form(&self, _: &str, _: &[(String, String)]) -> Result<(u16, Value), String> { Err("unused".into()) }
        async fn post_json_ns(&self, url: &str, bearer: Option<&str>, ns: &str, _: &Value) -> Result<(u16, Value), String> {
            self.0.lock().unwrap().push((format!("{url}#{ns}"), bearer.map(str::to_string)));
            Ok((self.1, self.2.clone()))
        }
        async fn get_range(&self, url: &str, range: Option<&str>) -> Result<crate::integrations::email::RangeReply, String> {
            self.0.lock().unwrap().push((url.into(), range.map(str::to_string)));
            if self.2["down"] == json!(true) { return Err("connection refused".into()); }
            Ok(crate::integrations::email::RangeReply { status: self.2["file_status"].as_u64().unwrap_or(206) as u16, content_type: self.2["mime"].as_str().map(str::to_string),
                content_range: Some("bytes 0-1/2".into()), content_length: Some("2".into()), body: "hi".into() })
        }
    }

    async fn at(app: &Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        use tower::ServiceExt;
        let req = axum::http::Request::builder().method(method).uri(path).header("content-type", "application/json").header("range", "bytes=0-")
            .body(axum::body::Body::from(body.map(|b| b.to_string()).unwrap_or_default())).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn two_libraries_are_kept_side_by_side_and_one_is_read_at_a_time() {
        let home = tempfile::tempdir().unwrap();
        let docs = json!({"namespace_name": "Mine", "results": [
            {"document_id": "d1", "photo_id": "p1", "media_type": "video", "image_url": "/data/a b.jpg", "taken_at": 5.0},
            {"document_id": "d2", "photo_id": "p1", "media_type": "video", "image_url": "https://s3/x.jpg", "taken_at": 5.0},
            {"document_id": "d3", "photo_id": "p3", "media_type": "photo", "image_url": "https://s3/y.jpg", "taken_at": 4.0},
            {"document_id": "d4"}]});
        let m = Arc::new(Mock(Mutex::new(vec![]), 200, docs));
        let a = app(home.path(), m.clone());
        assert_eq!(at(&a, "GET", "/api/photos/library", None).await.0, StatusCode::CONFLICT);
        assert_eq!(at(&a, "GET", "/api/photos/other", None).await.0, StatusCode::NOT_FOUND);
        for (p, e) in [("minipeek", "http://127.0.0.1:8088"), ("mixpeek", "https://api.mixpeek.com")] {
            assert_eq!(at(&a, "POST", &format!("/api/photos/{p}"), Some(json!({"endpoint": e, "namespace": format!("ns_{p}")}))).await.0, StatusCode::OK);
        }
        let (_, v) = at(&a, "GET", "/api/photos/connections", None).await;
        assert_eq!(v["active"], json!("mixpeek"), "the one connected last");
        assert_eq!(v["connections"].as_array().unwrap().iter().filter(|c| c["configured"] == json!(true)).count(), 2);

        let (_, v) = at(&a, "GET", "/api/photos/library", None).await;
        assert_eq!((v["provider"].as_str(), v["skipped"].as_u64(), v["next"].as_u64()), (Some("mixpeek"), Some(1), Some(4)));
        assert_eq!(v["items"][1]["thumb"], json!("https://s3/x.jpg"));

        assert_eq!(at(&a, "POST", "/api/photos/active", Some(json!({"provider": "minipeek"}))).await.0, StatusCode::OK);
        let (_, v) = at(&a, "GET", "/api/photos/library", None).await;
        assert_eq!(v["items"][0]["thumb"], json!("/api/photos/media?provider=minipeek&ref=%2Fdata%2Fa%20b.jpg"));
        assert!(m.0.lock().unwrap().last().unwrap().0.starts_with("http://127.0.0.1:8088/v1/collections/photos/documents/list#ns_minipeek"));

        // A search is read for its medium, and a video answers once.
        let (_, v) = at(&a, "GET", "/api/photos/search?q=videos%20of%20the%20beach", None).await;
        assert_eq!((v["read_as"]["media"].as_str(), v["items"].as_array().unwrap().len()), (Some("video"), 1));
        let (_, v) = at(&a, "GET", "/api/photos/search?q=videos%20of%20the%20beach&without=media", None).await;
        assert_eq!(v["items"].as_array().unwrap().len(), 2);

        // Like d1: not d1, nor d2, another moment of the same video.
        let (_, v) = at(&a, "GET", "/api/photos/similar?id=d1", None).await;
        assert_eq!(v["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap()).collect::<Vec<_>>(), ["d3"]);
        assert!(m.0.lock().unwrap().last().unwrap().0.contains("/v1/retrievers/photo_similar/execute"));
        assert_eq!(at(&a, "GET", "/api/photos/similar", None).await.0, StatusCode::BAD_REQUEST);

        assert_eq!(at(&a, "DELETE", "/api/photos/minipeek", None).await.0, StatusCode::OK);
        let (_, v) = at(&a, "GET", "/api/photos/connections", None).await;
        assert_eq!(v["active"], json!("mixpeek"), "forgetting the active one falls back to the other");
    }

    #[tokio::test]
    async fn media_comes_from_the_library_a_chunk_at_a_time_and_only_as_a_picture_or_video() {
        for (mime, want) in [("video/mp4", StatusCode::PARTIAL_CONTENT), ("text/html", StatusCode::UNSUPPORTED_MEDIA_TYPE), ("image/svg+xml", StatusCode::UNSUPPORTED_MEDIA_TYPE)] {
            let home = tempfile::tempdir().unwrap();
            let m = Arc::new(Mock(Mutex::new(vec![]), 200, json!({"mime": mime})));
            let a = app(home.path(), m.clone());
            at(&a, "POST", "/api/photos/minipeek", Some(json!({"endpoint": "http://127.0.0.1:8088", "namespace": "n"}))).await;
            assert_eq!(at(&a, "GET", "/api/photos/media?provider=minipeek&ref=/x%26y.mp4", None).await.0, want);
            let last = m.0.lock().unwrap().last().unwrap().clone();
            assert_eq!(last, ("http://127.0.0.1:8088/ui/media?ns=n&ref=%2Fx%26y.mp4".into(), Some("bytes=0-4194303".into())));
        }
        // A library's error page never reaches amux's origin, and a library
        // that does not answer is the one named.
        for (reply, want, named) in [
            (json!({"mime": "text/html", "file_status": 404}), StatusCode::NOT_FOUND, Value::Null),
            (json!({"down": true}), StatusCode::BAD_GATEWAY, json!("mixpeek")),
        ] {
            use tower::ServiceExt;
            let home = tempfile::tempdir().unwrap();
            let a = app(home.path(), Arc::new(Mock(Mutex::new(vec![]), 200, reply)));
            at(&a, "POST", "/api/photos/mixpeek", Some(json!({"endpoint": "https://api.mixpeek.com", "namespace": "n"}))).await;
            let req = axum::http::Request::builder().uri("/api/photos/media?provider=mixpeek&ref=x").body(axum::body::Body::empty()).unwrap();
            let resp = a.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), want);
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
            assert!(!bytes.starts_with(b"hi"));
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null)["provider"], named);
        }
        assert_eq!(bounded("bytes=10-20").as_deref(), Some("bytes=10-20"));
        assert_eq!((bounded("bytes=-5"), bounded("bytes=9-3"), bounded("lines=0-")), (None, None, None));
        assert_eq!(bounded(&format!("bytes={}-", u64::MAX)), None);
    }

    async fn call(app: &Router, method: &str, body: Option<Value>, query: &str) -> (StatusCode, Value) {
        use tower::ServiceExt;
        let req = axum::http::Request::builder().method(method).uri(format!("/api/photos/mixpeek{query}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.map(|b| b.to_string()).unwrap_or_default())).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn app(home: &std::path::Path, mock: Arc<Mock>) -> Router {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState {
            store: Arc::new(crate::db::Store::open(&dir.path().join("p.db")).unwrap()),
            started: std::time::Instant::now(), build_hash: "test".into(), auth_token: None,
            reconciled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        std::mem::forget(dir);
        routes_with(Arc::new(PhotosCtx { home: home.to_path_buf(), http: mock })).with_state(state)
    }

    #[tokio::test]
    async fn a_connection_is_saved_only_when_its_key_can_read_the_namespace_and_the_key_never_comes_back() {
        let home = tempfile::tempdir().unwrap();
        let ok = Arc::new(Mock(Mutex::new(vec![]), 200, json!({"namespace_id": "ns_1", "namespace_name": "Family photos"})));
        let a = app(home.path(), ok.clone());
        let (st, v) = call(&a, "GET", None, "").await;
        assert_eq!((st, v["configured"].clone()), (StatusCode::OK, json!(false)));

        let (st, v) = call(&a, "POST", Some(json!({"endpoint": "https://mx.example.com/v1/", "api_key": "sk_test_1", "namespace": "ns_1"})), "").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["status"], json!("connected"));
        assert_eq!(v["namespace_name"], json!("Family photos"));
        assert_eq!(v["key_set"], json!(true));
        assert!(!v.to_string().contains("sk_test_1"), "the key never comes back: {v}");
        assert_eq!(ok.0.lock().unwrap()[0], ("https://mx.example.com/v1/namespaces/ns_1".to_string(), Some("sk_test_1".into())));

        let (_, v) = call(&a, "GET", None, "?check=1").await;
        assert_eq!(v["status"], json!("connected"));
        assert!(!v.to_string().contains("sk_test_1"));
        // A re-check with no key typed keeps the saved one.
        let (st, _) = call(&a, "POST", Some(json!({"endpoint": "https://mx.example.com", "namespace": "ns_1"})), "").await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(ok.0.lock().unwrap().last().unwrap().1, Some("sk_test_1".into()));

        let (_, v) = call(&a, "DELETE", None, "").await;
        assert_eq!(v["configured"], json!(false));
        let (_, v) = call(&a, "GET", None, "").await;
        assert_eq!(v["configured"], json!(false));
    }

    #[tokio::test]
    async fn a_refused_key_a_missing_namespace_or_no_answer_saves_nothing_and_says_which() {
        for (http, status, field) in [(401, "key_rejected", "api_key"), (404, "namespace_not_found", "namespace"), (0, "unreachable", "endpoint")] {
            let home = tempfile::tempdir().unwrap();
            let a = app(home.path(), Arc::new(Mock(Mutex::new(vec![]), http, json!({}))));
            let (st, v) = call(&a, "POST", Some(json!({"endpoint": "http://localhost:8000", "api_key": "k", "namespace": "ns"})), "").await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
            assert_eq!(v["status"], json!(status));
            assert_eq!(v["field"], json!(field));
            assert!(!home.path().join("photos/mixpeek.json").exists());
        }
        let home = tempfile::tempdir().unwrap();
        let a = app(home.path(), Arc::new(Mock(Mutex::new(vec![]), 200, json!({}))));
        let (st, v) = call(&a, "POST", Some(json!({"endpoint": "localhost:8000", "namespace": "ns"})), "").await;
        assert_eq!((st, v["field"].clone()), (StatusCode::BAD_REQUEST, json!("endpoint")));
        let (st, v) = call(&a, "POST", Some(json!({"endpoint": "http://localhost:8000", "namespace": "../x"})), "").await;
        assert_eq!((st, v["field"].clone()), (StatusCode::BAD_REQUEST, json!("namespace")));
    }
}
