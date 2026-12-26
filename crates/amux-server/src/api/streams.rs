//! `/api/streams`: fast data that never ends, for any app allowed to it (docs/platform/building-a-feature.md).
//!
//! `stream_store` keeps it. This decides who may: each request asks `access::allow` for one verb, and a
//! reader waiting for news is asked about again each time there is some, so taking a grant away ends a live
//! view too. Only this module opens a stream's file.
//!
//! - `POST /` `{app, name, fields, keep_hours, max_mb}` makes one. The limits have to be given.
//! - `POST /{id}/events` `{events: [...]}` adds a batch.
//! - `GET /{id}/events?after=&limit=&wait=&only=` reads. `after` is the number of the last event seen; without
//!   it, the newest. `wait` holds the answer up to 25 seconds for something new, which is the live view.
//! - `GET /{id}` says what it holds, and `DELETE /{id}` ends it, for whoever may share it.
//!
//! A reader who may see only its own events can tell from the gaps in their numbers that others wrote, and about
//! how much. Nothing else of the others' is told.
//!
//! All streams together may hold a tenth of the free disk, or `AMUX_STREAMS_MAX_GB`.
//!
//! Log signal: `stream_made`, `stream_ended`, `stream_write_refused`, `stream_sweep`.

use super::access::{self, No, Res};
use super::stream_store::{self as store, Fault, Marks, Want};
use super::AppState;
use amux_core::access::{Allowed, Artifact, Caller, Kind, Role, Verb, OWNER};
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const DIR: &str = "streams";
const MAX_BATCH: usize = 8 * 1024 * 1024;
const MAX_WAIT: u64 = 25;
/// What one maker's streams may hold together, in MB.
const MAKER_MB: i64 = 2_048;
const OWNER_MB: i64 = 10_240;
/// Readers held waiting at once, for one party and in all. Each holds a task, and a busy stream wakes them all.
const WAITS_EACH: usize = 4;
const WAITS_ALL: usize = 256;

/// What all streams together may hold, in MB: the setting, or a tenth of the disk that is free.
fn host_mb(setting: Option<&str>, free_gb: Option<f64>) -> i64 {
    match setting.and_then(|s| s.trim().parse::<i64>().ok()).filter(|gb| *gb >= 0) {
        Some(gb) => gb.saturating_mul(1024),
        // A disk that could not be read is taken for a small one.
        None => (free_gb.unwrap_or(20.0) * 1024.0 / 10.0) as i64,
    }
}

/// A place among the held readers, given back when it is dropped.
struct Held(String);
fn waiting() -> std::sync::MutexGuard<'static, HashMap<String, usize>> {
    static WAITING: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    WAITING.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner())
}
impl Held {
    fn take(who: &str, each: usize, all: usize) -> Option<Held> {
        let mut w = waiting();
        if w.values().sum::<usize>() >= all || w.get(who).is_some_and(|n| *n >= each) {
            return None;
        }
        *w.entry(who.to_string()).or_insert(0) += 1;
        Some(Held(who.to_string()))
    }
}
impl Drop for Held {
    fn drop(&mut self) {
        let mut w = waiting();
        if let Some(n) = w.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                w.remove(&self.0);
            }
        }
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(all).post(create))
        .route("/{id}", get(describe).delete(end))
        .route("/{id}/events", post(add).layer(DefaultBodyLimit::max(MAX_BATCH)).get(read))
}

/// The id of a stream that was just added to.
fn news() -> &'static tokio::sync::broadcast::Sender<String> {
    static NEWS: OnceLock<tokio::sync::broadcast::Sender<String>> = OnceLock::new();
    NEWS.get_or_init(|| tokio::sync::broadcast::channel(1024).0)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn internal(e: impl std::fmt::Display) -> No {
    tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "stream_store_failed", "a stream could not be read or written");
    No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the stream could not be read or written")
}
impl From<Fault> for No {
    fn from(f: Fault) -> No {
        match f {
            Fault::Bad(why) => No::bad(why),
            Fault::TooFast => {
                tracing::warn!(measured = true, n_considered = 1, verdict = "stream_write_refused", "a stream was sent more than its pace");
                No::new(StatusCode::TOO_MANY_REQUESTS, "too_fast", "that is more than this stream takes in a minute, a tenth of its size; none of it was kept")
            }
            Fault::Store(e) => internal(e),
        }
    }
}

