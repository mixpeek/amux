//! Who may use an artifact: the registry, the grants and the tokens, and the one
//! way to ask (docs/design/table-artifacts.md).
//!
//! The decision is `amux_core::access::authorize`, which is pure. This module
//! gathers what it needs and is the only one that calls it or touches these
//! tables (`tests/access_guard.rs`). Every surface that opens an artifact calls
//! [`allow`] and hands the answer to a store.
//!
//! Anything that cannot be read is a refusal.
//!
//! Log signal: `artifact_grant_refused` (who, what, which verb, why),
//! `artifact_granted`, `artifact_revoked`, `artifact_registered`.

use super::AppState;
use amux_core::access::{self, Alias, Allowed, Artifact, Caller, Grant, Kind, Limits, Offer, Refused, Rows, Verb};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(show))
        .route("/grants", post(give))
        .route("/grants/{id}", delete(revoke))
        .route("/tokens", post(token))
        .route("/rename", post(rename))
        .route("/{id}/lineage", get(super::lineage::show))
        .route("/{id}/used", post(super::lineage::used).delete(super::lineage::no_longer_used))
}

pub(super) const TOKEN_HEADER: &str = "x-amux-access-token";
/// The longest a token lasts that only one worker can use.
const TOKEN_SECS: i64 = 3600;
/// And one that whoever holds it can use, for a page or an app.
const BEARER_SECS: i64 = 600;
/// Tokens made from tokens, at most this deep.
const TOKEN_DEPTH: usize = 8;

pub(super) fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// This server's workspace in an alias.
pub(super) fn workspace() -> String {
    std::env::var("AMUX_WORKSPACE").ok().filter(|w| Alias::parse(&format!("table:{w}/x")).is_some()).unwrap_or_else(|| "main".into())
}

/// An answer that is not the thing asked for.
#[derive(Debug)]
pub(super) struct No(pub StatusCode, pub Value);

impl No {
    pub fn new(s: StatusCode, code: &str, m: impl Into<String>) -> Self {
        No(s, json!({ "error": m.into(), "code": code }))
    }
    pub fn bad(m: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", m)
    }
    /// The same words whether it is not there or not theirs to see.
    pub fn gone() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "there is no such artifact, or you may not open it")
    }
}
impl From<rusqlite::Error> for No {
    fn from(e: rusqlite::Error) -> Self {
        tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "access_store_failed", "the artifact records could not be read or written");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the request could not be finished")
    }
}
impl IntoResponse for No {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}
pub(super) type Res<T> = Result<T, No>;

// ── Who asks ──

/// Everyone behind a request, from what the server proved.
pub(super) fn caller(conn: &Connection, headers: &HeaderMap) -> Res<Caller> {
    let home = crate::config::amux_home();
    let actor = super::ledger::principal(&home, headers).actor;
    if let Some(t) = headers.get(TOKEN_HEADER) {
        return from_token(conn, t.to_str().unwrap_or(""), actor.starts_with("worker:").then_some(actor.as_str()), now());
    }
    let says = actor.strip_prefix("worker:").and_then(|w| super::doc_api::working_for(&home, w));
    Ok(parties(&actor, says.as_deref()))
}

fn person_of(actor: &str) -> String {
    match actor.strip_prefix("member:") {
        Some(m) => format!("person:{}", m.to_lowercase()),
        None => actor.to_string(),
    }
}

/// The parties to a request by its proven actor. `says` is whom a worker's own
/// file names: the worker can write that file, so the name is carried unproven
/// and is never the owner's authority or anyone else's.
pub(super) fn parties(actor: &str, says: Option<&str>) -> Caller {
    let mut c = Caller::default();
    let mut person = |actor: &str, proven: bool| {
        c.person = Some(person_of(actor));
        c.person_proven = proven;
        c.also = vec!["members".into()];
    };
    if actor == access::OWNER || actor.starts_with("member:") {
        person(actor, true);
    } else if actor.starts_with("worker:") {
        if let Some(p) = says {
            person(p, false);
        }
        c.worker = Some(actor.to_string());
    } else if actor.starts_with("app:") {
        c.app = Some(actor.to_string());
    }
    c
}

