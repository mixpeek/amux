//! `/api/definitions`: workers others use by name (VISION.md A24, docs/design/platform-plan.md "Workers as
//! the unit of intelligence"). **Off unless `AMUX_WORKER_DEFINITIONS=1`**: every route then answers 404
//! before it reads anything.
//!
//! A definition is an artifact of kind `worker`: a permanent id, the name `worker:<workspace>/<name>`, and
//! grants (`/api/access`). `{id}` is the id or the short name. The rules for its versions are
//! `amux_core::definition`; this keeps them and runs one.
//!
//! - `GET /` lists those the caller may read. `POST / {name, instructions, reach}` makes one, its first
//!   version a draft. `reach` is `{tools, hosts, data, provider, model}`: a tool is `name@version`, a host is
//!   exact, and data is `read a_<id>`. Anything that could grow under its name is refused (`loose_reach`).
//! - `GET /{id}` is its versions, and for those who may change it drafts, users and recent runs too.
//! - `POST /{id}/versions {instructions, reach}` adds a draft. Refused as `copied` when eight words in a row
//!   are from what this definition's runs were given in the last day.
//! - `PATCH /{id}/versions/{n} {state}`: `"draft"`, `{"trial": 20}` (percent), `"released"`, `"stopped"`.
//! - `POST /{id}/users {as_user, version, channel}` agrees to the reach of one version, for `app:<name>` or
//!   `worker:<name>` (the owner says so) or for oneself. `channel` is `"stable"` or `{"pinned": 2}`.
//! - `POST /{id}/learned {text, source}` keeps something learned from an artifact, and
//!   `DELETE /{id}/learned/{item}` forgets it. A run is given it only while its grants stand and everybody
//!   who may run the definition may read all of that artifact.
//! - `POST /{id}/run {input, as_user}` is one model call. The person, the worker and the app must each hold
//!   `run`. Naming an app in `as_user` adds it to those asked, so it can only narrow.
//!
//! A run has no tools, no hosts and no data yet: a version whose reach names any is refused when it is run.
//! It has a time limit, a size limit, a limit a day for each caller and for all of them, and two run at once.
//! What was said is never kept: a run's row has who, version, time, tokens, cost and outcome. Beside it, for
//! a day, are keyed hashes of every eight words it was given, which is what `copied` looks in.
//!
//! Log signals: `definition_made`, `definition_versioned`, `definition_moved`, `definition_agreed`,
//! `definition_learned`, `definition_forgot`, `definition_run`, `definition_refused` (with `why`).

use super::access::{self, now, No, Res};
use super::mdai::{call_usage, ModelClient};
use super::AppState;
use crate::db::interactions;
use amux_core::access::{Alias, Allowed, Caller, Kind, Verb, OWNER};
use amux_core::definition::{carried, copied_from, prompt, serve, windows, Channel, Learned, Reach, State as Stage, Unserved, User, Version};
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use hmac::{Hmac, Mac};
use rusqlite::{params, Connection, OptionalExtension};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, SemaphorePermit};

pub const SWITCH: &str = "AMUX_WORKER_DEFINITIONS";

/// Characters, each: what a run is given, a version's instructions, one learned item, and what of the
/// learned items goes into a run.
const MOST_INPUT: usize = 16_000;
const MOST_INSTRUCTIONS: usize = 32_000;
const MOST_LEARNED: usize = 1_000;
const MOST_CARRIED: usize = 16_000;
/// Characters of an answer that are given back. More is cut, and said to be.
const MOST_ANSWER: usize = 64_000;
const MOST_VERSIONS: i64 = 500;
const MOST_ITEMS: i64 = 200;
/// Names in one list of a reach.
const MOST_NAMES: usize = 50;
const MADE_A_DAY: i64 = 50;
const RUNS_A_DAY_EACH: i64 = 100;
const RUNS_A_DAY: i64 = 1_000;
const DAY: i64 = 86_400;
/// How long a caller waits for the model, and for a turn.
const ANSWER_IN: Duration = Duration::from_secs(60);
const TURN_IN: Duration = Duration::from_secs(30);
const AT_ONCE: usize = 2;
const IN_LINE: usize = 8;

static TURNS: Semaphore = Semaphore::const_new(AT_ONCE);
static LINE: Semaphore = Semaphore::const_new(IN_LINE);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(all).post(make))
        .route("/{id}", get(read))
        .route("/{id}/versions", post(add_version))
        .route("/{id}/versions/{n}", patch(move_version))
        .route("/{id}/users", post(agree))
        .route("/{id}/learned", post(learn))
        .route("/{id}/learned/{item}", delete(unlearn))
        .route("/{id}/run", post(run))
        .layer(DefaultBodyLimit::max(256 * 1024))
        // Last, so it is asked first: before a body is read or a caller looked up.
        .layer(axum::middleware::from_fn(switched_on))
}

