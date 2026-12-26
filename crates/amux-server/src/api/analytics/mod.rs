//! Analytics: what people do on the owner's websites and apps
//! (docs/design/analytics.md).
//!
//! - This file: the dashboard's side, `/api/analytics`.
//! - `intake`: where events arrive, `/pub/t`.
//! - `query`: the questions it answers. `flags`: feature flags.
//! - `visual`: heatmaps and A/B test results.
//! - `store`: its own database file.
//!
//! Workers can read and ask, and save charts and dashboards. A flag that is on
//! changes what visitors see, so turning one on or changing it is for a person.

mod flags;
mod intake;
pub(crate) use intake::at_app;
pub mod query;
mod sites;
pub mod store;
pub mod visual;

use super::AppState;
use axum::extract::{Extension, Path as AxPath, Query as Q};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono_tz::Tz;
use rusqlite::{params, types::ValueRef, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
pub(crate) use store::Db;

#[derive(Debug, Clone, PartialEq)]
pub struct No(pub StatusCode, pub &'static str, pub String);
pub type Res<T> = Result<T, No>;
impl No {
    fn bad(code: &'static str, m: impl Into<String>) -> No {
        No(StatusCode::UNPROCESSABLE_ENTITY, code, m.into())
    }
    fn gone(m: &str) -> No {
        No(StatusCode::NOT_FOUND, "not_found", m.into())
    }
}
impl IntoResponse for No {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.2, "code": self.1 }))).into_response()
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
use super::bookings::{host_tz, new_id};

/// Database work, off the threads that answer requests.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> rusqlite::Result<T> + Send + 'static) -> Res<T> {
    let e = |e: String| {
        tracing::warn!(error = %e, verdict = "analytics_failed", measured = true, n_considered = 1, "an analytics request failed");
        No(StatusCode::INTERNAL_SERVER_ERROR, "internal", "Something went wrong. Try again.".into())
    };
    tokio::task::spawn_blocking(f).await.map_err(|x| e(x.to_string()))?.map_err(|x| e(x.to_string()))
}

/// The database, for an app's page served outside `/api/analytics`.
pub(crate) fn shared() -> &'static Db {
    static DB: std::sync::OnceLock<Db> = std::sync::OnceLock::new();
    DB.get_or_init(|| Db::new(&crate::config::amux_home()))
}

/// The project key of an app amux hosts, made the first time it is asked for.
pub(crate) fn app_key(db: &Db, app: &str, title: &str) -> rusqlite::Result<String> {
    const FIND: &str = "SELECT key FROM projects WHERE json_extract(body,'$.app')=?1";
    if let Some(k) = db.read()?.query_row(FIND, [app], |r| r.get(0)).optional()? {
        return Ok(k);
    }
    db.write(|c| {
        // Another request may have made it since.
        if let Some(k) = c.query_row(FIND, [app], |r| r.get(0)).optional()? {
            return Ok(k);
        }
        let (id, key) = (new_id(12), format!("amx_{}", new_id(32)));
        let name: String = title.chars().take(100).collect();
        c.execute("INSERT INTO projects(id,key,body) VALUES(?1,?2,?3)", params![id, key, json!({"name": name, "tz": host_tz(), "keep_days": 730, "app": app}).to_string()])?;
        tracing::info!(app, project = %id, verdict = "analytics_app_added", measured = true, n_considered = 1, "an app joined analytics");
        Ok(key)
    })
}

pub fn routes(home: std::path::PathBuf) -> Router<AppState> {
    let inside = Router::new()
        .route("/", get(projects).post(new_project))
        .route("/{p}", axum::routing::patch(edit_project).delete(drop_project))
        .route("/{p}/meta", get(meta))
        .route("/{p}/query", post(ask))
        .route("/{p}/web", post(web))
        .route("/{p}/heatmap", post(heatmap))
        .route("/{p}/experiment", post(experiment))
        .route("/{p}/events", get(events))
        .route("/{p}/people", get(people))
        .route("/{p}/people/{id}", get(person_page))
        .route("/{p}/saved", get(saved).post(save_new))
        .route("/{p}/saved/{id}", put(save_old).delete(drop_saved))
        .route("/{p}/sql", post(sql))
        .merge(sites::routes());
    Router::new().nest("/api/analytics", inside).merge(intake::routes()).layer(Extension(Db::new(&home)))
}

/// What a website sends to, on analytics' own domain (static_files/shared_domains.rs).
pub(crate) fn public_routes(home: &std::path::Path) -> Router<AppState> {
    intake::routes().layer(Extension(Db::new(home)))
}

