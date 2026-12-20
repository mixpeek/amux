//! Who may act on a worker's terminal, code and settings, and which names may
//! address one.
//!
//! WHAT THIS REPLACES. The per-worker routes took no caller at all: any worker
//! could type into a peer's terminal, clear or delete it, push its checkout or
//! rewrite its folder and permissions, and `/api/workers/..%2Famux/pause` wrote
//! into `~/.amux/amux.env`, the layer every worker reads (security review,
//! 2026-12-19). One layer in front of both route families answers it, so a new
//! verb cannot forget to.
//!
//! - A name that could leave its folder is refused, whoever asks.
//! - The worker itself, the owner, a signed-in member, and an admin-group
//!   worker that proves it is that worker may use these verbs on a worker.
//! - Extra permissions or environment for any worker, its own included, are the
//!   owner's or a proven admin worker's.
//!
//! Stop and pause keep their own, stricter rule (`session_verbs::worker_stop_refusal`).

use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use super::session_verbs::{hdr_worker, is_admin_worker, unproven_admin_refusal, unproven_config_refusal};
use super::AppState;

/// The largest create or change body read here; both are a few fields.
const MAX_BODY: usize = 2 * 1024 * 1024;

/// One URL segment as the router will hand it to a handler.
fn decoded(seg: &str) -> String {
    let b = seg.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| b.get(i + 1..i + 3)).flatten()
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(v) => { out.push(v); i += 3; }
            None => { out.push(b[i]); i += 1; }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A name becomes part of a file path, so it may not be a path. A `%` left
/// after decoding is a path still wrapped, and no worker has one in its name.
pub(crate) fn name_leaves_its_folder(name: &str) -> bool {
    name == "." || name == ".." || name.contains(['/', '\\', '\0', '%'])
}

/// The worker a path names and what is asked of it: `("w", "git/push")`.
/// `None` is not a worker path; an empty name is the collection.
fn addressed(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("/api/workers").or_else(|| path.strip_prefix("/api/sessions"))?;
    if rest.is_empty() || rest == "/" {
        return Some(Default::default());
    }
    let (name, verb) = rest.strip_prefix('/')?.split_once('/').unwrap_or((rest.trim_start_matches('/'), ""));
    let verb = verb.split('/').filter(|s| !s.is_empty()).map(decoded).collect::<Vec<_>>().join("/");
    Some((decoded(name), verb))
}

/// The verbs that act on the worker itself rather than talk to it or read it.
/// Messages, starts, reports and the config fields have their own checks.
fn controls(method: &Method, verb: &str) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    matches!(verb, "" | "keys" | "answer" | "clear" | "reset" | "git" | "git-push" | "git/push" | "git/commit-guard"
        | "git/tracked-files" | "worktree" | "share")
}

/// Fields that widen what a worker may do or where its requests go. Taking
/// something away from a worker (`deny:`) is not widening, but dropping a deny
/// is, so any permissions list on a change counts.
fn widens(body: &Value, creating: bool) -> Option<&'static str> {
    if body["environment"].as_object().is_some_and(|e| !creating || !e.is_empty()) {
        return Some("environment");
    }
    let p = body.get("permissions").filter(|p| !p.is_null())?;
    let only_denies = p.as_array().is_some_and(|a| a.iter().all(|x| x.as_str().is_some_and(|s| s.starts_with("deny:"))));
    (!(creating && only_denies)).then_some("permissions")
}

/// The owner, a signed-in member, or an admin-group worker that proves itself.
fn not_the_owner(headers: &HeaderMap, target: &str, what: &str) -> Option<Response> {
    let caller = hdr_worker(headers);
    if caller.is_empty() {
        return unproven_config_refusal(headers);
    }
    if super::org::local_member_actor(headers).is_some() {
        return None;
    }
    if is_admin_worker(&caller) {
        return unproven_admin_refusal(headers, "worker_control");
    }
    tracing::warn!(caller = %caller, target_worker = %target, what, verdict = "worker_control_refused", measured = true, n_considered = 1,
        "a worker tried to control a worker that is not its own");
    Some((StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "worker_control_owner_only", "what": what,
        "error": format!("'{what}' on {} is the owner's to do. A worker may do it to itself; send a peer a message instead.",
            if target.is_empty() { "a new worker" } else { target })}))).into_response())
}