fn on() -> bool {
    std::env::var(SWITCH).is_ok_and(|v| v.trim().trim_matches('"') == "1")
}

async fn switched_on(req: Request, next: Next) -> Response {
    if !on() {
        return No::new(StatusCode::NOT_FOUND, "not_found", "there is nothing here").into_response();
    }
    next.run(req).await
}

// ── What is kept ──

/// A refusal of our own. Those by grant are logged where they are decided.
fn refused(id: &str, c: &Caller, s: StatusCode, why: &'static str, says: impl Into<String>) -> No {
    tracing::info!(definition = %id, by = %access::named(c), why, measured = true, n_considered = 1, verdict = "definition_refused", "a request about a worker definition was refused");
    No::new(s, why, says)
}

/// A name without its workspace. A short name has no `_`, which every id has.
fn full(name: &str) -> String {
    if name.contains(['_', ':']) { name.to_string() } else { format!("{}:{}/{name}", Kind::Worker.as_str(), access::workspace()) }
}

fn may(conn: &Connection, c: &Caller, name: &str, verb: Verb) -> Res<Allowed> {
    access::allow(conn, c, &full(name), Kind::Worker, verb)
}

/// What this module wrote and can no longer read stops the request: a version, an agreement or a state
/// taken as something else would give somebody what they were not to have.
fn kept<T: DeserializeOwned>(s: &str) -> Res<T> {
    serde_json::from_str(s).map_err(|e| {
        tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "definition_unreadable", "a kept part of a worker definition could not be read");
        No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the request could not be finished")
    })
}
fn text(v: &impl serde::Serialize) -> Res<String> {
    serde_json::to_string(v).map_err(|_| No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the request could not be finished"))
}

fn versions(conn: &Connection, id: &str) -> Res<Vec<Version>> {
    let rows: Vec<(u32, String, String)> = conn.prepare("SELECT n, state, reach FROM _amux_definition_versions WHERE definition=?1 ORDER BY n")?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    rows.into_iter().map(|(n, state, reach)| Ok(Version { n, state: kept(&state)?, reach: kept(&reach)? })).collect()
}

/// Somebody who has agreed to nothing has a reach of nothing, which no version is within.
fn user(conn: &Connection, id: &str, name: &str) -> Res<User> {
    let row: Option<(String, String)> = conn.query_row("SELECT channel, agreed FROM _amux_definition_users WHERE definition=?1 AND name=?2", [id, name], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    Ok(match row {
        Some((channel, agreed)) => User { name: name.into(), channel: kept(&channel)?, agreed: kept(&agreed)? },
        None => User { name: name.into(), channel: Channel::Stable, agreed: Reach::default() },
    })
}

fn sized(what: &str, s: &str, most: usize) -> Res<()> {
    if s.trim().is_empty() {
        return Err(No::bad(format!("{what} is empty")));
    }
    if s.chars().count() > most {
        return Err(No::new(StatusCode::PAYLOAD_TOO_LARGE, "too_long", format!("{what} is at most {most} characters")));
    }
    Ok(())
}

fn reach_ok(r: &Reach) -> Res<()> {
    let word = |s: &str| !s.is_empty() && s.len() <= 200 && !s.starts_with('-') && !s.chars().any(char::is_control);
    let plain = |s: &str| word(s) && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:/[]".contains(c));
    if !plain(&r.provider) || !plain(&r.model) {
        return Err(No::bad("reach names a provider and a model, such as claude and haiku"));
    }
    if [&r.tools, &r.hosts, &r.data].iter().any(|l| l.len() > MOST_NAMES || !l.iter().all(|s| word(s))) {
        return Err(No::bad(format!("each list in reach is at most {MOST_NAMES} short names")));
    }
    Ok(())
}

/// Refuse a reach with an entry that could come to mean more under the same name, which no comparison of
/// two reaches would show (mixpeek-security, 2026-12-26).
fn tight(id: &str, c: &Caller, r: &Reach) -> Res<()> {
    match r.loose() {
        Some(x) => Err(refused(id, c, StatusCode::BAD_REQUEST, "loose_reach", format!("\"{x}\" could come to mean more later: a tool is name@version, a host is one exact host, and data is a verb and an artifact's id, such as read a_01"))),
        None => Ok(()),
    }
}

// ── What runs were given, for a day, as hashes ──

/// The key those hashes are made with, in a file of its own and not in the database. Eight words slide by one, so without
/// a key whoever read the hashes could guess a text a word at a time.
fn key() -> Res<Vec<u8>> {
    let path = crate::config::amux_home().join("definitions").join("marks.key");
    let made = || -> std::io::Result<Vec<u8>> {
        use crate::integrations::secure_store;
        if !path.exists() {
            let _held = secure_store::lock(&path)?;
            if !path.exists() {
                let mut k = [0u8; 32];
                getrandom::fill(&mut k).map_err(|e| std::io::Error::other(e.to_string()))?;
                secure_store::write(&path, &k)?;
            }
        }
        std::fs::read(&path).and_then(|k| if k.len() == 32 { Ok(k) } else { Err(std::io::ErrorKind::InvalidData.into()) })
    };
    made().map_err(|e| {
        tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "definition_key_failed", "the key for what runs were given could not be read or made, so nothing runs and no version is added");
        No::new(StatusCode::SERVICE_UNAVAILABLE, "no_key", "the server cannot check what was copied, so this waits until it can")
    })
}

/// One definition's hash of eight words: the same words in another definition are another hash.
fn mark(key: &[u8], id: &str, words: &str) -> Option<[u8; 8]> {
    let mut m = <Hmac<sha2::Sha256> as Mac>::new_from_slice(key).ok()?;
    m.update(id.as_bytes());
    m.update(b"\n");
    m.update(words.as_bytes());
    m.finalize().into_bytes().first_chunk::<8>().copied()
}

/// Forget what is older than a day. Also asked every hour by the storage job (`runtime_jobs/storage.rs`).
pub(crate) fn forget(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute("DELETE FROM _amux_definition_marks WHERE created_at<=?1", [now() - DAY])
}

/// Refuse words that came from what this definition's runs were given.
fn not_copied(conn: &Connection, key: &[u8], id: &str, c: &Caller, said: &str) -> Res<()> {
    let blobs: Vec<Vec<u8>> = conn.prepare("SELECT marks FROM _amux_definition_marks WHERE definition=?1 AND created_at>?2")?
        .query_map(params![id, now() - DAY], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let seen: HashSet<&[u8]> = blobs.iter().flat_map(|b| b.chunks_exact(8)).collect();
    match copied_from(said, |w| mark(key, id, w).is_none_or(|m| seen.contains(&m[..]))) {
        Some(w) => Err(refused(id, c, StatusCode::CONFLICT, "copied", format!("\"{w}\" is from what a run was given in the last day; say it in your own words"))),
        None => Ok(()),
    }
}

// ── What was learned ──

/// What one run may be given of what the definition learned, newest first, and how much was kept from it.
fn carry(conn: &Connection, id: &str) -> Res<(Vec<String>, usize)> {
    let all: Vec<Learned> = conn.prepare("SELECT text, source, grants FROM _amux_definition_learned WHERE definition=?1 ORDER BY created_at DESC, id DESC")?
        .query_map([id], |r| Ok(Learned { text: r.get(0)?, source: r.get(1)?, grant: r.get(2)? }))?.collect::<rusqlite::Result<_>>()?;
    if all.is_empty() {
        return Ok((vec![], 0));
    }
    let runners = access::holders(conn, id, Verb::Run)?;
    let asked: RefCell<HashMap<(String, String), bool>> = RefCell::default();
    let reads = |who: &str, source: &str| *asked.borrow_mut().entry((who.into(), source.into())).or_insert_with(|| access::reads_whole(conn, who, source));
    let stands = |grants: &str| grants.split(',').all(|g| access::grant_stands(conn, g));
    let mut left = MOST_CARRIED;
    let given: Vec<String> = carried(&all, &runners, stands, reads).into_iter().map_while(|l| {
        left = left.checked_sub(l.text.chars().count())?;
        Some(l.text.clone())
    }).collect();
    let out = all.len() - given.len();
    Ok((given, out))
}

// ── Routes ──

async fn all(State(state): State<AppState>, headers: HeaderMap) -> Response {
    access::reading(&state, move |conn| {
        let c = access::caller(conn, &headers)?;
        let list: Vec<Value> = access::readable(conn, &c, Kind::Worker)?.into_iter().map(|e| json!({ "id": e.artifact.id, "alias": e.alias })).collect();
        Ok(Json(json!({ "measured": true, "n_considered": list.len(), "definitions": list })))
    }).await.into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct New {
    name: String,
    instructions: String,
    reach: Reach,
}

fn insert(conn: &Connection, id: &str, n: i64, by: &str, instructions: &str, reach: &Reach) -> Res<()> {
    conn.execute(
        "INSERT INTO _amux_definition_versions (definition, n, instructions, reach, state, made_by, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![id, n, instructions, text(reach)?, text(&Stage::Draft)?, by, now()],
    )?;
    Ok(())
}

async fn make(State(state): State<AppState>, headers: HeaderMap, Json(n): Json<New>) -> Response {
    access::writing(&state, "worker_definition", move |conn| {
        let c = access::caller(conn, &headers)?;
        if !(c.person_proven || c.worker.is_some()) || c.app.is_some() || !c.tokens.is_empty() {
            return Err(refused("", &c, StatusCode::FORBIDDEN, "nobody_proven", "sign in to make a worker definition"));
        }
        if !super::pages::valid_name(&n.name) {
            return Err(No::bad("name is lowercase letters, digits and dashes"));
        }
        sized("instructions", &n.instructions, MOST_INSTRUCTIONS)?;
        reach_ok(&n.reach)?;
        tight("", &c, &n.reach)?;
        let by = access::named(&c);
        if access::made_today(conn, Kind::Worker, &by)? >= MADE_A_DAY {
            return Err(refused("", &c, StatusCode::TOO_MANY_REQUESTS, "daily_limit", "that is the most definitions one maker can add in a day"));
        }
        let alias = Alias::parse(&full(&n.name)).ok_or_else(|| No::bad("that name cannot be used"))?;
        if access::find(conn, &alias.to_string())?.is_some() {
            return Err(No::new(StatusCode::CONFLICT, "alias_taken", "that name is in use"));
        }
        let a = access::register(conn, &c, &alias, "definitions", None)?;
        if let Err(e) = insert(conn, &a.id, 1, &by, &n.instructions, &n.reach) {
            access::unregister(conn, &a.id)?;
            return Err(e);
        }
        tracing::info!(definition = %a.id, by = %by, measured = true, n_considered = 1, verdict = "definition_made", "a worker definition was made, its first version a draft");
        Ok(((StatusCode::CREATED, Json(json!({ "id": a.id, "alias": alias.to_string(), "version": 1 }))), a.id))
    }).await.into_response()
}

async fn read(State(state): State<AppState>, headers: HeaderMap, UrlPath(name): UrlPath<String>) -> Response {
    access::reading(&state, move |conn| {
        let c = access::caller(conn, &headers)?;
        let a = may(conn, &c, &name, Verb::Read)?.artifact().clone();
        // A draft, who uses it and what it costs are for those who work on it.
        let works_on = access::decide(conn, &c, &a, Verb::Change).is_ok();
        let rows: Vec<(u32, String, String, String, String, i64, Option<String>, Option<i64>)> = conn
            .prepare("SELECT n, instructions, reach, state, made_by, created_at, moved_by, moved_at FROM _amux_definition_versions WHERE definition=?1 ORDER BY n")?
            .query_map([&a.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?.collect::<rusqlite::Result<_>>()?;
        let mut list = Vec::new();
        for (n, instructions, reach, state, made_by, created_at, moved_by, moved_at) in rows {
            let state: Stage = kept(&state)?;
            if works_on || state != Stage::Draft {
                list.push(json!({ "version": n, "instructions": instructions, "reach": kept::<Reach>(&reach)?, "state": state, "made_by": made_by, "created_at": created_at, "moved_by": moved_by, "moved_at": moved_at }));
            }
        }
        let mut out = json!({ "id": a.id, "alias": access::find(conn, &a.id)?.map(|e| e.alias), "versions": list });
        if works_on {
            let users: Vec<(String, String, String, String, i64)> = conn.prepare("SELECT name, channel, agreed, agreed_by, agreed_at FROM _amux_definition_users WHERE definition=?1 ORDER BY name")?
                .query_map([&a.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
            out["users"] = users.into_iter().map(|(name, channel, agreed, by, at)| Ok(json!({ "as_user": name, "channel": kept::<Channel>(&channel)?, "agreed": kept::<Reach>(&agreed)?, "agreed_by": by, "agreed_at": at }))).collect::<Res<Value>>()?;
            // Working on it does not open what it learned from: each item is shown to those who may read its source.
            let learned: Vec<(String, String, String, String, i64)> = conn.prepare("SELECT id, text, source, made_by, created_at FROM _amux_definition_learned WHERE definition=?1 ORDER BY created_at DESC, id DESC")?
                .query_map([&a.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
            let mut shown = Vec::new();
            for (id, text, source, by, at) in learned {
                if source_whole(conn, &c, &source)?.is_some() {
                    shown.push(json!({ "id": id, "text": text, "source": source, "made_by": by, "created_at": at }));
                }
            }
            out["learned"] = json!(shown);
            let runs: Vec<Value> = conn.prepare("SELECT id, version, who, used_as, started_at, ms, tokens_in, tokens_out, cost_usd, outcome FROM _amux_definition_runs WHERE definition=?1 ORDER BY started_at DESC, id DESC LIMIT 50")?
                .query_map([&a.id], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "version": r.get::<_, i64>(1)?, "who": r.get::<_, String>(2)?, "as_user": r.get::<_, String>(3)?, "started_at": r.get::<_, i64>(4)?,
                    "ms": r.get::<_, Option<i64>>(5)?, "tokens_in": r.get::<_, Option<i64>>(6)?, "tokens_out": r.get::<_, Option<i64>>(7)?, "cost_usd": r.get::<_, Option<f64>>(8)?, "outcome": r.get::<_, String>(9)? })))?.collect::<rusqlite::Result<_>>()?;
            out["runs"] = json!({ "measured": true, "n_considered": runs.len(), "newest": runs });
        }
        Ok(Json(out))
    }).await.into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    instructions: String,
    reach: Reach,
}

async fn add_version(State(state): State<AppState>, headers: HeaderMap, UrlPath(name): UrlPath<String>, Json(v): Json<Draft>) -> Response {
    access::writing(&state, "worker_definition", move |conn| {
        let c = access::caller(conn, &headers)?;
        let id = may(conn, &c, &name, Verb::Change)?.artifact().id.clone();
        sized("instructions", &v.instructions, MOST_INSTRUCTIONS)?;
        reach_ok(&v.reach)?;
        tight(&id, &c, &v.reach)?;
        not_copied(conn, &key()?, &id, &c, &v.instructions)?;
        let n: i64 = conn.query_row("SELECT coalesce(max(n), 0) + 1 FROM _amux_definition_versions WHERE definition=?1", [&id], |r| r.get(0))?;
        if n > MOST_VERSIONS {
            return Err(refused(&id, &c, StatusCode::CONFLICT, "too_many", format!("a definition has at most {MOST_VERSIONS} versions")));
        }
        insert(conn, &id, n, &access::named(&c), &v.instructions, &v.reach)?;
        tracing::info!(definition = %id, version = n, by = %access::named(&c), measured = true, n_considered = 1, verdict = "definition_versioned", "a worker definition got a new draft");
        Ok(((StatusCode::CREATED, Json(json!({ "id": id, "version": n }))), id))
    }).await.into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    state: Stage,
}

async fn move_version(State(state): State<AppState>, headers: HeaderMap, UrlPath((name, n)): UrlPath<(String, u32)>, Json(m): Json<Move>) -> Response {
    access::writing(&state, "worker_definition", move |conn| {
        let c = access::caller(conn, &headers)?;
        let id = may(conn, &c, &name, Verb::Change)?.artifact().id.clone();
        if matches!(m.state, Stage::Trial(share) if share == 0 || share > 100) {
            return Err(No::bad("a trial is for 1 to 100 percent of users"));
        }
        let done = conn.execute("UPDATE _amux_definition_versions SET state=?3, moved_by=?4, moved_at=?5 WHERE definition=?1 AND n=?2", params![id, n, text(&m.state)?, access::named(&c), now()])?;
        if done == 0 {
            return Err(No::gone());
        }
        tracing::info!(definition = %id, version = n, to = ?m.state, by = %access::named(&c), measured = true, n_considered = 1, verdict = "definition_moved", "a version was moved; whoever it serves changes with their next run");
        Ok((Json(json!({ "id": id, "version": n, "state": m.state })), id))
    }).await.into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Agree {
    as_user: String,
    /// The version whose reach they were shown. A version never changes, so this is what they said yes to.
    version: u32,
    #[serde(default = "stable")]
    channel: Channel,
}
fn stable() -> Channel {
    Channel::Stable
}

async fn agree(State(state): State<AppState>, headers: HeaderMap, UrlPath(name): UrlPath<String>, Json(a): Json<Agree>) -> Response {
    access::writing(&state, "worker_definition", move |conn| {
        let c = access::caller(conn, &headers)?;
        let id = may(conn, &c, &name, Verb::Read)?.artifact().id.clone();
        access::themselves(&c)?;
        // An app and a worker here belong to the owner. Who published an app is a file its worker can write
        // (`pages::worker_of`), so it does not say who may agree for it. A person agrees for themselves alone.
        let me = c.person.as_deref();
        let theirs = if ["app:", "worker:"].iter().any(|k| a.as_user.starts_with(k)) { me == Some(OWNER) && access::principal_ok(&a.as_user) } else { me == Some(a.as_user.as_str()) };
        if !theirs {
            return Err(refused(&id, &c, StatusCode::FORBIDDEN, "not_yours", "the owner agrees for an app or a worker, and a person for themselves"));
        }
        let list = versions(conn, &id)?;
        let offered = |n: u32| list.iter().find(|v| v.n == n && matches!(v.state, Stage::Trial(_) | Stage::Released));
        let v = offered(a.version).ok_or_else(|| No::new(StatusCode::CONFLICT, "not_offered", "that version is not on trial or released"))?;
        tight(&id, &c, &v.reach)?;
        if matches!(a.channel, Channel::Pinned(n) if offered(n).is_none()) {
            return Err(No::new(StatusCode::CONFLICT, "not_offered", "the pinned version is not on trial or released"));
        }
        conn.execute(
            "INSERT INTO _amux_definition_users (definition, name, channel, agreed, agreed_by, agreed_at) VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(definition, name) DO UPDATE SET channel=?3, agreed=?4, agreed_by=?5, agreed_at=?6",
            params![id, a.as_user, text(&a.channel)?, text(&v.reach)?, access::named(&c), now()],
        )?;
        tracing::info!(definition = %id, version = v.n, by = %access::named(&c), measured = true, n_considered = 1, verdict = "definition_agreed", "a user of a worker definition agreed to a version's reach");
        Ok((Json(json!({ "id": id, "as_user": a.as_user, "channel": a.channel, "agreed": v.reach })), id))
    }).await.into_response()
}

/// The caller's leave to read all of an artifact, or nothing.
fn source_whole(conn: &Connection, c: &Caller, source: &str) -> Res<Option<Allowed>> {
    Ok(access::find(conn, source)?.and_then(|e| access::decide(conn, c, &e.artifact, Verb::Read).ok()).filter(Allowed::whole))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Learn {
    text: String,
    source: String,
}

async fn learn(State(state): State<AppState>, headers: HeaderMap, UrlPath(name): UrlPath<String>, Json(l): Json<Learn>) -> Response {
    access::writing(&state, "worker_definition", move |conn| {
        let c = access::caller(conn, &headers)?;
        let id = may(conn, &c, &name, Verb::Change)?.artifact().id.clone();
        sized("text", &l.text, MOST_LEARNED)?;
        let from = source_whole(conn, &c, &l.source)?.ok_or_else(|| refused(&id, &c, StatusCode::FORBIDDEN, "source_not_read", "source is an artifact you may read all of"))?;
        not_copied(conn, &key()?, &id, &c, &l.text)?;
        let n: i64 = conn.query_row("SELECT count(*) FROM _amux_definition_learned WHERE definition=?1", [&id], |r| r.get(0))?;
        if n >= MOST_ITEMS {
            return Err(refused(&id, &c, StatusCode::CONFLICT, "too_many", format!("a definition keeps at most {MOST_ITEMS} learned items; forget one first")));
        }
        let item = access::new_id("l");
        conn.execute("INSERT INTO _amux_definition_learned (id, definition, text, source, grants, made_by, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![item, id, l.text.trim(), from.artifact().id, from.grants().join(","), access::named(&c), now()])?;
        tracing::info!(definition = %id, source = %from.artifact().id, by = %access::named(&c), measured = true, n_considered = 1, verdict = "definition_learned", "a worker definition learned something from an artifact");
        Ok(((StatusCode::CREATED, Json(json!({ "id": item, "definition": id }))), id))
    }).await.into_response()
}

async fn unlearn(State(state): State<AppState>, headers: HeaderMap, UrlPath((name, item)): UrlPath<(String, String)>) -> Response {
    access::writing(&state, "worker_definition", move |conn| {
        let c = access::caller(conn, &headers)?;
        let id = may(conn, &c, &name, Verb::Change)?.artifact().id.clone();
        if conn.execute("DELETE FROM _amux_definition_learned WHERE definition=?1 AND id=?2", [&id, &item])? == 0 {
            return Err(No::gone());
        }
        tracing::info!(definition = %id, by = %access::named(&c), measured = true, n_considered = 1, verdict = "definition_forgot", "a worker definition forgot something it learned");
        Ok((Json(json!({ "ok": true })), id))
    }).await.into_response()
}

// ── A run ──

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    input: String,
    #[serde(default)]
    as_user: Option<String>,
}

/// The user this run is for. An app may be named by whoever asks through it (the page host does), and is then
/// one more party that needs a grant. Anybody else is only who they were proven to be.
fn using(c: &mut Caller, said: Option<&str>) -> Res<String> {
    let app = said.filter(|s| s.starts_with("app:") && access::principal_ok(s));
    if let (Some(a), None) = (app, &c.app) {
        c.app = Some(a.to_string());
    }
    // A person a worker only names is never reached: the worker comes first.
    let own = [&c.app, &c.worker, &c.person].into_iter().flatten().next().cloned().ok_or_else(No::gone)?;
    match said {
        Some(s) if s != own => Err(No::bad("as_user is the app, the worker or the person that asks")),
        _ => Ok(own),
    }
}

struct Plan {
    id: String,
    who: String,
    used_as: String,
    n: u32,
    reach: Reach,
    instructions: String,
    learned: Vec<String>,
    waiting: Option<(u32, Vec<String>)>,
}

/// Everything decided about a run before it costs anything.
fn plan(conn: &Connection, headers: &HeaderMap, name: &str, as_user: Option<&str>) -> Res<Plan> {
    let mut c = access::caller(conn, headers)?;
    let used_as = using(&mut c, as_user)?;
    let id = may(conn, &c, name, Verb::Run)?.artifact().id.clone();
    let list = versions(conn, &id)?;
    let user = user(conn, &id, &used_as)?;
    // As it is kept, and not only as it was when they agreed.
    tight(&id, &c, &user.agreed)?;
    let no = |why, says: String| refused(&id, &c, StatusCode::CONFLICT, why, says);
    let served = serve(&list, &user).map_err(|u| match u {
        Unserved::NoVersion => no("no_version", "no version of this is released to you".into()),
        Unserved::NothingAgreed => {
            let mut e = no("nothing_agreed", format!("each version asks for more than was agreed for {used_as}"));
            if let Some(v) = list.iter().rev().find(|v| v.state == Stage::Released) {
                e.1["version"] = json!(v.n);
                e.1["wants"] = json!(v.reach.beyond(&user.agreed));
            }
            e
        }
    })?;
    let Some(v) = list.into_iter().find(|v| v.n == served.n) else { return Err(no("no_version", "no version of this is released to you".into())) };
    if !(v.reach.tools.is_empty() && v.reach.hosts.is_empty() && v.reach.data.is_empty()) {
        return Err(no("reach_not_built", format!("version {} asks for tools, hosts or data, and a run cannot be given any yet", v.n)));
    }
    // The helper has one provider for the whole server. Another than the one agreed to would get the input.
    let here = std::env::var("AMUX_HELPER_PROVIDER").unwrap_or_else(|_| "claude".into());
    if v.reach.provider != here {
        return Err(no("provider_not_here", format!("version {} runs on {}, which this server does not use", v.n, v.reach.provider)));
    }
    let instructions = conn.query_row("SELECT instructions FROM _amux_definition_versions WHERE definition=?1 AND n=?2", params![id, v.n], |r| r.get(0))?;
    let (learned, kept_out) = carry(conn, &id)?;
    if kept_out > 0 {
        tracing::info!(definition = %id, given = learned.len(), kept_out, measured = true, n_considered = learned.len() + kept_out, verdict = "definition_learned_kept_out", "part of what a definition learned was not given to a run");
    }
    Ok(Plan { who: access::named(&c), used_as, n: v.n, reach: v.reach, instructions, learned, waiting: served.waiting, id })
}

/// A turn to use the model, or `None` when too many wait already or it took too long.
async fn turn() -> Option<SemaphorePermit<'static>> {
    if let Ok(t) = TURNS.try_acquire() {
        return Some(t);
    }
    let _place = LINE.try_acquire().ok()?;
    tokio::time::timeout(TURN_IN, TURNS.acquire()).await.ok()?.ok()
}

/// Count the run against its limits and keep its row and hashes, in one write, before the model is asked. A
/// run that then fails has still been counted.
fn begin(conn: &Connection, key: &[u8], p: &Plan, input: &str) -> Res<String> {
    forget(conn)?;
    let since = now() - DAY;
    let (each, every): (i64, i64) = conn.query_row("SELECT coalesce(sum(who=?2), 0), count(*) FROM _amux_definition_runs WHERE started_at>?1", params![since, p.who], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if each >= RUNS_A_DAY_EACH || every >= RUNS_A_DAY {
        tracing::warn!(definition = %p.id, by = %p.who, each, every, why = "daily_limit", measured = true, n_considered = every, verdict = "definition_refused", "a caller or the server reached the day's limit of runs");
        return Err(No::new(StatusCode::TOO_MANY_REQUESTS, "daily_limit", "that is the most runs for one day"));
    }
    let run = access::new_id("r");
    let marks: Vec<u8> = windows(input).iter().filter_map(|w| mark(key, &p.id, w)).flatten().collect();
    conn.execute("INSERT INTO _amux_definition_runs (id, definition, version, who, used_as, started_at, outcome) VALUES (?1,?2,?3,?4,?5,?6,'started')", params![run, p.id, p.n, p.who, p.used_as, now()])?;
    conn.execute("INSERT INTO _amux_definition_marks (run, definition, created_at, marks) VALUES (?1,?2,?3,?4)", params![run, p.id, now(), marks])?;
    Ok(run)
}

/// What the call used, and what that costs at list price. A figure the provider did not give stays out.
fn cost(model: &str, usage: Option<&Value>) -> (Option<i64>, Option<i64>, Option<f64>) {
    use crate::runtime_jobs::token_ledger::{model_is_priced, prices, turn_cost_usd};
    let u = call_usage(usage);
    let n = |k: &str| usage.and_then(|v| v.get(k)).and_then(Value::as_i64).unwrap_or(0);
    let usd = u.cost_usd.or_else(|| {
        let table = prices(&crate::config::amux_home());
        (u.tokens_in.is_some() && u.tokens_out.is_some() && model_is_priced(&table, model))
            .then(|| turn_cost_usd(&table, model, [n("input_tokens"), n("cache_read_input_tokens"), n("cache_creation_input_tokens"), n("output_tokens")]))
    });
    (u.tokens_in, u.tokens_out, usd)
}

/// Ask the model once and record what came of it. It goes on when the caller has left or stopped waiting: the
/// call is paid for by then, and its turn is taken until it really ends.
async fn ask(state: AppState, client: Arc<dyn ModelClient>, p: Arc<Plan>, said: String, run: String, turn: SemaphorePermit<'static>) -> Option<(String, Value)> {
    let start = Instant::now();
    let reach = p.reach.clone();
    let done = interactions::spawn_blocking(move || {
        let _turn = turn;
        client.complete_for_provider(&reach.provider, &reach.model, &said)
    }).await;
    let ms = start.elapsed().as_millis() as i64;
    let (answer, usage) = match done {
        Ok(Ok(c)) => (Some(c.text), c.usage),
        // Its message can hold what was said, so it stays out of the log.
        Ok(Err(e)) => (None, e.usage),
        Err(_) => (None, None),
    };
    let outcome = match &answer {
        None => "failed",
        Some(_) if start.elapsed() > ANSWER_IN => "late",
        Some(_) => "answered",
    };
    let (tokens_in, tokens_out, usd) = cost(&p.reach.model, usage.as_ref());
    let r = run.clone();
    let recorded = access::writing(&state, "worker_run", move |conn| {
        conn.execute("UPDATE _amux_definition_runs SET ms=?2, tokens_in=?3, tokens_out=?4, cost_usd=?5, outcome=?6 WHERE id=?1", params![r, ms, tokens_in, tokens_out, usd, outcome])?;
        Ok(((), r))
    }).await.is_ok();
    tracing::info!(definition = %p.id, run = %run, version = p.n, by = %p.who, outcome, ms, ?tokens_in, ?tokens_out, cost_usd = ?usd, recorded, measured = usd.is_some(), n_considered = 1, verdict = "definition_run", "a worker definition was run");
    Some((answer?, json!({ "measured": usd.is_some(), "tokens_in": tokens_in, "tokens_out": tokens_out, "usd": usd })))
}

fn model() -> Option<Arc<dyn ModelClient>> {
    #[cfg(test)]
    if let Some(m) = tests::stand_in() {
        return Some(m);
    }
    super::board_intake::model_client()
}

async fn run(State(state): State<AppState>, headers: HeaderMap, UrlPath(name): UrlPath<String>, Json(q): Json<Ask>) -> Response {
    match run_once(state, headers, name, q).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn run_once(state: AppState, headers: HeaderMap, name: String, q: Ask) -> Res<Value> {
    sized("input", &q.input, MOST_INPUT)?;
    let q = Arc::new(q);
    let look = || {
        let (headers, name, q) = (headers.clone(), name.clone(), q.clone());
        access::reading(&state, move |conn| plan(conn, &headers, &name, q.as_user.as_deref()))
    };
    let first = look().await?;
    let busy = |why: &'static str, says: &str| {
        tracing::warn!(definition = %first.id, by = %first.who, why, measured = true, n_considered = 1, verdict = "definition_refused", "a run was not started");
        No::new(StatusCode::SERVICE_UNAVAILABLE, why, says)
    };
    let client = model().ok_or_else(|| busy("no_model", "this server has no model for one quick question"))?;
    let turn = turn().await.ok_or_else(|| busy("busy", "too many runs are waiting; try again in a moment"))?;
    // Asked again: a grant can end and a version be stopped while this waited.
    let p = Arc::new(look().await?);
    let (p2, q2) = (p.clone(), q.clone());
    let run = access::writing(&state, "worker_run", move |conn| begin(conn, &key()?, &p2, &q2.input).map(|r| (r.clone(), r))).await?;

    let mut b = [0u8; 8];
    getrandom::fill(&mut b).map_err(|_| No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the run could not be started"))?;
    let clean = super::session_verbs::redact_prompt_secrets;
    let learned: Vec<String> = p.learned.iter().map(|l| clean(l)).collect();
    let said = prompt(&p.instructions, &learned.iter().map(String::as_str).collect::<Vec<_>>(), &clean(&q.input), &hex::encode(b));
    let work = interactions::spawn(ask(state.clone(), client, p.clone(), said, run.clone(), turn));
    let (mut answer, cost) = match tokio::time::timeout(ANSWER_IN, work).await {
        Ok(Ok(Some(a))) => a,
        Ok(_) => return Err(No::new(StatusCode::BAD_GATEWAY, "model_failed", "the model did not answer")),
        Err(_) => return Err(No::new(StatusCode::GATEWAY_TIMEOUT, "too_slow", format!("the model did not answer in {} seconds", ANSWER_IN.as_secs()))),
    };
    let cut = answer.char_indices().nth(MOST_ANSWER).map(|(i, _)| i);
    if let Some(i) = cut {
        answer.truncate(i);
    }
    let waiting = p.waiting.as_ref().map(|(n, wants)| json!({ "version": n, "wants": wants }));
    Ok(json!({ "run": run, "answer": answer, "cut": cut.is_some(), "version": p.n, "as_user": p.used_as, "waiting": waiting, "cost": cost }))
}

#[cfg(test)]
#[path = "definitions_tests.rs"]
mod tests;
