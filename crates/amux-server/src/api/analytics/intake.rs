//! Where websites and apps send events: `/pub/t`. It speaks the capture and flags
//! calls PostHog's own libraries make, so one of those works here by changing its
//! host to `<amux address>/pub/t`. The project key only lets someone add events: it is
//! in every page's source, so nothing here reads anything back but flag values.

use super::store::{self, Event};
use super::{blocking, channel, flags, health, links, now_ms, replay, Db, No, Res};
use crate::api::AppState;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Query as Q, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::io::Read;

const MAX_BODY: usize = 8 * 1024 * 1024;
const MAX_BATCH: usize = 5_000;
const MAX_EVENT: usize = 256 * 1024;

pub fn routes() -> Router<AppState> {
    let cap = || post(capture).options(preflight);
    let flag = || post(decide).options(preflight);
    Router::new()
        .route("/pub/t/a.js", get(script))
        .route("/pub/t/e/", cap())
        .route("/pub/t/i/v0/e/", cap())
        .route("/pub/t/capture/", cap())
        .route("/pub/t/batch/", cap())
        .route("/pub/t/flags/", flag())
        .route("/pub/t/decide/", flag())
        .route("/pub/t/s/", post(replay::intake).options(preflight))
        .route("/pub/t/r.js", get(recorder))
        .route("/pub/t/c", get(settings))
        .layer(DefaultBodyLimit::max(MAX_BODY))
}

/// Any website may send events, so any origin may call. No cookie is read or set.
pub fn cors(mut r: Response) -> Response {
    let h = r.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("POST, OPTIONS"));
    h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("content-type, content-encoding"));
    h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));
    r
}
async fn preflight() -> Response {
    cors(StatusCode::NO_CONTENT.into_response())
}
async fn script() -> Response {
    js(include_str!("a.js"), "public, max-age=3600")
}
/// rrweb's recorder (MIT), which a.js asks for only on a visit that is being recorded.
async fn recorder() -> Response {
    js(include_str!("rrweb-record.js"), "public, max-age=86400")
}
fn js(text: &'static str, keep: &'static str) -> Response {
    let mut r = cors(([(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, keep), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], text).into_response());
    r.headers_mut().insert("cross-origin-resource-policy", HeaderValue::from_static("cross-origin"));
    r
}

#[derive(serde::Deserialize)]
struct Which {
    k: String,
}
/// What a page should do: how many visits to record, and which surveys to show.
async fn settings(Extension(db): Extension<Db>, Q(w): Q<Which>) -> Response {
    let r = blocking(move || {
        let c = db.read()?;
        let Some(p) = store::project_by_key(&c, &w.k)? else { return Ok(json!({})) };
        let b = super::project_body(&c, &p)?.unwrap_or_default();
        Ok(json!({"replay": b["replay"].as_f64().unwrap_or(0.0), "surveys": health::live(&c, &p)?}))
    }).await;
    let mut r = cors(match r { Ok(v) => axum::Json(v).into_response(), Err(e) => e.into_response() });
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=120"));
    r
}

/// The same calls at an app's own address, `<app>/_amux/t/...`. A server behind a
/// sign-in lets the public reach `/pub/<id>/` and nothing beside it, and an app on
/// its own domain sends to that domain. Only this app's key is taken here.
pub async fn at_app(app: &str, method: &axum::http::Method, sub: &str, h: HeaderMap, body: axum::body::Body) -> Response {
    use axum::http::Method;
    if method == Method::OPTIONS {
        return preflight().await;
    }
    if method == Method::GET && sub == "a.js" {
        return script().await;
    }
    if method == Method::GET && sub == "r.js" {
        return recorder().await;
    }
    if method != Method::POST || !["e/", "i/v0/e/", "capture/", "batch/", "flags/", "decide/", "s/"].contains(&sub) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(body) = axum::body::to_bytes(body, MAX_BODY).await else { return cors(StatusCode::PAYLOAD_TOO_LARGE.into_response()) };
    let sent = decode(&body).ok().map(|v| match events(v.clone(), now_ms()) {
        Ok((k, _)) if !k.is_empty() => k,
        _ => first(&v, &["api_key", "token"]).to_string(),
    });
    let name = app.to_string();
    let own = blocking(move || super::app_key(super::shared(), &name, &name)).await;
    // Two failures are not a match: a key that could not be read lets nobody in.
    if !matches!((&own, &sent), (Ok(k), Some(s)) if k == s) {
        return cors(StatusCode::UNAUTHORIZED.into_response());
    }
    let db = Extension(super::shared().clone());
    match sub {
        "flags/" | "decide/" => decide(db, body).await,
        "s/" => replay::intake(db, h, body).await,
        // Tracked links go to our own websites, never into an app's page.
        _ => take(db, None, h, body).await,
    }
}

