//! What a sealed worker may ask this server to do.
//!
//! A worker inside a customer boundary (`customer_isolation.rs`, `enforce`)
//! runs where the rest of the home is not there. The API was the way around
//! that: this server runs outside the boundary, so a worker with nothing but
//! its own token could open a web terminal, move its own folder to the home,
//! or have a file read for it (review before the first customer server,
//! 2026-12-25). Closing those one at a time leaves the next route open, so the
//! rule is the other way round here: a sealed worker may use the routes in
//! [`ALLOW`], and every other one is refused.
//!
//! - The owner adds a route with `AMUX_CAP_ROUTES` on the worker, its group or
//!   globally (`GET /api/board, POST /api/board/*`). `AMUX_CAP_*` is
//!   owner-only, so a worker cannot add its own.
//! - A body may not name a file the worker cannot see: the server would read
//!   it for the worker.
//! - A schedule may only be the worker's own, and so may a held email, whatever it wants to do with it.
//! - What it says after `?` is held to the same rules as a body: no worker but itself, and no file.
//!
//! Untouched: the owner and members (proven people), apps with their own
//! credential, workers outside a boundary, and this server's own in-process
//! calls. A worker that drops its name is refused by `AMUX_LOOPBACK_TRUST` and
//! `AMUX_WORKER_IDENTITY`, which is why `customer_isolation::report` says the
//! boundary does not hold unless both are `enforce`.

use super::customer_isolation as iso;
use super::AppState;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::Path;

pub const ROUTES_KEY: &str = "AMUX_CAP_ROUTES";
const BODY_MAX: usize = 8 << 20;

/// `{me}` is the worker itself, `*` any one part of the path.
const ALLOW: &[(&str, &str)] = &[
    ("GET", "/api/health"),
    ("GET", "/api/boundaries"),
    ("POST", "/api/otel/*"),
    ("POST", "/api/otel/v1/*"),
    // Its own state, and messages to a peer (who it may message is decided there).
    ("GET", "/api/sessions/{me}"),
    ("GET", "/api/sessions/{me}/peek"),
    ("POST", "/api/sessions/{me}/report"),
    ("POST", "/api/sessions/{me}/commit-report"),
    ("POST", "/api/sessions/{me}/owner-ask"),
    ("GET", "/api/workers/{me}/isolation"),
    ("GET", "/api/workers/{me}/capabilities"),
    ("POST", "/api/sessions/*/send"),
    ("POST", "/api/workers/*/send"),
    // Its own schedules (whose they are is checked below).
    ("GET", "/api/schedules"),
    ("POST", "/api/schedules"),
    ("GET", "/api/schedules/*"),
    ("PATCH", "/api/schedules/*"),
    ("DELETE", "/api/schedules/*"),
    ("POST", "/api/schedules/*/run"),
    // Email out is held for a person; reading the mailbox is not here.
    ("POST", "/api/email/send"),
    ("POST", "/api/email/reply"),
    ("GET", "/api/email/approval/*"),
    ("POST", "/api/email/approvals/*/edit"),
    ("POST", "/api/email/approvals/*/withdraw"),
    // An app or a file it offers waits for a person.
    ("GET", "/api/page-links"),
    ("POST", "/api/page-links"),
];

/// Diagnostics and the calendar feed: open to whoever is on the machine, but where workers are sealed held to the same three
/// checks as every other route.
pub(crate) fn signed_in_only_where_sealed(state: &AppState, sealed: bool, open: axum::Router<AppState>) -> axum::Router<AppState> {
    if !sealed {
        return open;
    }
    open.layer(axum::middleware::from_fn(people_for_the_feed))
        .layer(axum::middleware::from_fn_with_state(state.clone(), gate))
        .layer(axum::middleware::from_fn(super::worker_identity::enforce))
        .layer(axum::middleware::from_fn_with_state(state.clone(), super::auth::require_bearer))
}

