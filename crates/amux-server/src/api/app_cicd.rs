//! `/api/app-cicd`: an App's link to a git repository, the workers the owner
//! allowed to release it, and its releases (docs/design/apps-cicd.md).
//!
//! | Route | Who |
//! |---|---|
//! | `GET /api/app-cicd` | links with their current release, and recent releases, for the Apps and Pipelines tabs |
//! | `GET /api/app-cicd/{app}` | one App |
//! | `PUT`, `DELETE /api/app-cicd/{app}` | link, unlink: the owner or an allowed worker |
//! | `POST /api/app-cicd/{app}/release` | release a commit: the same |
//! | `POST /api/app-cicd/{app}/rollback` | go back to the version before the live one: the same |
//! | `POST /api/app-cicd/{app}/land` | land a git bundle of commits on the branch: the same |
//! | `GET /api/app-cicd/{app}/releases/{id}`, `/lands/{id}` | one, with its log |
//! | `PUT`, `DELETE /api/app-cicd/{app}/workers/{worker}` | allow a worker: the owner |
//!
//! "The owner" is a signed-in person (`public_links::person_of`), as for
//! approving a public link: a worker can read the owner bearer. A worker is
//! one that presented its minted token. Refusals log `app_release_refused`.

use super::app_land::{self, Land};
use super::app_release::{self as release, Begin, Remote};
use super::app_run;
use super::static_files::public_links;
use super::AppState;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Value};
use std::collections::HashMap;

const RECENT: usize = 100;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list))
        .route("/{app}", get(detail).put(link).delete(unlink))
        .route("/{app}/release", post(start))
        .route("/{app}/releases/{id}", get(one))
        .route("/{app}/rollback", post(rollback))
        .route("/{app}/land", post(start_land).layer(axum::extract::DefaultBodyLimit::max(app_land::MAX_BUNDLE)))
        .route("/{app}/lands/{id}", get(one_land))
        .route("/{app}/workers/{worker}", put(allow).delete(disallow))
}

fn bad(code: StatusCode, why: impl Into<String>) -> Response {
    (code, Json(json!({"error": why.into()}))).into_response()
}
fn broke(e: impl std::fmt::Display) -> Response {
    tracing::warn!(target: "amux::apps", error = %e, measured = false, verdict = "app_cicd_store_failed", "an App release record could not be read or written");
    bad(StatusCode::INTERNAL_SERVER_ERROR, "the record could not be read or written")
}

// ── Who may ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum By {
    Owner,
    Worker(String),
}
impl By {
    fn text(&self) -> String {
        match self {
            By::Owner => "owner".into(),
            By::Worker(w) => format!("worker:{w}"),
        }
    }
}

fn refuse(app: &str, who: &str, what: &str, why: &str) -> Box<Response> {
    tracing::warn!(target: "amux::apps", app, who, what, why, measured = true, n_considered = 1, verdict = "app_release_refused", "a request to link or release an App was refused");
    Box::new(bad(StatusCode::FORBIDDEN, why))
}

fn owner(state: &AppState, headers: &HeaderMap) -> bool {
    super::session_verbs::hdr_worker(headers).is_empty()
        && super::static_files::public_links::person_of(state, headers).as_deref() == Some("owner")
}

/// The one decision on who may link or release `app` (A14).
fn authorize(state: &AppState, headers: &HeaderMap, app: &str, what: &str) -> Result<By, Box<Response>> {
    use super::worker_identity as id;
    if owner(state, headers) {
        return Ok(By::Owner);
    }
    let worker = super::session_verbs::hdr_worker(headers);
    if worker.is_empty() {
        return Err(refuse(app, "-", what, "only the owner, signed in to the dashboard, or a worker the owner allowed for this App can do this"));
    }
    let shown = headers.get(id::TOKEN_HEADER).and_then(|v| v.to_str().ok());
    if id::check_with(&crate::config::amux_home(), &worker, shown, id::Mode::Enforce) != id::Check::Valid {
        return Err(refuse(app, &worker, what, "this worker did not present its own token; restart it to get one"));
    }
    let allowed = state.store.read().and_then(|c| {
        Ok(c.query_row("SELECT 1 FROM app_release_workers WHERE app = ?1 AND session = ?2", params![app, worker], |_| Ok(())).optional()?.is_some())
    });
    match allowed {
        Ok(true) => Ok(By::Worker(worker)),
        Ok(false) => Err(refuse(app, &worker, what, &format!("the owner has not allowed {worker} for {app}: in Apps, open {app}'s menu, Repository and releases"))),
        Err(e) => Err(Box::new(broke(e))),
    }
}

