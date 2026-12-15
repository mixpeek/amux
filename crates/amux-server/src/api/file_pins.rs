//! /api/file-pins: pin a file or folder to the file viewer, for one worker, a
//! group or everyone (owner, 2026-12-15: "Make sure workers can pin files to
//! their file viewer via api and thats saved on the server. Pinned to group,
//! worker or global").
//!
//! The pins are the file viewer's own Pinned shortcuts, stored where the
//! dashboard already reads them (/api/prefs): global `files_bookmarks`, group
//! `files_bookmarks@group:<g>`, worker `files_bookmarks::<w>`, each a JSON list
//! of `{label, path, type}`. This route adds what a raw prefs write lacks:
//! - one add or removal at a time, inside one write, so two workers pinning at
//!   once do not drop each other's pins (a prefs POST replaces the whole list);
//! - who may write which scope: a worker pins to itself, to a group it is in,
//!   or for everyone; the owner pins anywhere;
//! - who pinned it (`by`), so a worker removes only its own pins from a group
//!   or the global list, and anything from its own list.
//!
//! GET ?worker=<w> (default: the calling worker) returns that worker's layers
//! (its own, then each group's, then global) and the merged list the viewer
//! shows, nearest scope first and each path once.

use super::AppState;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

pub fn routes() -> Router<AppState> {
    Router::new().route("/", get(list).post(add).delete(remove))
}

/// A scope as the API names it, and the prefs key that stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Scope {
    Worker(String),
    Group(String),
    Global,
}

impl Scope {
    fn key(&self) -> String {
        match self {
            Scope::Worker(w) => format!("files_bookmarks::{w}"),
            Scope::Group(g) => format!("files_bookmarks@group:{g}"),
            Scope::Global => "files_bookmarks".into(),
        }
    }
    fn name(&self) -> String {
        match self {
            Scope::Worker(w) => format!("worker:{w}"),
            Scope::Group(g) => format!("group:{g}"),
            Scope::Global => "global".into(),
        }
    }
}

fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | ':'))
}

/// `worker` (the caller's own), `worker:<w>`, `group:<g>` or `global`.
fn parse_scope(s: &str, actor: &str) -> Result<Scope, String> {
    let s = s.trim();
    match s {
        "" | "worker" | "self" => {
            if actor.is_empty() {
                Err("name the worker: scope worker:<name> (no X-Amux-Session to default to)".into())
            } else {
                Ok(Scope::Worker(actor.into()))
            }
        }
        "global" | "all" | "everyone" => Ok(Scope::Global),
        _ => match s.split_once(':') {
            Some(("worker", w)) if valid_name(w) => Ok(Scope::Worker(w.into())),
            Some(("group", g)) if valid_name(g) => Ok(Scope::Group(g.to_lowercase())),
            _ => Err(format!("unknown scope {s:?}: use worker, worker:<name>, group:<name> or global")),
        },
    }
}

/// Who is calling: a worker (its name), or the owner (empty). An invited
/// member reads as the owner here, as scope.rs treats one. None: no worker
/// identity and no owner bearer while an owner token is configured.
fn caller(state: &AppState, headers: &HeaderMap, uri: &Uri) -> Option<String> {
    let actor = super::groups::hdr_worker(headers);
    if actor.starts_with("member:") {
        return Some(String::new());
    }
    if actor.is_empty() && state.auth_token.is_some() && !super::auth::has_owner_token(state, headers, uri) {
        return None;
    }
    Some(actor)
}

/// May `actor` write `scope`? A worker writes its own list, a group it is in,
/// and the global list; never another worker's. The owner writes anything.
fn may_write(actor: &str, scope: &Scope) -> Result<(), String> {
    if actor.is_empty() {
        return Ok(());
    }
    match scope {
        Scope::Worker(w) if w == actor => Ok(()),
        Scope::Worker(w) => Err(format!("{actor} may not pin to {w}'s file view")),
        Scope::Group(g) if super::session_verbs::lane_groups(actor).contains(g) => Ok(()),
        Scope::Group(g) => Err(format!("{actor} is not in group {g}")),
        Scope::Global => Ok(()),
    }
}

/// The global list before anything was stored: the viewer's defaults
/// (_FILES_DEFAULT_BOOKMARKS in app.js), so a first pin adds to them rather
/// than replacing them.
fn default_global() -> Vec<Value> {
    let home = std::env::var("HOME").unwrap_or_default();
    [(".amux", format!("{home}/.amux")), ("Home", home.clone()), ("Downloads", format!("{home}/Downloads"))]
        .into_iter()
        .map(|(l, p)| json!({"label": l, "path": p}))
        .collect()
}