fn file_of(id: &str) -> Res<PathBuf> {
    // An id is ours (`access::new_id`), and this keeps it so.
    if !id.starts_with("a_") || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(No::gone());
    }
    Ok(crate::config::amux_home().join(DIR).join(format!("{id}.db")))
}

fn connect(id: &str, make: bool) -> Res<Connection> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if make {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let c = Connection::open_with_flags(file_of(id)?, flags).map_err(internal)?;
    c.busy_timeout(Duration::from_secs(5)).map_err(internal)?;
    c.pragma_update(None, "journal_mode", "WAL").map_err(internal)?;
    // A power cut may lose the last moments of a stream and never damage it.
    c.pragma_update(None, "synchronous", "NORMAL").map_err(internal)?;
    Ok(c)
}

/// The one way into a stream that exists: with leave for this verb on it.
fn open(a: &Allowed, verb: Verb) -> Res<Connection> {
    if a.verb() != verb || a.artifact().kind != Kind::Stream {
        return Err(internal(format!("leave for {:?} was used for {verb:?}", a.verb())));
    }
    connect(&a.artifact().id, false)
}

fn discard(id: &str) {
    let Ok(f) = file_of(id) else { return };
    for tail in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{tail}", f.display()));
        if let Err(e) = std::fs::remove_file(&p) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(file = %p.display(), error = %e, measured = true, n_considered = 1, verdict = "stream_file_left", "a stream that ended left a file behind");
            }
        }
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Res<T> + Send + 'static) -> Res<T> {
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| Err(internal(e)))
}

async fn leave(state: &AppState, headers: &HeaderMap, id: &str, verb: Verb) -> Res<Allowed> {
    let (headers, id) = (headers.clone(), id.to_string());
    access::reading(state, move |conn| access::allow(conn, &access::caller(conn, &headers)?, &id, Kind::Stream, verb)).await
}

/// Whose events this leave covers.
fn mine(a: &Allowed) -> Marks {
    let mut m: Marks = [None, None, None];
    for (r, who) in a.conditions() {
        m[r as usize] = Some(who.to_string());
    }
    m
}

async fn all(State(state): State<AppState>, headers: HeaderMap) -> Response {
    access::reading(&state, move |conn| {
        let c = access::caller(conn, &headers)?;
        let s: Vec<Value> = access::readable(conn, &c, Kind::Stream)?.into_iter().map(|e| json!({ "id": e.artifact.id, "alias": e.alias })).collect();
        Ok(Json(json!({ "streams": s })))
    }).await.into_response()
}

#[derive(Deserialize)]
struct New {
    app: String,
    name: String,
    /// `[["host", "text"], ...]`, in order.
    fields: Vec<(String, String)>,
    keep_hours: i64,
    max_mb: i64,
}

/// A new stream for an app, by somebody proven, within what they and this machine may hold.
pub(super) fn make(conn: &Connection, c: &Caller, app: &str, name: &str, fields: &[(String, String)], keep_hours: i64, max_mb: i64) -> Res<(Artifact, String)> {
    let alias = super::tables::under_app(conn, c, Kind::Stream, app, name)?;
    let (by, owner) = (access::named(c), c.person_proven && c.person.as_deref() == Some(OWNER));
    // Writes go one at a time, so two asked for together cannot both take the last of the room.
    let mine = access::made_by(conn, Kind::Stream, &by)?;
    let (mut held, mut every) = (0, 0);
    for id in access::all_of(conn, Kind::Stream)? {
        let mb = store::describe(&connect(&id, false)?)?["max_mb"].as_i64().unwrap_or(0);
        every += mb;
        if mine.contains(&id) {
            held += mb;
        }
    }
    let room = host_mb(std::env::var("AMUX_STREAMS_MAX_GB").ok().as_deref(), crate::runtime_jobs::host_guard::disk_free_gb());
    if max_mb > 0 && every.saturating_add(max_mb) > room {
        tracing::warn!(by = %by, every, room, asked = max_mb, measured = true, n_considered = 1, verdict = "stream_host_limit", "all streams together would hold more than this machine gives them");
        return Err(No::new(StatusCode::INSUFFICIENT_STORAGE, "host_limit", format!("streams on this machine may hold {room} MB together and {every} MB is taken")));
    }
    if held.saturating_add(max_mb) > if owner { OWNER_MB } else { MAKER_MB } {
        tracing::warn!(by = %by, held, asked = max_mb, measured = true, n_considered = 1, verdict = "stream_space_limit", "a maker's streams would hold more than they may");
        return Err(No::new(StatusCode::TOO_MANY_REQUESTS, "space_limit", format!("your streams already hold up to {held} MB; end one or ask for less")));
    }
    std::fs::create_dir_all(crate::config::amux_home().join(DIR)).map_err(internal)?;
    let a = access::register(conn, c, &alias, DIR, Some(&format!("app:{}", app)))?;
    let shape = store::Shape { fields, keep_hours, max_mb };
    if let Err(e) = connect(&a.id, true).and_then(|f| Ok(store::create(&f, &shape)?)) {
        discard(&a.id);
        access::unregister(conn, &a.id)?;
        return Err(e);
    }
    tracing::info!(stream = %a.id, by = %by, keep_hours = keep_hours, max_mb = max_mb, measured = true, n_considered = 1, verdict = "stream_made", "a stream was made");
    Ok((a, alias.to_string()))
}

