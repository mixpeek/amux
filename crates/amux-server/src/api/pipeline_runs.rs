//! Work as stages: the plan a worker sets out, what happened to each stage, and where it stands
//! (docs/design/pipeline-placement.md, "Stages and events"; VISION.md A25).
//!
//! `amux_core::pipeline` holds every rule and is pure. This module keeps plans and events, says who an
//! event comes from, and answers one question for every reader: where is this work? The worker's status,
//! its card and the page all read [`summary_of`] or the routes below, and none works it out again.
//!
//! - `GET  /api/pipelines/runs[?worker=&open=1]`: runs with their stages, the line that says where each is
//! - `POST /api/pipelines/runs` `{title?, template? | stages, request?, worker?}`: set one out
//! - `GET  /api/pipelines/runs/templates`
//! - `GET  /api/pipelines/runs/{id}`: with its events
//! - `PATCH /api/pipelines/runs/{id}` `{stages, why}` changes the plan; `{stop: "why"}` ends it
//! - `POST /api/pipelines/runs/{id}/events` `{stage, kind, say?, version?}`: a worker's word on its own work
//! - `POST /api/pipelines/runs/{id}/decide` `{stage, yes, say?}`: a person's yes or no
//! - `POST /api/pipelines/runs/{id}/check`: look now, for an app or a worker that knows something just changed
//!
//! WHO SAYS IT is decided here from the request and never read from the body: a request that names a worker
//! is that worker, on its own runs alone; the owner is a person; what amux itself saw comes from
//! `runtime_jobs::pipeline_watch`. Every accepted event is also a `pipeline.stage.<kind>` event, so any
//! subscription can wait for it. Verdicts: `pipeline_run_made`, `pipeline_stage_moved`, `pipeline_event_refused`.

use super::land_approvals::{owner_only, worker_origin};
use super::AppState;
use crate::db::{SharedStore, WriteOutcome};
use amux_core::pipeline::{self as pl, Check, Event, Kind, Plan, Source, Stage, Standing, State as St};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, RwLock};

const TEMPLATES: &str = include_str!("pipeline_templates.json");
/// Events one run keeps. A run past it is a loop, and says so.
const EVENTS_MAX: usize = 2000;
const OPEN_PER_WORKER: i64 = 20;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/pipelines/runs", get(list).post(make))
        .route("/api/pipelines/runs/templates", get(templates))
        .route("/api/pipelines/runs/{id}", get(one).patch(change))
        .route("/api/pipelines/runs/{id}/events", post(word))
        .route("/api/pipelines/runs/{id}/decide", post(decide))
        .route("/api/pipelines/runs/{id}/check", post(check))
}

pub(crate) fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn refuse(code: StatusCode, error: impl Into<String>) -> Response {
    (code, Json(json!({"ok": false, "error": error.into()}))).into_response()
}

#[derive(Debug, Clone)]
pub(crate) struct Run {
    pub id: String,
    pub worker: String,
    pub kind: String,
    pub request: String,
    pub dir: String,
    pub plan: Plan,
    pub version: i64,
    pub began: i64,
    pub closed: Option<i64>,
    pub closed_why: String,
    pub events: Vec<Event>,
}

impl Run {
    pub fn standing(&self) -> Standing {
        pl::fold(&self.plan, self.began, &self.events)
    }
}

const COLS: &str = "id, worker, kind, request, plan, version, began, closed, closed_why, dir";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Option<Run>> {
    let Ok(plan) = serde_json::from_str(&r.get::<_, String>(4)?) else { return Ok(None) };
    Ok(Some(Run { id: r.get(0)?, worker: r.get(1)?, kind: r.get(2)?, request: r.get(3)?, plan, version: r.get(5)?, began: r.get(6)?,
        closed: r.get(7)?, closed_why: r.get(8)?, dir: r.get(9)?, events: vec![] }))
}

fn with_events(c: &Connection, mut run: Run) -> rusqlite::Result<Run> {
    let mut st = c.prepare_cached("SELECT event FROM pipeline_run_events WHERE run=?1 ORDER BY seq")?;
    run.events = st.query_map([&run.id], |r| r.get::<_, String>(0))?.flatten().filter_map(|t| serde_json::from_str(&t).ok()).collect();
    // The last sign of life of a machine at work, kept apart so it is not a log.
    let mut st = c.prepare_cached("SELECT event FROM pipeline_run_beats WHERE run=?1")?;
    run.events.extend(st.query_map([&run.id], |r| r.get::<_, String>(0))?.flatten().filter_map(|t| serde_json::from_str::<Event>(&t).ok()));
    Ok(run)
}