fn read_items(conn: &rusqlite::Connection, scope: &Scope) -> Vec<Value> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM prefs WHERE key = ?1", [scope.key()], |r| r.get(0))
        .ok();
    match raw {
        Some(v) if !v.trim().is_empty() => serde_json::from_str::<Vec<Value>>(&v).unwrap_or_default(),
        _ if *scope == Scope::Global => default_global(),
        _ => Vec::new(),
    }
}

fn path_of(v: &Value) -> &str {
    v.get("path").and_then(Value::as_str).unwrap_or("")
}

#[derive(Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    worker: String,
    #[serde(default)]
    scope: String,
}

async fn list(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Query(q): Query<ListQuery>) -> Response {
    let Some(actor) = caller(&state, &headers, &uri) else {
        return refuse(StatusCode::FORBIDDEN, "owner_proof_required", "no X-Amux-Session and no owner bearer");
    };
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
    };
    // One layer, when asked for by name.
    if !q.scope.is_empty() {
        let scope = match parse_scope(&q.scope, &actor) {
            Ok(s) => s,
            Err(e) => return refuse(StatusCode::BAD_REQUEST, "bad_scope", &e),
        };
        let items = read_items(&conn, &scope);
        return Json(json!({"measured": true, "n_considered": items.len(), "scope": scope.name(), "key": scope.key(), "items": items}))
            .into_response();
    }
    let worker = if q.worker.is_empty() { actor.clone() } else { q.worker.clone() };
    let mut layers = Vec::new();
    if !worker.is_empty() {
        if !valid_name(&worker) {
            return refuse(StatusCode::BAD_REQUEST, "bad_worker", "not a worker name");
        }
        layers.push(Scope::Worker(worker.clone()));
        layers.extend(super::session_verbs::lane_groups(&worker).into_iter().map(Scope::Group));
    }
    layers.push(Scope::Global);
    let mut seen = std::collections::HashSet::new();
    let mut pins = Vec::new();
    let mut out_layers = Vec::new();
    for scope in &layers {
        let items = read_items(&conn, scope);
        for it in &items {
            let p = path_of(it);
            if !p.is_empty() && seen.insert(p.to_string()) {
                let mut row = it.clone();
                row["scope"] = json!(scope.name());
                pins.push(row);
            }
        }
        out_layers.push(json!({"scope": scope.name(), "key": scope.key(), "items": items}));
    }
    Json(json!({"measured": true, "n_considered": pins.len(), "worker": worker, "layers": out_layers, "pins": pins})).into_response()
}

#[derive(Deserialize)]
pub struct PinBody {
    #[serde(default)]
    path: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    label: String,
}

/// The validated request: caller, scope, absolute path.
fn prepare(state: &AppState, headers: &HeaderMap, uri: &Uri, body: &PinBody, verb: &str) -> Result<(String, Scope, String), Box<Response>> {
    let Some(actor) = caller(state, headers, uri) else {
        tracing::warn!(target: "amux::file_pins", measured = true, n_considered = 1, verdict = "file_pin_unproven_refused",
            "a file pin {verb} with no worker identity and no owner bearer was refused");
        return Err(Box::new(refuse(StatusCode::FORBIDDEN, "owner_proof_required", "no X-Amux-Session and no owner bearer")));
    };
    let scope = parse_scope(&body.scope, &actor).map_err(|e| Box::new(refuse(StatusCode::BAD_REQUEST, "bad_scope", &e)))?;
    if let Err(why) = may_write(&actor, &scope) {
        tracing::warn!(target: "amux::file_pins", actor = %actor, scope = %scope.name(), measured = true, n_considered = 1,
            verdict = "file_pin_scope_refused", "{why}");
        return Err(Box::new(refuse(StatusCode::FORBIDDEN, "scope_not_yours", &why)));
    }
    let path = body.path.trim().trim_end_matches('/').to_string();
    let path = if path.is_empty() && body.path.trim() == "/" { "/".to_string() } else { path };
    if !path.starts_with('/') {
        return Err(Box::new(refuse(StatusCode::BAD_REQUEST, "path_not_absolute", "give an absolute path")));
    }
    Ok((actor, scope, path))
}

