//! /api/terminal — the Workspace tab's web-terminal panes (AMUX-2885).
//!
//! A PORT of a live contract: the SPA ships an xterm.js terminal per Workspace
//! pane (`_wsTerm*` in app.js) and has 404'd on every keystroke since the
//! python retirement. Contract derived from the SPA's OWN calls — the actual
//! contract, the way graph/speedtest were ported — not the deleted python:
//!
//!   POST   /api/terminal/create            {cols,rows,worker?} -> {id} | {error,reason?}
//!   POST   /api/terminal/{id}/input        {data: base64}      -> {ok}
//!   POST   /api/terminal/{id}/resize       {cols,rows}         -> {ok}
//!   GET    /api/terminal/{id}/output[?wait=N]  -> {alive, data: base64}
//!   DELETE /api/terminal/{id}                                  -> {ok}
//!
//! `output` is a long-poll: with `?wait=N` it blocks up to N seconds for new
//! bytes, then drains and returns them base64. The SPA re-polls immediately
//! (`wait=25`), so this is a chunk-by-chunk stream over plain HTTP. Without
//! `wait` it returns the buffered bytes at once — the reconnect path, so a
//! reloaded pane repaints scrollback.
//!
//! LOCAL SHELL ONLY. The SPA sends `{cols,rows}` and never a `host`, so this
//! spawns `$SHELL`/bash in a PTY on the machine the server runs on. The python
//! had an ssh-to-arbitrary-host branch; it is DELIBERATELY not ported — an
//! ssh-out surface is a real escalation and nothing in the UI asks for it.
//! This is no new capability: the same bearer/ui-token auth guards it, and an
//! agent that can reach this endpoint can already run shell on this box.
//!
//! `GET /api/terminal/{id}/ws[?replay=1]` is the live transport the SPA prefers
//! (2026-12-25, docs/perf/terminal-hillclimb-2026-12-25.md): a WebSocket that
//! carries output down as binary frames the moment the PTY produces it, and
//! keys up as binary frames, with `{"t":"resize","cols","rows"}` text frames for
//! size. The server sends `{"t":"exit"}` when the shell ends and
//! `{"t":"exit","reason":"gone"}` for an id it does not hold (the server
//! restarted). `replay=1` first repaints the last REPLAY_CAP bytes, so a
//! reloaded page reattaches to a shell with its screen. The long-poll above
//! stays as the fallback for a client whose socket cannot open. A socket from
//! another origin is refused: a WebSocket is not covered by CORS.
//!
//! A WORKER'S OWN TERMINAL (2026-12-25, "type into the input via worker as if ur
//! typing into term"). `create` with `{"worker": name}` opens no shell: it runs
//! `tmux attach-session` on that worker, so every key reaches its CLI and the
//! CLI's own `/` menu, pickers and shortcuts answer. Same socket, same frames.
//!   - The worker must be running: 409 `not_running` otherwise.
//!   - The attach program keeps a prefix key for itself; those bytes are doubled
//!     on the way in (`for_worker`), so Ctrl+B and Ctrl+A reach the CLI.
//!   - A viewer sets the worker's width, so it is let go the moment its socket
//!     ends, or after GONE_AFTER of silence from a page that vanished
//!     (`runtime_jobs::pane_size` then restores the width). The worker is never
//!     touched by any of this: only the attach process ends.
//!
//! Undelivered output is held to PENDING_CAP per shell by flow control: when
//! the page reads slower than the program writes, the PTY reader waits, the
//! kernel's PTY buffer fills, and the program's writes block, the way a real
//! terminal pauses a fast producer. Nothing is dropped. Before, a shell
//! printing with no page reading it grew the server's memory without bound
//! until the idle reaper ran an hour later. (6433c4d3f dropped the oldest
//! bytes instead, which lost output whenever the page fell behind.)
//!
//! Every blocking PTY op runs on `spawn_blocking` — portable-pty is sync and
//! the long-poll wait would otherwise stall the async executor (the exact
//! class the sessions single-flight fix was about).

use super::AppState;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxPath, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/create", post(create))
        .route("/{id}/input", post(input))
        .route("/{id}/resize", post(resize))
        .route("/{id}/output", get(output))
        .route("/{id}/ws", get(ws))
        .route("/{id}", delete(kill))
}

/// One live PTY: the master (for writes + resize), the child (for kill), and a
/// buffer a reader thread fills. `alive` flips false on EOF/exit; `buf` +
/// `cv` are the long-poll's wait/notify pair.
struct Session {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    shared: Arc<Shared>,
    last_activity: Instant,
    /// The worker this terminal is attached to; None for a shell.
    worker: Option<String>,
}