pub(crate) fn load(c: &Connection, id: &str) -> rusqlite::Result<Option<Run>> {
    let r = c.query_row(&format!("SELECT {COLS} FROM pipeline_runs WHERE id=?1"), [id], row).optional()?.flatten();
    r.map(|r| with_events(c, r)).transpose()
}

/// Every open run, for the watcher and the status cache.
pub(crate) fn open_runs(c: &Connection) -> rusqlite::Result<Vec<Run>> {
    let mut st = c.prepare_cached(&format!("SELECT {COLS} FROM pipeline_runs WHERE closed IS NULL ORDER BY began"))?;
    let rows: Vec<Run> = st.query_map([], row)?.flatten().flatten().collect();
    rows.into_iter().map(|r| with_events(c, r)).collect()
}

// ── Where a worker's work is, for its status ────────────────────────────────

type Kept = HashMap<String, Vec<Run>>;
/// The open runs by worker, read again after every change here and by the watcher. A copy for speed: the
/// worker list asks for it for every worker, and the tables are the truth.
static OPEN: LazyLock<RwLock<Kept>> = LazyLock::new(Default::default);

pub(crate) async fn refresh(store: &SharedStore) {
    let read = store.read_async(|c| Ok(open_runs(c)?)).await;
    let Ok(runs) = read else {
        tracing::warn!(measured = false, n_considered = 0, verdict = "pipeline_runs_unread", "open pipelines could not be read; statuses keep the last answer");
        return;
    };
    let mut by: Kept = HashMap::new();
    for r in runs {
        by.entry(r.worker.clone()).or_default().push(r);
    }
    if let Ok(mut o) = OPEN.write() {
        *o = by;
    }
}

/// How far a run has got: nearer the start is further behind.
fn share(s: &Standing) -> f64 {
    s.at.map_or(1.0, |i| i as f64 / s.stages.len().max(1) as f64)
}

/// What a worker's status shows of its work, or null when it has none open. With several, the one furthest
/// behind, and how many there are.
pub(crate) fn summary_of(worker: &str) -> Value {
    let Ok(open) = OPEN.read() else { return Value::Null };
    let Some(runs) = open.get(worker) else { return Value::Null };
    let mut all: Vec<(&Run, Standing)> = runs.iter().map(|r| (r, r.standing())).collect();
    all.sort_by(|a, b| share(&a.1).total_cmp(&share(&b.1)));
    let Some((r, s)) = all.first() else { return Value::Null };
    let t = now();
    json!({"id": r.id, "title": r.plan.title, "steps": r.plan.stages.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(),
        "n": s.at.unwrap_or(r.plan.stages.len()), "text": pl::say(&r.plan, s, t), "health": pl::health(&r.plan, s, t, &|_| None),
        "needs_worker": pl::needs_worker(&r.plan, s), "open": all.len()})
}

/// When this worker's last pipeline finished, if it had one and none is open: a scratch worker's work is over.
pub(crate) fn finished_at(c: &Connection, worker: &str) -> rusqlite::Result<Option<i64>> {
    c.query_row("SELECT MAX(closed) FROM pipeline_runs WHERE worker=?1 AND closed_why='done' \
                 AND NOT EXISTS (SELECT 1 FROM pipeline_runs WHERE worker=?1 AND closed IS NULL)", [worker], |r| r.get(0))
}

// ── Writing ─────────────────────────────────────────────────────────────────