/// A link to this App exists for people outside amux, approved or waiting.
fn has_public_link(app: &str) -> bool {
    let all = public_links::load(&crate::config::amux_home());
    all.iter().any(|l| l.kind == "page" && l.path == app) || public_links::lookup(all, app).is_some_and(|l| l.port > 0 && l.is_public())
}

/// What `app` names: an HTML App (`page`) or an App on a port (`port`), by its
/// name in the Apps tab.
fn known(app: &str) -> Result<&'static str, Box<Response>> {
    if !super::pages::valid_name(app) && !public_links::valid_id(app) {
        return Err(Box::new(bad(StatusCode::BAD_REQUEST, "an App's name is lowercase letters, digits and dashes")));
    }
    let page = super::pages::valid_name(app) && super::pages::root().join(app).join("index.html").is_file();
    let port = app_run::link_port(&crate::config::amux_home(), app).is_some();
    match (page, port) {
        (true, true) => Err(Box::new(bad(StatusCode::CONFLICT, format!("an HTML App and an App on a port are both named {app}; rename the one on a port in Apps")))),
        (true, false) => Ok("page"),
        (false, true) => Ok("port"),
        _ => Err(Box::new(bad(StatusCode::NOT_FOUND, format!("no App named {app}")))),
    }
}

// ── Reading ─────────────────────────────────────────────────────────────────

const REL_COLS: &str = "id, app, repo, branch, sha, subject, checks, build, artifact, health, linked_by, requested_by, request, state, stage, stages, error, created_at, finished_at, artifact_sha256, kind, start, port, install";

fn release_json(r: &Row) -> rusqlite::Result<Value> {
    let s = |i: usize| r.get::<_, String>(i);
    let (repo, sha) = (s(2)?, s(4)?);
    let url = (repo.starts_with("https://github.com/") && sha.len() == 40).then(|| format!("{repo}/commit/{sha}"));
    let (created, finished) = (r.get::<_, i64>(17)?, r.get::<_, Option<i64>>(18)?);
    Ok(json!({
        "id": s(0)?, "app": s(1)?, "repo": repo, "branch": s(3)?, "sha": sha, "subject": s(5)?, "commit_url": url,
        "checks": s(6)?, "build": s(7)?, "artifact": s(8)?, "health": s(9)?, "linked_by": s(10)?,
        "requested_by": s(11)?, "request": s(12)?, "state": s(13)?, "stage": s(14)?,
        "stages": serde_json::from_str::<Value>(&s(15)?).unwrap_or_else(|_| json!([])),
        "error": s(16)?, "created_at": created, "finished_at": finished, "total_s": finished.map(|f| f - created),
        "artifact_sha256": s(19)?, "kind": s(20)?, "start": s(21)?, "port": r.get::<_, u16>(22)?, "install": s(23)?, "where": "local",
    }))
}

fn releases(c: &Connection, app: Option<&str>, n: usize) -> rusqlite::Result<Vec<Value>> {
    let mut q = c.prepare(&format!("SELECT {REL_COLS} FROM app_releases WHERE ?1 IS NULL OR app = ?1 ORDER BY id DESC LIMIT ?2"))?;
    let rows = q.query_map(params![app, n as i64], release_json)?.collect();
    rows
}

const LAND_COLS: &str = "id, app, repo, branch, checks, linked_by, requested_by, request, base, head, sha, subject, commits, attempts, state, stage, stages, error, release_id, created_at, finished_at, install";