/// The sign-in lets the calendar feed by for everybody, since a calendar app cannot sign in (auth.rs). Where workers are
/// sealed nothing outside can reach it without the door's sign-in anyway, so what is left asking is on this machine.
async fn people_for_the_feed(req: Request, next: Next) -> Response {
    if feed_refused(req.uri().path(), req.headers()) {
        tracing::warn!(measured = true, n_considered = 1, verdict = "calendar_feed_refused", "the calendar feed was asked for by nobody who is signed in, on a server with sealed workers");
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "sign in to read this calendar", "code": "calendar_feed_signed_in_only" }))).into_response();
    }
    next.run(req).await
}

fn feed_refused(path: &str, headers: &HeaderMap) -> bool {
    path == "/api/calendar.ics" && super::human_proof::proven(headers).is_none() && !super::org::is_verified_local_member(headers)
}

fn matches(pattern: &str, path: &str, me: &str) -> bool {
    let (mut p, mut q) = (pattern.split('/'), path.split('/'));
    loop {
        match (p.next(), q.next()) {
            (None, None) => return true,
            (Some("*"), Some(s)) if !s.is_empty() => {}
            (Some("{me}"), Some(s)) if s == me => {}
            (Some(a), Some(b)) if a == b => {}
            _ => return false,
        }
    }
}

fn listed(method: &Method, path: &str, me: &str, more: &[String]) -> bool {
    // A path that is not the one it seems (`//`, `..`, `%2f`) is never on the list.
    if path.contains("//") || path.contains("/..") || path.contains('%') {
        return false;
    }
    let m = if *method == Method::HEAD { "GET" } else { method.as_str() };
    ALLOW.iter().any(|(am, ap)| *am == m && matches(ap, path, me))
        || more.iter().any(|r| r.split_once(' ').is_some_and(|(am, ap)| am.trim().eq_ignore_ascii_case(m) && matches(ap.trim(), path, me)))
}

/// Whether `v` names a worker other than `me`, in a field that says whose something is, however deep.
fn names_another(v: &Value, me: &str) -> bool {
    match v {
        Value::Array(a) => a.iter().any(|x| names_another(x, me)),
        Value::Object(o) => o.iter().any(|(k, x)| {
            (matches!(k.as_str(), "session" | "worker" | "lane" | "sessions" | "workers" | "target" | "owner_session") && !is_me(x, me)) || names_another(x, me)
        }),
        _ => false,
    }
}

fn is_me(v: &Value, me: &str) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s == me,
        Value::Array(a) => a.iter().all(|x| x.as_str() == Some(me)),
        _ => false,
    }
}

/// Why a query is refused, if it is. `parse_qs` has undone the escapes, as the handler will.
fn query_refused(query: &str, me: &str) -> Option<&'static str> {
    for (k, v) in super::fs::parse_qs(query) {
        if matches!(k.as_str(), "session" | "worker" | "lane" | "sessions" | "workers") && v != me {
            return Some("a request may name only the worker that makes it");
        }
        let t = v.trim_start();
        if matches!(k.as_str(), "path" | "file" | "dir" | "folder") || t.starts_with('/') || t.starts_with('~') || t.starts_with("file:") || v.contains("../") {
            return Some("a request may not name a file after the ?");
        }
    }
    None
}

/// Every worker the request names, in either header.
fn named(headers: &HeaderMap) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for h in ["x-amux-worker", "x-amux-session"] {
        for v in headers.get_all(h) {
            let v = v.to_str().unwrap_or("?").trim().to_string();
            if !v.is_empty() && !out.contains(&v) {
                out.push(v);
            }
        }
    }
    out
}

/// Fields that are words for a person, an agent or the worker's own shell. No handler opens them, and "/api/v2 is live" is a
/// sentence. (A schedule's command runs inside the worker's boundary, where a path is the worker's.)
const WORDS: &[&str] = &["body", "text", "subject", "html", "title", "desc", "description", "message", "command", "prompt"];