async fn add(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Json(body): Json<PinBody>) -> Response {
    let (actor, scope, path) = match prepare(&state, &headers, &uri, &body, "add") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let kind = match std::fs::metadata(&path) {
        Ok(m) if m.is_dir() => "dir",
        Ok(_) => "file",
        Err(_) => return refuse(StatusCode::NOT_FOUND, "path_not_found", &format!("{path} does not exist")),
    };
    let label = if body.label.trim().is_empty() {
        path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("/").to_string()
    } else {
        body.label.trim().to_string()
    };
    let by = if actor.is_empty() { "owner".to_string() } else { actor.clone() };
    let at = chrono::Utc::now().to_rfc3339();
    let (sc, p) = (scope.clone(), path.clone());
    let result = state
        .store
        .write_async(move |conn| {
            let mut items = read_items(conn, &sc);
            if items.iter().any(|v| path_of(v) == p) {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            items.push(json!({"label": label, "path": p, "type": kind, "by": by, "at": at}));
            write_items(conn, &sc, &items)
        })
        .await;
    finish(result, &actor, &scope, &path, "added", "file_pin_added")
}

async fn remove(State(state): State<AppState>, headers: HeaderMap, uri: Uri, Json(body): Json<PinBody>) -> Response {
    let (actor, scope, path) = match prepare(&state, &headers, &uri, &body, "removal") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let (sc, p, who) = (scope.clone(), path.clone(), actor.clone());
    let refused = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let refused_w = refused.clone();
    let result = state
        .store
        .write_async(move |conn| {
            let mut items = read_items(conn, &sc);
            let Some(i) = items.iter().position(|v| path_of(v) == p) else {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            };
            // From a shared list (a group's, everyone's) a worker removes only
            // what it pinned; its own list is all its own.
            let mine = who.is_empty()
                || matches!(&sc, Scope::Worker(_))
                || items[i].get("by").and_then(Value::as_str) == Some(who.as_str());
            if !mine {
                refused_w.store(true, std::sync::atomic::Ordering::SeqCst);
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            items.remove(i);
            write_items(conn, &sc, &items)
        })
        .await;
    if refused.load(std::sync::atomic::Ordering::SeqCst) {
        tracing::warn!(target: "amux::file_pins", actor = %actor, scope = %scope.name(), path = %path, measured = true,
            n_considered = 1, verdict = "file_pin_remove_refused", "a worker tried to remove a shared pin it did not add");
        return refuse(StatusCode::FORBIDDEN, "pinned_by_someone_else",
            &format!("{path} was pinned to {} by someone else; only they or the owner remove it", scope.name()));
    }
    finish(result, &actor, &scope, &path, "removed", "file_pin_removed")
}

fn write_items(conn: &rusqlite::Connection, scope: &Scope, items: &[Value]) -> rusqlite::Result<crate::db::WriteOutcome> {
    let key = scope.key();
    let value = serde_json::to_string(items).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    conn.execute(
        "INSERT INTO prefs (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
        rusqlite::params![key, value],
    )?;
    Ok(crate::db::WriteOutcome {
        applied: true,
        events: vec![crate::db::PendingEvent {
            entity_type: amux_core::revision::EntityType::Other("pref".into()),
            entity_id: key,
            mutation: amux_core::revision::MutationKind::Updated,
            payload: None,
        }],
    })
}

fn finish(result: anyhow::Result<crate::db::WriteReply>, actor: &str, scope: &Scope, path: &str, did: &str, verdict: &str) -> Response {
    match result {
        Ok(o) => {
            let who = if actor.is_empty() { "owner" } else { actor };
            if o.applied {
                tracing::info!(target: "amux::file_pins", actor = %who, scope = %scope.name(), path, measured = true, n_considered = 1,
                    verdict, "file pin {did}");
            }
            Json(json!({"ok": true, "changed": o.applied, "scope": scope.name(), "key": scope.key(), "path": path,
                "note": if o.applied { did.to_string() } else { format!("nothing to do: already {}", if did == "added" { "pinned" } else { "not pinned" }) }}))
                .into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

fn refuse(status: StatusCode, code: &str, why: &str) -> Response {
    (status, Json(json!({"error": why, "code": code}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_parse_and_map_to_the_viewer_keys() {
        assert_eq!(parse_scope("", "w1").unwrap().key(), "files_bookmarks::w1");
        assert_eq!(parse_scope("worker:w2", "").unwrap().key(), "files_bookmarks::w2");
        assert_eq!(parse_scope("group:GTM", "w1").unwrap().key(), "files_bookmarks@group:gtm");
        assert_eq!(parse_scope("global", "w1").unwrap().key(), "files_bookmarks");
        assert!(parse_scope("", "").is_err(), "the owner names the worker");
        assert!(parse_scope("group:a/b", "w1").is_err());
        assert!(parse_scope("team:x", "w1").is_err());
    }

    #[test]
    fn a_worker_writes_its_own_list_and_global_but_not_a_peers() {
        assert!(may_write("w1", &Scope::Worker("w1".into())).is_ok());
        assert!(may_write("w1", &Scope::Worker("w2".into())).is_err());
        assert!(may_write("w1", &Scope::Global).is_ok());
        assert!(may_write("", &Scope::Worker("w2".into())).is_ok(), "the owner pins anywhere");
    }
}