/// Take one event in, or say why it does not count. The check and the write are one transaction, so two
/// answers to one question cannot both stand.
pub(crate) async fn take(store: &SharedStore, run: &str, e: Event) -> Result<(Run, Standing), String> {
    let out: Arc<Mutex<Result<(Run, Standing), String>>> = Arc::new(Mutex::new(Err("it could not be saved".into())));
    let (slot, id) = (out.clone(), run.to_string());
    let (stage, kind, who) = (e.stage.clone(), e.kind, e.who.clone());
    let wrote = store
        .write_async(move |c| {
            let answer = take_in(c, &id, e)?;
            let applied = answer.is_ok();
            if let Ok(mut s) = slot.lock() {
                *s = answer;
            }
            Ok(WriteOutcome { applied, events: vec![] })
        })
        .await;
    let answer = match wrote {
        Ok(_) => out.lock().map(|s| s.clone()).unwrap_or_else(|_| Err("it could not be saved".into())),
        Err(err) => Err(format!("it could not be saved: {err}")),
    };
    match &answer {
        Ok((r, s)) => {
            tracing::info!(run, worker = %r.worker, stage, ?kind, by = %who, done = s.done, measured = true, n_considered = 1, verdict = "pipeline_stage_moved", "a stage moved");
            if kind != Kind::Progress {
                refresh(store).await;
            }
        }
        Err(why) => tracing::info!(run, stage, ?kind, by = %who, why, measured = true, n_considered = 1, verdict = "pipeline_event_refused", "an event changed nothing"),
    }
    answer
}

fn take_in(c: &Connection, id: &str, mut e: Event) -> rusqlite::Result<Result<(Run, Standing), String>> {
    let Some(mut run) = load(c, id)? else { return Ok(Err("there is no such pipeline".into())) };
    if run.closed.is_some() {
        return Ok(Err(format!("it is over: {}", run.closed_why)));
    }
    if run.events.iter().any(|x| x.id == e.id) {
        let s = run.standing();
        return Ok(Ok((run, s)));   // heard before
    }
    if run.events.len() >= EVENTS_MAX {
        return Ok(Err(format!("this pipeline has {EVENTS_MAX} events, which is a loop; stop it and set out a new one")));
    }
    let before = run.standing();
    if e.attempt == 0 {
        // The one speaking does not count tries: after a failure it is the next, else the one it is on.
        e.attempt = run.plan.index(&e.stage).map_or(1, |i| before.stages[i].attempt + (before.stages[i].state == St::Failed) as u32);
    }
    if let Err(why) = pl::accepts(&run.plan, &before, &e) {
        return Ok(Err(why));
    }
    let text = serde_json::to_string(&e).unwrap_or_default();
    if e.kind == Kind::Progress {
        c.execute("INSERT INTO pipeline_run_beats (run, stage, event) VALUES (?1,?2,?3) ON CONFLICT(run, stage) DO UPDATE SET event=excluded.event", params![id, e.stage, text])?;
        run.events.push(e);
        let s = run.standing();
        return Ok(Ok((run, s)));
    }
    c.execute("INSERT INTO pipeline_run_events (run, id, event, seen) VALUES (?1,?2,?3,?4)", params![id, e.id, text, now()])?;
    if !matches!(e.kind, Kind::Started | Kind::Waiting) {
        c.execute("DELETE FROM pipeline_run_beats WHERE run=?1 AND stage=?2", params![id, e.stage])?;
        run.events.retain(|x| !(x.kind == Kind::Progress && x.stage == e.stage));
    }
    let kind = serde_json::to_value(e.kind).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    run.events.push(e.clone());
    let s = run.standing();
    if s.done {
        let at = s.stages.iter().filter_map(|x| x.ended_at).max().unwrap_or(e.at);
        c.execute("UPDATE pipeline_runs SET closed=?2, closed_why='done' WHERE id=?1", params![id, at])?;
        run.closed = Some(at);
        run.closed_why = "done".into();
    }
    let data = json!({"run": id, "title": run.plan.title, "request": run.request, "stage": e.stage,
        "name": run.plan.index(&e.stage).map(|i| run.plan.stages[i].name.clone()), "kind": kind, "by": e.by, "who": e.who, "say": e.say,
        "attempt": e.attempt, "place": e.place, "version": e.version, "wait": e.wait, "happened_at": e.at, "done": s.done});
    ledger(c, &run.worker, &format!("pipeline.stage.{kind}"), &data, &format!("pipeline:{id}:{}", e.id))?;
    if s.done {
        ledger(c, &run.worker, "pipeline.finished", &json!({"run": id, "title": run.plan.title, "request": run.request}), &format!("pipeline:{id}:finished"))?;
    }
    Ok(Ok((run, s)))
}