fn land_json(r: &Row) -> rusqlite::Result<Value> {
    let s = |i: usize| r.get::<_, String>(i);
    let (repo, sha, state) = (s(2)?, s(10)?, s(14)?);
    let url = (state == "landed" && repo.starts_with("https://github.com/") && sha.len() == 40).then(|| format!("{repo}/commit/{sha}"));
    let (created, finished) = (r.get::<_, i64>(19)?, r.get::<_, Option<i64>>(20)?);
    Ok(json!({
        "id": s(0)?, "app": s(1)?, "repo": repo, "branch": s(3)?, "checks": s(4)?, "linked_by": s(5)?, "requested_by": s(6)?, "request": s(7)?,
        "base": s(8)?, "head": s(9)?, "sha": sha, "commit_url": url, "subject": s(11)?, "commits": r.get::<_, i64>(12)?, "attempts": r.get::<_, i64>(13)?,
        "state": state, "stage": s(15)?, "stages": serde_json::from_str::<Value>(&s(16)?).unwrap_or_else(|_| json!([])), "error": s(17)?,
        "release": s(18)?, "install": s(21)?, "created_at": created, "finished_at": finished, "total_s": finished.map(|f| f - created), "where": "local",
    }))
}

fn lands(c: &Connection, app: Option<&str>, n: usize) -> rusqlite::Result<Vec<Value>> {
    let mut q = c.prepare(&format!("SELECT {LAND_COLS} FROM app_lands WHERE ?1 IS NULL OR app = ?1 ORDER BY id DESC LIMIT ?2"))?;
    let rows = q.query_map(params![app, n as i64], land_json)?.collect();
    rows
}

fn app_json(c: &Connection, app: &str) -> rusqlite::Result<Value> {
    let link = c.query_row("SELECT repo, branch, checks, build, artifact, health, linked_by, linked_at, release_on_land, kind, start, install FROM app_repos WHERE app = ?1", [app], |r| {
        Ok(json!({"repo": r.get::<_, String>(0)?, "branch": r.get::<_, String>(1)?, "checks": r.get::<_, String>(2)?, "build": r.get::<_, String>(3)?,
            "artifact": r.get::<_, String>(4)?, "health": r.get::<_, String>(5)?, "linked_by": r.get::<_, String>(6)?, "linked_at": r.get::<_, i64>(7)?,
            "release_on_land": r.get::<_, bool>(8)?, "kind": r.get::<_, String>(9)?, "start": r.get::<_, String>(10)?, "install": r.get::<_, String>(11)?}))
    }).optional()?;
    let mut q = c.prepare("SELECT session FROM app_release_workers WHERE app = ?1 ORDER BY session")?;
    let workers = q.query_map([app], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let live = c.query_row(&format!("SELECT {REL_COLS} FROM app_releases WHERE app = ?1 AND state = 'live' ORDER BY id DESC LIMIT 1"), [app], release_json).optional()?;
    // Edited, restored or pointed elsewhere since the release: the App no longer serves that commit.
    let edited = match (live.as_ref().and_then(|l| l["kind"].as_str()), release::live_hash(c, app)?) {
        (Some("port"), _) => json!(app_run::link_port(&crate::config::amux_home(), app) != app_run::live_port(c, app)?),
        (Some(_), Some(h)) => json!(release::serving(app).as_deref() != Some(h.as_str())),
        _ => Value::Null,
    };
    Ok(json!({"app": app, "link": link, "workers": workers, "live": live, "edited_since": edited,
        "last": releases(c, Some(app), 1)?.into_iter().next(), "public": has_public_link(app)}))
}

async fn list(State(state): State<AppState>) -> Response {
    let out = state.store.read_async(|c| {
        let mut q = c.prepare("SELECT app FROM app_repos UNION SELECT app FROM app_release_workers ORDER BY 1")?;
        let names = q.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let apps = names.iter().map(|n| app_json(c, n)).collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({"n_considered": apps.len(), "apps": apps, "releases": releases(c, None, RECENT)?, "lands": lands(c, None, RECENT)?}))
    }).await;
    let sandbox = tokio::task::spawn_blocking(super::app_sandbox::runner).await.unwrap_or_else(|e| Err(e.to_string()));
    match out {
        Ok(mut v) => {
            v["measured"] = json!(true);
            v["sandbox"] = match sandbox {
                Ok(k) => json!({"kind": k}),
                Err(why) => json!({"kind": null, "why": why}),
            };
            Json(v).into_response()
        }
        Err(e) => broke(e),
    }
}

async fn detail(State(state): State<AppState>, UrlPath(app): UrlPath<String>) -> Response {
    let kind = match known(&app) {
        Ok(k) => k,
        Err(r) => return *r,
    };
    match state.store.read_async(move |c| {
        let mut v = app_json(c, &app)?;
        v["kind"] = json!(kind);
        v["releases"] = json!(releases(c, Some(&app), 20)?);
        v["lands"] = json!(lands(c, Some(&app), 20)?);
        Ok(v)
    }).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => broke(e),
    }
}

