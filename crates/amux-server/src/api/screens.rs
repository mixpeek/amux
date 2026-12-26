//! `/api/screens`: see and use a computer from the Screens tab
//! (docs/design/screens.md).
//!
//! A HOST is a computer that can be shown. A Mac is one when its amux app is
//! allowed to share it: the app keeps a control socket open here
//! (`GET /host`) and, for each viewer, dials a second one (`GET /host/session`)
//! that carries that viewer's pictures and input. A Linux server is its own
//! host (crates/amux-screens), so nothing dials.
//!
//! This module joins the two ends and changes nothing on the way. The viewer
//! and the host pace each other, so no picture waits here: the channel between
//! them holds a few messages and a full one holds the host back.
//!
//! OWNER ONLY, every route. A viewer has the whole computer, so a worker, an
//! invited member or a page from another origin is refused.

use super::AppState;
use amux_screens::{hosts, Msg};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{OriginalUri, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

/// Messages waiting between the two ends before the sender is held back.
const DEPTH: usize = 8;
/// A picture of a whole 4K screen is well under this.
const MAX_MESSAGE: usize = 16 << 20;
/// How long a host has to dial back for a viewer.
const DIAL_WAIT: Duration = Duration::from_secs(8);
/// The app pings every 10 s; a host silent for longer has slept or lost its network.
const HOST_SILENCE: Duration = Duration::from_secs(25);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list))
        .route("/view", get(view))
        .route("/host", get(host))
        .route("/host/session", get(host_session))
}

struct Host {
    /// Which connection registered it: a late goodbye from an old one is ignored.
    connection: u64,
    hello: Value,
    to_host: mpsc::Sender<Value>,
    since: i64,
}

#[derive(Default)]
struct Hub {
    next: u64,
    hosts: BTreeMap<String, Host>,
    /// Viewers waiting for their host to dial, by session id.
    waiting: HashMap<String, (String, oneshot::Sender<WebSocket>)>,
    /// Open sessions: id -> (host, started).
    open: BTreeMap<String, (String, Instant)>,
}

fn hub() -> MutexGuard<'static, Hub> {
    static HUB: OnceLock<Mutex<Hub>> = OnceLock::new();
    HUB.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn switched_off() -> bool {
    std::env::var("AMUX_SCREENS").is_ok_and(|v| v == "0")
}

fn err(status: StatusCode, code: &str, error: &str) -> Response {
    (status, Json(json!({ "ok": false, "code": code, "error": error }))).into_response()
}

fn allowed(state: &AppState, headers: &HeaderMap, uri: &Uri, what: &str) -> Result<(), Box<Response>> {
    if super::rt::cross_origin(headers, uri) {
        return Err(Box::new(super::rt::refuse_cross_origin(headers, "/api/screens")));
    }
    super::land_approvals::owner_only(state, headers, uri, "screens_refused", what)?;
    if switched_off() {
        return Err(Box::new(err(StatusCode::FORBIDDEN, "screens_off", "Screens is turned off on this server (AMUX_SCREENS=0)")));
    }
    Ok(())
}

fn hostname() -> String {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        std::process::Command::new("hostname").output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().split('.').next().unwrap_or("").to_string())
            .filter(|s| !s.is_empty()).unwrap_or_else(|| "This server".into())
    }).clone()
}

/// The host as the tab lists it. Only named fields: what an app sends is data.
fn row(id: &str, h: &Host, open: usize) -> Value {
    let s = |k: &str| h.hello[k].as_str().unwrap_or("").chars().take(200).collect::<String>();
    let ok = |k: &str| h.hello[k].as_bool().unwrap_or(false);
    let ready = ok("enabled") && ok("capture");
    json!({ "id": id, "name": s("name"), "os": s("os"), "kind": "app", "version": s("version"), "model": s("model"),
        "enabled": ok("enabled"), "capture": ok("capture"), "control": ok("control"), "locked": ok("locked"),
        "ready": ready, "why": s("why"), "viewers": open, "since": h.since })
}

