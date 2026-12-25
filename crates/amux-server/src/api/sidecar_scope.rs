//! What a sidecar may read (owner, 2026-12-18: "the sidecar may message the same workers its
//! parent worker can message, but it should not gain access to other workers' files, peek view,
//! or internal state. Sidecars should remain strictly scoped for reading to their parent worker's
//! domain").
//!
//! A caller named `<worker>@converse` (Converse's own sidecar) or `<worker>@sc-<id>` (a named one)
//! reads its own worker's sessions, board, messages, logs and files, and nobody else's. Sending is
//! not decided here: `/send`, `/steer` and their receipts pass, and the messaging rules give the
//! sidecar its worker's reach (`session_verbs::peer_input_refusal`).
//!
//! THE LIMIT OF THIS. It covers the amux API. A sidecar's CLI runs as the same macOS user as every
//! worker, so its own file tools are told the rule (sidecars.rs `scope_note`), not held to it.
//!
//! Verdict: sidecar_read_refused.

use super::AppState;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use std::path::{Component, Path, PathBuf};

/// The worker a caller's name is a sidecar of. By its form alone: an id that is not on record is
/// still held to the rule, never let past it.
pub(crate) fn scoped_to(caller: &str) -> Option<&str> {
    let caller = caller.trim();
    caller.strip_suffix(super::chat_worker::CONVERSE_SUFFIX)
        .or_else(|| caller.split_once("@sc-").map(|(w, _)| w))
        .filter(|w| !w.is_empty())
}

#[derive(Debug, PartialEq)]
pub(crate) enum Ruling {
    Allow,
    Refuse(String),
    /// Allowed only when this board card is the worker's.
    Card(String),
}

/// Families whose rows belong to workers: a read names the sidecar's own worker, or is refused.
const PER_WORKER: &[&str] = &["board", "tasks", "issues", "history", "messages", "schedules", "logs", "debug", "conversations",
    "search", "graph", "artifacts", "ledger", "traces", "transcripts", "memory", "memories", "tokens", "audit", "channels", "compliance",
    "decision-digest", "directives", "events", "harness", "interactions", "intent", "log-search", "metrics", "needs-input", "outbound",
    "palette", "peek", "review", "rt", "saved-messages", "sessions-git", "state", "task-history", "trace", "usage", "velocity", "why",
    "worker-worktrees", "worktrees", "chat-delegate", "bridge", "scope", "env"];

/// Ways around every rule above: the whole database, a shell, every pane on the machine, a full export.
const NEVER: &[&str] = &["sql", "terminal", "tmux-sessions", "iterm2", "sync", "move"];