/// Every string in a body that is a path on this machine, wherever it is, replaced by what `take` makes of it: this
/// server's own copy. Under a name that says it is a file, any string is one: a relative path is read from this server's
/// folder, not the worker's.
fn take_paths(v: &mut Value, file: bool, take: &mut dyn FnMut(&str) -> Result<String, String>) -> Result<(), String> {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if !t.is_empty() && (file || ((t.starts_with('/') || t.starts_with("~/") || t == "~" || t.starts_with("file:")) && !t.contains('\n') && t.len() < 4096)) {
                let t = t.strip_prefix("file://").unwrap_or(t).to_string();
                *s = take(&t).map_err(|why| format!("{t}: {why}"))?;
            }
        }
        Value::Array(a) => {
            for x in a {
                take_paths(x, file, take)?;
            }
        }
        Value::Object(o) => {
            for (k, x) in o.iter_mut().filter(|(k, x)| !(x.is_string() && WORDS.contains(&k.as_str()))) {
                let named = matches!(k.as_str(), "path" | "script_path" | "file" | "files" | "dir" | "folder" | "attachments") && !x.is_object();
                take_paths(x, named, take)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Whether nothing shows where `c` is: all of Unicode's Default_Ignorable_Code_Point, and the blank braille cell. The whole
/// set, because a list of the ones somebody thought of left out U+2066 (land review, 2026-12-26).
fn unseen(c: char) -> bool {
    matches!(u32::from(c), 0xAD | 0x34F | 0x61C | 0x115F..=0x1160 | 0x17B4..=0x17B5 | 0x180B..=0x180F | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F
        | 0x2800 | 0x3164 | 0xFE00..=0xFE0F | 0xFEFF | 0xFFA0 | 0xFFF0..=0xFFF8 | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A | 0xE0000..=0xE0FFF)
}

/// A message is its words. `!` opens a shell in the agent's terminal and `/` commands the agent itself, neither of
/// which one worker decides for another.
fn message_refused(v: &Value) -> Option<&'static str> {
    if v.as_object().is_none_or(|o| o.keys().any(|k| !["text", "msg_id", "no_board"].contains(&k.as_str()))) {
        return Some("a message carries only its text");
    }
    let t = v.get("text").and_then(Value::as_str).unwrap_or("");
    // The other worker's terminal gets these as keys: an escape ends the paste they arrive in, and what follows is typed.
    if t.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t')) {
        return Some("a message may not hold control characters");
    }
    // Characters nobody sees do not make a command something else.
    let seen = |s: &str| s.trim_start_matches(|c: char| c.is_whitespace() || unseen(c)).chars().next();
    if matches!(seen(t), Some('!' | '/')) || t.lines().any(|l| seen(l) == Some('!')) {
        return Some("a message may not start with ! or /, or have a line that starts with !: those are commands to the agent");
    }
    None
}

fn refuse(lane: &str, method: &Method, path: &str, why: &str) -> Response {
    iso::counters::bump("route_refused");
    tracing::warn!(session = lane, %method, path, why, measured = true, n_considered = 1, verdict = "sealed_route_refused",
        "a worker inside a customer boundary asked for something outside it");
    (StatusCode::FORBIDDEN, Json(json!({
        "ok": false,
        "code": "sealed_route_refused",
        "error": format!("{lane} is inside a customer boundary: {why}"),
        "how_to_fix": format!("the owner can allow a route for this worker, its group or everyone with {ROUTES_KEY} (for example \"{method} {path}\")"),
    }))).into_response()
}

pub async fn gate(State(state): State<AppState>, req: Request, next: Next) -> Response {
    gate_in(&crate::config::amux_home(), &state, req, next).await
}