fn ledger(c: &Connection, worker: &str, kind: &str, data: &Value, idem: &str) -> rusqlite::Result<()> {
    c.execute("INSERT OR IGNORE INTO session_events (ts, session, type, data, idem, source) VALUES (?1,?2,?3,?4,?5,'amux')",
        params![chrono::Utc::now().timestamp_millis() as f64 / 1000.0, worker, kind, data.to_string(), idem])?;
    Ok(())
}

pub(crate) fn event(stage: &str, kind: Kind, by: Source, who: &str) -> Event {
    Event { id: ulid::Ulid::new().to_string(), stage: stage.into(), kind, at: now(), attempt: 0, by, who: who.into(), wait: None, say: String::new(), version: None, place: None }
}

// ── Reading ─────────────────────────────────────────────────────────────────

pub(crate) fn view(run: &Run, whole: bool) -> Value {
    let (s, t) = (run.standing(), now());
    let stages: Vec<Value> = run.plan.stages.iter().zip(&s.stages).map(|(p, n)| {
        let mut v = serde_json::to_value(p).unwrap_or_default();
        if let (Some(o), Ok(Value::Object(now))) = (v.as_object_mut(), serde_json::to_value(n)) {
            // The plan's place is where it should run; the event's is where it did.
            o.insert("planned_place".into(), json!(p.place));
            o.extend(now);
            o.insert("waited_s".into(), json!(n.ready_at.map(|a| n.started_at.or(n.ended_at).unwrap_or(t) - a)));
            o.insert("ran_s".into(), json!(n.started_at.map(|a| n.ended_at.unwrap_or(t) - a)));
            o.insert("judged".into(), json!(p.check == Check::Judge));
        }
        v
    }).collect();
    let mut v = json!({"id": run.id, "worker": run.worker, "kind": run.kind, "request": run.request, "title": run.plan.title, "version": run.version,
        "began": run.began, "closed": run.closed, "closed_why": run.closed_why, "at": s.at, "done": s.done, "stages": stages,
        "text": if run.closed.is_some() && !s.done { format!("Stopped: {}", run.closed_why) } else { pl::say(&run.plan, &s, t) },
        "health": pl::health(&run.plan, &s, t, &|_| None), "needs_worker": run.closed.is_none() && pl::needs_worker(&run.plan, &s)});
    if whole {
        v["events"] = json!(run.events);
    }
    v
}

async fn templates() -> Response {
    let t: Value = serde_json::from_str(TEMPLATES).unwrap_or_default();
    Json(json!({"measured": true, "n_considered": t.as_object().map_or(0, Map::len), "templates": t})).into_response()
}

/// The runs a caller may see: the owner and a worker that is not isolated see all, an isolated one its own.
fn hidden_from(headers: &HeaderMap, worker: &str) -> bool {
    worker_origin(headers).is_some_and(|w| w != worker && (super::session_verbs::session_is_isolated(&w) || super::session_verbs::session_is_isolated(worker)))
}

async fn list(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let (worker, open) = (q.get("worker").cloned().unwrap_or_default(), q.get("open").is_some_and(|v| v == "1"));
    let read = state.store.read_async(move |c| {
        let mut st = c.prepare(&format!("SELECT {COLS} FROM pipeline_runs WHERE (?1='' OR worker=?1) AND (?2=0 OR closed IS NULL) ORDER BY closed IS NOT NULL, began DESC LIMIT 200"))?;
        let rows: Vec<Run> = st.query_map(params![worker, open], row)?.flatten().flatten().collect();
        Ok(rows.into_iter().map(|r| with_events(c, r)).collect::<rusqlite::Result<Vec<_>>>()?)
    }).await;
    match read {
        Ok(runs) => {
            let n = runs.len();
            let runs: Vec<Value> = runs.iter().filter(|r| !hidden_from(&headers, &r.worker)).map(|r| view(r, false)).collect();
            Json(json!({"measured": true, "n_considered": n, "runs": runs})).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"measured": false, "n_considered": 0, "why_unmeasured": e.to_string(), "runs": []}))).into_response(),
    }
}

async fn found(state: &AppState, id: &str) -> Result<Run, Box<Response>> {
    let key = id.to_string();
    match state.store.read_async(move |c| Ok(load(c, &key)?)).await {
        Ok(Some(r)) => Ok(r),
        Ok(None) => Err(Box::new(refuse(StatusCode::NOT_FOUND, "there is no such pipeline"))),
        Err(e) => Err(Box::new(refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))),
    }
}