async fn one(State(state): State<AppState>, UrlPath((app, id)): UrlPath<(String, String)>) -> Response {
    let got = state.store.read_async(move |c| {
        Ok(c.query_row(&format!("SELECT {REL_COLS}, log FROM app_releases WHERE app = ?1 AND id = ?2"), params![app, id], |r| {
            let mut v = release_json(r)?;
            v["log"] = json!(r.get::<_, String>(24)?);
            Ok(v)
        }).optional()?)
    }).await;
    match got {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => bad(StatusCode::NOT_FOUND, "no such release"),
        Err(e) => broke(e),
    }
}

async fn one_land(State(state): State<AppState>, UrlPath((app, id)): UrlPath<(String, String)>) -> Response {
    let got = state.store.read_async(move |c| {
        Ok(c.query_row(&format!("SELECT {LAND_COLS}, log FROM app_lands WHERE app = ?1 AND id = ?2"), params![app, id], |r| {
            let mut v = land_json(r)?;
            v["log"] = json!(r.get::<_, String>(22)?);
            Ok(v)
        }).optional()?)
    }).await;
    match got {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => bad(StatusCode::NOT_FOUND, "no such land"),
        Err(e) => broke(e),
    }
}

// ── Changing ────────────────────────────────────────────────────────────────

fn linked_by(state: &AppState, app: &str) -> Result<Option<String>, Box<Response>> {
    state.store.read()
        .and_then(|c| Ok(c.query_row("SELECT linked_by FROM app_repos WHERE app = ?1", [app], |r| r.get(0)).optional()?))
        .map_err(|e| Box::new(broke(e)))
}

/// What a worker may not do to a link even when the owner allowed it for the App.
fn worker_limits(state: &AppState, app: &str, by: &By, what: &str) -> Result<(), Box<Response>> {
    let By::Worker(w) = by else { return Ok(()) };
    if has_public_link(app) {
        return Err(refuse(app, w, what, "this App has a public link, so only the owner changes which repository it comes from"));
    }
    if linked_by(state, app)?.as_deref() == Some("owner") {
        return Err(refuse(app, w, what, "the owner linked this App; only the owner changes that link"));
    }
    Ok(())
}

async fn link(State(state): State<AppState>, UrlPath(app): UrlPath<String>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let (kind, by) = match known(&app).and_then(|k| Ok((k, authorize(&state, &headers, &app, "link")?))) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    if let Err(r) = worker_limits(&state, &app, &by, "link") {
        return *r;
    }
    let s = |k: &str, d: &str| body[k].as_str().map(str::trim).filter(|v| !v.is_empty()).unwrap_or(d).to_string();
    let remote = match Remote::parse(&s("repo", "")) {
        Ok(r) => r,
        Err(e) => return bad(StatusCode::BAD_REQUEST, e),
    };
    if let Remote::Local(p) = &remote {
        if let By::Worker(w) = &by {
            return *refuse(&app, w, "link", "only the owner links a repository by its path on this server");
        }
        if !p.is_dir() {
            return bad(StatusCode::BAD_REQUEST, "no repository at that path");
        }
    }
    let (branch, artifact) = (s("branch", "main"), s("artifact", "index.html"));
    if !release::valid_branch(&branch) {
        return bad(StatusCode::BAD_REQUEST, "that is not a branch name");
    }
    if !release::valid_artifact(&artifact) {
        return bad(StatusCode::BAD_REQUEST, "artifact is a file inside the repository, such as dist/index.html");
    }
    let (checks, build, start) = (s("checks", ""), s("build", ""), if kind == "port" { s("start", "") } else { String::new() });
    let health = s("health", if kind == "port" { "/" } else { "" });
    if kind == "port" {
        if start.is_empty() {
            return bad(StatusCode::BAD_REQUEST, "start is required: the command that serves the App on 127.0.0.1, port $PORT");
        }
        if !health.starts_with('/') || health.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return bad(StatusCode::BAD_REQUEST, "for an App on a port, health is the path to request, such as /health");
        }
        let calls = public_links::lookup(public_links::load(&crate::config::amux_home()), &app).is_some_and(|l| !l.api_allow.is_empty() || !l.api_requested.is_empty());
        if calls {
            return bad(StatusCode::CONFLICT, "this App calls amux, and a released version runs with no way out to the network; amux cannot release it yet");
        }
    }
    if checks.is_empty() {
        return bad(StatusCode::BAD_REQUEST, "checks is required: the command that must pass before a commit is released");
    }
    if [&checks, &build, &health, &start].iter().any(|c| c.len() > 2000) {
        return bad(StatusCode::BAD_REQUEST, "a command is at most 2000 characters; put a longer one in a script in the repository");
    }
    let install = s("install", "");
    if !super::app_packages::valid(&install) {
        return bad(StatusCode::BAD_REQUEST, "install is npm, which reads package-lock.json, or nothing");
    }
    let on_land = body["release_on_land"].as_bool().unwrap_or(false);
    let (a, who, url) = (app.clone(), by.text(), remote.url());
    let (w2, u2) = (who.clone(), url.clone());
    if let Err(e) = release::write(&state.store, move |c| {
        c.execute("INSERT OR REPLACE INTO app_repos (app, repo, branch, checks, build, artifact, health, linked_by, linked_at, release_on_land, kind, start, install) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![a, u2, branch, checks, build, artifact, health, w2, crate::config::now_f64() as i64, on_land, kind, start, install])
    }).await {
        return broke(e);
    }
    super::attribution::note(&state.store, "app_repo", &app, "linked", &who, Some(url.clone())).await;
    tracing::info!(target: "amux::apps", app = %app, repo = %url, by = %who, measured = true, n_considered = 1, verdict = "app_repo_linked", "an App was linked to a repository");
    detail(State(state), UrlPath(app)).await
}