fn hash(t: &str) -> String {
    super::ledger::sha256_hex(t.as_bytes())
}

/// Who a token stands for, with its limits and those of every token above it.
/// A token with a worker in it works for that worker alone, by its own proof. One
/// without is for a page or an app, and a worker that presents it is refused.
fn from_token(conn: &Connection, token: &str, worker: Option<&str>, now: i64) -> Res<Caller> {
    let ended = || No::new(StatusCode::UNAUTHORIZED, "token_ended", "this token has ended or was never made");
    let mut at = Some(hash(token));
    let mut out: Option<Caller> = None;
    let mut limits = Vec::new();
    while let Some(h) = at {
        if limits.len() >= TOKEN_DEPTH {
            return Err(ended());
        }
        let row: Option<(String, String, Option<String>)> = conn
            .query_row("SELECT caller, limits, parent FROM _amux_access_tokens WHERE hash=?1 AND until>?2", params![h, now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let (who, lim, parent) = row.ok_or_else(ended)?;
        limits.push(serde_json::from_str::<Limits>(&lim).map_err(|_| ended())?);
        if out.is_none() {
            out = Some(read_caller(&who).ok_or_else(ended)?);
        }
        at = parent;
    }
    let mut c = out.ok_or_else(ended)?;
    if c.worker.as_deref() != worker {
        tracing::warn!(token_for = ?c.worker, presented_by = ?worker, measured = true, n_considered = 1,
            verdict = "access_token_wrong_holder", "an access token was used by somebody it was not made for");
        return Err(ended());
    }
    c.tokens = limits;
    Ok(c)
}

/// Whether the person was proven is kept with the name, so a token made while a
/// worker named somebody stays a token that proves nobody.
fn write_caller(c: &Caller) -> String {
    json!({ "person": c.person, "person_proven": c.person_proven, "also": c.also, "worker": c.worker, "app": c.app }).to_string()
}
fn read_caller(s: &str) -> Option<Caller> {
    let v: Value = serde_json::from_str(s).ok()?;
    let text = |k: &str| v[k].as_str().map(String::from);
    Some(Caller {
        person: text("person"),
        person_proven: v["person_proven"].as_bool()?,
        also: v["also"].as_array()?.iter().filter_map(Value::as_str).map(String::from).collect(),
        worker: text("worker"),
        app: text("app"),
        tokens: vec![],
    })
}

/// One name for the record: who did it, then through what.
pub(super) fn named(c: &Caller) -> String {
    [&c.worker, &c.person, &c.app].into_iter().flatten().next().cloned().unwrap_or_else(|| "anonymous".into())
}

// ── What is asked for ──

pub(super) struct Entry {
    pub artifact: Artifact,
    pub alias: String,
}

fn kind_of(s: &str) -> Option<Kind> {
    Kind::ALL.into_iter().find(|k| k.as_str() == s)
}

/// An artifact by its id, or by its alias.
pub(super) fn find(conn: &Connection, name: &str) -> Res<Option<Entry>> {
    Ok(conn
        .query_row("SELECT id, kind, alias FROM _amux_artifacts WHERE (id=?1 OR alias=?1) AND deleted_at IS NULL", [name], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })
        .optional()?
        .and_then(|(id, k, alias)| Some(Entry { artifact: Artifact { id, kind: kind_of(&k)? }, alias })))
}

/// The live grants of one artifact. One that cannot be read refuses them all.
fn grants(conn: &Connection, artifact: &str) -> Result<Vec<Grant>, Refused> {
    let read = || -> rusqlite::Result<Vec<String>> {
        conn.prepare_cached("SELECT body FROM _amux_artifact_grants WHERE artifact=?1 AND revoked_at IS NULL")?.query_map([artifact], |r| r.get(0))?.collect()
    };
    read().map_err(|_| Refused::Unknown)?.iter().map(|b| serde_json::from_str(b).map_err(|_| Refused::Unknown)).collect()
}

/// Of one artifact's live grants, those that can bear on this caller. An artifact shared with thousands is
/// opened by one of them at a time. One of these that cannot be read refuses.
fn grants_for(conn: &Connection, artifact: &str, caller: &Caller) -> Result<Vec<Grant>, Refused> {
    let who = caller.concerned();
    let marks = vec!["?"; who.len()].join(",");
    let read = || -> rusqlite::Result<Vec<String>> {
        conn.prepare_cached(&format!("SELECT body FROM _amux_artifact_grants WHERE artifact=? AND revoked_at IS NULL AND principal IN ({marks})"))?
            .query_map(rusqlite::params_from_iter(std::iter::once(artifact).chain(who.iter().copied())), |r| r.get(0))?.collect()
    };
    read().map_err(|_| Refused::Unknown)?.iter().map(|b| serde_json::from_str(b).map_err(|_| Refused::Unknown)).collect()
}

/// May `caller` do `verb` to `artifact`? The one place this is asked.
pub(super) fn decide(conn: &Connection, caller: &Caller, artifact: &Artifact, verb: Verb) -> Result<Allowed, Refused> {
    let r = grants_for(conn, &artifact.id, caller).and_then(|g| access::authorize(caller, artifact, &g, verb, now()));
    if let Err(why) = &r {
        tracing::info!(artifact = %artifact.id, verb = ?verb, person = ?caller.person, person_proven = caller.person_proven, worker = ?caller.worker, app = ?caller.app, why = why.as_str(),
            measured = *why != Refused::Unknown, n_considered = 1, verdict = "artifact_grant_refused", "an artifact was not opened");
    }
    r
}

/// [`decide`], as an answer to a request. Somebody who may not even read it is
/// told what they would be told if it did not exist.
pub(super) fn allow(conn: &Connection, caller: &Caller, name: &str, kind: Kind, verb: Verb) -> Res<Allowed> {
    let e = find(conn, name)?.filter(|e| e.artifact.kind == kind).ok_or_else(No::gone)?;
    decide(conn, caller, &e.artifact, verb).map_err(|why| {
        let seen = verb != Verb::Read && grants_for(conn, &e.artifact.id, caller).is_ok_and(|g| access::authorize(caller, &e.artifact, &g, Verb::Read, now()).is_ok());
        if seen { No::new(StatusCode::FORBIDDEN, why.as_str(), "you may open this and may not do that to it") } else { No::gone() }
    })
}

/// The artifacts of one kind this caller may read.
pub(super) fn readable(conn: &Connection, caller: &Caller, kind: Kind) -> Res<Vec<Entry>> {
    let all: Vec<(String, String)> = conn
        .prepare("SELECT id, alias FROM _amux_artifacts WHERE kind=?1 AND deleted_at IS NULL ORDER BY alias")?
        .query_map([kind.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(all.into_iter().map(|(id, alias)| Entry { artifact: Artifact { id, kind }, alias })
        .filter(|e| grants_for(conn, &e.artifact.id, caller).is_ok_and(|g| access::authorize(caller, &e.artifact, &g, Verb::Read, now()).is_ok()))
        .collect())
}

/// Everybody a live grant lets do `verb`, by the name on it, and the owner. A class is one name.
pub(super) fn holders(conn: &Connection, artifact: &str, verb: Verb) -> Res<Vec<String>> {
    let live = grants(conn, artifact).map_err(|w| No::new(StatusCode::SERVICE_UNAVAILABLE, w.as_str(), "the grants could not be read"))?;
    let mut out: BTreeSet<String> = live.into_iter().filter(|g| g.verbs.contains(&verb) && g.until.is_none_or(|t| t > now())).map(|g| g.principal).collect();
    out.insert(access::OWNER.into());
    Ok(out.into_iter().collect())
}

/// Whether one name that may be on a grant may read every row and column of an artifact. A worker is asked
/// about with nobody behind it, and an app with the owner, so each answers for itself alone. What cannot be
/// read is a no.
pub(super) fn reads_whole(conn: &Connection, who: &str, artifact: &str) -> bool {
    let Ok(Some(e)) = find(conn, artifact) else { return false };
    let c = if who.starts_with("worker:") {
        parties(who, None)
    } else if who.starts_with("app:") {
        Caller { app: Some(who.into()), ..parties(access::OWNER, None) }
    } else {
        let also = if who.starts_with("person:") { vec!["members".into()] } else { vec![] };
        Caller { person: Some(who.into()), person_proven: true, also, ..Caller::default() }
    };
    grants_for(conn, &e.artifact.id, &c).and_then(|g| access::authorize(&c, &e.artifact, &g, Verb::Read, now())).is_ok_and(|a| a.whole())
}

/// Whether a grant still stands. The owner's own right is not a row and does not end.
pub(super) fn grant_stands(conn: &Connection, id: &str) -> bool {
    let body = || conn.query_row("SELECT body FROM _amux_artifact_grants WHERE id=?1 AND revoked_at IS NULL", [id], |r| r.get::<_, String>(0));
    id == access::OWNER || body().is_ok_and(|b| serde_json::from_str::<Grant>(&b).is_ok_and(|g| g.until.is_none_or(|t| t > now())))
}

// ── Changing it ──

pub(super) fn save_grant(conn: &Connection, artifact: &str, g: &Grant, by: &str, parent: Option<&str>, reason: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO _amux_artifact_grants (id, artifact, principal, body, reason, granted_by, parent, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![g.id, artifact, g.principal, serde_json::to_string(g).unwrap_or_default(), reason, by, parent, now()],
    )?;
    Ok(())
}

pub(super) fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", ulid::Ulid::new().to_string().to_lowercase())
}

/// Name something new and give its maker, and the app it is for, their grants.
/// `location` says where its store keeps it. Runs inside a write.
pub(super) fn register(conn: &Connection, caller: &Caller, alias: &Alias, location: &str, app: Option<&str>) -> rusqlite::Result<Artifact> {
    let a = Artifact { id: new_id("a"), kind: alias.kind };
    let by = named(caller);
    // Whom a worker said it was for is kept as that, never as the person.
    let made_for = caller.person.as_ref().map(|p| if caller.person_proven { p.clone() } else { format!("said:{p}") });
    conn.execute(
        "INSERT INTO _amux_artifacts (id, kind, alias, location, created_by, created_for, trace, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![a.id, a.kind.as_str(), alias.to_string(), location, by, made_for, super::trace::current().map(|t| t.trace_id), now()],
    )?;
    let use_it: BTreeSet<Verb> = [Verb::Read, Verb::Add, Verb::Change, Verb::Delete].into();
    let give = |principal: &str, verbs: BTreeSet<Verb>, alone: bool| {
        let g = Grant { id: new_id("g"), principal: principal.into(), verbs, rows: Rows::All, columns: None, until: None, alone };
        save_grant(conn, &a.id, &g, &by, None, "made it")
    };
    // The owner holds everything already.
    if let Some(p) = caller.person.as_deref().filter(|p| caller.person_proven && *p != access::OWNER) {
        give(p, Verb::ALL.into(), false)?;
    }
    // A worker keeps the use of what it made itself, with nobody behind it. It
    // cannot share it: that is for a person.
    if let Some(w) = &caller.worker {
        let run = (alias.kind == Kind::Worker).then_some(Verb::Run);
        give(w, use_it.iter().copied().chain([Verb::Shape]).chain(run).collect(), true)?;
    }
    if let Some(app) = app {
        give(app, use_it.clone(), false)?;
    }
    tracing::info!(artifact = %a.id, alias = %alias, by = %by, measured = true, n_considered = 1, verdict = "artifact_registered", "an artifact got its permanent id");
    Ok(a)
}

/// The id of every artifact of one kind, for the server's own work on them.
pub(super) fn all_of(conn: &Connection, kind: Kind) -> rusqlite::Result<Vec<String>> {
    conn.prepare("SELECT id FROM _amux_artifacts WHERE kind=?1 AND deleted_at IS NULL")?.query_map([kind.as_str()], |r| r.get(0))?.collect()
}

/// How many of a kind one maker has made since a day ago.
pub(super) fn made_today(conn: &Connection, kind: Kind, by: &str) -> rusqlite::Result<i64> {
    conn.query_row("SELECT count(*) FROM _amux_artifacts WHERE kind=?1 AND created_by=?2 AND created_at>?3", params![kind.as_str(), by, now() - 86_400], |r| r.get(0))
}

/// Those of a kind one maker has now.
pub(super) fn made_by(conn: &Connection, kind: Kind, by: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare("SELECT id FROM _amux_artifacts WHERE kind=?1 AND created_by=?2 AND deleted_at IS NULL")?.query_map([kind.as_str(), by], |r| r.get(0))?.collect()
}

/// End an artifact. Its id, its grants and who ended it stay on record, and nothing finds it again.
pub(super) fn retire(conn: &Connection, id: &str, by: &str) -> rusqlite::Result<()> {
    conn.execute("UPDATE _amux_artifact_grants SET revoked_at=?2, revoked_by=?3 WHERE artifact=?1 AND revoked_at IS NULL", params![id, now(), by])?;
    conn.execute("UPDATE _amux_artifacts SET deleted_at=?2 WHERE id=?1", params![id, now()])?;
    Ok(())
}

/// Take back a registration in the same write that made it.
pub(super) fn unregister(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM _amux_artifact_grants WHERE artifact=?1", [id])?;
    super::lineage::forget(conn, id)?;
    conn.execute("DELETE FROM _amux_artifacts WHERE id=?1", [id])?;
    Ok(())
}

/// A read against amux's own database, off the threads that answer requests.
pub(super) async fn reading<T: Send + 'static>(state: &AppState, f: impl FnOnce(&Connection) -> Res<T> + Send + 'static) -> Res<T> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        let conn = store.read().map_err(|e| {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "access_store_failed", "no database connection to check a grant with");
            No::new(StatusCode::SERVICE_UNAVAILABLE, "busy", "try again in a moment")
        })?;
        f(&conn)
    })
    .await
    .unwrap_or_else(|_| Err(No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the request could not be finished")))
}

/// A write to it. The check runs in the same transaction as what it allows.
pub(super) async fn writing<T: Send + 'static>(state: &AppState, entity: &'static str, f: impl FnOnce(&Connection) -> Res<(T, String)> + Send + 'static) -> Res<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    // The write runs on the database's own thread, which does not know the request it serves. Without this
    // an artifact is kept with no trace, and nobody can follow it back to the message that asked for it.
    let trace = super::trace::current();
    let done = state.store.write_async(move |conn| {
        let r = match trace {
            Some(t) => super::trace::CURRENT.sync_scope(t, || f(conn)),
            None => f(conn),
        };
        let events = match &r {
            Ok((_, id)) => vec![crate::db::PendingEvent {
                entity_type: amux_core::revision::EntityType::Other(entity.into()), entity_id: id.clone(),
                mutation: amux_core::revision::MutationKind::Updated, payload: None,
            }],
            Err(_) => vec![],
        };
        let applied = r.is_ok();
        _ = tx.send(r.map(|(v, _)| v));
        Ok(crate::db::WriteOutcome { applied, events })
    }).await;
    // An answer counts only once the transaction it came from is kept.
    match (done, rx.await) {
        (Ok(_), Ok(r)) => r,
        _ => Err(No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the request could not be finished")),
    }
}

// ── Routes ──

#[derive(Deserialize)]
struct Of {
    artifact: String,
}

#[derive(Deserialize)]
struct Ask {
    artifact: String,
    #[serde(default)]
    principal: String,
    verbs: BTreeSet<Verb>,
    #[serde(default = "own")]
    rows: Rows,
    #[serde(default)]
    columns: Option<BTreeSet<String>>,
    #[serde(default)]
    until: Option<i64>,
    #[serde(default)]
    alone: bool,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    seconds: Option<i64>,
}
/// Not said is the narrower answer.
fn own() -> Rows {
    Rows::Own
}

/// A person, by their own sign-in: no worker, app or token in between.
pub(super) fn themselves(c: &Caller) -> Res<()> {
    if c.person_proven && c.worker.is_none() && c.app.is_none() && c.tokens.is_empty() {
        return Ok(());
    }
    Err(No::new(StatusCode::FORBIDDEN, "person_only", "a person gives and takes away access; ask yours to"))
}

pub(super) fn principal_ok(p: &str) -> bool {
    p == "members" || ["person:", "worker:", "app:", "users:", "user:", "key:"].iter().any(|k| p.strip_prefix(k).is_some_and(|n| !n.is_empty() && n.len() <= 200 && !n.chars().any(|c| c.is_control() || c.is_whitespace())))
}

async fn show(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<Of>) -> Response {
    reading(&state, move |conn| {
        let c = caller(conn, &headers)?;
        let e = find(conn, &q.artifact)?.ok_or_else(No::gone)?;
        // Only whether: nothing is opened with it.
        _ = decide(conn, &c, &e.artifact, Verb::Read).map_err(|_| No::gone())?;
        // Who else has it is for those who may share it.
        let list = match decide(conn, &c, &e.artifact, Verb::Share) {
            Ok(_) => Some(conn.prepare("SELECT id, principal, body, reason, granted_by, created_at FROM _amux_artifact_grants WHERE artifact=?1 AND revoked_at IS NULL ORDER BY created_at")?
                .query_map([&e.artifact.id], |r| {
                    let g: Value = serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or(Value::Null);
                    Ok(json!({ "id": r.get::<_, String>(0)?, "principal": r.get::<_, String>(1)?, "verbs": g["verbs"], "rows": g["rows"], "columns": g["columns"], "until": g["until"], "alone": g["alone"],
                        "reason": r.get::<_, String>(3)?, "granted_by": r.get::<_, String>(4)?, "created_at": r.get::<_, i64>(5)? }))
                })?.collect::<rusqlite::Result<Vec<_>>>()?),
            Err(_) => None,
        };
        Ok(Json(json!({ "id": e.artifact.id, "kind": e.artifact.kind, "alias": e.alias, "grants": list })))
    }).await.into_response()
}

async fn give(State(state): State<AppState>, headers: HeaderMap, Json(a): Json<Ask>) -> Response {
    writing(&state, "artifact_grant", move |conn| {
        let c = caller(conn, &headers)?;
        themselves(&c)?;
        let mut principal = a.principal.trim().to_string();
        if principal.starts_with("person:") {
            principal = principal.to_lowercase();
        }
        if !principal_ok(&principal) {
            return Err(No::bad("principal is person:<email>, members, worker:<name>, app:<name>, users:<app>, user:<app>/<id> or key:<app>/<id>"));
        }
        let e = find(conn, &a.artifact)?.ok_or_else(No::gone)?;
        let share = decide(conn, &c, &e.artifact, Verb::Share).map_err(|w| match decide(conn, &c, &e.artifact, Verb::Read) {
            Ok(_) => No::new(StatusCode::FORBIDDEN, w.as_str(), "you may open this and may not share it"),
            Err(_) => No::gone(),
        })?;
        let offer = Offer { verbs: a.verbs.clone(), rows: a.rows, columns: a.columns.clone(), until: a.until };
        let live = grants(conn, &e.artifact.id).map_err(|w| No::new(StatusCode::SERVICE_UNAVAILABLE, w.as_str(), "the grants could not be read"))?;
        access::within(&c, &e.artifact, &live, &offer, now()).map_err(|w| No::new(StatusCode::FORBIDDEN, w.as_str(), "you can give what you hold and no more"))?;
        let g = Grant { id: new_id("g"), principal, verbs: a.verbs, rows: a.rows, columns: a.columns, until: a.until, alone: a.alone };
        // It ends with the grant that let it be given.
        let parent = share.grants().first().filter(|p| *p != "owner").cloned();
        save_grant(conn, &e.artifact.id, &g, &named(&c), parent.as_deref(), a.reason.trim())?;
        tracing::info!(artifact = %e.artifact.id, to = %g.principal, by = %named(&c), verbs = ?g.verbs, measured = true, n_considered = 1, verdict = "artifact_granted", "access was given");
        let id = g.id.clone();
        Ok(((StatusCode::CREATED, Json(json!({ "id": g.id, "artifact": e.artifact.id }))), id))
    }).await.into_response()
}

async fn revoke(State(state): State<AppState>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    writing(&state, "artifact_grant", move |conn| {
        let c = caller(conn, &headers)?;
        themselves(&c)?;
        let of: Option<String> = conn.query_row("SELECT artifact FROM _amux_artifact_grants WHERE id=?1 AND revoked_at IS NULL", [&id], |r| r.get(0)).optional()?;
        let e = find(conn, &of.ok_or_else(No::gone)?)?.ok_or_else(No::gone)?;
        // Only whether: nothing is opened with it.
        _ = decide(conn, &c, &e.artifact, Verb::Share).map_err(|_| No::gone())?;
        // And everything given on the strength of it.
        let n = conn.execute(
            "WITH RECURSIVE under(id) AS (SELECT ?1 UNION SELECT g.id FROM _amux_artifact_grants g JOIN under u ON g.parent = u.id)
             UPDATE _amux_artifact_grants SET revoked_at=?2, revoked_by=?3 WHERE id IN (SELECT id FROM under) AND revoked_at IS NULL",
            params![id, now(), named(&c)],
        )?;
        tracing::info!(artifact = %e.artifact.id, grant = %id, by = %named(&c), measured = true, n_considered = n, verdict = "artifact_revoked", "access was taken away");
        Ok((Json(json!({ "ok": true, "revoked": n })), id))
    }).await.into_response()
}

async fn token(State(state): State<AppState>, headers: HeaderMap, Json(a): Json<Ask>) -> Response {
    writing(&state, "access_token", move |conn| {
        let mut c = caller(conn, &headers)?;
        let e = find(conn, &a.artifact)?.ok_or_else(No::gone)?;
        let most = if c.worker.is_some() || a.principal.starts_with("worker:") { TOKEN_SECS } else { BEARER_SECS };
        let until = now() + a.seconds.unwrap_or(BEARER_SECS).clamp(1, most);
        // A child ends with its parent.
        let until = c.tokens.iter().map(|t| t.until).fold(until, i64::min);
        if c.tokens.len() + 1 > TOKEN_DEPTH {
            return Err(No::bad("this token was made from too many others"));
        }
        let live = grants(conn, &e.artifact.id).map_err(|_| No::gone())?;
        let offer = Offer { verbs: a.verbs.clone(), rows: a.rows, columns: a.columns.clone(), until: Some(until) };
        access::within(&c, &e.artifact, &live, &offer, now()).map_err(|_| No::gone())?;
        let limits = Limits { artifact: e.artifact.id.clone(), verbs: a.verbs, rows: a.rows, columns: a.columns, until };
        // `principal` hands it to one worker: only a person may, and only that worker may use it.
        if !a.principal.is_empty() {
            themselves(&c)?;
            if !a.principal.starts_with("worker:") || !principal_ok(&a.principal) {
                return Err(No::bad("principal is worker:<name>, the one worker the token is for"));
            }
            c.worker = Some(a.principal.clone());
        }
        let mut b = [0u8; 32];
        getrandom::fill(&mut b).map_err(|_| No::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "no token could be made"))?;
        let t = format!("axt_{}", hex::encode(b));
        let parent = headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok()).map(hash);
        conn.execute("DELETE FROM _amux_access_tokens WHERE until<?1", [now() - TOKEN_SECS])?;
        conn.execute("INSERT INTO _amux_access_tokens (hash, caller, limits, parent, until, created_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![hash(&t), write_caller(&c), serde_json::to_string(&limits).unwrap_or_default(), parent, until, now()])?;
        let id = e.artifact.id;
        Ok(((StatusCode::CREATED, Json(json!({ "token": t, "until": until, "artifact": id }))), id))
    }).await.into_response()
}