struct Shared {
    buf: Mutex<Vec<u8>>,
    /// The last REPLAY_CAP bytes of output, delivered or not: what a
    /// reattaching page repaints.
    replay: Mutex<VecDeque<u8>>,
    cv: Condvar,
    /// Wakes the WebSocket writer (the long-poll waits on `cv`).
    notify: tokio::sync::Notify,
    alive: AtomicBool,
    /// Times the reader waited at PENDING_CAP for a page to catch up.
    paused: AtomicU64,
    /// Open WebSockets: a shell somebody is watching is never idle-reaped.
    viewers: AtomicUsize,
}

/// Undelivered output kept per shell.
const PENDING_CAP: usize = 4 << 20;
/// Recent output a reattaching page repaints.
const REPLAY_CAP: usize = 256 << 10;

/// How often a page watching a worker is pinged, and how long it may be silent.
/// A phone that slept never closes its socket, and it would hold the width.
const PING_EVERY: std::time::Duration = std::time::Duration::from_secs(15);
const GONE_AFTER: std::time::Duration = std::time::Duration::from_secs(45);

/// Append `chunk` to the undelivered output, first waiting while it holds
/// `cap` bytes or more and the shell is alive. Consumers notify `cv` after
/// they drain. Returns false when the lock is poisoned.
fn push_waiting(sh: &Shared, chunk: &[u8], cap: usize) -> bool {
    let Ok(mut b) = sh.buf.lock() else { return false };
    let mut waited = false;
    while b.len() >= cap && sh.alive.load(Ordering::SeqCst) {
        if !waited {
            waited = true;
            if sh.paused.fetch_add(1, Ordering::Relaxed) == 0 {
                tracing::info!(target: "amux::terminal", verdict = "terminal_output_backpressure",
                    cap, measured = true, n_considered = 1,
                    "a terminal's page reads slower than its program writes; the program is paused until the page catches up");
            }
        }
        match sh.cv.wait_timeout(b, std::time::Duration::from_millis(500)) {
            Ok((g, _)) => b = g,
            Err(_) => return false,
        }
    }
    b.extend_from_slice(chunk);
    true
}

/// Append `chunk` to a ring that keeps only the newest `cap` bytes.
fn push_ring(ring: &mut VecDeque<u8>, chunk: &[u8], cap: usize) {
    let chunk = if chunk.len() > cap { &chunk[chunk.len() - cap..] } else { chunk };
    let over = (ring.len() + chunk.len()).saturating_sub(cap);
    ring.drain(..over);
    ring.extend(chunk.iter().copied());
}

fn store() -> &'static Mutex<HashMap<String, Session>> {
    static S: OnceLock<Mutex<HashMap<String, Session>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Monotonic id counter — the id only needs to be unique + unguessable-enough
/// for a same-origin authed API. `pty-<n>` matches the python id shape.
fn next_id() -> String {
    use std::sync::atomic::AtomicU64;
    static N: AtomicU64 = AtomicU64::new(1);
    format!("pty-{}", N.fetch_add(1, Ordering::Relaxed))
}

