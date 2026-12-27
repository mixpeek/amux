//! Analytics: what people do on the owner's websites and apps
//! (docs/design/analytics.md).
//!
//! - This file: the dashboard's side, `/api/analytics`.
//! - `intake`: where events arrive, `/pub/t`.
//! - `query`: the questions it answers. `flags`: feature flags.
//! - `visual`: heatmaps and A/B test results.
//! - `store`: its own database file.
//!
//! - `attribution`: which channel or campaign gets the credit. `channel`: what a channel is.
//! - `links`: links that say which message or post they were in. `reach`: what those brought.
//! - `cohorts`: groups of people. `health`: errors, page speed, surveys. `replay`: recordings.
//!
//! Workers do everything here a person can (owner, 2026-12-26: "make sure its all
//! accessible via workers"), except delete a project or shorten how long events are kept,
//! which destroy data. A change to what visitors see is written down with who made it.

pub mod attribution;
pub mod channel;
pub mod cohorts;
mod flags;
pub mod health;
pub(crate) mod links;
mod reach;
mod replay;
mod intake;
pub(crate) use intake::at_app;
pub mod query;
pub(crate) mod sites;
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

/// Share a flag out for a pipeline's rollout stage (runtime_jobs/pipeline_rollout.rs). A flag that is on belongs to
/// whoever turned it on: a run may change only one that was off, or the one it turned on itself. 0 turns it off.
pub(crate) fn share_flag(c: &Connection, project: &str, key: &str, percent: u8, run: &str) -> rusqlite::Result<Result<String, String>> {
    let p: Option<String> = c.query_row("SELECT id FROM projects WHERE id=?1 OR json_extract(body,'$.name')=?1 LIMIT 1", [project], |r| r.get(0)).optional()?;
    let Some(p) = p else { return Ok(Err(format!("Analytics has no project {project}"))) };
    let old = c.query_row("SELECT id,body FROM saved WHERE project=?1 AND kind='flag' AND json_extract(body,'$.key')=?2", params![p, key], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional()?;
    let Some((id, body)) = old else { return Ok(Err(format!("{project} has no flag {key}"))) };
    let was: Value = serde_json::from_str(&body).unwrap_or_default();
    let mut b = was.clone();
    // Somebody changed it by hand while this run had it. Off is an answer too, and it is not taken back on the next try.
    if b["taken_from"] == run {
        return Ok(Err(format!("the flag {key} was changed by hand during this release, so the release leaves it alone now")));
    }
    if b["on"] == true && b["pipeline"] != run {
        return Ok(Err(format!("the flag {key} was already on, so a release may not change it")));
    }
    if b["on"] != true && percent == 0 {
        return Ok(Ok(p));
    }
    let filters = b["groups"][0]["filters"].clone();
    b["groups"] = json!([{"filters": if filters.is_array() { filters } else { json!([]) }, "percent": percent}]);
    b["on"] = json!(percent > 0);
    b["pipeline"] = json!(run);
    if b != was {
        c.execute("UPDATE saved SET body=?2, updated=?3 WHERE id=?1", params![id, b.to_string(), now_ms()])?;
        seen_change(c, &p, "flag", &was, &b, &format!("pipeline {run}"))?;
    }
    Ok(Ok(p))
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
        .route("/{p}/attribution", post(credit))
        .route("/{p}/reach", post(reached))
        .route("/{p}/errors", post(errors).put(fixed))
        .route("/{p}/vitals", post(vitals))
        .route("/{p}/survey/{id}", post(survey))
        .route("/{p}/cohort", post(cohort))
        .route("/{p}/replays", get(replay::list))
        .route("/{p}/replays/{session}", get(replay::show))
        .route("/links", post(links::make))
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
        let b = project_body(c, project)?.unwrap_or_default();
        let days = b["keep_days"].as_i64().unwrap_or(730).max(1);
        replay::prune(c, project, b["replay_days"].as_i64().unwrap_or(30), now)?;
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
    /// Record this share of visits, in percent.
    replay: Option<f64>,
    replay_days: Option<i64>,
    /// The website a project made before it had one is for. It is proven again after.
    site: Option<String>,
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
        if let Some(site) = self.site {
            let host = sites::host_of(&site).ok_or_else(|| No::bad("site", "Enter the site's address, like example.com."))?;
            if b["app"].is_string() {
                return Err(No::bad("site", "This project counts an amux app."));
            }
            if b["site"] != host.as_str() {
                b["site"] = json!(host);
                b["verified"] = Value::Null;
            }
        }
        if let Some(n) = self.replay {
            if !(0.0..=100.0).contains(&n) {
                return Err(No::bad("replay", "Record 0 to 100 percent of visits."));
            }
            b["replay"] = json!(n);
        }
        if let Some(d) = self.replay_days {
            if !(1..=365).contains(&d) {
                return Err(No::bad("replay_days", "Keep recordings for 1 to 365 days."));
            }
            b["replay_days"] = json!(d);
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
    if p.keep_days.is_some() || p.replay_days.is_some() {
        human(&h, "Changing how long things are kept")?;
    }
    blocking(move || db.write(|c| {
        let Some(mut b) = project_body(c, &id)? else { return Ok(Err(no_project())) };
        if let Some(h) = p.site.as_deref().and_then(sites::host_of) {
            if c.query_row("SELECT EXISTS(SELECT 1 FROM projects WHERE json_extract(body,'$.site')=?1 AND id<>?2)", params![h, id], |r| r.get(0))? {
                return Ok(Err(No(StatusCode::CONFLICT, "connected", format!("{h} is already connected."))));
            }
        }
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
        for t in ["events", "aliases", "people", "saved", "replays", "replay_parts"] {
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
        let people: Vec<String> = c.prepare("SELECT DISTINCT j.key FROM (SELECT props FROM people WHERE project=?1 ORDER BY last DESC LIMIT 2000) e, json_each(e.props) j ORDER BY 1 LIMIT 300")?
            .query_map([&p], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let cohorts: Vec<Value> = c.prepare("SELECT id, json_extract(body,'$.name') FROM saved WHERE project=?1 AND kind='cohort' ORDER BY 2")?
            .query_map([&p], |r| Ok(json!({"id": r.get::<_, String>(0)?, "name": r.get::<_, Option<String>>(1)?})))?.collect::<rusqlite::Result<_>>()?;
        Ok(Json(json!({"events": events, "props": props, "people": people, "cohorts": cohorts})))
    }).await
}

async fn ask(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(q): Json<query::Query>) -> Res<Json<Value>> {
    if q.steps.len() > 12 || q.filters.len() > 20 {
        return Err(No::bad("query", "Use at most 12 steps and 20 filters."));
    }
    if q.steps.iter().any(|s| s.about_people()) {
        return Err(No::bad("query", "A filter on a person or a group goes on the whole question, not on one step."));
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
async fn experiment(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(mut q): Json<visual::TestQuery>) -> Res<Json<Value>> {
    blocking(move || {
        let c = db.read()?;
        let Some(tz) = zone(&c, &p)? else { return Ok(Err(no_project())) };
        let body: Option<String> = c.query_row("SELECT body FROM saved WHERE project=?1 AND kind='flag' AND json_extract(body,'$.key')=?2", params![p, q.flag], |r| r.get(0)).optional()?;
        let Some(f) = body.and_then(|b| serde_json::from_str::<flags::Flag>(&b).ok()) else { return Ok(Err(No::gone("That test is gone."))) };
        // Asked with no goal, it is the one kept with the test.
        if let Some(t) = f.test.filter(|_| q.goal.event.is_empty()) {
            (q.goal, q.more, q.mde) = (t.goal, t.more, t.mde);
        }
        if q.goal.event.is_empty() {
            return Ok(Err(No::bad("goal", "Pick the event that counts as a win.")));
        }
        let order: Vec<(String, f64)> = f.variants.into_iter().map(|v| (v.key, v.percent)).collect();
        let r = query::Query { days: q.days, ..Default::default() }.range(tz, now_ms());
        Ok(Ok(Json(visual::test(&c, &p, &q, &order, &r)?)))
    }).await?
}

/// The project's goals, or the ones named.
fn goals(c: &Connection, p: &str, only: &[String]) -> rusqlite::Result<Vec<attribution::Goal>> {
    let list: Vec<(String, String)> = c.prepare("SELECT id,body FROM saved WHERE project=?1 AND kind='goal' ORDER BY updated")?.query_map([p], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(list.into_iter().filter(|(id, _)| only.is_empty() || only.contains(id)).filter_map(|(_, b)| serde_json::from_str(&b).ok()).collect())
}
fn span(q: &attribution::Ask, tz: Tz) -> query::Range {
    query::Query { days: q.days, from: q.from.clone(), to: q.to.clone(), ..Default::default() }.range(tz, now_ms())
}
/// A question about a project over some days.
async fn over<T: Send + 'static>(db: Db, p: String, days: u32, f: impl FnOnce(&Connection, &str, &query::Range) -> rusqlite::Result<T> + Send + 'static) -> Res<Json<T>> {
    blocking(move || {
        let c = db.read()?;
        let Some(tz) = zone(&c, &p)? else { return Ok(Err(no_project())) };
        let r = query::Query { days, ..Default::default() }.range(tz, now_ms());
        Ok(Ok(Json(f(&c, &p, &r)?)))
    }).await?
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Days {
    days: u32,
}

async fn credit(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(q): Json<attribution::Ask>) -> Res<Json<Value>> {
    blocking(move || {
        let c = db.read()?;
        let Some(tz) = zone(&c, &p)? else { return Ok(Err(no_project())) };
        Ok(Ok(Json(attribution::report(&c, &p, &goals(&c, &p, &q.goals)?, &q, &span(&q, tz))?)))
    }).await?
}
/// What amux sent, and what it brought (reach.rs).
async fn reached(axum::extract::State(st): axum::extract::State<AppState>, Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(q): Json<attribution::Ask>) -> Res<Json<Value>> {
    let main = st.store.read().map_err(|e| No(StatusCode::SERVICE_UNAVAILABLE, "busy", format!("The CRM could not be read: {e}")))?;
    blocking(move || {
        let c = db.read()?;
        let Some(tz) = zone(&c, &p)? else { return Ok(Err(no_project())) };
        Ok(Ok(Json(reach::report(&main, &c, &p, &goals(&c, &p, &q.goals)?, &span(&q, tz))?)))
    }).await?
}
async fn errors(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(q): Json<Days>) -> Res<Json<Value>> {
    over(db, p, q.days, health::errors).await
}
#[derive(Deserialize)]
struct Fixed {
    print: String,
    fixed: bool,
}
async fn fixed(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(f): Json<Fixed>) -> Res<Json<Value>> {
    blocking(move || db.write(|c| health::set_fixed(c, &p, &f.print, f.fixed, now_ms()))).await?;
    Ok(Json(json!({"ok": true})))
}
async fn vitals(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(q): Json<Days>) -> Res<Json<Value>> {
    over(db, p, q.days, health::vitals).await
}
async fn survey(Extension(db): Extension<Db>, AxPath((p, id)): AxPath<(String, String)>, Json(q): Json<Days>) -> Res<Json<Value>> {
    let r = over(db, p, q.days, move |c, p, r| {
        let body: Option<String> = c.query_row("SELECT body FROM saved WHERE project=?1 AND kind='survey' AND id=?2", params![p, id], |r| r.get(0)).optional()?;
        body.and_then(|b| serde_json::from_str::<health::Survey>(&b).ok()).map(|s| health::answers(c, p, &id, &s, r)).transpose()
    }).await?;
    r.0.map(Json).ok_or_else(|| No::gone("That survey was deleted."))
}
/// How many people a group has, and some of them, before or after it is saved.
async fn cohort(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(g): Json<cohorts::Cohort>) -> Res<Json<Value>> {
    if let Some(w) = g.problem() {
        return Err(No::bad("cohort", w));
    }
    over(db, p, 1, move |c, p, _| {
        let mut who: Vec<String> = cohorts::who(c, p, &g, now_ms())?.into_iter().collect();
        who.sort();
        let n = who.len();
        who.truncate(100);
        Ok(json!({"n": n, "people": who}))
    }).await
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
fn told(r: Result<Option<&'static str>, serde_json::Error>) -> Res<()> {
    match r {
        Ok(None) => Ok(()),
        Ok(Some(why)) => Err(No::bad("body", why)),
        Err(e) => Err(No::bad("body", format!("That does not fit: {e}"))),
    }
}
/// Write down a change to what visitors see: in the log, and as a note on every chart.
fn seen_change(c: &Connection, p: &str, kind: &str, was: &Value, now: &Value, by: &str) -> rusqlite::Result<()> {
    if !["flag", "survey"].contains(&kind) || (was["on"] != true && now["on"] != true) || was == now {
        return Ok(());
    }
    let name = now["key"].as_str().or(now["name"].as_str()).or(was["key"].as_str()).or(was["name"].as_str()).unwrap_or("");
    let what = match (was["on"] == true, now["on"] == true) { (false, true) => "on", (true, false) => "off", _ => "changed" };
    tracing::info!(project = p, kind, name, by, what, verdict = "analytics_visitors_see_change", measured = true, n_considered = 1, "what visitors see was changed");
    c.execute("INSERT INTO saved(id,project,kind,updated,body) VALUES(?1,?2,'note',?3,?4)", params![new_id(12), p, now_ms(), json!({"at": now_ms(), "text": format!("{kind} {name} {what}"), "by": by, "auto": true}).to_string()])?;
    Ok(())
}
fn check(kind: &str, body: &Value) -> Res<()> {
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
            Ok(())
        }
        "goal" => told(serde_json::from_value::<attribution::Goal>(body.clone()).map(|g| if g.step.about_people() { Some("A goal is something people do. Use a group to look at some people.") } else { g.problem() })),
        "cohort" => told(serde_json::from_value::<cohorts::Cohort>(body.clone()).map(|g| if g.rules.iter().any(|r| r.step.about_people()) { Some("A rule's event can't ask about the person. Add an “is” rule.") } else { g.problem() })),
        "survey" => told(serde_json::from_value::<health::Survey>(body.clone()).map(|g| g.problem())),
        // A line on every chart: a launch, a release, an outage.
        "note" => if body["text"].as_str().is_some_and(|t| !t.trim().is_empty()) && body["at"].is_i64() { Ok(()) } else { Err(No::bad("note", "A note needs words and a time.")) },
        _ => Err(No::bad("kind", "Save an insight, dashboard, flag, goal, cohort, survey or note.")),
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
    check(&s.kind, &s.body)?;
    let by = worker(&h).unwrap_or_else(|| "a person".into());
    blocking(move || db.write(|c| {
        if project_body(c, &p)?.is_none() {
            return Ok(Err(no_project()));
        }
        let id = new_id(12);
        if s.kind == "flag" && same_flag(c, &p, &id, &s.body)? {
            return Ok(Err(No::bad("flag", "Another flag already has that key.")));
        }
        let body = if s.kind == "flag" { owned(s.body, &Value::Null) } else { s.body };
        c.execute("INSERT INTO saved(id,project,kind,updated,body) VALUES(?1,?2,?3,?4,?5)", params![id, p, s.kind, now_ms(), body.to_string()])?;
        seen_change(c, &p, &s.kind, &Value::Null, &body, &by)?;
        Ok(Ok(Json(json!({"id": id, "body": body}))))
    })).await?
}
/// Whose flag it is, is this server's to say and never the request's: a save ends a pipeline's hold on it, and the run that
/// had it may not take it again (`share_flag`).
fn owned(mut body: Value, was: &Value) -> Value {
    if let Some(b) = body.as_object_mut() {
        b.remove("pipeline");
        b.remove("taken_from");
        if let Some(run) = was["pipeline"].as_str().or(was["taken_from"].as_str()) {
            tracing::info!(run, flag = was["key"].as_str().unwrap_or(""), measured = true, n_considered = 1, verdict = "pipeline_flag_taken_back", "a flag a pipeline shared out was changed by hand and is no longer the pipeline's");
            b.insert("taken_from".into(), json!(run));
        }
    }
    body
}
async fn save_old(Extension(db): Extension<Db>, h: HeaderMap, AxPath((p, id)): AxPath<(String, String)>, Json(s): Json<SaveIn>) -> Res<Json<Value>> {
    let by = worker(&h).unwrap_or_else(|| "a person".into());
    blocking(move || db.write(|c| {
        let old = c.query_row("SELECT kind,body FROM saved WHERE id=?1 AND project=?2", params![id, p], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional()?;
        let Some((kind, was)) = old else { return Ok(Err(No::gone("That was deleted."))) };
        let was: Value = serde_json::from_str(&was).unwrap_or_default();
        if let Err(e) = check(&kind, &s.body) {
            return Ok(Err(e));
        }
        if kind == "flag" && same_flag(c, &p, &id, &s.body)? {
            return Ok(Err(No::bad("flag", "Another flag already has that key.")));
        }
        let body = if kind == "flag" { owned(s.body, &was) } else { s.body };
        c.execute("UPDATE saved SET body=?3, updated=?4 WHERE id=?1 AND project=?2", params![id, p, body.to_string(), now_ms()])?;
        seen_change(c, &p, &kind, &was, &body, &by)?;
        Ok(Ok(Json(json!({"id": id, "body": body}))))
    })).await?
}
async fn drop_saved(Extension(db): Extension<Db>, h: HeaderMap, AxPath((p, id)): AxPath<(String, String)>) -> Res<Json<Value>> {
    let by = worker(&h).unwrap_or_else(|| "a person".into());
    blocking(move || db.write(|c| {
        let old = c.query_row("SELECT kind,body FROM saved WHERE id=?1 AND project=?2", params![id, p], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional()?;
        if let Some((kind, was)) = old {
            seen_change(c, &p, &kind, &serde_json::from_str(&was).unwrap_or_default(), &Value::Null, &by)?;
        }
        c.execute("DELETE FROM saved WHERE id=?1 AND project=?2", params![id, p])
    })).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct SqlIn {
    sql: String,
}
/// Any question SQLite can answer. The file is opened read-only, so SQLite refuses a
/// write whatever the text says. The tables hold the site in the address (`read_one`).
async fn sql(Extension(db): Extension<Db>, AxPath(p): AxPath<String>, Json(q): Json<SqlIn>) -> Res<Json<Value>> {
    blocking(move || {
        let c = db.read_one(&p)?;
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