/// The body as JSON: plain, gzipped, or a base64 form field, as the libraries send it.
pub fn decode(body: &[u8]) -> Res<Value> {
    let bad = || No::bad("body", "That is not an event.");
    let un = |b: &[u8]| -> Res<Vec<u8>> {
        if !b.starts_with(&[0x1f, 0x8b]) {
            return Ok(b.to_vec());
        }
        let mut out = vec![];
        flate2::read::GzDecoder::new(b).take(4 * MAX_BODY as u64 + 1).read_to_end(&mut out).map_err(|_| bad())?;
        if out.len() > 4 * MAX_BODY { Err(bad()) } else { Ok(out) }
    };
    let mut b = un(body)?;
    if b.starts_with(b"data=") {
        let form = url::form_urlencoded::parse(&b).find(|(k, _)| k == "data").map(|(_, v)| v.into_owned()).ok_or_else(bad)?;
        b = un(&base64::engine::general_purpose::STANDARD.decode(form.replace(' ', "+")).map_err(|_| bad())?)?;
    }
    serde_json::from_slice(&b).map_err(|_| bad())
}

fn time(v: &Value) -> Option<i64> {
    match v {
        Value::String(s) => chrono::DateTime::parse_from_rfc3339(s).map(|t| t.timestamp_millis()).ok()
            .or_else(|| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").map(|t| t.and_utc().timestamp_millis()).ok()),
        Value::Number(n) => n.as_i64().map(|n| if n < 100_000_000_000 { n * 1000 } else { n }),
        _ => None,
    }
}

fn first<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter().find_map(|k| v[*k].as_str().filter(|s| !s.is_empty())).unwrap_or("")
}

/// The project key and the events in a body, whichever shape it has.
pub fn events(v: Value, now: i64) -> Res<(String, Vec<Event>)> {
    let mut key = first(&v, &["api_key", "token"]).to_string();
    let sent = time(&v["sent_at"]);
    let list = match v {
        Value::Array(a) => a,
        Value::Object(mut o) => match o.remove("batch") {
            Some(Value::Array(a)) => a,
            _ => vec![Value::Object(o)],
        },
        _ => return Err(No::bad("body", "That is not an event.")),
    };
    if list.len() > MAX_BATCH {
        return Err(No::bad("batch", "Send at most 5000 events at once."));
    }
    let mut out = vec![];
    // Anything in a batch that is not an event is left out, not a reason to fail.
    for mut e in list.into_iter().filter(Value::is_object) {
        let mut props = match e["properties"].take() { Value::Object(o) => o, _ => Map::new() };
        if key.is_empty() {
            key = first(&e, &["api_key", "token"]).to_string();
        }
        if key.is_empty() {
            key = props.get("token").and_then(Value::as_str).unwrap_or("").to_string();
        }
        // The server says these; a page that sends them is guessing.
        for k in ["token", "$ip", "$channel", "$source", "$medium", "$campaign", "$link", "$link_kind", "$link_ref", "$contact"] {
            props.remove(k);
        }
        for k in ["$set", "$set_once"] {
            if e[k].is_object() {
                props.insert(k.into(), e[k].take());
            }
        }
        let mut name: String = first(&e, &["event"]).chars().take(200).collect();
        // PostHog's libraries say which version someone got in a flag call; that is an exposure here.
        if name == "$feature_flag_called" {
            if let (Some(f), Some(v)) = (props.get("$feature_flag").cloned(), props.get("$feature_flag_response").filter(|v| v.is_string()).cloned()) {
                props.insert("$flag".into(), f);
                props.insert("$variant".into(), v);
                name = super::visual::EXPOSURE.into();
            }
        }
        let own = props.get("distinct_id").map(|d| d.as_str().map_or_else(|| d.to_string(), str::to_string));
        let person: String = Some(first(&e, &["distinct_id", "$distinct_id"]).to_string()).filter(|p| !p.is_empty()).or(own).unwrap_or_default().chars().take(400).collect();
        // Session recordings, and flags with no versions, are not events.
        if name.is_empty() || person.is_empty() || name == "$snapshot" || name == "$feature_flag_called" {
            continue;
        }
        // The sender's clock may be wrong: keep how long ago it was, not its time.
        let ts = match (time(&e["timestamp"]), e["offset"].as_i64()) {
            (Some(t), _) => sent.map_or(t, |s| now - (s - t)),
            (None, Some(ago)) => now - ago,
            _ => now,
        };
        let props = Value::Object(props);
        if props.to_string().len() > MAX_EVENT {
            continue;
        }
        let uuid = Some(first(&e, &["uuid"]).to_string()).filter(|u| !u.is_empty()).or_else(|| props["$insert_id"].as_str().map(str::to_string)).unwrap_or_else(|| super::new_id(32));
        out.push(Event { uuid: uuid.chars().take(80).collect(), ts: ts.clamp(0, now + 60_000), event: name, person, props });
    }
    Ok((key, out))
}