async fn one(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    match found(&state, &id).await {
        Ok(r) if hidden_from(&headers, &r.worker) => refuse(StatusCode::NOT_FOUND, "there is no such pipeline"),
        Ok(r) => Json(view(&r, true)).into_response(),
        Err(r) => *r,
    }
}

// ── Setting out and changing ────────────────────────────────────────────────

/// The stages this work must have, whoever writes the plan: a template's own required ones.
fn required(kind: &str) -> Vec<Stage> {
    template(kind).map(|p| p.stages.into_iter().filter(|s| s.required).collect()).unwrap_or_default()
}

fn template(kind: &str) -> Option<Plan> {
    let all: Value = serde_json::from_str(TEMPLATES).ok()?;
    serde_json::from_value(json!({"title": all[kind]["title"], "stages": all[kind]["stages"]})).ok()
}

/// A plan from what was sent: a template, stages, or a template with stages that replace its own.
fn plan_from(body: &Value) -> Result<(Plan, String, Vec<String>), String> {
    let kind = body["template"].as_str().unwrap_or("").trim().to_string();
    let base = if kind.is_empty() { None } else {
        Some(template(&kind).ok_or_else(|| format!("there is no template {kind}; see GET /api/pipelines/runs/templates"))?)
    };
    let title = body["title"].as_str().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
    let stages = match body.get("stages") {
        Some(v) if !v.is_null() => serde_json::from_value::<Vec<Stage>>(v.clone()).map_err(|e| format!("the stages do not read: {e}"))?,
        _ => base.as_ref().map(|b| b.stages.clone()).ok_or("send stages, or name a template")?,
    };
    let plan = Plan { title: title.or(base.map(|b| b.title)).unwrap_or_default(), stages };
    let (plan, added) = plan.with_required(&required(&kind));
    match plan.problems() {
        p if p.is_empty() => Ok((plan, kind, added)),
        p => Err(p.join("; ")),
    }
}