async fn unlink(State(state): State<AppState>, UrlPath(app): UrlPath<String>, headers: HeaderMap) -> Response {
    let by = match authorize(&state, &headers, &app, "unlink") {
        Ok(b) => b,
        Err(r) => return *r,
    };
    if let Err(r) = worker_limits(&state, &app, &by, "unlink") {
        return *r;
    }
    match linked_by(&state, &app) {
        Err(r) => return *r,
        Ok(None) => return bad(StatusCode::NOT_FOUND, format!("{app} is not linked to a repository")),
        Ok(Some(_)) => {}
    }
    let a = app.clone();
    if let Err(e) = release::write(&state.store, move |c| c.execute("DELETE FROM app_repos WHERE app = ?1", [a])).await {
        return broke(e);
    }
    super::attribution::note(&state.store, "app_repo", &app, "unlinked", &by.text(), None).await;
    tracing::info!(target: "amux::apps", app = %app, by = %by.text(), measured = true, n_considered = 1, verdict = "app_repo_unlinked", "an App was unlinked from its repository");
    // The App keeps serving what it serves, and its releases stay on record.
    Json(json!({"ok": true, "app": app})).into_response()
}

async fn start(State(state): State<AppState>, UrlPath(app): UrlPath<String>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    let by = match known(&app).and_then(|_| authorize(&state, &headers, &app, "release")) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    // No body at all means the branch's newest commit.
    let raw: &[u8] = if body.is_empty() { b"{}" } else { &body };
    let body = match serde_json::from_slice::<Value>(raw) {
        Ok(b) => b,
        Err(_) => return bad(StatusCode::BAD_REQUEST, "send JSON: {\"sha\": ..., \"request\": ...}, or nothing"),
    };
    let sha = body["sha"].as_str().unwrap_or("").trim().to_lowercase();
    if !sha.is_empty() && !release::valid_sha(&sha) {
        return bad(StatusCode::BAD_REQUEST, "sha is 7 to 40 hex characters; leave it out for the branch's newest commit");
    }
    let request = body["request"].as_str().unwrap_or("").trim().to_string();
    if !request.is_empty() && !app_land::valid_request(&request) {
        return bad(StatusCode::BAD_REQUEST, "request is the message it serves, MSG-<id>");
    }
    match linked_by(&state, &app) {
        Err(r) => return *r,
        Ok(None) => return bad(StatusCode::CONFLICT, format!("{app} is not linked to a repository")),
        Ok(Some(_)) => {}
    }
    match tokio::task::spawn_blocking(super::app_sandbox::runner).await {
        Ok(Ok(_)) => {}
        Ok(Err(why)) => return bad(StatusCode::SERVICE_UNAVAILABLE, format!("nothing was released: this server has no sandbox to run the checks in ({why})")),
        Err(e) => return broke(e),
    }
    match release::begin(&state.store, &crate::config::amux_home(), &app, &sha, &by.text(), &request).await {
        Ok(Begin::Started(id)) => (StatusCode::ACCEPTED, Json(json!({"ok": true, "id": id, "app": app, "state": "active"}))).into_response(),
        Ok(Begin::Busy) => bad(StatusCode::CONFLICT, format!("a release of {app} is already running")),
        Ok(Begin::NoLink) => bad(StatusCode::CONFLICT, format!("{app} is not linked to a repository")),
        Err(e) => broke(e),
    }
}