fn clean(p: &str) -> Option<PathBuf> {
    let p = Path::new(p);
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    // Through links, so a link inside the folder cannot lead out of it.
    Some(std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
}

fn inside(path: &str, roots: &[PathBuf]) -> bool {
    clean(path).is_some_and(|p| roots.iter().any(|r| p.starts_with(std::fs::canonicalize(r).unwrap_or_else(|_| r.clone()))))
}

pub(crate) fn judge(method: &Method, path: &str, query: &str, worker: &str, roots: &[PathBuf]) -> Ruling {
    use super::converse_tools::urldecode;
    let segs: Vec<String> = path.split('/').filter(|s| !s.is_empty()).map(urldecode).collect();
    let seg = |i: usize| segs.get(i).map(String::as_str).unwrap_or("");
    if seg(0) != "api" {
        return Ruling::Allow;
    }
    let read = matches!(*method, Method::GET | Method::HEAD);
    let params: Vec<(String, String)> = query.split('&').filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_string(), urldecode(v))).collect();
    let mine = |n: &str| n.split('@').next() == Some(worker);
    let named: Vec<&str> = params.iter().filter(|(k, _)| matches!(k.as_str(), "session" | "worker" | "sessions" | "lane"))
        .flat_map(|(_, v)| v.split(',')).map(str::trim).filter(|v| !v.is_empty()).collect();
    let other = |n: &str| Ruling::Refuse(format!("a sidecar of {worker} reads only {worker}; {n} is another worker. It may message the workers {worker} can"));
    match seg(1) {
        "sessions" | "workers" | "worker" | "converse" => {
            let name = seg(2);
            if name.is_empty() {
                return Ruling::Refuse(format!("a sidecar of {worker} reads only {worker}: use /api/sessions/{worker}"));
            }
            if mine(name) || matches!(seg(3), "send" | "steer") { Ruling::Allow } else { other(name) }
        }
        family if NEVER.contains(&family) => Ruling::Refuse(format!("a sidecar of {worker} reads only {worker}, and /api/{family} reads every worker")),
        "file" | "files" | "fs" | "file-pins" | "ls" | "autocomplete" | "mdai" => {
            let mut paths: Vec<String> = params.iter().filter(|(k, _)| matches!(k.as_str(), "path" | "dir" | "file" | "root" | "cwd")).map(|(_, v)| v.clone()).collect();
            if seg(2) == "raw-path" {
                paths.push(format!("/{}", segs[3..].join("/")));
            }
            if !paths.is_empty() && paths.iter().all(|p| inside(p, roots)) {
                return Ruling::Allow;
            }
            Ruling::Refuse(format!("a sidecar of {worker} uses files only inside {worker}'s folder; name an absolute path there"))
        }
        family if PER_WORKER.contains(&family) => {
            if let Some(n) = named.iter().find(|n| !mine(n)) {
                return other(n);
            }
            let id = seg(2);
            let card = matches!(family, "board" | "tasks" | "issues") && id.rsplit_once('-').is_some_and(|(a, n)| !a.is_empty() && !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
            if card {
                return Ruling::Card(id.to_string());
            }
            if !read || !named.is_empty() || (family == "board" && matches!(id, "statuses" | "contract")) {
                return Ruling::Allow;
            }
            Ruling::Refuse(format!("a sidecar of {worker} reads only {worker}'s rows: add session={worker}"))
        }
        _ => Ruling::Allow,
    }
}

fn roots(worker: &str) -> Vec<PathBuf> {
    let home = crate::config::amux_home();
    let mut out = vec![home.join("uploads"), home.join("tmp").join(worker)];
    let dir = super::session_verbs::parse_env(worker).get_or("CC_DIR", "").trim().to_string();
    // An unset folder is not the whole disk.
    if !dir.is_empty() {
        out.push(super::session_verbs::expanduser(&dir));
    }
    out
}

