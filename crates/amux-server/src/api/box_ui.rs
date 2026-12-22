//! A box's own amux, opened inside the Boxes tab (owner, 2026-12-14: "open it as an amux
//! ui ... in the amux box tab contents. So I can open and see the full box with the full
//! amux ui", and "make sure its the most secure connection possible too").
//!
//! A box is provisioned like an amux Cloud standalone server, privately: no public IP,
//! Caddy with `tls internal`, the door (cloud/desktop/door.py) in front of amux, inbound only
//! IAP to port 22. The way in is the box's SSH:
//!
//! 1. `POST /api/boxes/{id}/ui` (the owner only, the same gate as every box action) starts an
//!    SSH local forward, `127.0.0.1:<ephemeral>` on this machine to the box's
//!    `127.0.0.1:<remote port>` (Caddy, `AMUX_BOX_UI_REMOTE_PORT`, default 443), over the
//!    box's own transport: `gcloud compute ssh --tunnel-through-iap` with the record's
//!    project, zone and account (gcloud's own known-hosts handling stays on), or `ssh` for a
//!    Tailscale box. A supervisor restarts a tunnel that drops and closes it when the box
//!    ends, after Back plus [`RELEASE_GRACE`] with no use, or after `AMUX_BOX_UI_IDLE_MIN`
//!    (15) minutes unused.
//! 2. This server signs in at the box's door as its owner, with the password provisioning
//!    left in `<AMUX_BOX_DIR>/secrets/<id>.login` (`{"email": ..., "password": ...}`, mode 0600;
//!    anything looser is refused). The door's session cookies stay in this process and ride
//!    on every request upstream; the browser never holds them or the password.
//! 3. The box's UI is served at `/` on a port of its own (app_ports.rs, the apps' range and
//!    certificate), so its SPA, SSE and terminal WebSockets work unmodified, from this Mac
//!    and from a phone, through this server's TLS. That origin opens only with a one-time
//!    token from step 1, traded for an HttpOnly session cookie for that box alone
//!    (apps_origin.rs's handoff). Anything else is refused.
//!
//! The upstream hop is HTTPS to Caddy's internal certificate, which is not checked: the hop
//! is this machine's loopback into an SSH channel whose host key gcloud (or ssh) checks, and
//! that is what authenticates the box.
//!
//! A box record may carry `ui_tunnel`, a shell command that makes `127.0.0.1:{port}` reach
//! the box's UI, for a transport this module does not know, and `ui_remote_port`; the e2e
//! suite uses the first. The record is the owner's file and already carries the goal check,
//! a shell command `amux box` runs.
//!
//! Verdicts: `box_ui_opened`, `box_ui_reused`, `box_ui_failed`, `box_ui_closed`,
//! `box_ui_tunnel_exited`, `box_ui_released`, `box_ui_refused`, `box_ui_door_signed_in`,
//! `box_ui_door_failed`, `box_ui_door_session_lost`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{Path as AxPath, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;

use super::static_files::{app_ports, app_relay, apps_origin};
use super::AppState;

/// The box's port the forward reaches, on the box's loopback: Caddy, with the door in front
/// of amux. The record's `ui_remote_port`, else `AMUX_BOX_UI_REMOTE_PORT`, else 443.
pub(crate) fn remote_port(rec: &Value) -> u16 {
    rec["ui_remote_port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0)
        .or_else(|| crate::api::settings::effective_env(&crate::config::amux_home(), "AMUX_BOX_UI_REMOTE_PORT")
            .and_then(|v| v.trim().parse::<u16>().ok()).filter(|p| *p > 0))
        .unwrap_or(443)
}
/// How long the first open waits for the tunnel and the box's amux to answer.
const READY_WAIT: Duration = Duration::from_secs(40);
/// After Back, how long the tunnel stays for another window still using it.
const RELEASE_GRACE: Duration = Duration::from_secs(120);
/// Restarts of a tunnel that was up and dropped, before it is left failed.
const MAX_RESTARTS: u32 = 3;
const STDERR_TAIL: usize = 1500;

#[derive(Clone, Debug, PartialEq)]
enum Phase {
    Starting,
    Up(&'static str),
    Failed(String),
}

struct Tunnel {
    /// The SSH forward's local port (it changes when the tunnel restarts).
    port: u16,
    phase: Phase,
    /// Something accepted a TCP connection on `port`: the forward is up, the far end may not be.
    tcp_ok: bool,
    last_used: Instant,
    released_at: Option<Instant>,
    ws_open: usize,
    stderr: String,
    /// The box door's session cookies (`name=value; ...`), held here, never sent to a browser.
    door: Option<String>,
    remote_port: u16,
    restarts: u32,
    /// The supervisor's own copy wakes it; this one lets the tests close a tunnel.
    #[cfg_attr(not(test), allow(dead_code))]
    stop: Arc<Notify>,
    /// Why `stop` was notified.
    stop_why: &'static str,
}

static TUNNELS: Mutex<Option<HashMap<String, Tunnel>>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut HashMap<String, Tunnel>) -> T) -> T {
    let mut g = TUNNELS.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(HashMap::new))
}

fn idle_limit() -> Duration {
    let home = crate::config::amux_home();
    let min = crate::api::settings::effective_env(&home, "AMUX_BOX_UI_IDLE_MIN").and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(15);
    Duration::from_secs(min.max(1) * 60)
}

/// The session key on the box's origin; never the same string as an app id.
fn session_key(id: &str) -> String {
    format!("boxui_{id}")
}

/// The command that makes `127.0.0.1:<port>` on this machine reach the box's amux.
pub(crate) fn tunnel_argv(rec: &Value, port: u16) -> Result<Vec<String>, String> {
    let forward = format!("127.0.0.1:{port}:127.0.0.1:{}", remote_port(rec));
    if let Some(cmd) = rec["ui_tunnel"].as_str().filter(|c| !c.trim().is_empty()) {
        return Ok(vec!["/bin/sh".into(), "-c".into(), cmd.replace("{port}", &port.to_string())]);
    }
    let id = rec["id"].as_str().unwrap_or("");
    let ssh_opts = ["-N", "-o", "ExitOnForwardFailure=yes", "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3", "-o", "BatchMode=yes"];
    if rec["transport"].as_str() == Some("tailscale") {
        let mut v: Vec<String> = vec!["ssh".into()];
        v.extend(ssh_opts.iter().map(|s| s.to_string()));
        v.extend(["-L".into(), forward, id.to_string()]);
        return Ok(v);
    }
    let project = rec["project"].as_str().filter(|s| !s.is_empty()).ok_or("the box record names no project")?;
    let zone = rec["zone"].as_str().filter(|s| !s.is_empty()).ok_or("the box record names no zone")?;
    let mut v: Vec<String> = vec!["gcloud".into(), "--quiet".into(), format!("--project={project}")];
    if let Some(a) = rec["account"].as_str().filter(|s| !s.is_empty()) {
        v.push(format!("--account={a}"));
    }
    v.extend(["compute".into(), "ssh".into(), id.to_string(), format!("--zone={zone}"), "--tunnel-through-iap".into(), "--".into()]);
    v.extend(ssh_opts.iter().map(|s| s.to_string()));
    v.extend(["-L".into(), forward]);
    Ok(v)
}