async fn create(State(state): State<AppState>, headers: HeaderMap, Json(n): Json<New>) -> Response {
    access::writing(&state, "artifact", move |conn| {
        let c = access::caller(conn, &headers)?;
        let (a, alias) = make(conn, &c, &n.app, &n.name, &n.fields, n.keep_hours, n.max_mb)?;
        Ok(((StatusCode::CREATED, Json(json!({ "id": a.id, "alias": alias }))), a.id))
    }).await.into_response()
}

#[derive(Deserialize)]
struct Batch {
    events: Vec<Map<String, Value>>,
}

/// Add events, all or none, and tell whoever is waiting.
pub(super) fn put(a: &Allowed, events: &[Map<String, Value>]) -> Res<Value> {
    let by: Marks = [Role::Person, Role::Worker, Role::App].map(|r| a.mark(r).map(str::to_string));
    let done = store::append(&mut open(a, Verb::Add)?, &by, events, now_ms())?;
    // Nobody listening is not a failure.
    news().send(a.artifact().id.clone()).ok();
    Ok(json!({ "first": done.first, "last": done.last, "dropped": done.dropped }))
}

/// The newest events this leave covers, with exactly these fields.
pub(super) fn newest(a: &Allowed, limit: usize, only: Vec<(String, Value)>) -> Res<Value> {
    let p = page(a, None, limit, &only)?;
    Ok(json!({ "events": p.events, "next": p.next, "more": p.more }))
}

async fn add(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>, Json(b): Json<Batch>) -> Response {
    let r = async {
        let a = leave(&state, &headers, &id, Verb::Add).await?;
        blocking(move || put(&a, &b.events).map(Json)).await
    };
    let r: Res<Json<Value>> = r.await;
    r.into_response()
}

#[derive(Deserialize)]
struct Ask {
    after: Option<i64>,
    limit: Option<usize>,
    wait: Option<u64>,
    /// `{"host": "x"}`: only events with exactly these.
    only: Option<String>,
}

/// One page as this leave allows it: its writers, and its fields.
fn page(a: &Allowed, after: Option<i64>, limit: usize, only: &[(String, Value)]) -> Res<store::Page> {
    if only.iter().any(|(f, _)| !a.column(f)) {
        return Err(No::bad("that is not a field of this stream"));
    }
    let mut p = store::read(&open(a, Verb::Read)?, &mine(a), &Want { after, limit, only }, now_ms())?;
    for e in p.events.iter_mut().filter_map(Value::as_object_mut) {
        e.retain(|k, _| matches!(k.as_str(), "n" | "at") || a.column(k));
    }
    Ok(p)
}

