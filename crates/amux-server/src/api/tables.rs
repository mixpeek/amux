//! `/api/tables`: shared tables over HTTP (docs/design/table-artifacts.md).
//!
//! Each route finds who asks, asks `access::allow` for one verb, and hands the
//! answer to `table_store`. `{id}` is the permanent id; `GET /api/tables` gives
//! it for each table the caller may read, beside the alias people use.

use super::access::{self, No, Res};
use super::{table_store as store, AppState};
use amux_core::access::{Alias, Allowed, Artifact, Caller, Kind, Verb};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::convert::Infallible;
use std::time::Duration;

/// A feed ends after this long, so who may hear it is found again from scratch.
const FEED_LIFE: Duration = Duration::from_secs(600);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(all).post(create))
        .route("/import", post(import).layer(axum::extract::DefaultBodyLimit::max(super::table_sheet::MAX_BYTES + 1)))
        .route("/{id}/export", get(export))
        .route("/{id}", get(describe))
        .route("/{id}/query", post(query))
        .route("/{id}/rows", post(add))
        .route("/{id}/rows/{key}", patch(change).delete(remove))
        .route("/{id}/fields", post(add_field))
        .route("/{id}/history", get(history))
        .route("/{id}/undo", post(undo))
        .route("/{id}/feed", get(feed))
}