fn idle_secs() -> u64 {
    std::env::var("AMUX_TERMINAL_IDLE_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3600)
}

/// Kill sessions untouched for longer than the idle window. Called on create
/// so a fleet of abandoned panes (laptop closed mid-session) does not leak
/// shells forever — there is no other lifecycle event a closed tab produces.
fn reap_idle(map: &mut HashMap<String, Session>) {
    let cutoff = idle_secs();
    let dead: Vec<String> = map
        .iter()
        .filter(|(_, s)| s.last_activity.elapsed().as_secs() > cutoff && s.shared.viewers.load(Ordering::SeqCst) == 0)
        .map(|(k, _)| k.clone())
        .collect();
    for id in dead {
        if let Some(mut s) = map.remove(&id) {
            let _ = s.child.kill();
            s.shared.alive.store(false, Ordering::SeqCst);
            tracing::info!(target: "amux::terminal", %id, "reaped idle PTY");
        }
    }
}

#[derive(serde::Deserialize)]
struct CreateBody {
    #[serde(default = "def_cols")]
    cols: u16,
    #[serde(default = "def_rows")]
    rows: u16,
    /// Attach to this worker's terminal instead of opening a shell.
    #[serde(default)]
    worker: Option<String>,
}
fn def_cols() -> u16 {
    100
}
fn def_rows() -> u16 {
    30
}

async fn create(headers: axum::http::HeaderMap, body: Option<Json<CreateBody>>) -> Response {
    let CreateBody { cols, rows, worker } = body.map(|Json(b)| b).unwrap_or(CreateBody {
        cols: def_cols(),
        rows: def_rows(),
        worker: None,
    });
    if let Some(worker) = worker {
        if super::session_verbs::valid_session_name(&worker) && super::worker_exec::is_shell(&worker) {
            if let Some(r) = super::worker_exec::plain_shell_refusal(&headers, "terminal_attach_shell") {
                return r;
            }
        }
        return create_attached(worker, cols, rows).await;
    }
    // No worker named: a new host shell, the one thing this route can open
    // that no worker sandbox contains.
    if let Some(r) = super::worker_exec::plain_shell_refusal(&headers, "terminal_shell") {
        return r;
    }
    let res = tokio::task::spawn_blocking(move || spawn_pty(cols, rows)).await;
    match res {
        Ok(Ok(id)) => (StatusCode::OK, Json(json!({ "id": id }))).into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Open a worker's own terminal for a page.
async fn create_attached(worker: String, cols: u16, rows: u16) -> Response {
    use super::session_verbs as sv;
    let refuse = |code: StatusCode, reason: &str, error: String| {
        tracing::info!(target: "amux::terminal", session = %worker, reason, verdict = "worker_terminal_refused",
            measured = reason != "unmeasured", n_considered = 1, "a worker's terminal was not opened");
        (code, Json(json!({ "error": error, "reason": reason }))).into_response()
    };
    // An exact match in the list of live terminals, so no name is ever a target pattern.
    match sv::chat_terminal_alive(&worker).await {
        Some(true) => {}
        Some(false) => return refuse(StatusCode::CONFLICT, "not_running", format!("{worker} has no running terminal")),
        None => return refuse(StatusCode::SERVICE_UNAVAILABLE, "unmeasured", "the terminal server did not answer; try again".into()),
    }
    // Sized before the attach, so the scrollback it replays is already wrapped to
    // this page. `resize-window` pins the size, and `latest` lets the viewer lead again.
    let (cols, rows) = (cols.max(1), rows.max(1));
    let (ptq, c, r) = (sv::pt(&worker), cols.to_string(), rows.to_string());
    for args in [
        &["resize-window", "-t", &ptq, "-x", &c, "-y", &r][..],
        &["set-option", "-w", "-t", &ptq, "window-size", "latest"][..],
    ] {
        if !sv::tmux(args).await.is_some_and(|o| o.status.success()) {
            tracing::warn!(target: "amux::terminal", session = %worker, command = args[0], verdict = "worker_terminal_presize_failed",
                measured = true, n_considered = 1, "the attach will size the terminal itself");
        }
    }
    let name = worker.clone();
    let opened = tokio::task::spawn_blocking(move || {
        let mut cmd = CommandBuilder::new("tmux");
        let stq = sv::st(&name);
        cmd.args(["attach-session", "-t", &stq]);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // tmux refuses to attach from inside itself.
        cmd.env_remove("TMUX");
        cmd.env_remove("TMUX_PANE");
        open_pty(cols, rows, cmd, Some(name))
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match opened {
        Ok(id) => {
            tracing::info!(target: "amux::terminal", session = %worker, %id, cols, rows, verdict = "worker_terminal_opened",
                measured = true, n_considered = 1, "a page opened a worker's own terminal");
            tokio::spawn(close_when_unwatched(id.clone()));
            Json(json!({ "id": id, "worker": worker })).into_response()
        }
        Err(e) => refuse(StatusCode::INTERNAL_SERVER_ERROR, "attach_failed", e),
    }
}

/// A worker's terminal nobody is watching is closed. A socket's end closes it at
/// once (`run_ws`); this covers a page that never opened one, or that stopped polling.
async fn close_when_unwatched(id: String) {
    loop {
        tokio::time::sleep(PING_EVERY).await;
        let unwatched = match store().lock() {
            Ok(m) => match m.get(&id) {
                Some(s) => s.shared.viewers.load(Ordering::SeqCst) == 0 && s.last_activity.elapsed() > GONE_AFTER,
                None => return,
            },
            Err(_) => return,
        };
        if unwatched {
            close(id, "unwatched").await;
            return;
        }
    }
}

/// End a terminal: the shell, or the attach process (its worker runs on).
async fn close(id: String, why: &'static str) {
    let done = tokio::task::spawn_blocking(move || {
        let taken = store().lock().ok().and_then(|mut m| m.remove(&id));
        if let Some(mut s) = taken {
            let killed = s.child.kill();
            s.shared.alive.store(false, Ordering::SeqCst);
            s.shared.cv.notify_all();
            s.shared.notify.notify_one();
            if let Some(worker) = s.worker {
                tracing::info!(target: "amux::terminal", session = %worker, %id, why, ended = killed.is_ok(),
                    verdict = "worker_terminal_closed", measured = true, n_considered = 1, "a page let go of a worker's terminal");
            }
        }
    })
    .await;
    if let Err(e) = done {
        tracing::warn!(target: "amux::terminal", error = %e, verdict = "terminal_close_failed", "closing a terminal panicked");
    }
}

/// Keys as a worker's CLI should see them. The attach program takes a prefix
/// key for itself (rmux: Ctrl+A and Ctrl+B; tmux: Ctrl+B) and passes it on when
/// it comes twice. In Claude Code those are "start of line" and "run in background".
fn for_worker(bytes: &[u8], prefixes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 2);
    for &b in bytes {
        out.push(b);
        if prefixes.contains(&b) {
            out.push(b);
        }
    }
    out
}

fn attach_prefixes() -> &'static [u8] {
    if crate::rmux::active() { &[1, 2] } else { &[2] }
}

fn spawn_pty(cols: u16, rows: u16) -> Result<String, String> {
    // `$SHELL` on the host, bash as the fallback the python used. Login-ish
    // interactive shell so the pane behaves like a real terminal.
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into());
    let mut cmd = CommandBuilder::new(&shell);
    cmd.env("TERM", "xterm-256color");
    // xterm.js draws 24-bit color; programs only use it when told.
    cmd.env("COLORTERM", "truecolor");
    // `/api/settings/env` is a runtime file update; it intentionally does not
    // mutate Rust's process-global environment. Resolve the current file-backed
    // values for every new terminal so a key the UI just saved is usable from
    // the official shell as well as from a newly launched worker.
    for (key, value) in super::settings::runtime_provider_env(&super::settings::amux_home()) {
        cmd.env(key, value);
    }
    // The amux CLI installs beside this server binary (~/.local/bin on an amux Cloud
    // server), and only a LOGIN shell's ~/.profile puts that on PATH. This shell is not
    // one, so `amux` was "command not found" here, and the dashboard's Connect GitHub,
    // which runs `amux github login` in this terminal, waited forever (sandbox.amux.io,
    // 2026-10-25).
    let cli_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(std::path::Path::to_path_buf));
    if let Some(path) = cli_dir.as_deref().and_then(|d| path_with_cli_dir(&std::env::var("PATH").unwrap_or_default(), d)) {
        cmd.env("PATH", path);
    }
    if let Ok(home) = std::env::var("HOME") {
        cmd.cwd(home);
    }
    open_pty(cols, rows, cmd, None)
}

/// Run `cmd` in a new PTY and keep it under an id.
fn open_pty(cols: u16, rows: u16, cmd: CommandBuilder, worker: Option<String>) -> Result<String, String> {
    let size = PtySize {
        rows: rows.max(1),
        cols: cols.max(1),
        pixel_width: 0,
        pixel_height: 0,
    };
    let pair = native_pty_system()
        .openpty(size)
        .map_err(|e| e.to_string())?;
    let child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
    // Slave handle is not needed after spawn; dropping it lets the child own
    // the tty and makes EOF arrive on the master when the shell exits.
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
    let writer = pair.master.take_writer().map_err(|e| e.to_string())?;
    let shared = Arc::new(Shared {
        buf: Mutex::new(Vec::new()),
        replay: Mutex::new(VecDeque::new()),
        cv: Condvar::new(),
        notify: tokio::sync::Notify::new(),
        alive: AtomicBool::new(true),
        paused: AtomicU64::new(0),
        viewers: AtomicUsize::new(0),
    });
    // Reader thread: drain the PTY into the shared buffer and wake any waiting
    // long-poll. Ends (marking the session dead) on EOF/exit.
    let sh = shared.clone();
    std::thread::spawn(move || {
        let mut tmp = [0u8; 8192];
        loop {
            match reader.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = &tmp[..n];
                    if !push_waiting(&sh, chunk, PENDING_CAP) {
                        break;
                    }
                    if let Ok(mut r) = sh.replay.lock() {
                        push_ring(&mut r, chunk, REPLAY_CAP);
                    }
                    sh.cv.notify_all();
                    sh.notify.notify_one();
                }
                Err(_) => break,
            }
        }
        sh.alive.store(false, Ordering::SeqCst);
        sh.cv.notify_all();
        sh.notify.notify_one();
    });
    let id = next_id();
    let mut map = store().lock().map_err(|_| "store poisoned".to_string())?;
    reap_idle(&mut map);
    map.insert(
        id.clone(),
        Session {
            master: pair.master,
            writer,
            child,
            shared,
            last_activity: Instant::now(),
            worker,
        },
    );
    Ok(id)
}