fn read_record(id: &str) -> Option<Value> {
    let dir = super::boxes::box_dir(&crate::config::amux_home());
    std::fs::read_to_string(dir.join(format!("{id}.json"))).ok().and_then(|s| serde_json::from_str(&s).ok())
}

fn is_live(rec: &Value) -> bool {
    matches!(rec["state"].as_str(), Some("running") | Some("creating"))
}

/// A free port on this machine's loopback, for the SSH forward to bind. Never 0.0.0.0.
fn free_loopback_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn insecure_client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            // The box's own self-signed certificate, reached through an SSH channel whose
            // host key is checked; see the module doc.
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, measured = true, n_considered = 1, verdict = "box_ui_client_fallback",
                    "the box UI's HTTP client could not be built; a plain client is used and box requests will say why they fail");
                reqwest::Client::new()
            })
    })
}

/// Whether the forward accepts, and which scheme the far end answers HTTP on.
async fn probe(port: u16) -> (bool, Option<&'static str>) {
    let tcp = tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(("127.0.0.1", port))).await.is_ok_and(|r| r.is_ok());
    if !tcp {
        return (false, None);
    }
    for scheme in ["https", "http"] {
        let r = insecure_client().get(format!("{scheme}://127.0.0.1:{port}/")).timeout(Duration::from_secs(5)).send().await;
        if r.is_ok() {
            return (true, Some(scheme));
        }
    }
    (true, None)
}

fn log_closed(id: &str, why: &str, port: u16) {
    tracing::info!(id, why, port, measured = true, n_considered = 1, verdict = "box_ui_closed", "a box's UI tunnel was closed");
}

#[cfg(unix)]
fn term_group(child: &tokio::process::Child) {
    if let Some(pid) = child.id() {
        // The group: gcloud runs ssh as a child, and killing gcloud alone leaves the forward up.
        unsafe { libc::kill(-(pid as i32), libc::SIGTERM) };
    }
}
#[cfg(not(unix))]
fn term_group(_: &tokio::process::Child) {}

/// Keep box `id`'s tunnel up until the box ends, it goes unused, or it fails for good.
async fn supervise(id: String, rec: Value, stop: Arc<Notify>) {
    loop {
        let port = match free_loopback_port() {
            Ok(p) => p,
            Err(e) => return fail(&id, format!("no free loopback port: {e}")),
        };
        let argv = match tunnel_argv(&rec, port) {
            Ok(a) => a,
            Err(e) => return fail(&id, e),
        };
        with(|m| {
            if let Some(t) = m.get_mut(&id) {
                t.port = port;
                t.phase = Phase::Starting;
                t.tcp_ok = false;
            }
        });
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        cmd.env_remove("AMUX_SESSION").env_remove("AMUX_WORKER").env_remove("AMUX_WORKER_TOKEN");
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return fail(&id, format!("{} did not start: {e}", argv[0])),
        };
        let reader = child.stderr.take().map(|mut err| {
            let id2 = id.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let chunk = String::from_utf8_lossy(&buf[..n]).to_string();
                    with(|m| {
                        if let Some(t) = m.get_mut(&id2) {
                            t.stderr.push_str(&chunk);
                            if t.stderr.len() > STDERR_TAIL {
                                let mut cut = t.stderr.len() - STDERR_TAIL;
                                while !t.stderr.is_char_boundary(cut) {
                                    cut += 1;
                                }
                                t.stderr.drain(..cut);
                            }
                        }
                    });
                }
            })
        });
        let mut was_up = false;
        let mut tick = tokio::time::interval(Duration::from_millis(400));
        let mut last_check = Instant::now();
        let exit = loop {
            tokio::select! {
                status = child.wait() => break status,
                _ = stop.notified() => {
                    term_group(&child);
                    if tokio::time::timeout(Duration::from_secs(3), child.wait()).await.is_err() {
                        if let Err(e) = child.kill().await {
                            tracing::warn!(id = %id, error = %e, measured = true, n_considered = 1, verdict = "box_ui_tunnel_kill_failed",
                                "a box UI tunnel did not exit on stop and could not be killed");
                        }
                    }
                    let why = with(|m| m.remove(&id).map(|t| t.stop_why)).unwrap_or("stopped");
                    app_ports::close_box_port(&id);
                    log_closed(&id, why, port);
                    return;
                }
                _ = tick.tick() => {
                    if !was_up {
                        let (tcp, scheme) = probe(port).await;
                        with(|m| if let Some(t) = m.get_mut(&id) { t.tcp_ok = tcp; if let Some(s) = scheme { t.phase = Phase::Up(s); } });
                        if let Some(s) = scheme {
                            was_up = true;
                            tick = tokio::time::interval(Duration::from_secs(15));
                            tracing::info!(id = %id, port, scheme = s, measured = true, n_considered = 1, verdict = "box_ui_opened",
                                "a box's UI tunnel is up and its amux answers");
                        }
                    }
                    if last_check.elapsed() >= Duration::from_secs(15) {
                        last_check = Instant::now();
                        if let Some(why) = close_reason(&id) {
                            with(|m| if let Some(t) = m.get_mut(&id) { t.stop_why = why; });
                            stop.notify_one();
                        }
                    }
                }
            }
        };
        if let Some(r) = reader {
            // The last of stderr is the reason; let the reader finish it.
            if tokio::time::timeout(Duration::from_secs(2), r).await.is_err() {
                tracing::debug!(id = %id, verdict = "box_ui_stderr_reader_slow", "the tunnel's stderr reader did not finish in 2 s");
            }
        }
        let code = exit.as_ref().ok().and_then(|s| s.code());
        let tail = with(|m| m.get(&id).map(|t| t.stderr.trim().to_string())).unwrap_or_default();
        let restarts = with(|m| m.get(&id).map(|t| t.restarts)).unwrap_or(0);
        tracing::warn!(id = %id, port, exit = ?code, was_up, restarts, stderr = %tail, measured = true, n_considered = 1,
            verdict = "box_ui_tunnel_exited", "a box's UI tunnel exited");
        let box_live = read_record(&id).is_some_and(|r| is_live(&r));
        if was_up && box_live && restarts < MAX_RESTARTS {
            with(|m| if let Some(t) = m.get_mut(&id) { t.restarts += 1; t.stderr.clear(); });
            tokio::time::sleep(Duration::from_secs(1 << restarts)).await;
            continue;
        }
        let why = if was_up && !box_live { "the box is no longer running".to_string() } else { format!("the tunnel exited ({}){}", code.map(|c| format!("exit {c}")).unwrap_or("signal".into()), if tail.is_empty() { String::new() } else { format!(": {tail}") }) };
        app_ports::close_box_port(&id);
        return fail(&id, why);
    }
}

fn fail(id: &str, why: String) {
    tracing::warn!(id, why = %why, measured = true, n_considered = 1, verdict = "box_ui_failed", "a box's UI tunnel failed");
    with(|m| {
        if let Some(t) = m.get_mut(id) {
            t.phase = Phase::Failed(why);
        }
    });
}