/// Drop events past the project's limit, at most once an hour.
fn prune(db: &Db, project: &str) {
    static LAST: std::sync::Mutex<Option<std::collections::HashMap<String, i64>>> = std::sync::Mutex::new(None);
    let now = now_ms();
    {
        let mut g = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let m = g.get_or_insert_with(Default::default);
        if m.get(project).is_some_and(|t| now - t < 3_600_000) {
            return;
        }
        m.insert(project.into(), now);
    }
    let r = db.write(|c| {
        let days = project_body(c, project)?.and_then(|b| b["keep_days"].as_i64()).unwrap_or(730).max(1);
        c.execute("DELETE FROM events WHERE id IN (SELECT id FROM events WHERE project=?1 AND ts<?2 LIMIT 50000)", params![project, now - days * 86_400_000])
    });
    match r {
        Ok(n) if n > 0 => tracing::info!(project, n, verdict = "analytics_pruned", measured = true, n_considered = n, "old events dropped"),
        Err(e) => tracing::warn!(project, error = %e, verdict = "analytics_prune_failed", measured = false, n_considered = 0, "old events were not dropped"),
        _ => {}
    }
}

fn project_body(c: &Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    Ok(c.query_row("SELECT body FROM projects WHERE id=?1", [id], |r| r.get::<_, String>(0)).optional()?.and_then(|b| serde_json::from_str(&b).ok()))
}
fn zone(c: &Connection, id: &str) -> rusqlite::Result<Option<Tz>> {
    Ok(project_body(c, id)?.map(|b| b["tz"].as_str().and_then(|t| t.parse().ok()).unwrap_or(Tz::UTC)))
}
fn no_project() -> No {
    No::gone("That project is gone.")
}

fn worker(h: &HeaderMap) -> Option<String> {
    (!super::standing_approvals::is_owner_request(h) && !super::org::is_verified_local_member(h)).then(|| super::email::hdr_lane(h)).flatten()
}
fn human(h: &HeaderMap, what: &str) -> Res<()> {
    match worker(h) {
        None => Ok(()),
        Some(w) => {
            tracing::info!(worker = %w, verdict = "analytics_needs_person", measured = true, n_considered = 1, "a worker's analytics change waits for a person");
            Err(No(StatusCode::FORBIDDEN, "person_only", format!("{what} is for a person, in the Analytics tab.")))
        }
    }
}

async fn projects(Extension(db): Extension<Db>, h: HeaderMap) -> Res<Json<Value>> {
    let person = worker(&h).is_none();
    let home = crate::config::amux_home();
    // On its own domain the script is at the top: https://e.example.com/a.js.
    let host = super::static_files::shared_domains::live(&home, super::static_files::shared_domains::ANALYTICS).map(|(u, _)| u);
    let base = super::static_files::public_links::public_url(&home).unwrap_or_default();
    let host = host.unwrap_or_else(|| if base.is_empty() { String::new() } else { format!("{}/pub/t", base.trim_end_matches('/')) });
    blocking(move || {
        for (app, title) in super::pages::counted() {
            app_key(&db, &app, &title)?;
        }
        let c = db.read()?;
        let list: Vec<Value> = c.prepare("SELECT id,key,body,(SELECT MAX(ts) FROM events WHERE project=projects.id) FROM projects ORDER BY rowid")?.query_map([], |r| {
            let mut b: Value = serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default();
            b["id"] = json!(r.get::<_, String>(0)?);
            b["key"] = json!(r.get::<_, String>(1)?);
            b["last"] = json!(r.get::<_, Option<i64>>(3)?);
            Ok(b)
        })?.collect::<rusqlite::Result<_>>()?;
        Ok(Json(json!({"projects": list, "base": base, "host": host, "person": person})))
    }).await
}