async fn make(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Json(body): Json<Value>) -> Response {
    let (worker, by) = match worker_origin(&headers) {
        Some(w) => (w.clone(), w),
        None => {
            let by = match owner_proven(&state, &headers, &uri, "pipeline_not_owner", "set out a pipeline for a worker") { Ok(b) => b, Err(r) => return *r };
            (body["worker"].as_str().unwrap_or("").trim().to_string(), by)
        }
    };
    if worker.is_empty() || !super::session_verbs::env_path(&worker).exists() {
        return refuse(StatusCode::BAD_REQUEST, "name the worker whose work this is");
    }
    let (plan, kind, added) = match plan_from(&body) {
        Ok(v) => v,
        Err(e) => return refuse(StatusCode::UNPROCESSABLE_ENTITY, e),
    };
    let request = body["request"].as_str().unwrap_or("").trim().chars().take(40).collect::<String>();
    let id = format!("run-{}", ulid::Ulid::new().to_string().to_lowercase());
    let (rid, w, text, t) = (id.clone(), worker.clone(), serde_json::to_string(&plan).unwrap_or_default(), now());
    let (k, req, title) = (kind.clone(), request.clone(), plan.title.clone());
    let wrote = state.store.write_async(move |c| {
        let n: i64 = c.query_row("SELECT COUNT(*) FROM pipeline_runs WHERE worker=?1 AND closed IS NULL", [&w], |r| r.get(0))?;
        if n >= OPEN_PER_WORKER {
            return Ok(WriteOutcome { applied: false, events: vec![] });
        }
        c.execute("INSERT INTO pipeline_runs (id, worker, kind, request, plan, began) VALUES (?1,?2,?3,?4,?5,?6)", params![rid, w, k, req, text, t])?;
        c.execute("INSERT INTO pipeline_run_plans (run, version, plan, by, at) VALUES (?1,1,?2,?3,?4)", params![rid, text, by, t])?;
        ledger(c, &w, "pipeline.started", &json!({"run": rid, "title": title, "kind": k, "request": req}), &format!("pipeline:{rid}:started"))?;
        Ok(WriteOutcome { applied: true, events: vec![] })
    }).await;
    match wrote {
        Ok(r) if r.applied => {}
        Ok(_) => return refuse(StatusCode::CONFLICT, format!("{worker} already has {OPEN_PER_WORKER} open pipelines; finish or stop one")),
        Err(e) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
    refresh(&state.store).await;
    tracing::info!(run = %id, worker = %worker, kind, stages = plan.stages.len(), put_back = added.len(), measured = true, n_considered = 1, verdict = "pipeline_run_made", "work was set out as stages");
    match found(&state, &id).await {
        Ok(r) => {
            let mut v = view(&r, false);
            v["ok"] = json!(true);
            v["put_back"] = json!(added);
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(r) => *r,
    }
}

/// A commit begins a pipeline when its worker has none open, so every change is followed to live without anyone
/// asking for it. A worker that set its own stages out keeps those. `AMUX_PIPELINE_AUTO=0` (worker, group or
/// global) turns it off. It ends at "On main" for a repository this server does not deploy.
pub(crate) async fn from_commit(state: &AppState, worker: &str, dir: &str, subject: &str, requests: &[i64]) {
    let off = crate::environment::resolve(crate::environment::Scope::Lane(worker), "AMUX_PIPELINE_AUTO").is_some_and(|v| v.trim() == "0");
    if off || dir.is_empty() || !std::path::Path::new(dir).is_dir() {
        return;
    }
    let (w, title, d) = (worker.to_string(), subject.trim().chars().take(140).collect::<String>(), dir.to_string());
    let here = d.clone();
    let deployed = tokio::task::spawn_blocking(move || same_repository(std::path::Path::new(&here), std::env::var("AMUX_REPO_DIR").ok().as_deref())).await.unwrap_or(false);
    let Some(mut plan) = template("code") else { return };
    plan.title = if title.is_empty() { "A change to code".into() } else { title };
    plan.stages.retain(|s| s.id != "seen" && (deployed || s.id != "live"));
    let (id, text, request) = (format!("run-{}", ulid::Ulid::new().to_string().to_lowercase()), serde_json::to_string(&plan).unwrap_or_default(), requests.first().map(|n| format!("MSG-{n}")).unwrap_or_default());
    // The commit is a moment old: the run begins just before it, so it is the first thing seen.
    let (rid, t) = (id.clone(), now() - 120);
    let made = state.store.write_async(move |c| {
        let n = c.execute("INSERT INTO pipeline_runs (id, worker, kind, request, dir, plan, began) SELECT ?1,?2,'auto',?3,?4,?5,?6 \
                           WHERE NOT EXISTS (SELECT 1 FROM pipeline_runs WHERE worker=?2 AND closed IS NULL)", params![rid, w, request, d, text, t])?;
        if n > 0 {
            c.execute("INSERT INTO pipeline_run_plans (run, version, plan, by, at) VALUES (?1,1,?2,'amux',?3)", params![rid, text, t])?;
            ledger(c, &w, "pipeline.started", &json!({"run": rid, "title": plan.title, "kind": "auto", "request": request}), &format!("pipeline:{rid}:started"))?;
        }
        Ok(WriteOutcome { applied: n > 0, events: vec![] })
    }).await;
    if made.is_ok_and(|r| r.applied) {
        tracing::info!(run = %id, worker, deployed, measured = true, n_considered = 1, verdict = "pipeline_run_made", "a commit began a pipeline");
        refresh(&state.store).await;
    }
}

fn same_repository(dir: &std::path::Path, served: Option<&str>) -> bool {
    let common = |d: &std::path::Path| {
        let o = std::process::Command::new("git").arg("-C").arg(d).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]).output().ok()?;
        o.status.success().then(|| std::fs::canonicalize(String::from_utf8_lossy(&o.stdout).trim()).ok()).flatten()
    };
    served.and_then(|s| common(std::path::Path::new(s))).is_some_and(|s| common(dir) == Some(s))
}