/// `GET /api/screens`: every computer that can be opened, and what one that
/// cannot is missing.
async fn list(State(state): State<AppState>, OriginalUri(uri): OriginalUri, headers: HeaderMap) -> Response {
    if let Err(r) = allowed(&state, &headers, &uri, "see the computers in Screens") {
        return *r;
    }
    let mut rows = {
        let h = hub();
        let viewers = |id: &str| h.open.values().filter(|(host, _)| host == id).count();
        h.hosts.iter().map(|(id, host)| row(id, host, viewers(id))).collect::<Vec<_>>()
    };
    // Looks through /proc and starts ffmpeg once: never on an async worker.
    let local = tokio::task::spawn_blocking(|| hosts::local(&hostname(), &crate::config::amux_home())).await;
    let (measured, why) = match local {
        Ok(found) => {
            rows.extend(found.into_iter().map(|l| json!({ "id": l.id, "name": l.name, "os": "linux", "kind": l.kind,
                "enabled": true, "capture": l.ready, "control": true, "ready": l.ready, "why": l.why, "viewers": 0 })));
            (true, None)
        }
        Err(e) => (false, Some(format!("this server's own screens could not be read: {e}"))),
    };
    let n = rows.len();
    Json(json!({ "ok": true, "hosts": rows, "server_os": std::env::consts::OS, "server_name": hostname(),
        "measured": measured, "n_considered": n, "why_unmeasured": why })).into_response()
}

/// `GET /api/screens/host`: the amux app says this Mac can be opened, and
/// hears here when somebody wants it.
async fn host(State(state): State<AppState>, OriginalUri(uri): OriginalUri, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    if let Err(r) = allowed(&state, &headers, &uri, "offer a computer to Screens") {
        return *r;
    }
    ws.max_message_size(64 << 10).on_upgrade(register)
}

fn valid_id(id: &str) -> bool {
    (4..=80).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.') && !id.starts_with("server-")
}

/// Lists a computer, or says something new about one already listed.
fn join(id: &str, mine: Option<&(String, u64)>, hello: Value, to_host: &mpsc::Sender<Value>) -> u64 {
    let mut h = hub();
    let connection = match mine {
        Some((same, c)) if same == id => *c,
        _ => {
            h.next += 1;
            tracing::info!(host = %id, measured = true, n_considered = 1, verdict = "screens_host_joined", "[screens] a computer is available");
            h.next
        }
    };
    let since = h.hosts.get(id).filter(|old| old.connection == connection).map(|old| old.since).unwrap_or_else(|| chrono::Utc::now().timestamp());
    h.hosts.insert(id.into(), Host { connection, hello, to_host: to_host.clone(), since });
    connection
}

async fn register(mut socket: WebSocket) {
    let (to_host, mut asks) = mpsc::channel::<Value>(16);
    let mut mine: Option<(String, u64)> = None;
    let why = loop {
        tokio::select! {
            said = tokio::time::timeout(HOST_SILENCE, socket.recv()) => {
                let text = match said {
                    Err(_) => break "silent",
                    Ok(Some(Ok(Message::Text(t)))) => t,
                    Ok(Some(Ok(Message::Close(_)))) | Ok(None) => break "closed",
                    Ok(Some(Err(_))) => break "connection lost",
                    Ok(Some(Ok(_))) => continue,
                };
                let Ok(m) = serde_json::from_str::<Value>(&text) else { continue };
                if m["t"] == "ping" {
                    if socket.send(Message::Text(json!({ "t": "pong" }).to_string().into())).await.is_err() { break "connection lost"; }
                    continue;
                }
                if m["t"] != "hello" { continue }
                let id = m["id"].as_str().unwrap_or("").to_string();
                if !valid_id(&id) { break "a bad id"; }
                let connection = join(&id, mine.as_ref(), m, &to_host);
                mine = Some((id, connection));
            }
            Some(ask) = asks.recv() => {
                if socket.send(Message::Text(ask.to_string().into())).await.is_err() { break "connection lost"; }
            }
        }
    };
    if let Some((id, connection)) = mine {
        let mut h = hub();
        if h.hosts.get(&id).is_some_and(|x| x.connection == connection) {
            h.hosts.remove(&id);
        }
        tracing::info!(host = %id, why, measured = true, n_considered = 1, verdict = "screens_host_left", "[screens] a computer is no longer available");
    }
}

/// `GET /api/screens/host/session?id=`: the app's answer to one viewer.
async fn host_session(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(r) = allowed(&state, &headers, &uri, "answer a Screens viewer") {
        return *r;
    }
    let id = q.get("id").cloned().unwrap_or_default();
    let Some((_, viewer)) = hub().waiting.remove(&id) else {
        return err(StatusCode::NOT_FOUND, "no_viewer", "no viewer is waiting on that session");
    };
    ws.max_message_size(MAX_MESSAGE).on_upgrade(move |socket| async move {
        // A viewer that has just left drops its end; the socket closes with it.
        drop(viewer.send(socket));
    })
}