async fn read(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>, Query(q): Query<Ask>) -> Response {
    let r = async {
        let only: Vec<(String, Value)> = match &q.only {
            Some(t) => serde_json::from_str::<Map<String, Value>>(t).map_err(|_| No::bad("only is an object of fields and values"))?.into_iter().collect(),
            None => vec![],
        };
        // Before the first look, so nothing written in between is waited for in vain.
        let mut heard = news().subscribe();
        let until = tokio::time::Instant::now() + Duration::from_secs(q.wait.unwrap_or(0).min(MAX_WAIT));
        let mut after = q.after;
        let mut place: Option<Held> = None;
        loop {
            let a = leave(&state, &headers, &id, Verb::Read).await?;
            if q.wait.unwrap_or(0) > 0 && place.is_none() {
                let who = [Role::Person, Role::Worker, Role::App].map(|r| a.mark(r).unwrap_or("-")).join(" ");
                place = Held::take(&who, WAITS_EACH, WAITS_ALL);
                if place.is_none() {
                    tracing::warn!(who = %who, measured = true, n_considered = 1, verdict = "stream_waits_limit", "too many reads were being held open");
                    return Err(No::new(StatusCode::TOO_MANY_REQUESTS, "too_many_waiting", "you have as many held reads as you may; read without wait, or close one"));
                }
            }
            let (key, only, limit) = (a.artifact().id.clone(), only.clone(), q.limit.unwrap_or(500));
            let p = blocking(move || page(&a, after, limit, &only)).await?;
            if !p.events.is_empty() || p.more || p.missed.is_some_and(|m| m > 0) || !woken(&mut heard, &key, until).await {
                return Ok(Json(json!({ "events": p.events, "next": p.next, "missed": p.missed, "more": p.more })));
            }
            after = Some(p.next);
            // A busy stream wakes a reader a few times a second and not once a batch.
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    };
    let r: Res<Json<Value>> = r.await;
    r.into_response()
}

/// Wait for this stream to be added to. False when the time is up.
async fn woken(heard: &mut tokio::sync::broadcast::Receiver<String>, id: &str, until: tokio::time::Instant) -> bool {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        match tokio::time::timeout_at(until, heard.recv()).await {
            Ok(Ok(which)) if which != id => {}
            // Too much news to follow: look again, since some of it may be this stream's.
            Ok(Ok(_) | Err(RecvError::Lagged(_))) => return true,
            Ok(Err(RecvError::Closed)) | Err(_) => return false,
        }
    }
}

async fn describe(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    let r = async {
        let a = leave(&state, &headers, &id, Verb::Read).await?;
        blocking(move || {
            let mut d = store::describe(&open(&a, Verb::Read)?)?;
            if let Some(f) = d["fields"].as_array_mut() {
                f.retain(|f| f["name"].as_str().is_some_and(|n| a.column(n)));
            }
            if !a.conditions().is_empty() {
                // How much others send is theirs.
                d = json!({ "fields": d["fields"], "keep_hours": d["keep_hours"], "max_mb": d["max_mb"], "measured": false });
            }
            Ok(Json(d))
        }).await
    };
    let r: Res<Json<Value>> = r.await;
    r.into_response()
}

async fn end(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    let r: Res<(Artifact, String)> = access::writing(&state, "artifact", move |conn| {
        let c = access::caller(conn, &headers)?;
        let a = access::allow(conn, &c, &id, Kind::Stream, Verb::Share)?.artifact().clone();
        access::retire(conn, &a.id, &access::named(&c))?;
        let key = a.id.clone();
        Ok(((a, access::named(&c)), key))
    }).await;
    match r {
        Ok((a, by)) => {
            tracing::info!(stream = %a.id, by = %by, measured = true, n_considered = 1, verdict = "stream_ended", "a stream was ended and its events deleted");
            let id = a.id.clone();
            match blocking(move || { discard(&id); Ok(()) }).await {
                Ok(()) => Json(json!({ "ended": a.id })).into_response(),
                Err(e) => e.into_response(),
            }
        }
        Err(e) => e.into_response(),
    }
}