/// Close what a commit began and nothing has touched for days: a change that was dropped.
pub(crate) async fn close_quiet(store: &SharedStore, run: &Run, days: i64) {
    let last = run.events.iter().map(|e| e.at).max().unwrap_or(run.began);
    if run.kind != "auto" || now() - last < days * 86_400 {
        return;
    }
    let (id, w, why, t) = (run.id.clone(), run.worker.clone(), format!("nothing happened for {days} days"), now());
    let shut = store.write_async(move |c| {
        let n = c.execute("UPDATE pipeline_runs SET closed=?2, closed_why=?3 WHERE id=?1 AND closed IS NULL", params![id, t, why])?;
        if n > 0 {
            ledger(c, &w, "pipeline.stopped", &json!({"run": id, "why": why, "by": "amux"}), &format!("pipeline:{id}:stopped"))?;
        }
        Ok(WriteOutcome { applied: n > 0, events: vec![] })
    }).await;
    match shut {
        Ok(r) if r.applied => tracing::info!(run = %run.id, worker = %run.worker, days, measured = true, n_considered = 1, verdict = "pipeline_run_quiet_closed", "a change nobody touched for days was closed"),
        Ok(_) => {}
        Err(e) => tracing::warn!(run = %run.id, error = %e, measured = false, n_considered = 1, verdict = "pipeline_run_not_closed", "a quiet pipeline could not be closed; tried again next pass"),
    }
}

/// The worker whose run it is, or the owner.
/// The owner, proven on this request, by the name the audit records. `owner_only` alone would take a caller with no worker
/// header for the owner on a server that has no owner credential; here such a server can approve nothing (security, 2026-12-27).
fn owner_proven(state: &AppState, headers: &HeaderMap, uri: &Uri, verdict: &'static str, what: &str) -> Result<String, Box<Response>> {
    use super::human_proof::{check, refusal, Proven, Verdict};
    owner_only(state, headers, uri, verdict, what)?;
    match check(headers, verdict) {
        Verdict::Proven(p @ Proven::Owner) => Ok(p.actor()),
        got => {
            tracing::warn!(what, ?got, measured = true, n_considered = 1, verdict, "nobody proved to be the owner, so it was refused");
            Err(Box::new(refusal(verdict)))
        }
    }
}

fn may_change(state: &AppState, headers: &HeaderMap, uri: &Uri, run: &Run) -> Result<String, Box<Response>> {
    match worker_origin(headers) {
        Some(w) if w == run.worker => Ok(w),
        Some(_) => Err(Box::new(refuse(StatusCode::FORBIDDEN, format!("this is {}'s work", run.worker)))),
        None => owner_proven(state, headers, uri, "pipeline_not_owner", "change another's pipeline"),
    }
}