/// `GET /api/screens/view?host=`: a person opens a computer.
async fn view(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(r) = allowed(&state, &headers, &uri, "see and use a computer through Screens") {
        return *r;
    }
    let host = q.get("host").cloned().unwrap_or_default();
    let from = headers.get("user-agent").and_then(|v| v.to_str().ok()).map(device).unwrap_or("a device").to_string();
    ws.max_message_size(1 << 20).on_upgrade(move |socket| async move {
        let session = ulid::Ulid::new().to_string();
        let started = Instant::now();
        tracing::info!(host = %host, session = %session, from = %from, measured = true, n_considered = 1, verdict = "screens_session_opened", "[screens] a viewer opened a computer");
        let end = run(socket, &host, &session, &from).await;
        hub().open.remove(&session);
        tracing::info!(host = %host, session = %session, from = %from, seconds = started.elapsed().as_secs(), pictures = end.pictures, inputs = end.inputs,
            why = %end.why, measured = true, n_considered = end.pictures, verdict = "screens_session_ended", "[screens] a viewer left");
        if end.pictures > 0 {
            super::browser::record_browser_event(&state, Some("owner"), &host, "screens_session",
                json!({ "seconds": started.elapsed().as_secs(), "inputs": end.inputs, "from": from })).await;
        }
    })
}

/// The viewer's kind of device, for the host's "being viewed from" line.
fn device(agent: &str) -> &'static str {
    match agent {
        a if a.contains("iPhone") => "an iPhone",
        a if a.contains("iPad") => "an iPad",
        a if a.contains("Android") => "an Android device",
        a if a.contains("Mac OS X") => "a Mac",
        a if a.contains("Windows") => "a Windows PC",
        a if a.contains("Linux") => "a Linux computer",
        _ => "a device",
    }
}

#[derive(Default)]
struct End {
    pictures: u64,
    inputs: u64,
    why: String,
}

async fn refuse(mut viewer: WebSocket, code: &str, error: String) -> End {
    let said = json!({ "t": "error", "code": code, "error": error }).to_string();
    // The viewer may have gone already, which changes nothing here.
    drop(viewer.send(Message::Text(said.into())).await);
    drop(viewer.send(Message::Close(None)).await);
    End { why: code.into(), ..End::default() }
}

/// Notes that this viewer waits for `host` to dial, and says how to ask it.
/// Not async: the hub is never held while something is awaited.
fn wait_for(host: &str, session: &str, dialed: oneshot::Sender<WebSocket>) -> Result<mpsc::Sender<Value>, (&'static str, &'static str)> {
    let mut h = hub();
    let x = h.hosts.get(host).ok_or(("host_away", "That computer is not connected to amux right now."))?;
    if x.hello["enabled"] != true {
        return Err(("host_not_ready", "Screens is off on that Mac. Turn it on in the amux app there."));
    }
    if x.hello["capture"] != true {
        return Err(("host_not_ready", "amux may not record that Mac's screen yet. Allow it in the amux app there."));
    }
    let to_host = x.to_host.clone();
    h.waiting.insert(session.into(), (host.into(), dialed));
    Ok(to_host)
}

async fn run(viewer: WebSocket, host: &str, session: &str, from: &str) -> End {
    if host.starts_with("server-") {
        return run_local(viewer, host, session).await;
    }
    let (socket_in, socket_here) = oneshot::channel();
    let ask = match wait_for(host, session, socket_in) {
        Ok(to_host) => to_host,
        Err((code, why)) => return refuse(viewer, code, why.into()).await,
    };
    let asked = ask.try_send(json!({ "t": "open", "session": session, "from": from })).is_ok();
    let dialed = if asked { tokio::time::timeout(DIAL_WAIT, socket_here).await.ok().and_then(Result::ok) } else { None };
    hub().waiting.remove(session);
    let Some(host_socket) = dialed else {
        return refuse(viewer, "host_no_answer", "That computer did not answer. It may be asleep.".into()).await;
    };
    hub().open.insert(session.into(), (host.into(), Instant::now()));
    let (mut to_host, mut from_host) = host_socket.split();
    let (mut to_viewer, mut from_viewer) = viewer.split();
    let (mut pictures, mut inputs) = (0u64, 0u64);
    let down = async {
        while let Some(Ok(m)) = from_host.next().await {
            if matches!(m, Message::Close(_)) { break }
            pictures += matches!(m, Message::Binary(_)) as u64;
            if to_viewer.send(m).await.is_err() { return "viewer closed" }
        }
        drop(to_viewer.close().await);
        "host closed"
    };
    let up = async {
        while let Some(Ok(m)) = from_viewer.next().await {
            if matches!(m, Message::Close(_)) { break }
            inputs += is_input(&m) as u64;
            if to_host.send(m).await.is_err() { return "host closed" }
        }
        drop(to_host.close().await);
        "viewer closed"
    };
    let why = tokio::select! { w = down => w, w = up => w };
    End { pictures, inputs, why: why.into() }
}