/// Delete what is past its time in every stream. Reads never show it, so this only frees the disk.
pub(crate) async fn sweep(state: &AppState) {
    let ids = match state.store.read_async(|c| Ok(access::all_of(c, Kind::Stream)?)).await {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "stream_sweep", "the streams could not be listed");
            return;
        }
    };
    let n = ids.len();
    let done = blocking(move || {
        let (mut freed, mut failed) = (0, 0);
        for id in ids {
            match connect(&id, false).and_then(|mut c| Ok(store::sweep(&mut c, now_ms())?)) {
                Ok(b) => freed += b,
                Err(_) => failed += 1,
            }
        }
        Ok((freed, failed))
    }).await;
    if let Ok((freed, failed)) = done {
        tracing::info!(freed_bytes = freed, failed, measured = failed == 0, n_considered = n, verdict = "stream_sweep", "events past their time were deleted");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::worker_identity;
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::Arc;
    use std::time::Instant;
    use tower::ServiceExt;

    const LANE: &str = "probe";
    #[derive(Clone, Copy)]
    enum As {
        Owner,
        Member(&'static str),
        Worker,
    }
    struct Rig {
        app: Router,
        token: String,
        home: PathBuf,
    }
    /// Held by the test itself: the home it sets is for one test at a time, and cannot go to another thread.
    type Kept = (super::super::settings::test_env::HomeGuard, tempfile::TempDir);
    impl Rig {
        fn new() -> (Arc<Rig>, Kept) {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let guard = super::super::settings::test_env::set_home(&home);
            let state = super::super::conversations::tests::test_state(dir.path());
            let app = Router::new().nest("/api/streams", routes()).nest("/api/access", access::routes()).nest("/api/tables", super::super::tables::routes()).with_state(state);
            (Arc::new(Rig { app, token: worker_identity::mint(&home, LANE).unwrap(), home }), (guard, dir))
        }
        async fn call(&self, who: As, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
            let b = Request::builder().method(method).uri(uri).header("content-type", "application/json");
            let b = match who {
                As::Owner => b.header("x-amux-internal-owner-proof", "1"),
                As::Member(m) => b.header("x-amux-local-member-verified", "1").header("x-amux-local-member-actor", m),
                As::Worker => b.header("x-amux-session", LANE).header(worker_identity::TOKEN_HEADER, self.token.as_str()),
            };
            let r = self.app.clone().oneshot(b.body(Body::from(body.to_string())).unwrap()).await.unwrap();
            let s = r.status();
            (s, serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 22).await.unwrap()).unwrap_or(Value::Null))
        }
        async fn make(&self, name: &str, max_mb: i64) -> (StatusCode, Value) {
            self.call(As::Owner, "POST", "/api/streams", json!({ "app": "net", "name": name, "fields": [["host", "text"], ["secret", "text"], ["bytes", "whole"]], "keep_hours": 1, "max_mb": max_mb })).await
        }
        async fn stream(&self) -> String {
            let (s, v) = self.make("packets", 10).await;
            assert_eq!(s, StatusCode::CREATED, "{v}");
            v["id"].as_str().unwrap().into()
        }
        async fn add(&self, who: As, id: &str, host: &str) -> (StatusCode, Value) {
            self.call(who, "POST", &format!("/api/streams/{id}/events"), json!({ "events": [{ "host": host, "secret": "s3", "bytes": 1 }] })).await
        }
        async fn read(&self, who: As, id: &str, q: &str) -> (StatusCode, Value) {
            self.call(who, "GET", &format!("/api/streams/{id}/events?{q}"), Value::Null).await
        }
        async fn grant(&self, id: &str, who: &str, verbs: &[&str], more: Value) -> String {
            let mut g = json!({ "artifact": id, "principal": who, "verbs": verbs, "rows": "all", "reason": "test" });
            g.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            let (s, v) = self.call(As::Owner, "POST", "/api/access/grants", g).await;
            assert_eq!(s, StatusCode::CREATED, "{v}");
            v["id"].as_str().unwrap().into()
        }
    }
    const X: As = As::Member("x@y.example");

    #[tokio::test]
    async fn without_a_grant_a_stream_is_not_there() {
        let (r, _kept) = Rig::new();
        let id = r.stream().await;
        assert_eq!(r.add(As::Owner, &id, "a").await.0, StatusCode::OK);
        for who in [X, As::Worker] {
            assert_eq!(r.read(who, &id, "").await.0, StatusCode::NOT_FOUND);
            assert_eq!(r.add(who, &id, "forged").await.0, StatusCode::NOT_FOUND);
            assert_eq!(r.call(who, "GET", &format!("/api/streams/{id}"), Value::Null).await.0, StatusCode::NOT_FOUND);
            assert_eq!(r.call(who, "DELETE", &format!("/api/streams/{id}"), Value::Null).await.0, StatusCode::NOT_FOUND);
            assert_eq!(r.call(who, "GET", "/api/streams", Value::Null).await.1["streams"], json!([]));
        }
        assert_eq!(r.call(As::Owner, "GET", &format!("/api/tables/{id}"), Value::Null).await.0, StatusCode::NOT_FOUND, "a stream is not a table");
        r.grant(&id, "person:x@y.example", &["read"], json!({})).await;
        assert_eq!(r.read(X, &id, "").await.1["events"][0]["host"], json!("a"));
        assert!(!r.add(X, &id, "forged").await.0.is_success(), "reading is not adding");
        assert!(!r.call(X, "DELETE", &format!("/api/streams/{id}"), Value::Null).await.0.is_success());
    }

    #[tokio::test]
    async fn a_reader_of_its_own_or_of_some_fields_gets_those_alone() {
        let (r, _kept) = Rig::new();
        let id = r.stream().await;
        r.grant(&id, &format!("worker:{LANE}"), &["read", "add"], json!({ "rows": "own", "alone": true })).await;
        r.add(As::Owner, &id, "the owner's").await;
        assert_eq!(r.add(As::Worker, &id, "the worker's").await.0, StatusCode::OK);
        let (_, v) = r.read(As::Worker, &id, "after=0").await;
        assert_eq!(v["events"].as_array().unwrap().iter().map(|e| e["host"].clone()).collect::<Vec<_>>(), [json!("the worker's")]);
        assert_eq!(r.call(As::Worker, "GET", &format!("/api/streams/{id}"), Value::Null).await.1["events_ever"], Value::Null);
        r.grant(&id, "person:x@y.example", &["read"], json!({ "columns": ["host"] })).await;
        let (_, v) = r.read(X, &id, "").await;
        assert_eq!(v["events"].as_array().unwrap().len(), 2);
        assert!(!v.to_string().contains("s3"), "{v}");
        assert_eq!(r.read(X, &id, "only=%7B%22secret%22%3A%22s3%22%7D").await.0, StatusCode::BAD_REQUEST, "nor can it be guessed at");
        assert!(!r.call(X, "GET", &format!("/api/streams/{id}"), Value::Null).await.1.to_string().contains("secret"));
    }

    #[tokio::test]
    async fn a_waiting_reader_hears_at_once_and_stops_when_its_grant_does() {
        let (r, _kept) = Rig::new();
        let id = r.stream().await;
        let g = r.grant(&id, "person:x@y.example", &["read"], json!({})).await;
        let wait = |after: i64| {
            let (r, id) = (r.clone(), id.clone());
            tokio::spawn(async move { r.read(X, &id, &format!("after={after}&wait=20")).await })
        };
        let (t, w) = (Instant::now(), wait(0));
        tokio::time::sleep(Duration::from_millis(300)).await;
        r.add(As::Owner, &id, "new").await;
        let (_, v) = w.await.unwrap();
        assert_eq!((&v["events"][0]["host"], &v["next"]), (&json!("new"), &json!(1)));
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
        let w = wait(1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(r.call(As::Owner, "DELETE", &format!("/api/access/grants/{g}"), Value::Null).await.0.is_success());
        r.add(As::Owner, &id, "not for x").await;
        let (s, v) = w.await.unwrap();
        assert!(!s.is_success() && !v.to_string().contains("not for x"), "{s} {v}");
        let t = Instant::now();
        assert_eq!(r.read(As::Owner, &id, "after=2&wait=1").await.1["events"], json!([]));
        assert!(t.elapsed() >= Duration::from_millis(900), "it waited");
    }

    #[tokio::test]
    async fn the_limits_are_not_optional_and_one_maker_cannot_fill_the_disk() {
        let (r, _kept) = Rig::new();
        std::env::set_var("AMUX_STREAMS_MAX_GB", "100");
        let no = json!({ "app": "net", "name": "a", "fields": [["host", "text"]] });
        assert!(r.call(As::Owner, "POST", "/api/streams", no).await.0.is_client_error());
        assert_eq!(r.make("zero", 0).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(r.call(As::Owner, "GET", "/api/streams", Value::Null).await.1["streams"], json!([]), "nothing half made");
        for i in 0..10 {
            assert_eq!(r.make(&format!("s{i}"), 1024).await.0, StatusCode::CREATED);
        }
        let (s, v) = r.make("one_more", 1).await;
        std::env::remove_var("AMUX_STREAMS_MAX_GB");
        assert_eq!((s, &v["code"]), (StatusCode::TOO_MANY_REQUESTS, &json!("space_limit")));
    }

    #[test]
    fn the_whole_machine_has_a_limit_too() {
        assert_eq!(host_mb(None, Some(500.0)), 51_200);
        assert_eq!(host_mb(None, None), 2_048, "a disk nobody could read");
        assert_eq!(host_mb(Some("3"), Some(500.0)), 3_072);
        assert_eq!(host_mb(Some("0"), Some(500.0)), 0, "none may be made");
        assert_eq!(host_mb(Some("lots"), Some(100.0)), 10_240);
    }

    #[tokio::test]
    async fn a_stream_that_would_not_fit_the_machine_is_refused() {
        let (r, _kept) = Rig::new();
        std::env::set_var("AMUX_STREAMS_MAX_GB", "1");
        let (a, b, c) = (r.make("a", 1000).await, r.make("b", 25).await, r.make("c", 24).await);
        std::env::remove_var("AMUX_STREAMS_MAX_GB");
        assert_eq!((a.0, b.0, &b.1["code"], c.0), (StatusCode::CREATED, StatusCode::INSUFFICIENT_STORAGE, &json!("host_limit"), StatusCode::CREATED));
    }

    #[test]
    fn places_to_wait_are_counted_for_each_and_for_all_and_given_back() {
        // Other tests wait too, under other names, so the whole is counted from where it stands.
        let four: Vec<_> = (0..4).map(|_| Held::take("t-ann", 4, usize::MAX).unwrap()).collect();
        assert!(Held::take("t-ann", 4, usize::MAX).is_none());
        let bob = Held::take("t-bob", 4, usize::MAX);
        assert!(bob.is_some(), "one party's waiting is not another's");
        assert!(Held::take("t-cat", 4, 5).is_none(), "the whole is full at five");
        drop(four);
        assert!(Held::take("t-ann", 4, usize::MAX).is_some());
        drop(bob);
        assert!(!waiting().contains_key("t-ann") && !waiting().contains_key("t-bob"));
    }

    #[tokio::test]
    async fn a_fifth_held_read_is_refused_and_a_plain_one_is_not() {
        let (r, _kept) = Rig::new();
        let id = r.stream().await;
        r.grant(&id, "person:w@y.example", &["read"], json!({})).await;
        const W: As = As::Member("w@y.example");
        let held: Vec<_> = (0..4).map(|_| { let (r, id) = (r.clone(), id.clone()); tokio::spawn(async move { r.read(W, &id, "after=0&wait=3").await.0 }) }).collect();
        tokio::time::sleep(Duration::from_millis(800)).await;
        let (s, v) = r.read(W, &id, "after=0&wait=3").await;
        assert_eq!((s, &v["code"]), (StatusCode::TOO_MANY_REQUESTS, &json!("too_many_waiting")));
        assert_eq!(r.read(W, &id, "after=0").await.0, StatusCode::OK);
        for h in held {
            assert_eq!(h.await.unwrap(), StatusCode::OK);
        }
        assert_eq!(r.read(W, &id, "after=0&wait=1").await.0, StatusCode::OK, "the places came back");
    }

    #[tokio::test]
    async fn ending_a_stream_deletes_its_file_and_frees_its_name() {
        let (r, _kept) = Rig::new();
        let id = r.stream().await;
        r.add(As::Owner, &id, "a").await;
        let f = r.home.join(DIR).join(format!("{id}.db"));
        assert!(f.exists(), "{}", f.display());
        assert_eq!(r.call(As::Owner, "DELETE", &format!("/api/streams/{id}"), Value::Null).await.0, StatusCode::OK);
        assert!(!f.exists());
        assert_eq!(r.read(As::Owner, &id, "").await.0, StatusCode::NOT_FOUND);
        assert_ne!(r.stream().await, id);
    }
}