#[derive(Deserialize)]
struct ProjectIn {
    name: Option<String>,
    tz: Option<String>,
    keep_days: Option<i64>,
}
impl ProjectIn {
    fn onto(self, b: &mut Value) -> Res<()> {
        if let Some(n) = self.name {
            let n: String = n.trim().chars().take(100).collect();
            if n.is_empty() {
                return Err(No::bad("name", "Give the project a name."));
            }
            b["name"] = json!(n);
        }
        if let Some(t) = self.tz {
            t.parse::<Tz>().map_err(|_| No::bad("tz", format!("{t} is not a time zone amux knows.")))?;
            b["tz"] = json!(t);
        }
        if let Some(d) = self.keep_days {
            if !(1..=3650).contains(&d) {
                return Err(No::bad("keep_days", "Keep events for 1 to 3650 days."));
            }
            b["keep_days"] = json!(d);
        }
        Ok(())
    }
}
async fn new_project(Extension(db): Extension<Db>, Json(p): Json<ProjectIn>) -> Res<Json<Value>> {
    let mut b = json!({"name": "", "tz": host_tz(), "keep_days": 730});
    p.onto(&mut b)?;
    if b["name"] == "" {
        return Err(No::bad("name", "Give the project a name."));
    }
    let (id, key) = (new_id(12), format!("amx_{}", new_id(32)));
    blocking(move || {
        db.write(|c| c.execute("INSERT INTO projects(id,key,body) VALUES(?1,?2,?3)", params![id, key, b.to_string()]))?;
        b["id"] = json!(id);
        b["key"] = json!(key);
        Ok(Json(json!({"project": b})))
    }).await
}
async fn edit_project(Extension(db): Extension<Db>, h: HeaderMap, AxPath(id): AxPath<String>, Json(p): Json<ProjectIn>) -> Res<Json<Value>> {
    human(&h, "Changing a project")?;
    blocking(move || db.write(|c| {
        let Some(mut b) = project_body(c, &id)? else { return Ok(Err(no_project())) };
        if let Err(e) = p.onto(&mut b) {
            return Ok(Err(e));
        }
        c.execute("UPDATE projects SET body=?2 WHERE id=?1", params![id, b.to_string()])?;
        Ok(Ok(Json(json!({"project": b}))))
    })).await?
}
async fn drop_project(Extension(db): Extension<Db>, h: HeaderMap, AxPath(id): AxPath<String>) -> Res<Json<Value>> {
    human(&h, "Deleting a project and its events")?;
    blocking(move || db.write(|c| {
        for t in ["events", "aliases", "people", "saved"] {
            c.execute(&format!("DELETE FROM {t} WHERE project=?1"), [&id])?;
        }
        c.execute("DELETE FROM projects WHERE id=?1", [&id])
    })).await?;
    Ok(Json(json!({"ok": true})))
}