async fn capture(State(st): State<AppState>, db: Extension<Db>, h: HeaderMap, body: Bytes) -> Response {
    take(db, Some(st), h, body).await
}
async fn take(Extension(db): Extension<Db>, st: Option<AppState>, h: HeaderMap, body: Bytes) -> Response {
    let r = async {
        let (key, mut list) = events(decode(&body)?, now_ms())?;
        // Cloudflare says which country a visitor is in, on analytics' own domain.
        if let Some(cc) = h.get("cf-ipcountry").and_then(|v| v.to_str().ok()).filter(|c| c.len() == 2 && *c != "XX") {
            for p in list.iter_mut().filter_map(|e| e.props.as_object_mut()) {
                p.entry("$geoip_country_code").or_insert_with(|| json!(cc));
            }
        }
        let origin = h.get(header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::to_string);
        let bot = from_bot(&h);
        blocking(move || {
            let Some(p) = store::project_by_key(&db.read()?, &key)? else {
                tracing::warn!(verdict = "analytics_unknown_key", measured = true, n_considered = list.len(), "events for a project key amux does not have");
                return Ok(Err(No(StatusCode::UNAUTHORIZED, "key", "amux has no project with this key.".into())));
            };
            if super::sites::refuses(&super::project_body(&db.read()?, &p)?.unwrap_or_default(), origin.as_deref()) {
                tracing::info!(project = %p, origin = origin.as_deref().unwrap_or(""), verdict = "analytics_other_site", measured = true, n_considered = list.len(), "events from a page that is not on this project's site were refused");
                return Ok(Err(No(StatusCode::FORBIDDEN, "other_site", "This key belongs to another website.".into())));
            }
            if !bot {
                // Read only when a visit came by a tracked link. amux's database being busy
                // costs the link's name, never the event.
                if let Some(st) = st.filter(|_| list.iter().any(|e| !e.props[links::PARAM].is_null())) {
                    if let Err(e) = st.store.read().map_err(|e| e.to_string()).and_then(|c| links::resolve(&c, &mut list).map_err(|e| e.to_string())) {
                        tracing::warn!(project = %p, error = %e, verdict = "analytics_link_unread", measured = false, n_considered = list.len(), "a tracked link was not looked up");
                    }
                }
                for p in list.iter_mut().filter(|e| e.event == "$pageview").filter_map(|e| e.props.as_object_mut()) {
                    channel::stamp(p);
                }
                db.write(|c| store::add(c, &p, &list))?;
                super::prune(&db, &p);
            }
            Ok(Ok(()))
        }).await?
    }.await;
    cors(match r {
        Ok(()) => axum::Json(json!({"status": 1})).into_response(),
        Err(e) => e.into_response(),
    })
}

/// One rule for events and recordings, so a crawler is in neither.
pub fn from_bot(h: &HeaderMap) -> bool {
    h.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).is_some_and(is_bot)
}

fn is_bot(ua: &str) -> bool {
    let u = ua.to_ascii_lowercase();
    ["bot/", "bot;", "crawler", "spider", "headlesschrome", "lighthouse", "googlebot", "bingbot", "gptbot", "claudebot"].iter().any(|b| u.contains(b))
}

async fn decide(Extension(db): Extension<Db>, body: Bytes) -> Response {
    let r = async {
        let v = decode(&body)?;
        let key = first(&v, &["api_key", "token"]).to_string();
        blocking(move || {
            let c = db.read()?;
            let Some(p) = store::project_by_key(&c, &key)? else {
                return Ok(Err(No(StatusCode::UNAUTHORIZED, "key", "amux has no project with this key.".into())));
            };
            Ok(Ok(flags::answer(&c, &p, first(&v, &["distinct_id"]), &v["person_properties"])?))
        }).await?
    }.await;
    cors(match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => e.into_response(),
    })
}