#[derive(serde::Deserialize)]
struct InputBody {
    #[serde(default)]
    data: String,
}

async fn input(AxPath(id): AxPath<String>, body: Option<Json<InputBody>>) -> Response {
    let data = body.map(|Json(b)| b.data).unwrap_or_default();
    let res = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        let bytes = crate::integrations::email::base64url_decode(&data)
            .or_else(|_| b64_std_decode(&data))
            .map_err(|_| "input data is not valid base64".to_string())?;
        write_pty(&id, &bytes)
    })
    .await;
    match res {
        Ok(Ok(true)) => Json(json!({ "ok": true })).into_response(),
        Ok(Ok(false)) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such terminal" })),
        )
            .into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
struct ResizeBody {
    cols: u16,
    rows: u16,
}

async fn resize(AxPath(id): AxPath<String>, body: Option<Json<ResizeBody>>) -> Response {
    let Some(Json(ResizeBody { cols, rows })) = body else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "cols and rows required" })),
        )
            .into_response();
    };
    let res = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        resize_pty(&id, cols, rows)
    })
    .await;
    match res {
        Ok(Ok(true)) => Json(json!({ "ok": true })).into_response(),
        Ok(Ok(false)) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such terminal" })),
        )
            .into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
struct OutputQ {
    #[serde(default)]
    wait: u64,
}