async fn change(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let run = match found(&state, &id).await { Ok(r) => r, Err(r) => return *r };
    let by = match may_change(&state, &headers, &uri, &run) { Ok(b) => b, Err(r) => return *r };
    if run.closed.is_some() {
        return refuse(StatusCode::CONFLICT, format!("it is over: {}", run.closed_why));
    }
    let why = body["why"].as_str().unwrap_or("").trim().chars().take(300).collect::<String>();
    let stop = body["stop"].as_str().map(str::trim).unwrap_or("").chars().take(300).collect::<String>();
    let next = if stop.is_empty() {
        let stages = match serde_json::from_value::<Vec<Stage>>(body["stages"].clone()) {
            Ok(s) => s,
            Err(e) => return refuse(StatusCode::UNPROCESSABLE_ENTITY, format!("the stages do not read: {e}")),
        };
        let title = body["title"].as_str().unwrap_or(&run.plan.title).to_string();
        let (p, _) = Plan { title, stages }.with_required(&required(&run.kind));
        // The owner may take out what the owner required; a worker may not.
        if let Err(e) = run.plan.may_become(&p, &run.standing()) {
            return refuse(StatusCode::CONFLICT, e);
        }
        Some(p)
    } else if stop == "done" {
        return refuse(StatusCode::UNPROCESSABLE_ENTITY, "a pipeline is done when its last stage passes; say why it is stopped instead");
    } else { None };
    let (rid, w, v, t) = (id.clone(), run.worker.clone(), run.version, now());
    let wrote = state.store.write_async(move |c| {
        let n = match &next {
            None => {
                let n = c.execute("UPDATE pipeline_runs SET closed=?2, closed_why=?3 WHERE id=?1 AND closed IS NULL", params![rid, t, stop])?;
                if n > 0 {
                    ledger(c, &w, "pipeline.stopped", &json!({"run": rid, "why": stop, "by": by}), &format!("pipeline:{rid}:stopped"))?;
                }
                n
            }
            Some(p) => {
                let text = serde_json::to_string(p).unwrap_or_default();
                // Only over the version that was read: two edits at once do not lose one.
                let n = c.execute("UPDATE pipeline_runs SET plan=?2, version=version+1 WHERE id=?1 AND version=?3 AND closed IS NULL", params![rid, text, v])?;
                if n > 0 {
                    c.execute("INSERT INTO pipeline_run_plans (run, version, plan, by, why, at) VALUES (?1,?2,?3,?4,?5,?6)", params![rid, v + 1, text, by, why, t])?;
                }
                n
            }
        };
        Ok(WriteOutcome { applied: n > 0, events: vec![] })
    }).await;
    match wrote {
        Ok(r) if r.applied => {}
        Ok(_) => return refuse(StatusCode::CONFLICT, "it changed while you were editing; read it again"),
        Err(e) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
    refresh(&state.store).await;
    match found(&state, &id).await { Ok(r) => Json(view(&r, false)).into_response(), Err(r) => *r }
}

fn text(v: &Value, max: usize) -> String {
    v.as_str().unwrap_or("").trim().chars().take(max).collect()
}

/// A worker's word on its own work.
async fn word(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let Some(w) = worker_origin(&headers) else {
        return refuse(StatusCode::FORBIDDEN, "this is for the worker doing the work; a person answers with /decide");
    };
    let run = match found(&state, &id).await { Ok(r) => r, Err(r) => return *r };
    if run.worker != w {
        return refuse(StatusCode::FORBIDDEN, format!("this is {}'s work", run.worker));
    }
    let Ok(kind) = serde_json::from_value::<Kind>(body["kind"].clone()) else {
        return refuse(StatusCode::UNPROCESSABLE_ENTITY, "kind is one of started, waiting, passed, failed, skipped");
    };
    if matches!(kind, Kind::Changed | Kind::Progress | Kind::Unmeasured) {
        return refuse(StatusCode::FORBIDDEN, "amux reports that itself");
    }
    let mut e = event(body["stage"].as_str().unwrap_or(""), kind, Source::Worker, &w);
    e.say = text(&body["say"], 400);
    e.wait = serde_json::from_value(body["wait"].clone()).ok();
    if let Some(i) = body["id"].as_str().filter(|i| !i.is_empty() && i.len() <= 80) {
        e.id = format!("w:{i}");   // its own retry is the same event
    }
    answer(take(&state.store, &id, e).await)
}

fn answer(r: Result<(Run, Standing), String>) -> Response {
    match r {
        Ok((run, _)) => {
            let mut v = view(&run, false);
            v["ok"] = json!(true);
            Json(v).into_response()
        }
        Err(why) => refuse(StatusCode::CONFLICT, why),
    }
}

/// Look now. It says nothing about any stage, so asking closes nothing that is not done.
async fn check(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Path(id): Path<String>) -> Response {
    let run = match found(&state, &id).await { Ok(r) => r, Err(r) => return *r };
    if let Err(r) = may_change(&state, &headers, &uri, &run) {
        return *r;
    }
    let run = if run.closed.is_some() { run } else { crate::runtime_jobs::pipeline_watch::check_now(&state, run).await };
    Json(view(&run, false)).into_response()
}

/// A person's yes or no. A yes is for the version there is when they press it, sent back so a page that is
/// out of date cannot approve what its reader never saw.
async fn decide(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let who = match owner_proven(&state, &headers, &uri, "pipeline_not_a_person", "answer for a person") { Ok(w) => w, Err(r) => return *r };
    let run = match found(&state, &id).await { Ok(r) => r, Err(r) => return *r };
    let stage = body["stage"].as_str().unwrap_or("");
    let Some(i) = run.plan.index(stage) else { return refuse(StatusCode::NOT_FOUND, "there is no such stage") };
    if !matches!(run.plan.stages[i].check, Check::Approve { .. } | Check::Judge | Check::Rollout { .. }) {
        return refuse(StatusCode::CONFLICT, format!("{} is not a person's to answer", run.plan.stages[i].name));
    }
    let Some(yes) = body["yes"].as_bool() else { return refuse(StatusCode::UNPROCESSABLE_ENTITY, "send yes: true or false") };
    let mut e = event(stage, if yes { Kind::Passed } else { Kind::Failed }, Source::Person, &who);
    e.say = text(&body["say"], 400);
    e.version = body["version"].as_str().map(str::to_string);
    answer(take(&state.store, &id, e).await)
}

#[cfg(test)]
#[path = "pipeline_runs_tests.rs"]
mod tests;