/// Counted, never logged: what somebody types is theirs.
fn is_input(m: &Message) -> bool {
    matches!(m, Message::Text(t) if ["{\"t\":\"b\"", "{\"t\":\"k\"", "{\"t\":\"text\"", "{\"t\":\"w\""].iter().any(|p| t.as_str().starts_with(p)))
}

async fn run_local(viewer: WebSocket, host: &str, session: &str) -> End {
    let (id, home) = (host.to_string(), crate::config::amux_home());
    let screen = match tokio::task::spawn_blocking(move || hosts::open(&id, &home)).await {
        Ok(Ok(s)) => s,
        Ok(Err(why)) => return refuse(viewer, "host_not_ready", why).await,
        Err(e) => return refuse(viewer, "host_not_ready", format!("that screen could not be opened: {e}")).await,
    };
    hub().open.insert(session.into(), (host.into(), Instant::now()));
    let (tx, mut from_host) = mpsc::channel::<Msg>(DEPTH);
    let (to_host, rx) = mpsc::channel::<Msg>(256);
    let worker = tokio::task::spawn_blocking(move || amux_screens::session::run(screen, amux_screens::Link { tx, rx }));
    let (mut to_viewer, mut from_viewer) = viewer.split();
    let down = async {
        while let Some(m) = from_host.recv().await {
            let m = match m {
                Msg::Text(t) => Message::Text(t.into()),
                Msg::Bin(b) => Message::Binary(b.into()),
            };
            if to_viewer.send(m).await.is_err() { break }
        }
        drop(to_viewer.close().await);
    };
    let up = async {
        while let Some(Ok(m)) = from_viewer.next().await {
            match m {
                Message::Text(t) => if to_host.send(Msg::Text(t.to_string())).await.is_err() { break },
                Message::Close(_) => break,
                _ => {}
            }
        }
    };
    tokio::select! { _ = down => {}, _ = up => {} }
    drop(to_host);
    drop(from_host);
    match worker.await {
        Ok(s) => End { pictures: s.frames, inputs: s.inputs, why: s.why },
        Err(e) => End { why: format!("the session failed: {e}"), ..End::default() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_cannot_pose_as_the_servers_own_screen() {
        assert!(valid_id("mac-4F1C.dev"));
        for bad in ["server-screen", "a b c d", "", "x\ny-long"] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn a_mac_is_ready_only_when_it_is_shared_and_may_record() {
        let (to_host, _rx) = mpsc::channel(1);
        let h = |hello| row("m", &Host { connection: 1, hello, to_host: to_host.clone(), since: 0 }, 2);
        assert_eq!(h(json!({ "enabled": true, "capture": true, "name": "Desk" }))["ready"], true);
        assert_eq!(h(json!({ "enabled": true, "capture": false }))["ready"], false);
        assert_eq!(h(json!({ "enabled": false, "capture": true }))["ready"], false);
        let r = h(json!({ "name": "x".repeat(900), "secret": "no" }));
        assert_eq!((r["name"].as_str().unwrap().len(), r.get("secret"), r["viewers"].as_i64()), (200, None, Some(2)));
    }

    #[test]
    fn input_is_counted_and_pointer_moves_are_not() {
        let t = |s: &str| Message::Text(s.to_string().into());
        assert!(is_input(&t(r#"{"t":"k","k":"a","d":1}"#)) && is_input(&t(r#"{"t":"b","b":0}"#)));
        assert!(!is_input(&t(r#"{"t":"ack","seq":1}"#)) && !is_input(&t(r#"{"t":"m","x":0}"#)));
    }
}