pub async fn enforce(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let who: Vec<String> = ["x-amux-session", "x-amux-worker"].iter()
        .filter_map(|h| req.headers().get(*h).and_then(|v| v.to_str().ok())).map(|v| v.trim().to_string()).collect();
    let Some((caller, worker)) = who.iter().find_map(|w| scoped_to(w).map(|p| (w.clone(), p.to_string()))) else {
        return next.run(req).await;
    };
    let path = req.uri().path().to_string();
    let why = match judge(req.method(), &path, req.uri().query().unwrap_or(""), &worker, &roots(&worker)) {
        Ruling::Allow => None,
        Ruling::Refuse(why) => Some(why),
        Ruling::Card(id) => {
            let card = id.clone();
            let of = state.store.read_async(move |c| {
                use rusqlite::OptionalExtension;
                Ok(c.query_row("SELECT COALESCE(session,'') FROM issues WHERE id=?1", [card], |r| r.get::<_, String>(0)).optional()?)
            }).await;
            match of {
                Ok(None) => None,   // the handler says it does not exist
                Ok(Some(s)) if s == worker => None,
                Ok(Some(_)) => Some(format!("card {id} is another worker's; a sidecar of {worker} uses only {worker}'s cards")),
                Err(e) => Some(format!("could not check whose card {id} is, so it was not opened: {e}")),
            }
        }
    };
    let Some(why) = why else { return next.run(req).await };
    tracing::warn!(caller = %caller, worker = %worker, method = %req.method(), path = %path, measured = true, n_considered = 1,
        verdict = "sidecar_read_refused", "a sidecar asked for something outside its worker");
    (StatusCode::FORBIDDEN, Json(json!({"ok": false, "code": "sidecar_read_refused", "error": why}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(path: &str, roots: &[PathBuf]) -> Ruling {
        let (p, q) = path.split_once('?').unwrap_or((path, ""));
        judge(&Method::GET, p, q, "w1", roots)
    }

    #[test]
    fn only_a_sidecars_name_is_scoped() {
        assert_eq!(scoped_to("w1@converse"), Some("w1"));
        assert_eq!(scoped_to("w1@sc-a1b2c3"), Some("w1"));
        assert_eq!(scoped_to("w1@sc-nonsense"), Some("w1"), "a made-up id is held to the rule, not let past it");
        for open in ["w1", "w1@chat", "", "@converse"] {
            assert_eq!(scoped_to(open), None, "{open}");
        }
    }

    #[test]
    fn a_sidecar_reads_its_own_worker_and_no_other() {
        for ok in ["/api/sessions/w1/peek?lines=600", "/api/sessions/w1", "/api/sessions/w1@sc-a1b2c3/peek", "/api/workers/w1/log",
            "/api/board?session=w1", "/api/history?session=w1&limit=5", "/api/board/statuses", "/api/crm/contacts", "/health"] {
            assert_eq!(get(ok, &[]), Ruling::Allow, "{ok}");
        }
        for no in ["/api/sessions/w2/peek", "/api/workers/w2", "/api/sessions/w2@chat/chat", "/api/sessions/w%32/peek", "/api/sessions", "/api/workers",
            "/api/converse/w2/context", "/api/converse/search?q=x", "/api/board", "/api/board?all=1", "/api/board?session=w2", "/api/board?session=w1,w2",
            "/api/history?session=w2", "/api/history/MSG-1", "/api/debug/logs", "/api/conversations/search?q=x",
            "/api/sql/rows", "/api/tmux-sessions", "/api/move/export", "/api/ls?path=/etc", "/api/velocity/w2", "/api/state/summary"] {
            assert!(matches!(get(no, &[]), Ruling::Refuse(_)), "{no}");
        }
        assert_eq!(get("/api/board/AF-12", &[]), Ruling::Card("AF-12".into()), "whose card it is decides");
        assert_eq!(judge(&Method::PATCH, "/api/board/AF-12", "", "w1", &[]), Ruling::Card("AF-12".into()), "and for a change too");
    }

    #[test]
    fn sending_to_another_worker_is_left_to_the_messaging_rules() {
        for path in ["/api/sessions/w2/send", "/api/workers/w2/send", "/api/sessions/w2/steer"] {
            assert_eq!(judge(&Method::POST, path, "", "w1", &[]), Ruling::Allow, "{path}");
        }
        for path in ["/api/sessions/w2/keys", "/api/sql", "/api/terminal/create"] {
            assert!(matches!(judge(&Method::POST, path, "", "w1", &[]), Ruling::Refuse(_)), "{path}");
        }
    }

    #[test]
    fn files_stay_inside_the_workers_folder_through_links_and_dots() {
        let d = tempfile::tempdir().unwrap();
        let (mine, theirs) = (d.path().join("mine"), d.path().join("mine-too"));
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::write(theirs.join("secret"), "x").unwrap();
        std::fs::write(mine.join("a.md"), "x").unwrap();
        std::os::unix::fs::symlink(theirs.join("secret"), mine.join("link")).unwrap();
        let roots = [mine.clone()];
        let at = |p: &Path| get(&format!("/api/file/raw?path={}", p.display()), &roots);
        assert_eq!(at(&mine.join("a.md")), Ruling::Allow);
        assert_eq!(get(&format!("/api/file/raw-path{}", mine.join("a.md").display()), &roots), Ruling::Allow);
        for p in [theirs.join("secret"), mine.join("link"), mine.join("../mine-too/secret")] {
            assert!(matches!(at(&p), Ruling::Refuse(_)), "{p:?}");
        }
        assert!(matches!(get("/api/fs/list", &roots), Ruling::Refuse(_)), "no path named");
        assert!(matches!(get("/api/fs/list?path=notes", &roots), Ruling::Refuse(_)), "a relative path has no folder to check");
    }
}