async fn output(AxPath(id): AxPath<String>, Query(q): Query<OutputQ>) -> Response {
    // Cap the long-poll so a client cannot pin a blocking thread indefinitely;
    // 25s matches the SPA and stays under proxy idle timeouts.
    let wait_ms = q.wait.min(25) * 1000;
    let res = tokio::task::spawn_blocking(move || -> Option<Value> {
        // Grab the shared handle without holding the store lock across the wait
        // (that would serialize every terminal's poll behind one mutex).
        let shared = {
            let mut map = store().lock().ok()?;
            let s = map.get_mut(&id)?;
            s.last_activity = Instant::now();
            s.shared.clone()
        };
        let mut b = shared.buf.lock().ok()?;
        if b.is_empty() && wait_ms > 0 && shared.alive.load(Ordering::SeqCst) {
            let (guard, _timeout) = shared
                .cv
                .wait_timeout_while(b, std::time::Duration::from_millis(wait_ms), |b| {
                    b.is_empty() && shared.alive.load(Ordering::SeqCst)
                })
                .ok()?;
            b = guard;
        }
        let drained: Vec<u8> = std::mem::take(&mut *b);
        // A reader paused at PENDING_CAP may continue.
        shared.cv.notify_all();
        let alive = shared.alive.load(Ordering::SeqCst) || !drained.is_empty();
        Some(json!({
            "alive": alive,
            "data": if drained.is_empty() { String::new() } else { b64_std_encode(&drained) },
        }))
    })
    .await;
    match res {
        Ok(Some(v)) => Json(v).into_response(),
        // No such terminal -> report not-alive so the SPA clears its saved id
        // and creates a fresh pane, rather than erroring the whole tab.
        Ok(None) => Json(json!({ "alive": false, "data": "" })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Write `bytes` to the shell's PTY. Ok(false): no such terminal.
fn write_pty(id: &str, bytes: &[u8]) -> Result<bool, String> {
    let mut map = store().lock().map_err(|_| "store poisoned".to_string())?;
    let Some(s) = map.get_mut(id) else {
        return Ok(false);
    };
    let doubled = s.worker.is_some().then(|| for_worker(bytes, attach_prefixes()));
    s.writer.write_all(doubled.as_deref().unwrap_or(bytes)).map_err(|e| e.to_string())?;
    let _ = s.writer.flush();
    s.last_activity = Instant::now();
    Ok(true)
}

/// Resize the shell's PTY. Ok(false): no such terminal.
fn resize_pty(id: &str, cols: u16, rows: u16) -> Result<bool, String> {
    let mut map = store().lock().map_err(|_| "store poisoned".to_string())?;
    let Some(s) = map.get_mut(id) else {
        return Ok(false);
    };
    s.master
        .resize(PtySize { rows: rows.max(1), cols: cols.max(1), pixel_width: 0, pixel_height: 0 })
        .map_err(|e| e.to_string())?;
    s.last_activity = Instant::now();
    Ok(true)
}

#[derive(serde::Deserialize, Default)]
struct WsQ {
    #[serde(default)]
    replay: Option<String>,
}

#[derive(serde::Deserialize)]
struct WsCtl {
    t: String,
    #[serde(default)]
    cols: u16,
    #[serde(default)]
    rows: u16,
}

async fn ws(
    upgrade: WebSocketUpgrade,
    AxPath(id): AxPath<String>,
    Query(q): Query<WsQ>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    if super::rt::cross_origin(&headers, &uri) {
        let origin = headers.get(axum::http::header::ORIGIN).and_then(|v| v.to_str().ok()).unwrap_or("");
        tracing::warn!(target: "amux::terminal", origin, verdict = "terminal_ws_cross_origin_refused",
            measured = true, n_considered = 1, "terminal socket from another origin refused");
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "cross-origin terminal socket refused" }))).into_response();
    }
    let found = store().lock().ok().and_then(|mut m| {
        m.get_mut(&id).map(|s| {
            s.last_activity = Instant::now();
            (s.shared.clone(), s.worker.is_some())
        })
    });
    let replay = q.replay.is_some_and(|v| v != "0");
    upgrade.on_upgrade(move |socket| async move {
        let of_worker = found.as_ref().is_some_and(|f| f.1);
        run_ws(socket, id.clone(), found.map(|f| f.0), replay, of_worker).await;
        if of_worker {
            close(id, "socket_ended").await;
        }
    })
}