#[derive(Deserialize)]
struct Rename {
    artifact: String,
    alias: String,
}

async fn rename(State(state): State<AppState>, headers: HeaderMap, Json(a): Json<Rename>) -> Response {
    writing(&state, "artifact", move |conn| {
        let c = caller(conn, &headers)?;
        themselves(&c)?;
        let e = find(conn, &a.artifact)?.ok_or_else(No::gone)?;
        // Only whether: nothing is opened with it.
        _ = decide(conn, &c, &e.artifact, Verb::Share).map_err(|_| No::gone())?;
        let to = Alias::parse(a.alias.trim()).filter(|t| t.kind == e.artifact.kind && t.workspace == workspace())
            .ok_or_else(|| No::bad(format!("alias is {}:{}/<name>", e.artifact.kind.as_str(), workspace())))?;
        if find(conn, &to.to_string())?.is_some() {
            return Err(No::new(StatusCode::CONFLICT, "alias_taken", "that name is in use"));
        }
        conn.execute("UPDATE _amux_artifacts SET alias=?2 WHERE id=?1", params![e.artifact.id, to.to_string()])?;
        let id = e.artifact.id;
        Ok((Json(json!({ "id": id, "alias": to.to_string() })), id))
    }).await.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> (tempfile::TempDir, Connection) {
        let d = tempfile::tempdir().unwrap();
        let c = Connection::open(d.path().join("t.db")).unwrap();
        c.execute_batch(include_str!("../../migrations/20261226013000_access.sql")).unwrap();
        (d, c)
    }
    fn make(c: &Connection, name: &str, who: &Caller, parent: Option<&str>, verbs: &[Verb]) {
        let l = Limits { artifact: "a_1".into(), verbs: verbs.iter().copied().collect(), rows: Rows::All, columns: None, until: now() + 60 };
        c.execute("INSERT INTO _amux_access_tokens (hash, caller, limits, parent, until, created_at) VALUES (?1,?2,?3,?4,?5,0)",
            params![hash(name), write_caller(who), serde_json::to_string(&l).unwrap(), parent.map(hash), l.until]).unwrap();
    }

    #[test]
    fn a_token_made_while_a_worker_named_the_owner_never_proves_the_owner() {
        let (_d, c) = table();
        make(&c, "t", &parties("worker:w", Some("owner")), None, &[Verb::Read]);
        // The file has since been cleared; the token is what it was.
        let who = from_token(&c, "t", Some("worker:w"), now()).unwrap();
        assert_eq!((who.person.as_deref(), who.person_proven), (Some("owner"), false));
        let g = |alone| [Grant { id: "g".into(), principal: "worker:w".into(), verbs: [Verb::Read].into(), rows: Rows::All, columns: None, until: None, alone }];
        let a = Artifact { id: "a_1".into(), kind: Kind::Table };
        assert_eq!(access::authorize(&who, &a, &g(false), Verb::Read, now()), Err(Refused::WorkerAlone));
        assert!(access::authorize(&who, &a, &g(true), Verb::Read, now()).is_ok());
        c.execute("UPDATE _amux_access_tokens SET caller='{\"person\":\"owner\",\"also\":[],\"worker\":\"worker:w\"}'", []).unwrap();
        assert!(from_token(&c, "t", Some("worker:w"), now()).is_err(), "one that does not say is not taken as proven");
    }

    /// mixpeek-security, 2026-12-26: a worker's token is always that worker's.
    #[test]
    fn a_token_works_for_the_one_it_was_made_for() {
        let (_d, c) = table();
        let owner = parties("owner", None);
        let for_w = Caller { worker: Some("worker:w".into()), ..owner.clone() };
        make(&c, "for-w", &for_w, None, &[Verb::Read]);
        make(&c, "by-w", &parties("worker:w", None), None, &[Verb::Read]);
        make(&c, "page", &owner, None, &[Verb::Read]);
        make(&c, "child", &owner, Some("page"), &[Verb::Read, Verb::Change]);
        let who = from_token(&c, "for-w", Some("worker:w"), now()).unwrap();
        assert_eq!((who.person_proven, who.worker.as_deref()), (true, Some("worker:w")), "the person is behind the worker, which needs its grant too");
        for t in ["for-w", "by-w"] {
            assert!(from_token(&c, t, Some("worker:w"), now()).is_ok(), "{t}");
            for other in [None, Some("worker:x")] {
                assert!(from_token(&c, t, other, now()).is_err(), "{t} held by {other:?}");
            }
        }
        assert!(from_token(&c, "page", None, now()).is_ok());
        assert!(from_token(&c, "page", Some("worker:w"), now()).is_err(), "a worker does not act as a person by a page's token");
        assert_eq!(from_token(&c, "child", None, now()).unwrap().tokens.len(), 2, "a child carries its parent's limits");
        c.execute("DELETE FROM _amux_access_tokens WHERE hash=?1", [hash("page")]).unwrap();
        assert!(from_token(&c, "child", None, now()).is_err(), "and ends with it");
    }
}