async fn rollback(State(state): State<AppState>, UrlPath(app): UrlPath<String>, headers: HeaderMap) -> Response {
    let (kind, by) = match known(&app).and_then(|k| Ok((k, authorize(&state, &headers, &app, "roll back")?))) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let (home, who) = (crate::config::amux_home(), by.text());
    let done = match kind {
        "port" => app_run::roll_back(&state.store, &home, &app, &who).await,
        _ => release::roll_back(&state.store, &home, &app, &who).await,
    };
    match done {
        Err(why) => bad(StatusCode::CONFLICT, format!("not rolled back: {why}")),
        Ok(id) => {
            super::attribution::note(&state.store, "app_release", &id, "rolled_back", &who, None).await;
            detail(State(state), UrlPath(app)).await
        }
    }
}

/// `POST /{app}/land?request=MSG-1`: the body is a git bundle of the worker's commits.
async fn start_land(State(state): State<AppState>, UrlPath(app): UrlPath<String>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, body: axum::body::Bytes) -> Response {
    let by = match known(&app).and_then(|_| authorize(&state, &headers, &app, "land")) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let request = q.get("request").map(|r| r.trim().to_string()).unwrap_or_default();
    if !request.is_empty() && !app_land::valid_request(&request) {
        return bad(StatusCode::BAD_REQUEST, "request is the message it serves, MSG-<id>");
    }
    if !(body.starts_with(b"# v2 git bundle\n") || body.starts_with(b"# v3 git bundle\n")) {
        return bad(StatusCode::BAD_REQUEST, "send a git bundle of the commits to land; amux app land makes one");
    }
    let a = app.clone();
    let link = state.store.read_async(move |c| {
        let link = c.query_row("SELECT repo, branch, checks, linked_by, install, release_on_land FROM app_repos WHERE app = ?1", [&a], |r| {
            Ok(([r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?], r.get::<_, bool>(5)?))
        }).optional()?;
        let waiting: i64 = c.query_row("SELECT COUNT(*) FROM app_lands WHERE app = ?1 AND finished_at IS NULL", [&a], |r| r.get(0))?;
        Ok((link, waiting))
    }).await;
    let ([repo, branch, checks, linked_by, install], release_on_land) = match link {
        Err(e) => return broke(e),
        Ok((None, _)) => return bad(StatusCode::CONFLICT, format!("{app} is not linked to a repository")),
        Ok((_, n)) if n >= app_land::QUEUE => return bad(StatusCode::TOO_MANY_REQUESTS, format!("{n} lands of {app} are already waiting")),
        Ok((Some(l), _)) => l,
    };
    // Pushing takes a credential, and amux lends its own only to a link the owner made.
    match Remote::parse(&repo) {
        Ok(Remote::Github { .. }) if linked_by == "owner" => {}
        Ok(Remote::Local(_)) => {}
        Ok(Remote::Github { .. }) => return bad(StatusCode::CONFLICT, "a worker linked this App, so amux pushes nothing there with its own credential; the owner links it"),
        _ => return bad(StatusCode::CONFLICT, "amux can land on GitHub repositories and on repositories on this server so far; push to this one yourself and release it"),
    }
    match tokio::task::spawn_blocking(super::app_sandbox::runner).await {
        Ok(Ok(_)) => {}
        Ok(Err(why)) => return bad(StatusCode::SERVICE_UNAVAILABLE, format!("nothing was landed: this server has no sandbox to run the checks in ({why})")),
        Err(e) => return broke(e),
    }
    let home = crate::config::amux_home();
    let land = Land { id: ulid::Ulid::new().to_string(), app: app.clone(), repo, branch, checks, linked_by, requested_by: by.text(), request: request.clone(), release: release_on_land, install };
    let dir = app_land::land_dir(&home, &land.id);
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join("change.bundle"), &body)) {
        return broke(e);
    }
    let l = land.clone();
    if let Err(e) = release::write(&state.store, move |c| {
        c.execute("INSERT INTO app_lands (id, app, repo, branch, checks, linked_by, requested_by, request, created_at, install) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![l.id, l.app, l.repo, l.branch, l.checks, l.linked_by, l.requested_by, l.request, crate::config::now_f64() as i64, l.install])
    }).await {
        return broke(e);
    }
    super::attribution::note(&state.store, "app_land", &land.id, "requested", &land.requested_by, (!request.is_empty()).then_some(request)).await;
    let (id, store) = (land.id.clone(), state.store.clone());
    crate::db::interactions::spawn(async move {
        let ran = tokio::spawn(super::attribution::carry(app_land::run(store.clone(), home.clone(), land))).await;
        if let Err(e) = ran {
            tracing::error!(target: "amux::apps", error = %e, measured = true, n_considered = 1, verdict = "app_land_panicked", "an App land stopped unexpectedly");
            app_land::recover(&store, &home).await;
        }
    });
    (StatusCode::ACCEPTED, Json(json!({"ok": true, "id": id, "app": app, "state": "active"}))).into_response()
}