async fn gate_in(home: &Path, state: &AppState, req: Request, next: Next) -> Response {
    let socket = req.extensions().get::<ConnectInfo<SocketAddr>>().is_some();
    if !socket || iso::mode() != iso::Mode::Enforce || super::human_proof::proven(req.headers()).is_some() {
        return next.run(req).await;
    }
    let lanes = named(req.headers());
    let Some(lane) = lanes.iter().find(|l| iso::boundary_for(home, l).is_some()).cloned() else {
        return next.run(req).await;
    };
    let (method, path) = (req.method().clone(), req.uri().path().to_string());
    if lanes.len() > 1 {
        return refuse(&lane, &method, &path, "a request may name only the worker that makes it");
    }
    if !path.starts_with("/api/") {
        // Pages, published apps and sockets are for people. A worker has the API.
        return if matches!(method, Method::GET | Method::HEAD) && path == "/health" { next.run(req).await } else { refuse(&lane, &method, &path, "this route is not one it may use") };
    }
    let more: Vec<String> = super::capabilities::layers(home, &lane, ROUTES_KEY).iter()
        .flat_map(|l| l.value.split([',', ';', '\n']).map(|s| s.trim().to_string()).collect::<Vec<_>>()).filter(|s| !s.is_empty()).collect();
    if !listed(&method, &path, &lane, &more) {
        return refuse(&lane, &method, &path, "this route is not one it may use");
    }
    if let Some(why) = query_refused(req.uri().query().unwrap_or(""), &lane) {
        return refuse(&lane, &method, &path, why);
    }
    if let Some(id) = path.strip_prefix("/api/email/approvals/").or_else(|| path.strip_prefix("/api/email/approval/")) {
        if super::email::approval_creator(home, id.split('/').next().unwrap_or("")).as_deref() != Some(lane.as_str()) {
            return refuse(&lane, &method, &path, "that held email is not its own");
        }
    }
    let schedules = path == "/api/schedules" || path.starts_with("/api/schedules/");
    if schedules && method == Method::GET && path == "/api/schedules" {
        let own = super::fs::parse_qs(req.uri().query().unwrap_or("")).into_iter().filter(|(k, _)| k == "session" || k == "worker").map(|(_, v)| v).collect::<Vec<_>>();
        if own.is_empty() || own.iter().any(|v| *v != lane) {
            return refuse(&lane, &method, &path, "it may list its own schedules only (?session=<its name>)");
        }
    } else if schedules && path != "/api/schedules" {
        let id = path.split('/').nth(3).unwrap_or("").to_string();
        let whose = state.store.read_async(move |c| Ok(c.query_row("SELECT COALESCE(session,'') FROM schedules WHERE id = ?1", [id], |r| r.get::<_, String>(0)).ok())).await;
        if !matches!(whose, Ok(Some(ref w)) if *w == lane) {
            return refuse(&lane, &method, &path, "that schedule is not its own");
        }
    }
    if matches!(method, Method::GET | Method::HEAD) {
        return next.run(req).await;
    }
    let (mut parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, BODY_MAX).await else {
        return refuse(&lane, &method, &path, "the request is larger than 8 MB");
    };
    if !bytes.is_empty() {
        // Read whatever its Content-Type says: a handler may do the same.
        let Ok(mut v) = serde_json::from_slice::<Value>(&bytes) else {
            return if path.starts_with("/api/otel/") { next.run(Request::from_parts(parts, axum::body::Body::from(bytes))).await }
                else { refuse(&lane, &method, &path, "the request is not JSON") };
        };
        if schedules {
            let target: Vec<&str> = ["session", "worker"].iter().filter_map(|k| v.get(*k)).map(|x| x.as_str().unwrap_or("")).collect();
            if target.iter().any(|t| *t != lane) || (path == "/api/schedules" && target.is_empty()) {
                return refuse(&lane, &method, &path, "a schedule it makes is for itself (\"session\": its name)");
            }
            if names_another(&v, &lane) {
                return refuse(&lane, &method, &path, "a schedule may name no worker but the one that makes it");
            }
            // The scripts this server keeps for schedules are shown to the command that names one. Only this server writes that.
            if v.to_string().contains("schedule-artifacts") {
                return refuse(&lane, &method, &path, "a schedule may not name this server's copy of a script");
            }
        }
        if let Some(why) = path.ends_with("/send").then(|| message_refused(&v)).flatten().filter(|_| !path.starts_with("/api/email/")) {
            return refuse(&lane, &method, &path, why);
        }
        let mut taken = 0usize;
        let copied = take_paths(&mut v, false, &mut |p| {
            if !(p.starts_with('/') || p.starts_with("~/")) {
                return Err("name it by its whole path".into());
            }
            taken += 1;
            iso::take_copy(home, &lane, p).map(|c| c.to_string_lossy().into_owned())
        });
        if let Err(why) = copied {
            return refuse(&lane, &method, &path, &format!("{why}. It can hand over files from its own folders, and no links"));
        }
        if taken > 0 {
            iso::counters::bump("files_copied");
            tracing::info!(session = %lane, %method, path, measured = true, n_considered = taken, verdict = "sealed_files_copied", "what a sealed worker handed over is this server's own copy");
            iso::counters::bump("route_allowed");
            parts.headers.remove(axum::http::header::CONTENT_LENGTH);
            return next.run(Request::from_parts(parts, axum::body::Body::from(v.to_string()))).await;
        }
    }
    iso::counters::bump("route_allowed");
    next.run(Request::from_parts(parts, axum::body::Body::from(bytes))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yes(m: &str, p: &str, more: &[&str]) -> bool {
        listed(&m.parse().unwrap(), p, "desk", &more.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    /// Each of these was a way out, by one call with the worker's own token.
    #[tokio::test]
    async fn where_workers_are_sealed_the_calendar_feed_answers_nobody_who_is_not_signed_in() {
        use tower::ServiceExt;
        let app = axum::Router::new().route("/api/calendar.ics", axum::routing::get(|| async { "events" })).route("/api/debug/x", axum::routing::get(|| async { "x" }))
            .layer(axum::middleware::from_fn(people_for_the_feed));
        let ask = |p: &str| app.clone().oneshot(axum::http::Request::builder().uri(p).body(axum::body::Body::empty()).unwrap());
        assert_eq!(ask("/api/calendar.ics").await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(ask("/api/debug/x").await.unwrap().status(), StatusCode::OK, "the other checks are for the rest");
    }

    #[test]
    fn the_ways_out_are_not_on_the_list() {
        for (m, p) in [
            ("POST", "/api/terminal/create"), ("PATCH", "/api/workers/desk/config"), ("PATCH", "/api/sessions/desk/config"),
            ("PUT", "/api/file"), ("GET", "/api/file"), ("GET", "/api/file/raw"), ("GET", "/api/ls"), ("GET", "/api/fs/list"),
            ("POST", "/api/upload"), ("POST", "/api/workers/desk/sidecars"), ("GET", "/api/sessions/desk/git"),
            ("GET", "/api/sessions/other/peek"), ("GET", "/api/sessions/other"), ("POST", "/api/sessions/other/keys"),
            ("POST", "/api/sessions"), ("PATCH", "/api/scope"), ("POST", "/api/browser/start"), ("GET", "/api/board"),
            ("POST", "/api/page-links/x/approve"), ("POST", "/api/email/approve/x"), ("GET", "/api/email/inbox"),
            ("GET", "/api/sessions/desk/../other/peek"), ("GET", "/api/sessions//peek"), ("GET", "/api/sessions/desk%2f..%2fother/peek"),
        ] {
            assert!(!yes(m, p, &[]), "{m} {p}");
        }
    }

    #[test]
    fn what_a_worker_needs_is_and_the_owner_can_add_to_it() {
        for (m, p) in [
            ("POST", "/api/sessions/desk/report"), ("POST", "/api/sessions/other/send"), ("GET", "/api/sessions/desk/peek"),
            ("POST", "/api/schedules"), ("POST", "/api/email/send"), ("POST", "/api/page-links"), ("POST", "/api/otel/v1/logs"),
        ] {
            assert!(yes(m, p, &[]), "{m} {p}");
        }
        assert!(yes("POST", "/api/board/A-1/claim", &["GET /api/board", "post /api/board/*/claim"]));
        assert!(!yes("GET", "/api/board/A-1/claim", &["POST /api/board/*/claim"]));
    }

    #[test]
    fn a_path_is_found_wherever_a_body_hides_it() {
        let mut v = json!({"to": "a@b.c", "body": "see /etc/hosts for it", "attachments": [{"path": "~/.amux/x"}, "/srv/y", "file:///srv/z", {"path": ".amux/x", "name": "x"}]});
        let mut seen = Vec::new();
        take_paths(&mut v, false, &mut |p| {
            seen.push(p.to_string());
            Ok(format!("copy{}", seen.len()))
        })
        .unwrap();
        assert_eq!(seen, ["~/.amux/x", "/srv/y", "/srv/z", ".amux/x"], "a relative path is this server's, so it is asked about too");
        assert_eq!(v, json!({"to": "a@b.c", "body": "see /etc/hosts for it", "attachments": [{"path": "copy1"}, "copy2", "copy3", {"path": "copy4", "name": "x"}]}), "what is read later is the copy");
        let mut words = json!({"to": "a@b.c", "subject": "/api/v2", "body": "/api/v2 is live", "command": "/usr/bin/true", "steps": [{"text": "~/x"}]});
        let same = words.clone();
        assert_eq!(take_paths(&mut words, false, &mut |p| Err(p.into())), Ok(()));
        assert_eq!(words, same, "words are not files");
        assert!(take_paths(&mut json!({"body": {"path": "/x"}}), false, &mut |_| Err("no".into())).is_err(), "what is inside them can be");
        assert_eq!(take_paths(&mut json!({"path": "/x"}), false, &mut |_| Err("a link is in its path".into())), Err("/x: a link is in its path".into()));
    }

    #[test]
    fn a_message_to_a_peer_is_words_and_never_a_command() {
        assert!(message_refused(&json!({"text": "the notice for 3B is ready", "msg_id": "m", "no_board": true})).is_none());
        assert!(message_refused(&json!({"text": "two files:\n/srv/a\n\tand b, really!"})).is_none());
        for b in [json!({"text": " !cat x"}), json!({"text": "/clear"}), json!({"text": "hi", "from": "owner"}), json!("hi"), json!({"text": "hello\n!cat x"}), json!({"text": "hello\n \u{200b}! cat x"}),
            json!({"text": "\u{feff}/clear"}), json!({"text": "hi\u{1b}[201~\r!cat x"}), json!({"text": "hi\r"}), json!({"text": "\u{3}"}), json!({"text": "hi\u{9b}201~"})] {
            assert!(message_refused(&b).is_some(), "{b}");
        }
        for c in ['\u{ad}', '\u{34f}', '\u{61c}', '\u{3164}', '\u{180e}', '\u{2028}', '\u{2066}', '\u{2069}', '\u{206f}', '\u{2800}', '\u{fe0f}', '\u{ffa0}', '\u{e0021}', '\u{a0}', '\u{3000}'] {
            for t in [format!("{c}!cat x"), format!("{c}{c} /clear"), format!("hello\n{c}!cat x")] {
                assert!(message_refused(&json!({"text": t})).is_some(), "U+{:04X}", u32::from(c));
            }
        }
        for t in ["\u{2192} /srv/a is ready", "\u{1f642}! done", "caf\u{e9} /menu"] {
            assert!(message_refused(&json!({"text": t})).is_none(), "{t}");
        }
    }

    #[test]
    fn a_name_or_a_file_is_found_wherever_a_request_puts_it() {
        for q in ["session=desk", "lines=600", "", "session=desk&count=2", "q=hello+there"] {
            assert_eq!(query_refused(q, "desk"), None, "{q}");
        }
        for q in ["session=other", "worker=other", "session=desk&session=other", "sess%69on=other", "path=x", "x=%2Fetc%2Fpasswd", "x=~/.amux/amux.db", "x=file:///etc/passwd", "x=a/../../b", "x=+/etc/passwd"] {
            assert!(query_refused(q, "desk").is_some(), "{q}");
        }
        assert!(!names_another(&json!({"session": "desk", "steps": [{"worker": "desk", "text": "other"}], "lane": null}), "desk"));
        for b in [json!({"steps": [{"session": "other"}]}), json!({"then": {"worker": "other"}}), json!({"workers": ["desk", "other"]}), json!({"session": {"name": "other"}}), json!({"target": 7})] {
            assert!(names_another(&b, "desk"), "{b}");
        }
    }
}