/// Ask for one verb and do one thing with the answer. The question is asked on
/// one of amux's own database connections and the work is not: a slow table
/// must not hold one. The second leave is to read, for a write that has to show
/// the row as it is now.
async fn with(state: &AppState, headers: HeaderMap, id: String, verb: Verb, f: impl FnOnce(&Allowed, Option<&Allowed>) -> Res<Value> + Send + 'static) -> Response {
    let leave = access::reading(state, move |conn| {
        let c = access::caller(conn, &headers)?;
        let a = access::allow(conn, &c, &id, Kind::Table, verb)?;
        let see = matches!(verb, Verb::Change | Verb::Delete).then(|| access::decide(conn, &c, a.artifact(), Verb::Read).ok()).flatten();
        Ok((a, see))
    }).await;
    let (a, see) = match leave {
        Ok(l) => l,
        Err(e) => return e.into_response(),
    };
    super::trace::blocking(move || f(&a, see.as_ref())).await
        .unwrap_or_else(|_| Err(No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the request could not be finished")))
        .map(Json).into_response()
}

async fn all(State(state): State<AppState>, headers: HeaderMap) -> Response {
    access::reading(&state, move |conn| {
        let c = access::caller(conn, &headers)?;
        let t: Vec<Value> = access::readable(conn, &c, Kind::Table)?.into_iter().map(|e| json!({ "id": e.artifact.id, "alias": e.alias })).collect();
        Ok(Json(json!({ "tables": t })))
    }).await.into_response()
}

#[derive(Deserialize)]
struct New {
    app: String,
    name: String,
    fields: Map<String, Value>,
}

async fn create(State(state): State<AppState>, headers: HeaderMap, Json(n): Json<New>) -> Response {
    access::writing(&state, "artifact", move |conn| {
        let c = access::caller(conn, &headers)?;
        let (a, alias) = make(conn, &c, &n.app, &n.name, &kinds(&n.fields))?;
        let id = a.id.clone();
        Ok(((StatusCode::CREATED, Json(json!({ "id": a.id, "alias": alias }))), id))
    }).await.into_response()
}

/// Fields as a request names them. A kind that is not text is refused with the ones that are not kinds.
fn kinds(fields: &Map<String, Value>) -> Vec<(String, String)> {
    fields.iter().map(|(n, k)| (n.clone(), k.as_str().unwrap_or("").to_string())).collect()
}

/// The name for something new kept for an app, once whoever asks is proven and may make it there.
pub(super) fn under_app(conn: &rusqlite::Connection, c: &Caller, kind: Kind, app: &str, name: &str) -> Res<Alias> {
    if !(c.person_proven || c.worker.is_some()) || !c.tokens.is_empty() {
        return Err(No::new(StatusCode::FORBIDDEN, "nobody_proven", "sign in to make one"));
    }
    // `~mia` is what the worker mia keeps for itself. No app can have such a name, so none can be waited for.
    let own = c.worker.as_deref().and_then(|w| w.strip_prefix("worker:")).is_some_and(|w| app.strip_prefix('~') == Some(w));
    if !(own || super::pages::valid_name(app)) || !store::field_name(name) {
        return Err(No::bad("app is an app's name, and name is small letters, digits and _"));
    }
    // A table under an app's name holds what that app writes, so whoever makes it must be the app, its own
    // worker or the owner. Anyone else could lie in wait for the app's data.
    let owner = c.person_proven && c.person.as_deref() == Some(amux_core::access::OWNER);
    let itself = c.app.as_deref().and_then(|a| a.strip_prefix("app:")) == Some(app);
    let its_worker = c.worker.as_deref().and_then(|w| w.strip_prefix("worker:")).is_some_and(|w| super::pages::worker_of(app).as_deref() == Some(w));
    if !(owner || itself || its_worker || own) {
        return Err(No::new(StatusCode::FORBIDDEN, "not_your_app", "only the app, its worker or the owner can make one under its name"));
    }
    if access::made_today(conn, kind, &access::named(c))? >= if owner { 1_000 } else { 50 } {
        tracing::warn!(by = %access::named(c), measured = true, n_considered = 1, verdict = "table_daily_limit", "a maker reached the day's limit of new ones");
        return Err(No::new(StatusCode::TOO_MANY_REQUESTS, "daily_limit", "that is the most one maker can add in a day"));
    }
    let alias = Alias::parse(&format!("{}:{}/{app}.{name}", kind.as_str(), access::workspace())).ok_or_else(|| No::bad("that name cannot be used"))?;
    if access::find(conn, &alias.to_string())?.is_some() {
        return Err(No::new(StatusCode::CONFLICT, "alias_taken", "the app has one with that name"));
    }
    Ok(alias)
}

/// A new table for an app, by somebody proven.
pub(super) fn make(conn: &rusqlite::Connection, c: &Caller, app: &str, name: &str, fields: &[(String, String)]) -> Res<(Artifact, String)> {
    let alias = under_app(conn, c, Kind::Table, app, name)?;
    // The file first: a registered table always has one. One left by a write
    // that was then lost holds no rows and has no name.
    let a = access::register(conn, c, &alias, "shared-tables", Some(&format!("app:{app}")))?;
    if let Err(e) = store::create(&a.id, fields) {
        store::discard(&a.id);
        access::unregister(conn, &a.id)?;
        return Err(e);
    }
    Ok((a, alias.to_string()))
}

#[derive(Deserialize)]
struct Import {
    app: String,
    name: String,
    /// Which sheet of a workbook; the first unless named.
    sheet: Option<String>,
}

/// A spreadsheet becomes a table. Until its rows are in, only its maker and the app it was made for can
/// open it, and a sheet that cannot be kept whole leaves no table behind.
async fn import(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<Import>, body: axum::body::Bytes) -> Response {
    // Two at a time: each may hold a few hundred megabytes while it is read.
    static TURN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let Ok(_turn) = TURN.acquire().await else {
        return No::new(StatusCode::SERVICE_UNAVAILABLE, "internal", "imports are closed").into_response();
    };
    let which = q.sheet.clone();
    let source = super::lineage::outside(&body);
    let sheet = match tokio::task::spawn_blocking(move || super::table_sheet::read(&body, which.as_deref())).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return e.into_response(),
        Err(_) => return No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the sheet could not be read").into_response(),
    };
    let (kinds, columns) = (sheet.kinds(), sheet.columns());
    let made = access::writing(&state, "artifact", move |conn| {
        let c = access::caller(conn, &headers)?;
        let (a, alias) = make(conn, &c, &q.app, &q.name, &kinds)?;
        super::lineage::record(conn, &a.id, &source, amux_core::lineage::How::Imported, &access::named(&c))?;
        let leave = access::decide(conn, &c, &a, Verb::Add).map_err(|w| No::new(StatusCode::FORBIDDEN, w.as_str(), "you may make this table and not add to it"));
        let id = a.id.clone();
        Ok(((a, alias, leave), id))
    }).await;
    let (a, alias, leave) = match made {
        Ok(m) => m,
        Err(e) => return e.into_response(),
    };
    let filled = super::trace::blocking(move || leave.and_then(|l| store::add_many(&l, &sheet.rows))).await
        .unwrap_or_else(|_| Err(No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the rows could not be kept")));
    match filled {
        Ok(n) => {
            tracing::info!(artifact = %a.id, rows = n, measured = true, n_considered = n, verdict = "table_imported", "a spreadsheet became a shared table");
            (StatusCode::CREATED, Json(json!({ "id": a.id, "alias": alias, "rows": n, "columns": columns }))).into_response()
        }
        Err(e) => {
            let id = a.id.clone();
            let gone = access::writing(&state, "artifact", move |conn| { access::unregister(conn, &id)?; Ok(((), id)) }).await;
            store::discard(&a.id);
            tracing::warn!(artifact = %a.id, taken_back = gone.is_ok(), measured = true, n_considered = 1, verdict = "table_import_undone", "an import did not finish, so its table was taken back");
            e.into_response()
        }
    }
}

async fn export(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    let leave = access::reading(&state, move |conn| {
        let c = access::caller(conn, &headers)?;
        access::allow(conn, &c, &id, Kind::Table, Verb::Read)
    }).await;
    let a = match leave {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let made = tokio::task::spawn_blocking(move || store::every(&a, super::table_sheet::MAX_IMPORT_ROWS).map(|(f, r)| super::table_sheet::to_csv(&f, &r))).await
        .unwrap_or_else(|_| Err(No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the file could not be made")));
    match made {
        Ok(csv) => ([
            (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (axum::http::header::CONTENT_DISPOSITION, "attachment; filename=\"table.csv\""),
            (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ], csv).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn describe(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    with(&state, headers, id, Verb::Read, |a, _| store::describe(a)).await
}
async fn query(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>, Json(q): Json<store::Ask>) -> Response {
    with(&state, headers, id, Verb::Read, move |a, _| store::list(a, &q)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    values: Map<String, Value>,
    #[serde(default)]
    version: Option<i64>,
}
async fn add(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>, Json(w): Json<Write>) -> Response {
    with(&state, headers, id, Verb::Add, move |a, _| store::add(a, &w.values)).await
}

fn need(v: Option<i64>) -> Res<i64> {
    v.ok_or_else(|| No::bad("send the version of the row you read"))
}

async fn change(State(state): State<AppState>, headers: HeaderMap, UrlPath((id, key)): UrlPath<(String, i64)>, Json(w): Json<Write>) -> Response {
    with(&state, headers, id, Verb::Change, move |a, see| store::change(a, see, key, need(w.version)?, &w.values)).await
}

#[derive(Deserialize, Default)]
struct Of {
    version: Option<i64>,
    key: Option<i64>,
    before: Option<i64>,
}
async fn remove(State(state): State<AppState>, headers: HeaderMap, UrlPath((id, key)): UrlPath<(String, i64)>, Query(q): Query<Of>) -> Response {
    with(&state, headers, id, Verb::Delete, move |a, see| store::delete(a, see, key, need(q.version)?)).await
}

#[derive(Deserialize)]
struct Field {
    name: String,
    kind: String,
}
async fn add_field(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>, Json(f): Json<Field>) -> Response {
    with(&state, headers, id, Verb::Shape, move |a, _| store::add_field(a, &f.name, &f.kind)).await
}
async fn history(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>, Query(q): Query<Of>) -> Response {
    with(&state, headers, id, Verb::Read, move |a, _| store::history(a, q.key, q.before)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Undo {
    /// `app:repairs`, `worker:mia` or `person:sam@shop.test`.
    by: String,
    /// Only what they wrote from this moment on, as `history` gives it.
    since: Option<String>,
}
async fn undo(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>, Json(u): Json<Undo>) -> Response {
    let leave = access::reading(&state, move |conn| {
        let c = access::caller(conn, &headers)?;
        let ask = |v| access::allow(conn, &c, &id, Kind::Table, v);
        Ok((ask(Verb::Add)?, ask(Verb::Change)?, ask(Verb::Delete)?))
    }).await;
    let (a, c, d) = match leave {
        Ok(l) => l,
        Err(e) => return e.into_response(),
    };
    super::trace::blocking(move || store::undo(&a, &c, &d, &u.by, u.since.as_deref())).await
        .unwrap_or_else(|_| Err(No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the request could not be finished")))
        .map(Json).into_response()
}

/// What a listener is told of one change, or that they may no longer listen.
async fn heard(state: &AppState, c: &Caller, a: &Artifact, ch: store::Change) -> Result<Option<Event>, ()> {
    let (c, a) = (c.clone(), a.clone());
    access::reading(state, move |conn| {
        Ok(match access::decide(conn, &c, &a, Verb::Read) {
            Ok(may) => Ok(store::covers(&may, &ch.marks).then(|| {
                let [person, worker, app] = ch.by;
                Event::default().event("row").data(json!({ "key": ch.key, "version": ch.version, "what": ch.what, "by": { "person": person, "worker": worker, "app": app } }).to_string())
            })),
            Err(_) => Err(()),
        })
    }).await.unwrap_or(Err(()))
}

/// Rows as they change. Leave to read is asked for again at every change, so
/// taking it away ends the feed, and nobody hears of a row they may not see.
async fn feed(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    let mut rx = store::feed().subscribe();
    let who = access::reading(&state, move |conn| {
        let c = access::caller(conn, &headers)?;
        let a = access::allow(conn, &c, &id, Kind::Table, Verb::Read)?.artifact().clone();
        Ok((c, a))
    }).await;
    let (c, a) = match who {
        Ok(w) => w,
        Err(e) => return e.into_response(),
    };
    let (tx, out) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);
    tokio::spawn(async move {
        let end = tokio::time::Instant::now() + FEED_LIFE;
        let say = |name: &str| Ok(Event::default().event(name).data("{}"));
        if tx.send(say("open")).await.is_err() { return; }
        loop {
            let ev = tokio::select! {
                r = tokio::time::timeout_at(end, rx.recv()) => match r {
                    Ok(Ok(ch)) if ch.artifact == a.id => match heard(&state, &c, &a, ch).await {
                        Ok(Some(e)) => Ok(e),
                        Ok(None) => continue,
                        Err(()) => return,
                    },
                    Ok(Ok(_)) => continue,
                    // It fell behind: read the table again.
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => say("reload"),
                    _ => return,
                },
                _ = tx.closed() => return,
            };
            if tx.send(ev).await.is_err() { return; }
        }
    });
    let stream = futures::stream::unfold(out, |mut out| async move { out.recv().await.map(|e| (e, out)) });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(20))).into_response()
}

#[cfg(test)]
mod sheet_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    struct Shop { app: Router, made: std::cell::RefCell<Vec<String>>, _home: super::super::settings::test_env::HomeGuard, _dir: tempfile::TempDir }
    impl Drop for Shop {
        fn drop(&mut self) {
            self.made.borrow().iter().for_each(|id| store::discard(id));
        }
    }
    impl Shop {
        fn new() -> Shop {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let guard = super::super::settings::test_env::set_home(&home);
            let state = super::super::conversations::tests::test_state(dir.path());
            let app = Router::new().nest("/api/tables", routes()).nest("/api/access", access::routes()).with_state(state);
            Shop { app, made: Default::default(), _home: guard, _dir: dir }
        }
        /// `who` is empty for the owner, or a member's address.
        async fn call(&self, who: &str, method: &str, uri: &str, body: impl Into<Body>) -> (StatusCode, String) {
            let b = Request::builder().method(method).uri(uri).header("content-type", "application/json");
            let b = if who.is_empty() { b.header("x-amux-internal-owner-proof", "1") } else { b.header("x-amux-local-member-verified", "1").header("x-amux-local-member-actor", who) };
            let r = self.app.clone().oneshot(b.body(body.into()).unwrap()).await.unwrap();
            let s = r.status();
            let bytes = axum::body::to_bytes(r.into_body(), 1 << 22).await.unwrap();
            (s, String::from_utf8(bytes.to_vec()).unwrap())
        }
        async fn import(&self, name: &str, body: &str) -> (StatusCode, Value) {
            let (s, t) = self.call("", "POST", &format!("/api/tables/import?app=repairs&name={name}"), body.to_string()).await;
            let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
            if let Some(id) = v["id"].as_str() { self.made.borrow_mut().push(id.into()) }
            (s, v)
        }
        async fn tables(&self) -> usize {
            serde_json::from_str::<Value>(&self.call("", "GET", "/api/tables", "").await.1).unwrap()["tables"].as_array().unwrap().len()
        }
    }

    #[tokio::test]
    async fn a_sheet_becomes_a_table_that_answers_and_exports_only_what_the_asker_may_read() {
        let d = Shop::new();
        let (s, v) = d.import("jobs", "Unit,Phone,Cost\r\n4B,0044 20,120.5\r\n5C,007,9\r\n").await;
        assert_eq!((s, &v["rows"]), (StatusCode::CREATED, &json!(2)), "{v}");
        assert_eq!(v["columns"][1], json!({"column": "Phone", "field": "phone", "kind": "text"}));
        let id = v["id"].as_str().unwrap().to_string();
        let (_, q) = d.call("", "POST", &format!("/api/tables/{id}/query"), json!({"sort": "key", "sum": ["cost"]}).to_string()).await;
        let q: Value = serde_json::from_str(&q).unwrap();
        assert_eq!((&q["rows"][0]["values"]["phone"], &q["sums"]["cost"]), (&json!("0044 20"), &json!(129.5)));
        assert_eq!(d.call("", "GET", &format!("/api/tables/{id}/export"), "").await.1, "\"unit\",\"phone\",\"cost\"\r\n\"4B\",\"0044 20\",120.5\r\n\"5C\",\"007\",9.0\r\n");

        // Sam holds a grant to his own rows and two fields. Mallory holds none.
        let grant = json!({"artifact": id, "principal": "person:sam@shop.test", "verbs": ["read", "add"], "rows": "own", "columns": ["unit", "cost"], "reason": "works here"});
        assert_eq!(d.call("", "POST", "/api/access/grants", grant.to_string()).await.0, StatusCode::CREATED);
        let (s, t) = d.call("sam@shop.test", "POST", &format!("/api/tables/{id}/rows"), json!({"values": {"unit": "sams"}}).to_string()).await;
        assert!(s.is_success(), "{t}");
        assert_eq!(d.call("sam@shop.test", "GET", &format!("/api/tables/{id}/export"), "").await, (StatusCode::OK, "\"unit\",\"cost\"\r\n\"sams\",\r\n".into()));
        assert_eq!(d.call("mallory@shop.test", "GET", &format!("/api/tables/{id}/export"), "").await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn undoing_one_writer_leaves_the_others_and_can_itself_be_undone() {
        let d = Shop::new();
        let (_, v) = d.import("jobs", "Unit,Cost\r\n4B,1\r\n").await;
        let id = v["id"].as_str().unwrap().to_string();
        let grant = json!({"artifact": id, "principal": "person:sam@shop.test", "verbs": ["read", "add", "change", "delete"], "rows": "all", "reason": "works here"});
        assert_eq!(d.call("", "POST", "/api/access/grants", grant.to_string()).await.0, StatusCode::CREATED);
        let row = format!("/api/tables/{id}/rows");
        // Sam changes both fields and adds a row; the owner then changes one of those fields.
        assert_eq!(d.call("sam@shop.test", "PATCH", &format!("{row}/1"), json!({"values": {"unit": "XX", "cost": 9}, "version": 1}).to_string()).await.0, StatusCode::OK);
        assert_eq!(d.call("sam@shop.test", "POST", &row, json!({"values": {"unit": "sams"}}).to_string()).await.0, StatusCode::OK);
        assert_eq!(d.call("", "PATCH", &format!("{row}/1"), json!({"values": {"cost": 50}, "version": 2}).to_string()).await.0, StatusCode::OK);
        let undo = |by: &str| json!({ "by": by }).to_string();
        assert_eq!(d.call("mallory@shop.test", "POST", &format!("/api/tables/{id}/undo"), undo("person:sam@shop.test")).await.0, StatusCode::NOT_FOUND);
        let (s, t) = d.call("", "POST", &format!("/api/tables/{id}/undo"), undo("person:sam@shop.test")).await;
        assert_eq!((s, serde_json::from_str::<Value>(&t).unwrap()), (StatusCode::OK, json!({"removed": 1, "put_back": 1, "left": []})));
        assert_eq!(d.call("", "GET", &format!("/api/tables/{id}/export"), "").await.1, "\"unit\",\"cost\"\r\n\"4B\",50\r\n");
        // A second time finds nothing more to take back.
        let (_, t) = d.call("", "POST", &format!("/api/tables/{id}/undo"), undo("person:sam@shop.test")).await;
        assert_eq!(serde_json::from_str::<Value>(&t).unwrap(), json!({"removed": 0, "put_back": 0, "left": []}), "{t}");
    }

    #[tokio::test]
    async fn nobody_makes_a_table_under_an_app_that_is_not_theirs() {
        let d = Shop::new();
        let (s, t) = d.call("mallory@shop.test", "POST", "/api/tables/import?app=repairs&name=jobs", "Unit\r\n4B\r\n").await;
        assert_eq!((s, serde_json::from_str::<Value>(&t).unwrap()["code"].clone()), (StatusCode::FORBIDDEN, json!("not_your_app")));
        assert_eq!(d.call("mallory@shop.test", "POST", "/api/tables", json!({"app": "repairs", "name": "jobs", "fields": {"unit": "text"}}).to_string()).await.0, StatusCode::FORBIDDEN);
        assert_eq!(d.import("jobs", "Unit\r\n4B\r\n").await.0, StatusCode::CREATED, "the name was still free for the app");
    }

    #[tokio::test]
    async fn an_undo_leaves_rows_its_caller_may_not_touch() {
        let d = Shop::new();
        let (_, v) = d.import("jobs", "Unit\r\n4B\r\n").await;
        let id = v["id"].as_str().unwrap().to_string();
        let row = format!("/api/tables/{id}/rows");
        for who in ["sam", "pat"] {
            let g = json!({"artifact": id, "principal": format!("person:{who}@shop.test"), "verbs": ["read", "add", "change", "delete"], "rows": "own", "reason": "works here"});
            assert_eq!(d.call("", "POST", "/api/access/grants", g.to_string()).await.0, StatusCode::CREATED);
        }
        // Sam's row is the newest and goes; Pat's comes after and must not take its key.
        assert!(d.call("sam@shop.test", "POST", &row, json!({"values": {"unit": "sams"}}).to_string()).await.0.is_success());
        assert_eq!(d.call("sam@shop.test", "DELETE", &format!("{row}/2?version=1"), "").await.0, StatusCode::OK);
        let (_, t) = d.call("pat@shop.test", "POST", &row, json!({"values": {"unit": "PATS"}}).to_string()).await;
        assert_eq!(serde_json::from_str::<Value>(&t).unwrap()["key"], json!(3), "a key is never used twice");
        let before = d.call("pat@shop.test", "GET", &format!("/api/tables/{id}/export"), "").await;
        for by in ["person:sam@shop.test", "person:pat@shop.test", "owner"] {
            d.call("sam@shop.test", "POST", &format!("/api/tables/{id}/undo"), json!({ "by": by }).to_string()).await;
        }
        assert_eq!(d.call("pat@shop.test", "GET", &format!("/api/tables/{id}/export"), "").await, before);
        assert!(d.call("", "GET", &format!("/api/tables/{id}/export"), "").await.1.contains("4B"));
    }

    #[tokio::test]
    async fn a_sheet_that_is_refused_leaves_no_table() {
        let d = Shop::new();
        assert_eq!(d.import("jobs", "Unit\r\n\"never closed").await.0, StatusCode::BAD_REQUEST);
        assert_eq!(d.tables().await, 0);
        assert_eq!(d.import("jobs", "Unit\r\n4B\r\n").await.0, StatusCode::CREATED);
        assert_eq!(d.import("jobs", "Unit\r\n5C\r\n").await.0, StatusCode::CONFLICT, "a second import never replaces the first");
        assert_eq!(d.tables().await, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use amux_core::access::{Grant, Refused, Rows};
    use axum::http::HeaderValue;

    fn who(person: &str, worker: &str, app: &str) -> Caller {
        let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
        Caller { person: some(person), worker: some(worker), app: some(app), person_proven: !person.is_empty(), ..Caller::default() }
    }
    /// A worker, naming somebody in its own file.
    fn says(person: &str, worker: &str) -> Caller {
        Caller { person_proven: false, ..who(person, worker, "") }
    }
    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }
    struct Desk {
        state: AppState,
        table: Artifact,
        _dir: tempfile::TempDir,
    }
    impl Drop for Desk {
        fn drop(&mut self) {
            store::discard(&self.table.id);
        }
    }
    impl Desk {
        /// The owner's repairs table, made for the app `repairs`.
        async fn new() -> Desk {
            let dir = tempfile::tempdir().unwrap();
            let state = super::super::conversations::tests::test_state(dir.path());
            let table = access::writing(&state, "artifact", |c| {
                let a = access::register(c, &who("owner", "", ""), &Alias::parse("table:main/repairs.jobs").unwrap(), "shared-tables", Some("app:repairs"))?;
                store::create(&a.id, &kinds(&map(json!({"unit": "text", "cost": "number", "done": "yes-no"}))))?;
                let id = a.id.clone();
                Ok((a, id))
            }).await.unwrap();
            Desk { state, table, _dir: dir }
        }
        async fn give(&self, to: &str, verbs: &[Verb], rows: Rows, columns: Option<&[&str]>) -> String {
            let g = Grant { id: access::new_id("g"), principal: to.into(), verbs: verbs.iter().copied().collect(), rows, columns: columns.map(|c| c.iter().map(|x| x.to_string()).collect()), until: None, alone: false };
            let (t, id) = (self.table.id.clone(), g.id.clone());
            access::writing(&self.state, "artifact_grant", move |c| { access::save_grant(c, &t, &g, "owner", None, "")?; Ok(((), t)) }).await.unwrap();
            id
        }
        fn may(&self, c: &Caller, v: Verb) -> Result<Allowed, Refused> {
            access::decide(&self.state.store.read().unwrap(), c, &self.table, v)
        }
        fn units(&self, c: &Caller) -> Vec<String> {
            let v = store::list(&self.may(c, Verb::Read).unwrap(), &store::Ask { sort: Some("key".into()), ..Default::default() }).unwrap();
            assert_eq!(v["count"].as_u64().unwrap() as usize, v["rows"].as_array().unwrap().len());
            v["rows"].as_array().unwrap().iter().map(|r| r["values"]["unit"].as_str().unwrap().to_string()).collect()
        }
        fn put(&self, c: &Caller, unit: &str, cost: f64) -> i64 {
            store::add(&self.may(c, Verb::Add).unwrap(), &map(json!({"unit": unit, "cost": cost}))).unwrap()["key"].as_i64().unwrap()
        }
    }
    const USE: [Verb; 4] = [Verb::Read, Verb::Add, Verb::Change, Verb::Delete];

    /// Two people and two apps on one table: each person sees their own rows in
    /// either app, the manager sees all, and nothing tells one of the other.
    #[tokio::test]
    async fn two_people_in_two_apps_share_a_table_and_not_each_others_rows() {
        let d = Desk::new().await;
        for p in ["person:dana", "person:lee"] { d.give(p, &USE, Rows::Own, None).await; }
        let (dana, lee) = (who("person:dana", "", "app:repairs"), who("person:lee", "", "app:repairs"));
        let k = d.put(&dana, "4B", 10.0);
        d.put(&lee, "9C", 99.0);
        assert_eq!((d.units(&dana), d.units(&lee)), (vec!["4B".to_string()], vec!["9C".to_string()]));
        assert_eq!(d.units(&who("owner", "", "")), ["4B", "9C"]);

        let grid = who("person:dana", "", "app:grid");
        assert_eq!(d.may(&grid, Verb::Read).unwrap_err(), Refused::AppNotGranted, "a second app is let in by a grant");
        d.give("app:grid", &[Verb::Read, Verb::Change], Rows::All, None).await;
        assert_eq!(d.units(&grid), ["4B"], "and shows her what she may see, however wide its own grant");
        assert!(d.may(&grid, Verb::Delete).is_err());

        // Counting, adding up, filtering, sorting, changing and history stay inside it.
        let sum = store::list(&d.may(&lee, Verb::Read).unwrap(), &store::Ask { sum: vec!["cost".into()], filter: vec![("cost".into(), "<".into(), json!(50))], ..Default::default() }).unwrap();
        assert_eq!((&sum["count"], &sum["sums"]["cost"]), (&json!(0), &json!(0.0)));
        for (v, r) in [("change", store::change(&d.may(&lee, Verb::Change).unwrap(), None, k, 1, &map(json!({"unit": "x"})))), ("delete", store::delete(&d.may(&lee, Verb::Delete).unwrap(), None, k, 1))] {
            assert_eq!(r.unwrap_err().0, StatusCode::NOT_FOUND, "{v}");
        }
        assert_eq!(store::history(&d.may(&lee, Verb::Read).unwrap(), Some(k), None).unwrap()["history"], json!([]));

        store::change(&d.may(&grid, Verb::Change).unwrap(), None, k, 1, &map(json!({"done": true}))).unwrap();
        let h = store::history(&d.may(&who("owner", "", ""), Verb::Read).unwrap(), Some(k), None).unwrap();
        assert_eq!((&h["history"][0]["by"]["person"], &h["history"][0]["by"]["app"], &h["history"][0]["before"]["done"], &h["history"][0]["after"]["done"]),
            (&json!("person:dana"), &json!("app:grid"), &Value::Null, &json!(true)), "the owner sees who, and through what");
    }

    #[tokio::test]
    async fn a_change_to_a_row_that_moved_on_is_refused_with_the_row_as_it_is() {
        let d = Desk::new().await;
        let o = who("owner", "", "");
        let k = d.put(&o, "4B", 1.0);
        let (w, r) = (d.may(&o, Verb::Change).unwrap(), d.may(&o, Verb::Read).unwrap());
        assert_eq!(store::change(&w, Some(&r), k, 1, &map(json!({"cost": 2}))).unwrap()["version"], 2);
        let late = store::change(&w, Some(&r), k, 1, &map(json!({"cost": 3}))).unwrap_err();
        assert_eq!((late.0, &late.1["current"]["version"], &late.1["current"]["values"]["cost"]), (StatusCode::CONFLICT, &json!(2), &json!(2.0)));
        let x = d.may(&o, Verb::Delete).unwrap();
        assert_eq!(store::delete(&x, Some(&r), k, 1).unwrap_err().0, StatusCode::CONFLICT);
        store::delete(&x, Some(&r), k, 2).unwrap();
        assert!(d.put(&o, "5A", 1.0) > k, "a key is never given to another row");
    }

    #[tokio::test]
    async fn a_hidden_field_cannot_be_read_filtered_sorted_or_written() {
        let d = Desk::new().await;
        d.put(&who("owner", "", ""), "4B", 77.0);
        d.give("person:lee", &USE, Rows::All, Some(&["unit"])).await;
        let lee = who("person:lee", "", "");
        let r = d.may(&lee, Verb::Read).unwrap();
        assert_eq!(store::list(&r, &store::Ask::default()).unwrap()["rows"][0]["values"], json!({"unit": "4B"}));
        for q in [store::Ask { sort: Some("cost".into()), ..Default::default() }, store::Ask { sum: vec!["cost".into()], ..Default::default() }, store::Ask { filter: vec![("cost".into(), ">".into(), json!(1))], ..Default::default() },
            store::Ask { sort: Some("_person".into()), ..Default::default() }, store::Ask { filter: vec![("unit\" OR 1=1 --".into(), "is".into(), json!("x"))], ..Default::default() }] {
            assert_eq!(store::list(&r, &q).unwrap_err().0, StatusCode::BAD_REQUEST, "{q:?}");
        }
        assert_eq!(store::history(&r, None, None).unwrap()["history"][0]["after"], json!({"unit": "4B"}));
        for v in [json!({"cost": 1}), json!({"_person": "person:dana"}), json!({"unit": 5})] {
            assert_eq!(store::add(&d.may(&lee, Verb::Add).unwrap(), &map(v.clone())).unwrap_err().0, StatusCode::BAD_REQUEST, "{v}");
        }
    }

    #[tokio::test]
    async fn leave_for_one_verb_does_nothing_else_and_ends_when_taken_away() {
        let d = Desk::new().await;
        let dana = who("person:dana", "worker:w", "app:repairs");
        let g = d.give("person:dana", &USE, Rows::Own, None).await;
        assert_eq!(d.may(&dana, Verb::Read).unwrap_err(), Refused::WorkerNotGranted);
        d.give("worker:w", &[Verb::Read], Rows::All, None).await;
        let read = d.may(&dana, Verb::Read).unwrap();
        assert!(store::add(&read, &map(json!({"unit": "1"}))).is_err(), "leave to read does not write");
        access::writing(&d.state, "artifact_grant", move |c| { c.execute("UPDATE _amux_artifact_grants SET revoked_at=1 WHERE id=?1", [&g])?; Ok(((), g)) }).await.unwrap();
        assert_eq!(d.may(&dana, Verb::Read).unwrap_err(), Refused::PersonNotGranted, "the next question is answered no");
        // A grant that cannot be read is not skipped over: it refuses whoever it was for, and nobody else.
        let t = d.table.id.clone();
        access::writing(&d.state, "artifact_grant", move |c| { c.execute("INSERT INTO _amux_artifact_grants (id, artifact, principal, body, granted_by, created_at) VALUES ('g_bad', ?1, 'person:dana', '{', 'x', 0)", [&t])?; Ok(((), t)) }).await.unwrap();
        assert_eq!(d.may(&dana, Verb::Read).unwrap_err(), Refused::Unknown);
        assert!(d.may(&who("owner", "", ""), Verb::Read).is_ok());
    }

    #[tokio::test]
    async fn the_feed_tells_each_listener_of_their_own_rows_and_stops_when_leave_ends() {
        let d = Desk::new().await;
        for p in ["person:dana", "person:lee"] { d.give(p, &USE, Rows::Own, None).await; }
        let (dana, lee) = (who("person:dana", "", ""), who("person:lee", "", ""));
        let mut rx = store::feed().subscribe();
        let k = d.put(&dana, "4B", 1.0);
        let ch = loop { let c = rx.recv().await.unwrap(); if c.artifact == d.table.id { break c; } };
        assert_eq!((ch.key, ch.version, ch.what), (k, 1, "add"));
        assert!(heard(&d.state, &dana, &d.table, ch.clone()).await.unwrap().is_some());
        assert!(heard(&d.state, &lee, &d.table, ch.clone()).await.unwrap().is_none(), "not even that a row was made");
        assert!(heard(&d.state, &who("person:new", "", ""), &d.table, ch).await.is_err());
    }

    /// mixpeek-security, 2026-12-25: `on_behalf` is a file the worker can write.
    #[tokio::test]
    async fn a_worker_that_names_somebody_in_its_own_file_gets_nothing_by_it() {
        let d = Desk::new().await;
        let k = d.put(&who("owner", "", ""), "4B", 1.0);
        d.give("person:x", &USE, Rows::All, None).await;
        d.give("worker:w", &USE, Rows::All, None).await;
        for name in ["owner", "member:x"] {
            let c = access::parties("worker:w", Some(name));
            assert!(!c.person_proven, "{name}");
            for v in USE.into_iter().chain([Verb::Share, Verb::Shape]) {
                assert!(d.may(&c, v).is_err(), "{name} {v:?}");
            }
            assert_eq!(d.may(&c, Verb::Read).unwrap_err(), Refused::WorkerAlone);
        }
        assert!(d.may(&access::parties("owner", None), Verb::Share).is_ok(), "the owner's own session is not touched by this");
        let g = Grant { id: access::new_id("g"), principal: "worker:w".into(), verbs: USE.into(), rows: Rows::All, columns: None, until: None, alone: true };
        let t = d.table.id.clone();
        access::writing(&d.state, "artifact_grant", move |c| { access::save_grant(c, &t, &g, "owner", None, "")?; Ok(((), t)) }).await.unwrap();
        let c = says("owner", "worker:w");
        store::change(&d.may(&c, Verb::Change).unwrap(), None, k, 1, &map(json!({"cost": 2}))).unwrap();
        let h = store::history(&d.may(&who("owner", "", ""), Verb::Read).unwrap(), Some(k), None).unwrap()["history"][0].clone();
        assert_eq!((&h["by"]["person"], &h["by"]["worker"], &h["said_for"]), (&Value::Null, &json!("worker:w"), &json!("owner")), "the record does not say the owner did it");
    }

    /// Over HTTP nobody is taken at their word.
    #[tokio::test]
    async fn a_request_that_proves_nobody_is_told_there_is_no_such_table() {
        let d = Desk::new().await;
        for (name, value) in [("x-nothing", "x"), ("x-amux-session", "some-worker"), ("x-amux-viewer", "owner"), (access::TOKEN_HEADER, "axt_made_up")] {
            let mut h = HeaderMap::new();
            h.insert(name, HeaderValue::from_static(value));
            let r = describe(State(d.state.clone()), h, UrlPath(d.table.id.clone())).await;
            assert!([StatusCode::NOT_FOUND, StatusCode::UNAUTHORIZED].contains(&r.status()), "{name}: {}", r.status());
        }
    }
}