/// The App was deleted: its link and the workers allowed to release it go with
/// its name. Its releases stay on record.
pub(crate) async fn forget(store: &crate::db::SharedStore, app: &str) -> Result<(), String> {
    let a = app.to_string();
    release::write(store, move |c| Ok(c.execute("DELETE FROM app_release_workers WHERE app = ?1", [&a])? + c.execute("DELETE FROM app_repos WHERE app = ?1", [&a])?)).await
}

/// The same for an App on a port, under every name it had. Its public access has
/// already ended, so a failure here is reported and does not undo that.
pub(crate) async fn forget_names(store: &crate::db::SharedStore, names: &[String]) {
    for app in names.iter().filter(|n| !super::pages::root().join(n).join("index.html").is_file()) {
        if let Err(e) = forget(store, app).await {
            tracing::error!(target: "amux::apps", app = %app, error = %e, measured = true, n_considered = 1, verdict = "app_release_permissions_left",
                "an App was removed and its repository link and allowed workers could not be");
        }
    }
}

async fn grant(state: AppState, app: String, worker: String, headers: HeaderMap, on: bool) -> Response {
    if let Err(r) = known(&app) {
        return *r;
    }
    if !owner(&state, &headers) {
        return *refuse(&app, &super::session_verbs::hdr_worker(&headers), "allow", "only the owner, signed in to the dashboard, says which workers release an App");
    }
    if !super::session_verbs::valid_session_name(&worker) || on && !crate::config::amux_home().join("sessions").join(format!("{worker}.env")).is_file() {
        return bad(StatusCode::NOT_FOUND, format!("no worker named {worker}"));
    }
    let (a, w) = (app.clone(), worker.clone());
    let done = release::write(&state.store, move |c| match on {
        true => c.execute("INSERT OR IGNORE INTO app_release_workers (app, session, allowed_by, allowed_at) VALUES (?1, ?2, 'owner', ?3)", params![a, w, crate::config::now_f64() as i64]),
        false => c.execute("DELETE FROM app_release_workers WHERE app = ?1 AND session = ?2", params![a, w]),
    }).await;
    if let Err(e) = done {
        return broke(e);
    }
    super::attribution::note(&state.store, "app_repo", &app, if on { "worker_allowed" } else { "worker_removed" }, "owner", Some(worker)).await;
    detail(State(state), UrlPath(app)).await
}

async fn allow(State(state): State<AppState>, UrlPath((app, worker)): UrlPath<(String, String)>, headers: HeaderMap) -> Response {
    grant(state, app, worker, headers, true).await
}
async fn disallow(State(state): State<AppState>, UrlPath((app, worker)): UrlPath<(String, String)>, headers: HeaderMap) -> Response {
    grant(state, app, worker, headers, false).await
}