/// Tell the page why the socket ends, then close it. A page that already left
/// cannot be told; that is logged, not an error.
async fn send_exit<S>(sink: &mut S, msg: Value)
where
    S: futures::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    if let Err(e) = sink.send(Message::Text(msg.to_string().into())).await {
        tracing::debug!(target: "amux::terminal", error = %e, verdict = "terminal_ws_peer_gone", "socket closed before the exit notice");
        return;
    }
    if let Err(e) = sink.close().await {
        tracing::debug!(target: "amux::terminal", error = %e, verdict = "terminal_ws_peer_gone", "socket close after the exit notice failed");
    }
}

struct ViewerGuard(Arc<Shared>);
impl Drop for ViewerGuard {
    fn drop(&mut self) {
        self.0.viewers.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn run_ws(socket: WebSocket, id: String, shared: Option<Arc<Shared>>, replay: bool, of_worker: bool) {
    let (mut sink, mut stream) = socket.split();
    let Some(sh) = shared else {
        send_exit(&mut sink, json!({ "t": "exit", "reason": "gone" })).await;
        return;
    };
    sh.viewers.fetch_add(1, Ordering::SeqCst);
    let _guard = ViewerGuard(sh.clone());
    if replay {
        // Pending bytes are also in the replay ring: drop them and send the ring.
        if let Ok(mut b) = sh.buf.lock() {
            b.clear();
        }
        let first: Vec<u8> = sh.replay.lock().map(|r| r.iter().copied().collect()).unwrap_or_default();
        if !first.is_empty() && sink.send(Message::Binary(first.into())).await.is_err() {
            return;
        }
    }
    let wsh = sh.clone();
    let writer = async move {
        let mut beat = tokio::time::interval(PING_EVERY);
        loop {
            // Take everything produced since the last frame: under heavy
            // output one frame carries many PTY reads.
            let chunk = wsh.buf.lock().map(|mut b| std::mem::take(&mut *b)).unwrap_or_default();
            // A reader paused at PENDING_CAP may continue.
            wsh.cv.notify_all();
            if !chunk.is_empty() {
                if sink.send(Message::Binary(chunk.into())).await.is_err() {
                    return;
                }
                continue;
            }
            if !wsh.alive.load(Ordering::SeqCst) {
                send_exit(&mut sink, json!({ "t": "exit" })).await;
                return;
            }
            // notify_one stores a permit, so output that lands between the
            // take above and this await is not missed.
            tokio::select! {
                _ = wsh.notify.notified() => {}
                _ = beat.tick(), if of_worker => {
                    if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                        return;
                    }
                }
            }
        }
    };
    let reader = async move {
        loop {
            // A live page answers every ping, so a worker's viewer is never silent this long.
            let next = if of_worker {
                match tokio::time::timeout(GONE_AFTER, stream.next()).await {
                    Ok(m) => m,
                    Err(_) => {
                        tracing::info!(target: "amux::terminal", %id, verdict = "worker_terminal_page_vanished",
                            measured = true, n_considered = 1, "no answer to pings; letting go of the worker's width");
                        break;
                    }
                }
            } else {
                stream.next().await
            };
            let Some(Ok(msg)) = next else { break };
            match msg {
                Message::Binary(b) => {
                    let id = id.clone();
                    let ok = tokio::task::spawn_blocking(move || write_pty(&id, &b)).await;
                    if !matches!(ok, Ok(Ok(true))) {
                        break;
                    }
                }
                Message::Text(t) => {
                    if let Ok(c) = serde_json::from_str::<WsCtl>(t.as_str()) {
                        if c.t == "resize" && c.cols > 0 && c.rows > 0 {
                            let id = id.clone();
                            let done = tokio::task::spawn_blocking(move || resize_pty(&id, c.cols, c.rows)).await;
                            if !matches!(done, Ok(Ok(true))) {
                                tracing::warn!(target: "amux::terminal", verdict = "terminal_resize_failed",
                                    result = ?done, measured = true, n_considered = 1, "terminal socket resize did not apply");
                            }
                        }
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    };
    tokio::select! {
        _ = writer => {}
        _ = reader => {}
    }
}

async fn kill(AxPath(id): AxPath<String>) -> Response {
    close(id, "asked").await;
    Json(json!({ "ok": true })).into_response()
}

// The SPA base64s with btoa (standard alphabet, padded); the shared email
// helper is URL-safe/no-pad. Accept both on input, emit standard on output so
// atob() on the client is exact.
fn b64_std_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn b64_std_decode(s: &str) -> Result<Vec<u8>, String> {
    // Reuse the URL-safe decoder — it already treats '+'/'/' and '-'/'_' alike
    // and ignores '=' padding, so a standard-alphabet string decodes cleanly.
    crate::integrations::email::base64url_decode(s)
}

/// `path` with `dir` in front when `dir` holds the amux CLI and is not on it yet.
fn path_with_cli_dir(path: &str, dir: &std::path::Path) -> Option<String> {
    if !dir.join("amux").is_file() || path.split(':').any(|p| std::path::Path::new(p) == dir) {
        return None;
    }
    Some(if path.is_empty() { dir.display().to_string() } else { format!("{}:{path}", dir.display()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr(pairs: &[(&'static str, &'static str)]) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, axum::http::HeaderValue::from_static(v));
        }
        h
    }

    /// mixpeek-security 2026-12-27: a worker that leaves X-Amux-Session off
    /// must not get a host shell. On a host with an owner credential, a request
    /// that proves no owner is refused, header or not.
    #[tokio::test]
    async fn a_plain_shell_needs_the_owner_not_a_missing_header() {
        use crate::api::human_proof::{test_override, Mode};
        let _g = test_override::set(Mode::Enforce, true);
        for h in [hdr(&[]), hdr(&[("x-amux-session", "w")]), hdr(&[("x-amux-worker-token", "t")])] {
            let r = create(h.clone(), None).await;
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "no worker field, headers {h:?}");
        }
    }

    #[test]
    fn a_terminal_finds_the_amux_cli_installed_beside_the_server() {
        let bin = tempfile::tempdir().unwrap();
        let d = bin.path();
        assert_eq!(path_with_cli_dir("/usr/bin:/bin", d), None, "no amux CLI there: PATH untouched");
        std::fs::write(d.join("amux"), "#!/bin/sh\n").unwrap();
        assert_eq!(path_with_cli_dir("/usr/bin:/bin", d), Some(format!("{}:/usr/bin:/bin", d.display())));
        let already = format!("/usr/bin:{}", d.display());
        assert_eq!(path_with_cli_dir(&already, d), None, "already on PATH: not added twice");
        assert_eq!(path_with_cli_dir("", d), Some(d.display().to_string()));
    }

    /// A program that writes faster than anyone reads is paused at the cap,
    /// and every byte arrives once the reader drains: nothing is dropped.
    #[test]
    fn a_fast_program_is_paused_at_the_cap_and_loses_nothing() {
        let id = spawn_pty(80, 24).expect("pty");
        let sh = store().lock().unwrap().get(&id).unwrap().shared.clone();
        let total = PENDING_CAP * 2;
        // Echo off first, so the command line itself adds no bytes to the count.
        write_pty(&id, b"stty -echo\r").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(800));
        sh.buf.lock().unwrap().clear();
        write_pty(&id, format!("head -c {total} /dev/zero | tr '\\0' Q; echo; echo FLOW_''DONE\r").as_bytes()).unwrap();
        // Nobody reads for a while: the buffer stops at the cap.
        std::thread::sleep(std::time::Duration::from_secs(3));
        let held = sh.buf.lock().unwrap().len();
        assert!(held <= PENDING_CAP + 8192, "held {held} bytes, cap {PENDING_CAP}");
        assert!(sh.paused.load(Ordering::Relaxed) >= 1, "the reader paused");
        let mut got = 0usize;
        let mut tail = Vec::new();
        let mut done = false;
        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        while Instant::now() < deadline {
            let chunk = std::mem::take(&mut *sh.buf.lock().unwrap());
            sh.cv.notify_all();
            got += chunk.iter().filter(|&&c| c == b'Q').count();
            tail.extend_from_slice(&chunk);
            // Room for the shell's next prompt, which can arrive in the same
            // chunk. With 64 bytes a long prompt pushed the marker out, and the
            // test sat out its 60 s deadline.
            if tail.len() > 4096 {
                tail.drain(..tail.len() - 4096);
            }
            done = String::from_utf8_lossy(&tail).contains("FLOW_DONE");
            if done {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(done, "the program never finished: {got} of {total} bytes, then {:?}", String::from_utf8_lossy(&tail));
        assert_eq!(got, total, "every byte the program wrote arrived");
        if let Some(mut s) = store().lock().unwrap().remove(&id) {
            s.child.kill().ok();
        }
    }

    #[test]
    fn prefix_keys_reach_a_workers_cli() {
        assert_eq!(for_worker(b"/model\r", &[1, 2]), b"/model\r");
        assert_eq!(for_worker(b"\x01a\x02", &[1, 2]), b"\x01\x01a\x02\x02", "rmux keeps Ctrl+A and Ctrl+B");
        assert_eq!(for_worker(b"\x01a\x02", &[2]), b"\x01a\x02\x02", "tmux keeps only Ctrl+B");
    }

    #[test]
    fn the_replay_ring_holds_only_the_newest_bytes() {
        let mut r = VecDeque::new();
        push_ring(&mut r, b"hello ", 8);
        push_ring(&mut r, b"world", 8);
        assert_eq!(r.iter().copied().collect::<Vec<u8>>(), b"lo world");
        push_ring(&mut r, b"0123456789", 8);
        assert_eq!(r.iter().copied().collect::<Vec<u8>>(), b"23456789", "a chunk larger than the ring keeps its tail");
    }

    /// The shipped socket path end to end: a real shell in a PTY, keys up the
    /// socket, its echo back down, a resize the shell sees, and exit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_terminal_socket_carries_keys_output_resize_and_exit() {
        use tokio_tungstenite::tungstenite::Message as M;
        let id = spawn_pty(80, 24).expect("pty");
        let app: Router = Router::new().route("/{id}/ws", get(ws));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut sock, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/{id}/ws")).await.expect("connect");
        sock.send(M::Text(r#"{"t":"resize","cols":91,"rows":17}"#.into())).await.unwrap();
        sock.send(M::Binary(b"stty size; echo AMUX_''WS_OK\r".to_vec())).await.unwrap();
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        while !String::from_utf8_lossy(&seen).contains("AMUX_WS_OK") {
            match tokio::time::timeout_at(deadline, sock.next()).await {
                Ok(Some(Ok(M::Binary(b)))) => seen.extend_from_slice(&b),
                Ok(Some(Ok(_))) => {}
                other => panic!("no echo over the socket: {other:?}; saw {:?}", String::from_utf8_lossy(&seen)),
            }
        }
        assert!(String::from_utf8_lossy(&seen).contains("17 91"), "the shell saw the resize: {:?}", String::from_utf8_lossy(&seen));
        sock.send(M::Binary(b"exit\r".to_vec())).await.unwrap();
        let mut exited = false;
        while let Ok(Some(Ok(m))) = tokio::time::timeout_at(deadline, sock.next()).await {
            if let M::Text(t) = m {
                if t.contains("\"exit\"") {
                    exited = true;
                    break;
                }
            }
        }
        assert!(exited, "the socket says when the shell ends");
        let (mut gone, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/pty-none/ws")).await.expect("connect");
        match tokio::time::timeout_at(deadline, gone.next()).await {
            Ok(Some(Ok(M::Text(t)))) => assert!(t.contains("gone"), "unknown id says gone: {t}"),
            other => panic!("unknown id: {other:?}"),
        }
    }

    #[test]
    fn base64_roundtrip_matches_standard_alphabet() {
        // btoa("hi") == "aGk=" — the exact string the SPA's atob() must reverse.
        assert_eq!(b64_std_encode(b"hi"), "aGk=");
        assert_eq!(b64_std_encode(b"echo"), "ZWNobw==");
        assert_eq!(b64_std_decode("aGk=").unwrap(), b"hi");
    }
}