/// The event and property names there are to pick from.
async fn meta(Extension(db): Extension<Db>, AxPath(p): AxPath<String>) -> Res<Json<Value>> {
    blocking(move || {
        let c = db.read()?;
        let events: Vec<Value> = c.prepare("SELECT event,COUNT(*),MAX(ts) FROM events WHERE project=?1 AND ts>?2 GROUP BY event ORDER BY 2 DESC LIMIT 500")?
            .query_map(params![p, now_ms() - 90 * 86_400_000], |r| Ok(json!({"name": r.get::<_, String>(0)?, "n": r.get::<_, i64>(1)?, "last": r.get::<_, i64>(2)?})))?.collect::<rusqlite::Result<_>>()?;
        let props: Vec<String> = c.prepare("SELECT DISTINCT j.key FROM (SELECT props FROM events WHERE project=?1 ORDER BY ts DESC LIMIT 2000) e, json_each(e.props) j ORDER BY 1 LIMIT 500")?
            .query_map([&p], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(Json(json!({"events": events, "props": props})))
    }).await
}

async fn ask(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(q): Json<query::Query>) -> Res<Json<Value>> {
    if q.steps.len() > 12 || q.filters.len() > 20 {
        return Err(No::bad("query", "Use at most 12 steps and 20 filters."));
    }
    blocking(move || {
        let c = db.read()?;
        let Some(tz) = zone(&c, &p)? else { return Ok(Err(no_project())) };
        Ok(Ok(Json(query::run(&c, &p, tz, &q, now_ms())?)))
    }).await?
}
async fn web(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(q): Json<query::Query>) -> Res<Json<Value>> {
    blocking(move || {
        let c = db.read()?;
        let Some(tz) = zone(&c, &p)? else { return Ok(Err(no_project())) };
        Ok(Ok(Json(query::web(&c, &p, tz, &q, now_ms())?)))
    }).await?
}

async fn heatmap(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(q): Json<visual::HeatQuery>) -> Res<Json<Value>> {
    blocking(move || {
        let c = db.read()?;
        let Some(tz) = zone(&c, &p)? else { return Ok(Err(no_project())) };
        let r = query::Query { days: q.days, ..Default::default() }.range(tz, now_ms());
        Ok(Ok(Json(visual::heat(&c, &p, &q, &r)?)))
    }).await?
}
async fn experiment(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(q): Json<visual::TestQuery>) -> Res<Json<Value>> {
    if q.goal.event.is_empty() {
        return Err(No::bad("goal", "Pick the event that counts as a win."));
    }
    blocking(move || {
        let c = db.read()?;
        let Some(tz) = zone(&c, &p)? else { return Ok(Err(no_project())) };
        let body: Option<String> = c.query_row("SELECT body FROM saved WHERE project=?1 AND kind='flag' AND json_extract(body,'$.key')=?2", params![p, q.flag], |r| r.get(0)).optional()?;
        let Some(f) = body.and_then(|b| serde_json::from_str::<flags::Flag>(&b).ok()) else { return Ok(Err(No::gone("That test is gone."))) };
        let order: Vec<String> = f.variants.into_iter().map(|v| v.key).collect();
        let r = query::Query { days: q.days, ..Default::default() }.range(tz, now_ms());
        Ok(Ok(Json(visual::test(&c, &p, &q, &order, &r)?)))
    }).await?
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Page {
    event: String,
    person: String,
    q: String,
    before: Option<i64>,
}
fn event_rows(c: &Connection, p: &str, q: &Page) -> rusqlite::Result<Vec<Value>> {
    c.prepare("SELECT e.id,e.ts,e.event,COALESCE(a.person,e.person),e.props FROM events e LEFT JOIN aliases a ON a.project=e.project AND a.anon=e.person
        WHERE e.project=?1 AND e.ts<?2 AND (?3='' OR e.event=?3) AND (?4='' OR COALESCE(a.person,e.person)=?4) ORDER BY e.ts DESC, e.id DESC LIMIT 100")?
        .query_map(params![p, q.before.unwrap_or(i64::MAX), q.event, q.person], |r| Ok(json!({"id": r.get::<_, i64>(0)?, "ts": r.get::<_, i64>(1)?, "event": r.get::<_, String>(2)?, "person": r.get::<_, String>(3)?,
            "props": serde_json::from_str::<Value>(&r.get::<_, String>(4)?).unwrap_or_default()})))?.collect()
}
async fn events(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Q(q): Q<Page>) -> Res<Json<Value>> {
    blocking(move || Ok(Json(json!({"events": event_rows(&db.read()?, &p, &q)?})))).await
}
async fn people(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Q(q): Q<Page>) -> Res<Json<Value>> {
    blocking(move || {
        let c = db.read()?;
        let like = format!("%{}%", q.q.trim().replace('%', ""));
        let list: Vec<Value> = c.prepare("SELECT id,first,last,props FROM people WHERE project=?1 AND last<?2 AND (?3='%%' OR id LIKE ?3 OR props LIKE ?3) ORDER BY last DESC LIMIT 100")?
            .query_map(params![p, q.before.unwrap_or(i64::MAX), like], |r| Ok(json!({"id": r.get::<_, String>(0)?, "first": r.get::<_, i64>(1)?, "last": r.get::<_, i64>(2)?, "props": serde_json::from_str::<Value>(&r.get::<_, String>(3)?).unwrap_or_default()})))?.collect::<rusqlite::Result<_>>()?;
        let total: i64 = c.query_row("SELECT COUNT(*) FROM people WHERE project=?1", [&p], |r| r.get(0))?;
        Ok(Json(json!({"people": list, "total": total})))
    }).await
}
async fn person_page(Extension(db): Extension<Db>, AxPath((p, id)): AxPath<(String, String)>) -> Res<Json<Value>> {
    blocking(move || {
        let c = db.read()?;
        let who = c.query_row("SELECT first,last,props FROM people WHERE project=?1 AND id=?2", params![p, id], |r| Ok(json!({"id": id, "first": r.get::<_, i64>(0)?, "last": r.get::<_, i64>(1)?, "props": serde_json::from_str::<Value>(&r.get::<_, String>(2)?).unwrap_or_default()}))).optional()?;
        let Some(who) = who else { return Ok(Err(No::gone("amux has not seen this person."))) };
        Ok(Ok(Json(json!({"person": who, "events": event_rows(&c, &p, &Page { person: id.clone(), ..Default::default() })?, "flags": flags::answer(&c, &p, &id, &Value::Null)?["featureFlags"]}))))
    }).await?
}

#[derive(Deserialize)]
struct Kind {
    kind: String,
}
fn artifact_row(id: &str, project: &str, kind: &str, updated: i64, body: &Value) -> Value {
    let board = kind == "dashboard";
    json!({"address": format!("analytics:{id}"), "kind": "chart", "name": body["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("Untitled"),
        "sub": if board { format!("dashboard, {} charts", body["tiles"].as_array().map_or(0, Vec::len)) } else { body["kind"].as_str().unwrap_or("insight").to_string() },
        "modified": updated / 1000, "href": "/?via=link#view=analytics",
        "open": {"app": "analytics", "project": project, "path": format!("{}/{id}", if board { "dashboards" } else { "insights" })}})
}

type Saved = (String, String, String, i64, Value);
fn saved_rows(c: &Connection, id: Option<&str>) -> rusqlite::Result<Vec<Saved>> {
    c.prepare("SELECT id,project,kind,updated,body FROM saved WHERE kind IN ('insight','dashboard') AND (?1 IS NULL OR id=?1) ORDER BY updated DESC LIMIT 1000")?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default())))?.collect()
}

/// Saved charts and dashboards as artifacts (artifact_address.rs).
pub(crate) async fn artifacts() -> Res<Vec<Value>> {
    let home = crate::config::amux_home();
    if !home.join("analytics.db").exists() {
        return Ok(vec![]);
    }
    blocking(move || Ok(saved_rows(&Db::new(&home).read()?, None)?.iter().map(|(i, p, k, u, b)| artifact_row(i, p, k, *u, b)).collect())).await
}

pub(crate) async fn artifact(id: String) -> Res<Value> {
    let home = crate::config::amux_home();
    let found = if home.join("analytics.db").exists() { blocking(move || one_artifact(&Db::new(&home).read()?, &id, now_ms())).await? } else { None };
    found.ok_or_else(|| No::gone("That chart was deleted."))
}

/// One saved chart with its numbers as they are now.
fn one_artifact(c: &Connection, id: &str, now: i64) -> rusqlite::Result<Option<Value>> {
    let Some((id, project, kind, updated, body)) = saved_rows(c, Some(id))?.pop() else { return Ok(None) };
    let mut v = artifact_row(&id, &project, &kind, updated, &body);
    let mut facts: Vec<Value> = vec![];
    if kind == "dashboard" {
        for t in body["tiles"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if let Some(s) = saved_rows(c, Some(t))?.pop() {
                facts.push(json!(["Chart", s.4["name"]]));
            }
        }
    } else if let (Ok(q), Some(tz)) = (serde_json::from_value::<query::Query>(body), zone(c, &project)?) {
        let r = query::run(c, &project, tz, &q, now)?;
        for s in r["series"].as_array().into_iter().flatten() {
            if let (Some(n), Some(t)) = (s["name"].as_str(), s["total"].as_f64()) {
                facts.push(json!([n, format!("{}", (t * 100.0).round() / 100.0)]));
            }
        }
        v["series"] = r["series"].clone();
    }
    v["facts"] = json!(facts);
    Ok(Some(v))
}

async fn saved(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Q(k): Q<Kind>) -> Res<Json<Value>> {
    blocking(move || {
        let c = db.read()?;
        let list: Vec<Value> = c.prepare("SELECT id,updated,body FROM saved WHERE project=?1 AND kind=?2 ORDER BY updated DESC LIMIT 500")?
            .query_map(params![p, k.kind], |r| Ok(json!({"id": r.get::<_, String>(0)?, "updated": r.get::<_, i64>(1)?, "body": serde_json::from_str::<Value>(&r.get::<_, String>(2)?).unwrap_or_default()})))?.collect::<rusqlite::Result<_>>()?;
        Ok(Json(json!({"saved": list})))
    }).await
}
fn check(kind: &str, h: &HeaderMap, body: &Value) -> Res<()> {
    if !body.is_object() || body.to_string().len() > 256 * 1024 {
        return Err(No::bad("body", "That can't be saved."));
    }
    match kind {
        "insight" | "dashboard" => Ok(()),
        "flag" => {
            let f: flags::Flag = serde_json::from_value(body.clone()).map_err(|e| No::bad("flag", format!("That flag does not fit: {e}")))?;
            if let Some(p) = f.problem() {
                return Err(No::bad("flag", p));
            }
            if f.on { human(h, "Changing a flag that is on") } else { Ok(()) }
        }
        _ => Err(No::bad("kind", "Save an insight, a dashboard or a flag.")),
    }
}
fn same_flag(c: &Connection, p: &str, id: &str, body: &Value) -> rusqlite::Result<bool> {
    c.query_row("SELECT EXISTS(SELECT 1 FROM saved WHERE project=?1 AND kind='flag' AND id<>?2 AND json_extract(body,'$.key')=?3)", params![p, id, body["key"].as_str()], |r| r.get(0))
}
#[derive(Deserialize)]
struct SaveIn {
    #[serde(default)]
    kind: String,
    body: Value,
}
async fn save_new(Extension(db): Extension<Db>, h: HeaderMap, AxPath(p): AxPath<String>, Json(s): Json<SaveIn>) -> Res<Json<Value>> {
    check(&s.kind, &h, &s.body)?;
    blocking(move || db.write(|c| {
        if project_body(c, &p)?.is_none() {
            return Ok(Err(no_project()));
        }
        let id = new_id(12);
        if s.kind == "flag" && same_flag(c, &p, &id, &s.body)? {
            return Ok(Err(No::bad("flag", "Another flag already has that key.")));
        }
        c.execute("INSERT INTO saved(id,project,kind,updated,body) VALUES(?1,?2,?3,?4,?5)", params![id, p, s.kind, now_ms(), s.body.to_string()])?;
        Ok(Ok(Json(json!({"id": id, "body": s.body}))))
    })).await?
}
async fn save_old(Extension(db): Extension<Db>, h: HeaderMap, AxPath((p, id)): AxPath<(String, String)>, Json(s): Json<SaveIn>) -> Res<Json<Value>> {
    blocking(move || db.write(|c| {
        let old = c.query_row("SELECT kind,body FROM saved WHERE id=?1 AND project=?2", params![id, p], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional()?;
        let Some((kind, was)) = old else { return Ok(Err(No::gone("That was deleted."))) };
        let on = kind == "flag" && serde_json::from_str::<Value>(&was).is_ok_and(|b| b["on"] == true);
        if let Err(e) = check(&kind, &h, &s.body).and_then(|_| if on { human(&h, "Changing a flag that is on") } else { Ok(()) }) {
            return Ok(Err(e));
        }
        if kind == "flag" && same_flag(c, &p, &id, &s.body)? {
            return Ok(Err(No::bad("flag", "Another flag already has that key.")));
        }
        c.execute("UPDATE saved SET body=?3, updated=?4 WHERE id=?1 AND project=?2", params![id, p, s.body.to_string(), now_ms()])?;
        Ok(Ok(Json(json!({"id": id, "body": s.body}))))
    })).await?
}
async fn drop_saved(Extension(db): Extension<Db>, h: HeaderMap, AxPath((p, id)): AxPath<(String, String)>) -> Res<Json<Value>> {
    human(&h, "Deleting this")?;
    blocking(move || db.write(|c| c.execute("DELETE FROM saved WHERE id=?1 AND project=?2", params![id, p]))).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct SqlIn {
    sql: String,
}
/// Any question SQLite can answer. The file is opened read-only, so SQLite refuses a
/// write whatever the text says. It reads every project, so it is for a person.
async fn sql(Extension(db): Extension<Db>, h: HeaderMap, AxPath(_p): AxPath<String>, Json(q): Json<SqlIn>) -> Res<Json<Value>> {
    human(&h, "Running SQL")?;
    blocking(move || {
        let c = db.read()?;
        let stop = c.get_interrupt_handle();
        let (done, wait) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            if wait.recv_timeout(Duration::from_secs(20)) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                stop.interrupt();
            }
        });
        let run = || -> rusqlite::Result<Value> {
            let mut st = c.prepare(&q.sql)?;
            let cols: Vec<String> = st.column_names().map(str::to_string).collect();
            let mut rows = st.query([])?;
            let (mut out, mut more) = (vec![], false);
            while let Some(r) = rows.next()? {
                if out.len() == 1000 {
                    more = true;
                    break;
                }
                out.push((0..cols.len()).map(|i| Ok(match r.get_ref(i)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => json!(n),
                    ValueRef::Real(n) => json!(n),
                    ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                    ValueRef::Blob(b) => json!(format!("{} bytes", b.len())),
                })).collect::<rusqlite::Result<Vec<_>>>()?);
            }
            Ok(json!({"columns": cols, "rows": out, "more": more}))
        };
        let r = run();
        drop(done);   // wakes the timer, which then leaves the query alone
        Ok(r.map(Json).map_err(|e| No::bad("sql", e.to_string())))
    }).await?
}

#[cfg(test)]
mod tests;