/// Why box `id`'s tunnel should close now, if it should.
fn close_reason(id: &str) -> Option<&'static str> {
    if !read_record(id).is_some_and(|r| is_live(&r)) {
        return Some("box_ended");
    }
    let idle = idle_limit();
    with(|m| {
        let t = m.get(id)?;
        if t.ws_open > 0 {
            return None;
        }
        let quiet = t.last_used.elapsed();
        if t.released_at.is_some_and(|r| r.elapsed() >= RELEASE_GRACE) && quiet >= RELEASE_GRACE {
            return Some("released");
        }
        (quiet >= idle).then_some("idle")
    })
}

/// Start box `id`'s tunnel unless one is running; true when this call started it.
fn ensure(id: &str, rec: &Value) -> bool {
    let start = with(|m| {
        let fresh = !matches!(m.get(id), Some(t) if !matches!(t.phase, Phase::Failed(_)));
        if fresh {
            let stop = Arc::new(Notify::new());
            m.insert(id.to_string(), Tunnel {
                port: 0, phase: Phase::Starting, tcp_ok: false, last_used: Instant::now(), released_at: None, ws_open: 0,
                stderr: String::new(), door: None, remote_port: remote_port(rec), restarts: 0, stop: stop.clone(), stop_why: "stopped",
            });
            Some(stop)
        } else {
            if let Some(t) = m.get_mut(id) {
                t.last_used = Instant::now();
                t.released_at = None;
            }
            None
        }
    });
    match start {
        Some(stop) => {
            tokio::spawn(supervise(id.to_string(), rec.clone(), stop));
            true
        }
        None => false,
    }
}

/// Where provisioning leaves the box door's owner sign-in, on this machine.
pub(crate) fn secret_path(id: &str) -> std::path::PathBuf {
    // The file `amux box up` writes (scripts/amux-box.py login_path): 0600 in a 0700 secrets dir,
    // outside the `box-*.json` records every box reader globs.
    super::boxes::box_dir(&crate::config::amux_home()).join("secrets").join(format!("{id}.login"))
}

/// The owner's door sign-in for box `id`: None when there is no file, Err when it is unusable.
/// The password is never logged or returned to a caller outside this module.
fn read_owner_secret(id: &str) -> Result<Option<(String, String)>, String> {
    read_secret_file(id, &secret_path(id))
}

fn read_secret_file(id: &str, path: &std::path::Path) -> Result<Option<(String, String)>, String> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} could not be read: {e}", path.display())),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            tracing::warn!(id, mode = format!("{mode:o}"), measured = true, n_considered = 1, verdict = "box_ui_secret_too_open",
                "a box's owner sign-in file is readable by others; refused");
            return Err(format!("{} is readable by other users (mode {mode:o}); chmod 600 it", path.display()));
        }
    }
    let v: Value = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok())
        .ok_or_else(|| format!("{} is not JSON with user and password", path.display()))?;
    let user = v["email"].as_str().or_else(|| v["user"].as_str());
    match (user, v["password"].as_str()) {
        (Some(u), Some(p)) if !u.is_empty() && !p.is_empty() => Ok(Some((u.to_string(), p.to_string()))),
        _ => Err(format!("{} names no user and password", path.display())),
    }
}

/// Whether a response is the door asking for a sign-in.
fn door_wants_signin(r: &Response) -> bool {
    let loc = r.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()).unwrap_or("");
    r.status() == StatusCode::UNAUTHORIZED || (r.status().is_redirection() && (loc.starts_with("/_door/login") || loc.starts_with("/_door/refresh")))
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The door's own words on a refused sign-in (`<div class="err">...</div>`).
fn door_error(page: &str) -> String {
    page.split_once("<div class=\"err\">").and_then(|(_, r)| r.split_once("</div>")).map(|(e, _)| e.trim().to_string())
        .unwrap_or_else(|| "no reason given".into())
}

/// Sign in at the door through the tunnel; the session cookies as one `Cookie` value.
async fn door_login(scheme: &str, port: u16, user: &str, password: &str) -> Result<String, String> {
    let client = if scheme == "https" { insecure_client() } else { app_relay_client() };
    let r = client.post(format!("{scheme}://127.0.0.1:{port}/_door/login"))
        .header(header::HOST, format!("localhost:{port}"))
        .form(&[("username", user), ("password", password), ("next", "/")])
        .timeout(Duration::from_secs(20))
        .send().await
        .map_err(|e| format!("the box's door did not answer: {e}"))?;
    let status = r.status().as_u16();
    let jar: Vec<String> = r.headers().get_all(header::SET_COOKIE).iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|c| c.split(';').next())
        .map(str::trim)
        .filter(|kv| kv.split_once('=').is_some_and(|(k, v)| k.starts_with("amux_door") && !v.is_empty()))
        .map(str::to_string)
        .collect();
    if jar.iter().any(|kv| kv.starts_with("amux_door=")) {
        return Ok(jar.join("; "));
    }
    let body = r.text().await.unwrap_or_default();
    Err(format!("the box's door refused the owner sign-in (HTTP {status}): {}", door_error(&body)))
}

/// Make sure this server holds a door session for box `id`, signing in when it has none.
/// A box with no door (its UI answers without asking for a sign-in) needs none.
async fn ensure_door(id: &str) -> Result<(), String> {
    let Some((port, scheme, has)) = with(|m| m.get(id).and_then(|t| match t.phase { Phase::Up(s) => Some((t.port, s, t.door.is_some())), _ => None })) else {
        return Err("the tunnel to the box is not up".into());
    };
    if has {
        return Ok(());
    }
    let secret = read_owner_secret(id);
    let fail = |text: String| {
        tracing::warn!(id, error = %text, measured = true, n_considered = 1, verdict = "box_ui_door_failed", "could not sign in to a box's door");
        Err(text)
    };
    match secret {
        Err(e) => fail(e),
        Ok(Some((user, password))) => match door_login(scheme, port, &user, &password).await {
            Ok(jar) => {
                with(|m| if let Some(t) = m.get_mut(id) { t.door = Some(jar); });
                tracing::info!(id, port, measured = true, n_considered = 1, verdict = "box_ui_door_signed_in",
                    "signed in to a box's door as its owner; the session stays on this server");
                Ok(())
            }
            Err(e) => fail(e),
        },
        Ok(None) => {
            let client = if scheme == "https" { insecure_client() } else { app_relay_client() };
            let asks = match client.get(format!("{scheme}://127.0.0.1:{port}/")).header(header::HOST, format!("localhost:{port}"))
                .header(header::ACCEPT, "text/html").timeout(Duration::from_secs(10)).send().await {
                Ok(r) => {
                    let loc = r.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                    r.status().as_u16() == 401 || loc.contains("/_door/")
                }
                Err(e) => return fail(format!("the box's UI did not answer: {e}")),
            };
            if asks {
                return fail(format!("the box's door asks for a sign-in and this Mac has no owner password for it ({} is missing)",
                    secret_path(id).display()));
            }
            Ok(())
        }
    }
}