fn display_name(state: &AppState, key: &str) -> Option<String> {
    let conn = state.store.read().ok()?;
    crate::db::queries::get_worker(&conn, key).ok().flatten().map(|r| r.display_name)
}

pub async fn guard(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let Some((name, verb)) = addressed(req.uri().path()) else { return next.run(req).await };
    let caller = hdr_worker(req.headers());
    if name_leaves_its_folder(&name) || name_leaves_its_folder(&caller) {
        tracing::warn!(target_worker = ?name, caller = ?caller, verdict = "worker_name_is_a_path", measured = true, n_considered = 1,
            "a worker name that is a path was refused");
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "code": "invalid_worker_name",
            "error": "that is not a worker's name"}))).into_response();
    }
    let creating = name.is_empty() && req.method() == Method::POST;
    if (verb.is_empty() && req.method() == Method::PATCH) || creating {
        let (parts, body) = req.into_parts();
        let Ok(bytes) = axum::body::to_bytes(body, MAX_BODY).await else {
            return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"ok": false, "error": "that request is too large"}))).into_response();
        };
        // Not JSON: the handler answers it, and changes nothing.
        let parsed = serde_json::from_slice::<Value>(&bytes).ok();
        // A new or changed name becomes a file path too.
        if parsed.as_ref().is_some_and(|b| ["display_name", "name"].iter().any(|k| b[*k].as_str().is_some_and(name_leaves_its_folder))) {
            tracing::warn!(target_worker = ?name, caller = ?caller, verdict = "worker_name_is_a_path", measured = true, n_considered = 1,
                "a new or changed worker name that is a path was refused");
            return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "code": "invalid_worker_name",
                "error": "a worker's name may not be a path"}))).into_response();
        }
        let field = parsed.and_then(|b| widens(&b, creating));
        if let Some(refusal) = field.and_then(|f| not_the_owner(&parts.headers, &name, f)) {
            return refusal;
        }
        req = Request::from_parts(parts, axum::body::Body::from(bytes));
    }
    if !name.is_empty() && controls(req.method(), &verb) && (caller.is_empty() || caller != name) {
        let itself = !caller.is_empty() && display_name(&state, &name).is_some_and(|d| d == caller);
        let what = if verb.is_empty() { req.method().as_str().to_ascii_lowercase() } else { verb };
        if !itself {
            if let Some(refusal) = not_the_owner(req.headers(), &name, &what) {
                return refusal;
            }
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_names_its_worker_as_the_router_will() {
        for (p, want) in [("/api/workers/w/pause", Some(("w", "pause"))), ("/api/sessions/w/git/push", Some(("w", "git/push"))),
                          ("/api/workers/..%2Famux/pause", Some(("../amux", "pause"))), ("/api/workers/%2e%2E%2famux", Some(("../amux", ""))),
                          ("/api/workers/w/%6Beys", Some(("w", "keys"))), ("/api/workers/w/", Some(("w", ""))),
                          ("/api/workers", Some(("", ""))), ("/api/board", None), ("/api/workersfoo/x", None), ("/api/workers/%zz/x", Some(("%zz", "x")))] {
            assert_eq!(addressed(p), want.map(|(a, b)| (a.to_string(), b.to_string())), "{p}");
        }
        for (n, bad) in [("w", false), ("a.b-c_d", false), ("wk_01ab", false), ("../amux", true), ("..", true), ("a/", true), ("a\\b", true), ("..%2Famux", true)] {
            assert_eq!(name_leaves_its_folder(n), bad, "{n}");
        }
    }

    #[test]
    fn widening_is_permissions_or_environment_and_a_new_worker_may_be_denied_things() {
        for (b, creating, want) in [
            (json!({"display_name": "x"}), true, None), (json!({"permissions": ["deny:execute_task"]}), true, None),
            (json!({"permissions": []}), true, None), (json!({"environment": {}}), true, None),
            (json!({"permissions": ["unsafe"]}), true, Some("permissions")), (json!({"environment": {"A": "b"}}), true, Some("environment")),
            (json!({"permissions": []}), false, Some("permissions")), (json!({"environment": {}}), false, Some("environment")),
            (json!({"permissions": null, "environment": null, "cwd": "/x"}), false, None)] {
            assert_eq!(widens(&b, creating), want, "{b}");
        }
    }
}