/// What the dashboard is told when the tunnel did not come up.
fn failure_text(phase: &Phase, tcp_ok: bool, stderr: &str, remote: u16) -> (&'static str, String) {
    match phase {
        Phase::Failed(why) => ("tunnel_failed", format!("The tunnel to the box failed: {why}")),
        _ if tcp_ok => ("not_amux", format!("The tunnel is up, but nothing answers on the box's 127.0.0.1:{remote}. \
            The box is not serving amux there; it may not be provisioned as an amux host.")),
        _ => ("tunnel_timeout", format!("The tunnel did not come up in {} s.{}", READY_WAIT.as_secs(),
            if stderr.trim().is_empty() { String::new() } else { format!(" {}", stderr.trim()) })),
    }
}

fn refuse(code: StatusCode, why: &'static str, error: &str) -> Response {
    tracing::warn!(why, error, measured = true, n_considered = 1, verdict = "box_ui_refused", "a box UI request was refused");
    (code, Json(json!({"ok": false, "error": error, "why": why}))).into_response()
}

/// `POST /api/boxes/{id}/ui`: open (or reuse) the box's tunnel and answer with a one-time
/// URL to its amux on an origin of its own.
pub(crate) async fn open(State(state): State<AppState>, headers: HeaderMap, uri: Uri, AxPath(id): AxPath<String>) -> Response {
    if let Err(r) = super::boxes::owner_gate(&state, &headers, &uri, "open a box's amux").and_then(|_| super::boxes::known_box(&id)) {
        return *r;
    }
    let Some(rec) = read_record(&id) else { return refuse(StatusCode::NOT_FOUND, "no_record", "no such box") };
    if !is_live(&rec) {
        return refuse(StatusCode::CONFLICT, "box_not_running", "the box is not running");
    }
    let base = match apps_origin::apps_url(&headers, &uri) {
        Ok(b) => b,
        Err(why) => return refuse(StatusCode::SERVICE_UNAVAILABLE, "no_apps_origin", &format!("this server has no apps origin: {why}")),
    };
    let started = ensure(&id, &rec);
    let deadline = Instant::now() + READY_WAIT;
    let (phase, tcp_ok, stderr, remote) = loop {
        let snap = with(|m| m.get(&id).map(|t| (t.phase.clone(), t.tcp_ok, t.stderr.clone(), t.remote_port)));
        let Some(snap) = snap else { break (Phase::Failed("the tunnel closed".into()), false, String::new(), remote_port(&rec)) };
        if matches!(snap.0, Phase::Up(_) | Phase::Failed(_)) || Instant::now() >= deadline {
            break snap;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    // 424, not 502: the dashboard's request layer retries a 5xx as transient, and a tunnel
    // or door that failed is an answer to show, not a blip to retry.
    if !matches!(phase, Phase::Up(_)) {
        let (why, text) = failure_text(&phase, tcp_ok, &stderr, remote);
        tracing::warn!(id = %id, why, measured = true, n_considered = 1, verdict = "box_ui_failed", "a box's amux could not be opened");
        return (StatusCode::FAILED_DEPENDENCY, Json(json!({"ok": false, "why": why, "error": text, "verdict": "box_ui_failed"}))).into_response();
    }
    if let Err(text) = ensure_door(&id).await {
        return (StatusCode::FAILED_DEPENDENCY, Json(json!({"ok": false, "why": "door_signin", "error": text, "verdict": "box_ui_failed"}))).into_response();
    }
    let port = match app_ports::port_for_box(&id) {
        Ok(p) => p,
        Err(e) => return refuse(StatusCode::SERVICE_UNAVAILABLE, "no_port", &e),
    };
    let Some(token) = apps_origin::issue_token(&session_key(&id)) else {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, "no_randomness", "no secure randomness available");
    };
    let verdict = if started { "box_ui_opened" } else { "box_ui_reused" };
    if !started {
        tracing::info!(id = %id, port, measured = true, n_considered = 1, verdict, "a box's UI tunnel was reused");
    }
    Json(json!({"ok": true, "url": format!("{}/?amux_t={token}", app_ports::on_port(&base, port)), "verdict": verdict, "port": port})).into_response()
}

/// `POST /api/boxes/{id}/ui/release`: Back was pressed. The tunnel closes once nothing has
/// used it for [`RELEASE_GRACE`].
pub(crate) async fn release(State(state): State<AppState>, headers: HeaderMap, uri: Uri, AxPath(id): AxPath<String>) -> Response {
    if let Err(r) = super::boxes::owner_gate(&state, &headers, &uri, "release a box's amux") {
        return *r;
    }
    let found = with(|m| m.get_mut(&id).map(|t| t.released_at = Some(Instant::now())).is_some());
    tracing::info!(id = %id, found, measured = true, n_considered = 1, verdict = "box_ui_released",
        "Back was pressed on a box's amux; its tunnel closes when unused");
    Json(json!({"ok": true, "open": found, "grace_s": RELEASE_GRACE.as_secs()})).into_response()
}

/// The tunnel's port and scheme, marking it used.
fn touch(id: &str) -> Option<(u16, &'static str)> {
    with(|m| {
        let t = m.get_mut(id)?;
        let Phase::Up(s) = t.phase else { return None };
        t.last_used = Instant::now();
        Some((t.port, s))
    })
}

fn page(status: StatusCode, title: &str, body: &str, why: &'static str, id: &str) -> Response {
    tracing::info!(id, why, measured = true, n_considered = 1, verdict = "box_ui_refused", "a box's origin refused a request");
    app_relay::page(status, title, body)
}

/// THE BOX COOKIE IS BOUND TO ITS PORT (mixpeek-security, sweep unit 56).
/// Every port on this host is the same site, so a page on another port (an
/// app, a /pub/ page) had the browser send a `SameSite=Lax` cookie with its
/// requests to a box. `__Host-` keeps the cookie to this exact origin's
/// scheme and host with no Domain; the Origin check below refuses a
/// WebSocket or a write that another origin started.
fn cookie_name(key: &str) -> String {
    format!("__Host-amux_app_{key}")
}

/// A GET or HEAD that is not a WebSocket upgrade passes. Anything else needs
/// an Origin header that is exactly this box's origin (box ports are TLS).
fn own_origin_or_safe(method: &axum::http::Method, headers: &axum::http::HeaderMap) -> bool {
    let safe = (*method == axum::http::Method::GET || *method == axum::http::Method::HEAD) && !app_ports::is_upgrade(headers);
    if safe {
        return true;
    }
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()).unwrap_or("");
    !host.is_empty() && origin == format!("https://{host}")
}

/// Every request on a box's own port (app_ports.rs): the owner's session for this box, then
/// the box's amux through the tunnel.
pub(crate) async fn serve(id: &str, req: Request) -> Response {
    let uri = req.uri().clone();
    let method = req.method().clone();
    let headers = req.headers().clone();
    let key = session_key(id);
    let (tail, token) = apps_origin::split_token(uri.path(), uri.query());
    let from_tab = "<p>Open this box from the Boxes tab in amux. It opens only for the signed-in owner.</p>";
    if let Some(t) = token {
        if !apps_origin::take_token(&t, &key) {
            return page(StatusCode::FORBIDDEN, "This link was used already",
                "<p>A box link from the Boxes tab works once, for a minute. Open the box from the Boxes tab again.</p>", "token_spent", id);
        }
        let Some(session) = apps_origin::new_session(&key) else { return StatusCode::INTERNAL_SERVER_ERROR.into_response() };
        tracing::info!(id, measured = true, n_considered = 1, verdict = "box_ui_session_started", "a box's amux was opened from the Boxes tab");
        let mut r = (StatusCode::SEE_OTHER, [(header::LOCATION, tail.clone())]).into_response();
        let cookie = format!("{}={session}; Path=/; Max-Age=43200; HttpOnly; Secure; SameSite=Lax", cookie_name(&key));
        if let Ok(v) = HeaderValue::from_str(&cookie) {
            r.headers_mut().insert(header::SET_COOKIE, v);
        }
        r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return r;
    }
    if !apps_origin::has_session_named(&cookie_name(&key), &key, &headers) {
        return page(StatusCode::FORBIDDEN, "Open this box from the Boxes tab", from_tab, "no_session", id);
    }
    if !own_origin_or_safe(&method, &headers) {
        return page(StatusCode::FORBIDDEN, "Open this box from the Boxes tab",
            "<p>Another page tried to act on this box. Only the box's own page can.</p>", "cross_origin", id);
    }
    let Some((port, scheme)) = touch(id) else {
        return page(StatusCode::BAD_GATEWAY, "The tunnel to this box is closed",
            "<p>It closes when the box ends or after it goes unused. Open the box again from the Boxes tab.</p>", "tunnel_closed", id);
    };
    if let Err(text) = ensure_door(id).await {
        return page(StatusCode::BAD_GATEWAY, "Could not sign in to the box", &format!("<p>{}</p>", html_escape(&text)), "door_signin", id);
    }
    let door = with(|m| m.get(id).and_then(|t| t.door.clone()));
    if app_ports::is_upgrade(&headers) {
        return relay_ws(id, scheme, port, &tail, req, door.as_deref()).await;
    }
    let body = req.into_body();
    let client = if scheme == "https" { insecure_client() } else { app_relay_client() };
    let r = app_relay::relay_via(client, scheme, "127.0.0.1", port, "", &tail, method, &headers, body, None, door.as_deref()).await;
    if door.is_some() && door_wants_signin(&r) {
        // The door's session lapsed (or its secret rotated): the next request signs in again.
        with(|m| if let Some(t) = m.get_mut(id) { t.door = None; });
        tracing::warn!(id, status = r.status().as_u16(), measured = true, n_considered = 1, verdict = "box_ui_door_session_lost",
            "a box's door asked for a sign-in again; the next request signs in");
    }
    apps_origin::frameable_by_dashboard(r, &headers, &uri, &key)
}

fn app_relay_client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(5)).build()
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, measured = true, n_considered = 1, verdict = "box_ui_client_fallback",
                "the box app relay's HTTP client could not be built; a plain client is used");
            reqwest::Client::new()
        }))
}

/// Accepts the box's certificate: the hop is loopback into a host-key-checked SSH channel.
#[derive(Debug)]
struct BoxCert;
impl rustls::client::danger::ServerCertVerifier for BoxCert {
    fn verify_server_cert(&self, _: &rustls::pki_types::CertificateDer<'_>, _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>, _: &[u8], _: rustls::pki_types::UnixTime)
        -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, m: &[u8], c: &rustls::pki_types::CertificateDer<'_>, d: &rustls::DigitallySignedStruct)
        -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &crate::tls::crypto_provider().signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, m: &[u8], c: &rustls::pki_types::CertificateDer<'_>, d: &rustls::DigitallySignedStruct)
        -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &crate::tls::crypto_provider().signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        crate::tls::crypto_provider().signature_verification_algorithms.supported_schemes()
    }
}

/// Counts an open WebSocket against the idle close while it lives.
struct WsGuard(String);
impl Drop for WsGuard {
    fn drop(&mut self) {
        with(|m| {
            if let Some(t) = m.get_mut(&self.0) {
                t.ws_open = t.ws_open.saturating_sub(1);
                t.last_used = Instant::now();
            }
        });
    }
}

/// A WebSocket (the box's terminals) relayed through the tunnel, TLS to the box's amux.
async fn relay_ws(id: &str, scheme: &str, port: u16, tail: &str, req: Request, door: Option<&str>) -> Response {
    use axum::extract::{ws::WebSocketUpgrade, FromRequestParts};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let (mut parts, _) = req.into_parts();
    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws,
        Err(e) => return e.into_response(),
    };
    let ws_scheme = if scheme == "https" { "wss" } else { "ws" };
    let Ok(mut up_req) = format!("{ws_scheme}://127.0.0.1:{port}{tail}").into_client_request() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let h = up_req.headers_mut();
    for k in [header::SEC_WEBSOCKET_PROTOCOL, header::USER_AGENT, header::ORIGIN] {
        if let Some(v) = parts.headers.get(&k) {
            h.insert(k, v.clone());
        }
    }
    let cookie = [app_relay::strip_amux_cookies(&parts.headers), door.map(str::to_string)].into_iter().flatten().collect::<Vec<_>>().join("; ");
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        if !cookie.is_empty() {
            h.insert(header::COOKIE, v);
        }
    }
    h.insert(header::HOST, HeaderValue::from_str(&format!("localhost:{port}")).unwrap_or(HeaderValue::from_static("localhost")));
    let fail = |error: String| {
        tracing::warn!(id, port, %error, measured = true, n_considered = 1, verdict = "box_ui_ws_failed", "a box's WebSocket could not reach its amux");
        (StatusCode::BAD_GATEWAY, "The box did not accept the WebSocket.\n").into_response()
    };
    let tcp = match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
        Ok(t) => t,
        Err(e) => return fail(e.to_string()),
    };
    let guard = {
        with(|m| if let Some(t) = m.get_mut(id) { t.ws_open += 1; });
        WsGuard(id.to_string())
    };
    if scheme == "https" {
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(crate::tls::crypto_provider()))
            .with_safe_default_protocol_versions()
            .map(|b| b.dangerous().with_custom_certificate_verifier(Arc::new(BoxCert)).with_no_client_auth());
        let cfg = match cfg {
            Ok(c) => c,
            Err(e) => return fail(e.to_string()),
        };
        let name = match rustls::pki_types::ServerName::try_from("localhost") {
            Ok(n) => n,
            Err(e) => return fail(e.to_string()),
        };
        let tls = match tokio_rustls::TlsConnector::from(Arc::new(cfg)).connect(name, tcp).await {
            Ok(t) => t,
            Err(e) => return fail(e.to_string()),
        };
        match tokio_tungstenite::client_async(up_req, tls).await {
            Ok((up, resp)) => upgrade(ws, up, resp, guard),
            Err(e) => fail(e.to_string()),
        }
    } else {
        match tokio_tungstenite::client_async(up_req, tcp).await {
            Ok((up, resp)) => upgrade(ws, up, resp, guard),
            Err(e) => fail(e.to_string()),
        }
    }
}

fn upgrade<S>(ws: axum::extract::ws::WebSocketUpgrade, up: tokio_tungstenite::WebSocketStream<S>,
    resp: tokio_tungstenite::tungstenite::handshake::client::Response, guard: WsGuard) -> Response
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let chosen = resp.headers().get(header::SEC_WEBSOCKET_PROTOCOL).and_then(|v| v.to_str().ok()).map(str::to_string);
    let ws = match chosen {
        Some(p) => ws.protocols([p]),
        None => ws,
    };
    ws.max_message_size(64 << 20).on_upgrade(move |client| async move {
        app_ports::pump(client, up).await;
        drop(guard);
    })
}

/// Close every tunnel (tests).
#[cfg(test)]
fn stop(id: &str, why: &'static str) {
    with(|m| {
        if let Some(t) = m.get_mut(id) {
            t.stop_why = why;
            t.stop.notify_one();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(extra: Value) -> Value {
        let mut r = json!({"id": "box-t-aaaaaa", "project": "p1", "zone": "us-east1-b", "state": "running", "transport": "iap"});
        if let (Some(o), Some(e)) = (r.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                o.insert(k.clone(), v.clone());
            }
        }
        r
    }

    #[test]
    fn the_iap_forward_binds_loopback_only_and_keeps_host_key_checking() {
        let a = tunnel_argv(&rec(json!({"account": "ops@x.iam"})), 40123).unwrap();
        let joined = a.join(" ");
        assert_eq!(a[0], "gcloud");
        assert!(joined.contains("--project=p1") && joined.contains("--account=ops@x.iam") && joined.contains("--zone=us-east1-b"));
        assert!(joined.contains("compute ssh box-t-aaaaaa") && joined.contains("--tunnel-through-iap"));
        assert!(joined.contains("-L 127.0.0.1:40123:127.0.0.1:443"), "the door's Caddy by default: {joined}");
        let p = tunnel_argv(&rec(json!({"ui_remote_port": 8443})), 5).unwrap().join(" ");
        assert!(p.ends_with("-L 127.0.0.1:5:127.0.0.1:8443"), "{p}");
        assert!(!joined.contains("0.0.0.0"), "the forward never binds every interface");
        assert!(!joined.to_ascii_lowercase().contains("stricthostkeychecking"), "host key checking is gcloud's, never turned off");
        assert!(joined.contains("ExitOnForwardFailure=yes"));
        let ts = tunnel_argv(&rec(json!({"transport": "tailscale"})), 9).unwrap();
        assert_eq!(ts[0], "ssh");
        assert!(ts.join(" ").ends_with("-L 127.0.0.1:9:127.0.0.1:443 box-t-aaaaaa"));
        let own = tunnel_argv(&rec(json!({"ui_tunnel": "fwd {port}"})), 7).unwrap();
        assert_eq!(own, vec!["/bin/sh", "-c", "fwd 7"]);
        assert!(tunnel_argv(&json!({"id": "box-x", "transport": "iap"}), 1).is_err(), "no project: no command");
    }

    #[test]
    fn the_owner_password_file_must_be_private_and_complete() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("box-t.login");
        assert_eq!(read_secret_file("box-t", &p).unwrap(), None, "no file: no door sign-in");
        std::fs::write(&p, r#"{"user":"owner@x.com","password":"pw-not-printed"}"#).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let e = read_secret_file("box-t", &p).unwrap_err();
        assert!(e.contains("chmod 600") && !e.contains("pw-not-printed"), "{e}");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_secret_file("box-t", &p).unwrap(), Some(("owner@x.com".into(), "pw-not-printed".into())));
        std::fs::write(&p, r#"{"email":"box@x.com","password":"pw-not-printed"}"#).unwrap();
        assert_eq!(read_secret_file("box-t", &p).unwrap(), Some(("box@x.com".into(), "pw-not-printed".into())),
            "the file amux box up writes names the owner by email");
        std::fs::write(&p, r#"{"user":"owner@x.com"}"#).unwrap();
        assert!(read_secret_file("box-t", &p).unwrap_err().contains("no user and password"));
    }

    /// A one-request-per-connection stub of the door's /_door/login.
    async fn door_stub(ok: bool) -> (u16, tokio::task::JoinHandle<String>) {
        use tokio::io::AsyncWriteExt;
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = s.read(&mut buf).await.unwrap();
            let got = String::from_utf8_lossy(&buf[..n]).to_string();
            let resp = if ok {
                "HTTP/1.1 303 See Other\r\nLocation: /\r\nSet-Cookie: amux_door_device=dev; Path=/; HttpOnly\r\n\
                 Set-Cookie: amux_door=sess; Path=/; HttpOnly\r\nSet-Cookie: amux_door_vm=1; Path=/\r\nSet-Cookie: other=x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else {
                let b = "<form><div class=\"err\">Wrong username or password.</div></form>";
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len())
            };
            s.write_all(resp.as_bytes()).await.unwrap();
            got
        });
        (port, h)
    }

    #[tokio::test]
    async fn the_door_session_is_kept_here_and_a_refusal_says_why() {
        let (port, h) = door_stub(true).await;
        let jar = door_login("http", port, "owner@x.com", "s3cret pw").await.unwrap();
        assert_eq!(jar, "amux_door_device=dev; amux_door=sess; amux_door_vm=1", "only the door's cookies are kept");
        let req = h.await.unwrap();
        assert!(req.starts_with("POST /_door/login "), "{req}");
        assert!(req.contains("username=owner%40x.com") && req.contains("password=s3cret+pw"), "the form the door reads: {req}");
        let (port, _h) = door_stub(false).await;
        let e = door_login("http", port, "owner@x.com", "bad").await.unwrap_err();
        assert!(e.contains("Wrong username or password.") && !e.contains("bad"), "{e}");
    }

    #[test]
    fn a_door_redirect_to_its_login_means_the_session_lapsed() {
        let r = |st: u16, loc: &str| {
            let mut r = Response::new(axum::body::Body::empty());
            *r.status_mut() = StatusCode::from_u16(st).unwrap();
            if !loc.is_empty() {
                r.headers_mut().insert(header::LOCATION, HeaderValue::from_str(loc).unwrap());
            }
            r
        };
        assert!(door_wants_signin(&r(302, "/_door/login?next=%2F")));
        assert!(door_wants_signin(&r(401, "")));
        assert!(!door_wants_signin(&r(302, "/w/x")));
        assert!(!door_wants_signin(&r(200, "")));
    }

    #[test]
    fn a_failure_reads_as_its_cause() {
        assert_eq!(failure_text(&Phase::Failed("exit 255: IAP refused".into()), false, "", 443).0, "tunnel_failed");
        let (why, text) = failure_text(&Phase::Starting, true, "", 443);
        assert_eq!(why, "not_amux");
        assert!(text.contains("provisioned as an amux host"));
        let (why, text) = failure_text(&Phase::Starting, false, "connecting...\n", 443);
        assert_eq!(why, "tunnel_timeout");
        assert!(text.contains("connecting..."));
    }

    fn req(path: &str, cookie: Option<&str>) -> Request {
        let mut b = axum::http::Request::builder().uri(path).header(header::HOST, "localhost:8826");
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, c);
        }
        b.body(axum::body::Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn the_box_origin_refuses_anyone_without_the_owners_handoff() {
        let id = "box-t-refuse";
        // No session, a planted cookie, a guessed token: all refused, nothing relayed.
        assert_eq!(serve(id, req("/", None)).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(serve(id, req("/api/sessions", Some("__Host-amux_app_boxui_box-t-refuse=planted"))).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(serve(id, req("/?amux_t=guess", None)).await.status(), StatusCode::FORBIDDEN);
        // A token issued for another box opens nothing here.
        let other = apps_origin::issue_token(&session_key("box-t-other")).unwrap();
        assert_eq!(serve(id, req(&format!("/?amux_t={other}"), None)).await.status(), StatusCode::FORBIDDEN);
        // The owner's handoff works once and sets a session cookie for this box only.
        let t = apps_origin::issue_token(&session_key(id)).unwrap();
        let r = serve(id, req(&format!("/?amux_t={t}"), None)).await;
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        let set = r.headers().get(header::SET_COOKIE).unwrap().to_str().unwrap().to_string();
        assert!(set.starts_with("__Host-amux_app_boxui_box-t-refuse=") && set.contains("HttpOnly") && set.contains("Secure")
            && set.contains("Path=/;") && !set.contains("Domain"), "{set}");
        assert_eq!(serve(id, req(&format!("/?amux_t={t}"), None)).await.status(), StatusCode::FORBIDDEN, "a token works once");
        let cookie = set.split(';').next().unwrap().to_string();
        // With the session but no tunnel: a readable page, never a relay.
        assert_eq!(serve(id, req("/", Some(&cookie))).await.status(), StatusCode::BAD_GATEWAY);
        // The old cookie name opens nothing.
        let old = cookie.replace("__Host-", "");
        assert_eq!(serve(id, req("/", Some(&old))).await.status(), StatusCode::FORBIDDEN);
        // A write or a WebSocket started by another origin on this host is refused
        // before anything is relayed; this box's own origin goes on to the tunnel.
        let with = |method: &str, origin: Option<&str>, upgrade: bool| {
            let mut b = axum::http::Request::builder().method(method).uri("/api/x").header(header::HOST, "localhost:8826").header(header::COOKIE, cookie.as_str());
            if let Some(o) = origin { b = b.header(header::ORIGIN, o); }
            if upgrade { b = b.header(header::CONNECTION, "Upgrade").header(header::UPGRADE, "websocket"); }
            b.body(axum::body::Body::empty()).unwrap()
        };
        for (m, o, up) in [("POST", Some("https://localhost:8830"), false), ("POST", None, false), ("PUT", Some("http://localhost:8826"), false),
                           ("GET", Some("https://localhost:8830"), true), ("GET", None, true)] {
            assert_eq!(serve(id, with(m, o, up)).await.status(), StatusCode::FORBIDDEN, "{m} {o:?} upgrade={up}");
        }
        assert_eq!(serve(id, with("POST", Some("https://localhost:8826"), false)).await.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(serve(id, with("GET", Some("https://localhost:8830"), false)).await.status(), StatusCode::BAD_GATEWAY, "a plain GET is not refused");
        // The session is this box's alone.
        let moved = cookie.replace("box-t-refuse", "box-t-other");
        assert_eq!(serve("box-t-other", req("/", Some(&moved))).await.status(), StatusCode::FORBIDDEN);
    }

    async fn wait_for(id: &str, f: impl Fn(&Phase) -> bool) -> Phase {
        let mut phase = Phase::Starting;
        for _ in 0..300 {
            match with(|m| m.get(id).map(|t| t.phase.clone())) {
                Some(p) if f(&p) => return p,
                Some(p) => phase = p,
                None => return Phase::Failed("removed".into()),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        phase
    }

    #[tokio::test]
    async fn a_tunnel_comes_up_relays_for_the_owner_and_closes_on_stop() {
        // The injected tunnel command is itself the far end: a plain HTTP server on the
        // forward's port, standing in for the box's amux behind the SSH forward.
        let id = "box-t-lifecycle";
        let r = rec(json!({"id": id, "ui_tunnel": "exec python3 -m http.server {port} --bind 127.0.0.1"}));
        assert!(ensure(id, &r), "the first open starts a tunnel");
        assert!(!ensure(id, &r), "a second open reuses it");
        let phase = wait_for(id, |p| matches!(p, Phase::Up(_) | Phase::Failed(_))).await;
        assert_eq!(phase, Phase::Up("http"), "a plain-HTTP far end is found after HTTPS fails");
        let (port, scheme) = touch(id).expect("an up tunnel is usable");
        assert_eq!(scheme, "http");
        assert!(port > 0);
        // The owner's session relays a page through the tunnel.
        let t = apps_origin::issue_token(&session_key(id)).unwrap();
        let open = serve(id, req(&format!("/?amux_t={t}"), None)).await;
        let cookie = open.headers().get(header::SET_COOKIE).unwrap().to_str().unwrap().split(';').next().unwrap().to_string();
        let page = serve(id, req("/", Some(&cookie))).await;
        assert_eq!(page.status(), StatusCode::OK, "the far end's directory listing came through");
        let fa = page.headers().get_all(header::CONTENT_SECURITY_POLICY).iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join(" ");
        assert!(fa.contains("frame-ancestors") && !fa.contains("'none'"), "only the dashboard may frame it: {fa}");
        stop(id, "test");
        let gone = wait_for(id, |_| false).await;
        assert_eq!(gone, Phase::Failed("removed".into()), "stop removes the tunnel");
        assert!(touch(id).is_none());
        // The forward's process is gone with it.
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err(), "the forward's port still answers after close");
    }

    #[tokio::test]
    async fn a_tunnel_command_that_dies_reports_its_stderr() {
        let id = "box-t-dies";
        let r = rec(json!({"id": id, "ui_tunnel": "echo 'ERROR: (gcloud.compute.start-iap-tunnel) refused' >&2; exit 255"}));
        assert!(ensure(id, &r));
        let phase = wait_for(id, |p| matches!(p, Phase::Failed(_))).await;
        let Phase::Failed(why) = phase else { panic!("never failed: {phase:?}") };
        assert!(why.contains("exit 255") && why.contains("start-iap-tunnel) refused"), "{why}");
        // A failed tunnel is started fresh by the next open.
        assert!(ensure(id, &r));
        stop(id, "test");
    }
}

// Independent security tests (amux sec-56), written from the findings and the
// pre-fix code only. Append to crates/amux-server/src/api/box_ui.rs.
#[cfg(test)]
mod indep_sec56 {
    use super::*;

    const HOST: &str = "localhost:8840";

    /// A box tunnel whose far end is a plain HTTP server on the forward's port
    /// (the pattern the module's own lifecycle test uses). Python's http.server
    /// logs every request line to stderr, which the supervisor keeps in the
    /// tunnel's `stderr`: that is how these tests see whether a request was
    /// relayed to the box.
    async fn up(id: &str) {
        let r = json!({"id": id, "project": "p1", "zone": "z", "state": "running", "transport": "iap",
                       "ui_tunnel": "exec python3 -u -m http.server {port} --bind 127.0.0.1"});
        assert!(ensure(id, &r), "a fresh tunnel starts");
        for _ in 0..300 {
            match with(|m| m.get(id).map(|t| t.phase.clone())) {
                Some(Phase::Up(_)) => return,
                Some(Phase::Failed(why)) => panic!("tunnel failed: {why}"),
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        panic!("tunnel never came up");
    }

    fn far_end_log(id: &str) -> String {
        with(|m| m.get(id).map(|t| t.stderr.clone())).unwrap_or_default()
    }

    async fn far_end_saw(id: &str, marker: &str, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        loop {
            if far_end_log(id).contains(marker) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn build(method: &str, path: &str, cookie: Option<&str>, origin: Option<&str>, ws: bool) -> Request {
        let mut b = axum::http::Request::builder().method(method).uri(path).header(header::HOST, HOST);
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, c);
        }
        if let Some(o) = origin {
            b = b.header(header::ORIGIN, o);
        }
        if ws {
            b = b
                .header(header::CONNECTION, "Upgrade")
                .header(header::UPGRADE, "websocket")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
                .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==");
        }
        let body = if method == "POST" { axum::body::Body::from("{\"x\":1}") } else { axum::body::Body::empty() };
        b.body(body).unwrap()
    }

    /// The owner's handoff, as the Boxes tab performs it: returns the Set-Cookie
    /// header and the `name=value` pair a browser would send back.
    async fn handoff(id: &str) -> (String, String) {
        let t = apps_origin::issue_token(&session_key(id)).unwrap();
        let r = serve(id, build("GET", &format!("/?amux_t={t}"), None, None, false)).await;
        assert_eq!(r.status(), StatusCode::SEE_OTHER, "the owner's one-time link opens the box");
        let set = r.headers().get(header::SET_COOKIE).expect("the handoff sets a session cookie").to_str().unwrap().to_string();
        let pair = set.split(';').next().unwrap().trim().to_string();
        (set, pair)
    }

    // ---- the session cookie ---------------------------------------------------

    #[tokio::test]
    async fn exploit_the_box_session_cookie_is_host_prefixed() {
        let (set, _) = handoff("box-indep56-cookie").await;
        assert!(set.starts_with("__Host-"), "the box session cookie must use the __Host- prefix: {set}");
        let attrs: Vec<String> = set.split(';').skip(1).map(|a| a.trim().to_ascii_lowercase()).collect();
        assert!(attrs.iter().any(|a| a == "secure"), "Secure is required: {set}");
        assert!(attrs.iter().any(|a| a == "path=/"), "Path=/ is required: {set}");
        assert!(!attrs.iter().any(|a| a.starts_with("domain")), "no Domain attribute: {set}");
        assert!(attrs.iter().any(|a| a == "httponly"), "HttpOnly stays: {set}");
    }

    // ---- cross-port Origin on the same host -----------------------------------

    #[tokio::test]
    async fn exploit_a_cross_port_websocket_with_the_session_is_refused_before_relay() {
        let id = "box-indep56-ws-x";
        up(id).await;
        let (_, cookie) = handoff(id).await;
        let r = serve(id, build("GET", "/ws?indep56-ws-cross", Some(&cookie), Some("https://localhost:8830"), true)).await;
        let st = r.status();
        stop(id, "test");
        assert_eq!(st, StatusCode::FORBIDDEN, "a WebSocket from another port's origin must be refused");
        assert!(!far_end_log(id).contains("indep56-ws-cross"), "the cross-origin WebSocket reached the box");
    }

    #[tokio::test]
    async fn exploit_a_cross_port_post_with_the_session_is_refused_before_relay() {
        let id = "box-indep56-post-x";
        up(id).await;
        let (_, cookie) = handoff(id).await;
        for (origin, marker) in [
            ("https://localhost:8830", "indep56-post-cross-port"),
            ("http://localhost:8840", "indep56-post-cross-scheme"),
            ("https://evil.example", "indep56-post-cross-host"),
            ("null", "indep56-post-null-origin"),
        ] {
            let r = serve(id, build("POST", &format!("/api/{marker}"), Some(&cookie), Some(origin), false)).await;
            let st = r.status();
            let relayed = far_end_saw(id, marker, Duration::from_millis(700)).await;
            if st != StatusCode::FORBIDDEN || relayed {
                stop(id, "test");
            }
            assert_eq!(st, StatusCode::FORBIDDEN, "a POST from {origin} must be refused");
            assert!(!relayed, "the POST from {origin} was relayed to the box");
        }
        stop(id, "test");
    }

    #[tokio::test]
    async fn control_no_session_is_still_refused() {
        let id = "box-indep56-nosess";
        up(id).await;
        for (m, ws, origin) in [("GET", false, None), ("POST", false, Some("https://localhost:8840")), ("GET", true, Some("https://localhost:8840"))] {
            let r = serve(id, build(m, "/indep56-nosess", None, origin, ws)).await;
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{m} ws={ws} without a session");
        }
        let relayed = far_end_saw(id, "indep56-nosess", Duration::from_millis(500)).await;
        stop(id, "test");
        assert!(!relayed, "a request with no session reached the box");
    }

    #[tokio::test]
    async fn control_same_origin_and_plain_requests_with_the_session_pass() {
        let id = "box-indep56-ok";
        up(id).await;
        let (_, cookie) = handoff(id).await;
        let same = format!("https://{HOST}");

        // A plain GET (a navigation, no Origin) relays.
        let r = serve(id, build("GET", "/?indep56-plain-get", Some(&cookie), None, false)).await;
        let st_get = r.status();
        let got_get = far_end_saw(id, "indep56-plain-get", Duration::from_secs(3)).await;

        // A same-origin POST relays (http.server answers POST with 501, relayed back).
        let r = serve(id, build("POST", "/api/indep56-same-post", Some(&cookie), Some(&same), false)).await;
        let st_post = r.status();
        let got_post = far_end_saw(id, "indep56-same-post", Duration::from_secs(3)).await;

        // A same-origin WebSocket passes the gate (the unit harness has no hyper
        // upgrade, so it stops at the upgrade extractor, never at the refusal).
        let r = serve(id, build("GET", "/ws?indep56-same-ws", Some(&cookie), Some(&same), true)).await;
        let st_ws = r.status();

        stop(id, "test");
        assert_eq!(st_get, StatusCode::OK, "a plain GET with the session relays");
        assert!(got_get, "the plain GET reached the box");
        assert_ne!(st_post, StatusCode::FORBIDDEN, "a same-origin POST with the session must pass");
        assert!(got_post, "the same-origin POST reached the box");
        assert_ne!(st_ws, StatusCode::FORBIDDEN, "a same-origin WebSocket with the session must pass the gate");
    }
}
