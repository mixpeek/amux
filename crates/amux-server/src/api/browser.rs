//! Browser API (RR-0092 + AMUX-2598 cutover): the FULL `/api/browser/*`
//! family, answered natively. Route names and request/response shapes follow
//! the Python server's handlers (amux-server.py `/api/browser` block,
//! py:74324-74828); the mechanics are `integrations::browser` — a native
//! Chrome launch plus a real CDP WebSocket client ([`chrome::CdpClient`]).
//!
//! What replaced the proxy (this module's rows used to be PROXIED_FAMILIES
//! row "browser driver verbs"):
//! - `/navigate`, `/screenshot`, `/state`, `/action`, `/inspect`(+`/clear`),
//!   `/search` — mechanical CDP against the Chrome the native `/start`
//!   launched. The pre-cutover seam (native /start's Chrome vs Python's own
//!   driver browser) is GONE: one browser, one owner.
//! - `/sessions`, `/pw-profiles`, `/save-profile`, `DELETE /profile/{name}`
//!   — process/filesystem state this server owns.
//! - `/agent` — an HONEST 501, not a port. The Python implementation runs a
//!   server-side model loop (Anthropic Computer Use driving browser-use);
//!   pinning a model + prompt loop inside the harness is the D1/D3 shape the
//!   ethos names — it cannot improve as models improve. The exit is the amux
//!   WORKER driving the browser through the native verbs with its own model:
//!   capability compounds with the model, and the harness stays mechanical.
//!
//! HARD INVARIANT (owner directive): **browser automation always executes on
//! the server machine; the dashboard is a remote viewer.** Every verb here
//! operates exclusively on the Chrome `integrations::browser` spawned — the
//! CDP client refuses non-loopback endpoints outright — and nothing in any
//! response asks the DASHBOARD-VIEWING browser to act. Artifacts a remote
//! viewer needs (screenshots) are served through the API
//! (`/screenshot/file`), never as a filesystem path the client is expected
//! to open itself.
//!
//! Session semantics (AC-293, ported): every verb resolves its session as
//! explicit `session` (body/query) → `X-Amux-Session` header → `"amux"`, and
//! each session binds to its own tab — two lanes never silently drive one
//! page (see `chrome::resolve_page`). With no amux-launched browser running,
//! driver verbs answer 409 + a pointer at `/start`; they NEVER attach to a
//! browser this process did not launch (a human's Chrome is not ours).
//!
//! Routes (nested at `/api/browser`):
//! - `POST /start {profile?, url?}`     — launch Chrome on a profile
//! - `GET  /status`                     — running child + CDP tab list
//! - `POST /stop`                       — SIGTERM, wait, clean stale locks
//! - `POST /identify {profile?}`       — label/raise the amux window (AF-496)
//! - `GET  /profiles?sizes=1`           — profile inventory
//! - `POST /profile/create {name,url?}` — create profile dir (+ sign-in window)
//! - `POST /profile/combine {name,sources[]}` — one profile holding several profiles' logins
//! - `DELETE /profile/{name}`           — delete an amux-owned profile
//! - `POST /navigate {url, session?}`   — navigate the session's tab
//! - `GET  /screenshot?session=&url=`   — PNG to ~/.amux/browser-screenshots
//! - `GET  /screenshot/file?session=`   — those bytes, served via the API
//! - `GET  /state?session=`             — url/title/text + indexed elements
//! - `POST /action {action, session?, ...}` — click/type/input/key/scroll/
//!   eval/wait/extract/back/viewport (schema ported from Python)
//! - `GET  /inspect` + `POST /inspect/clear` — console/network/error capture
//! - `GET  /search?q=`                  — google scrape (mechanical)
//! - `GET  /sessions`                   — session→tab bindings
//! - `GET  /history`                    — durable, redacted action trail
//! - `GET  /pw-profiles`                — playwright profile dirs
//! - `POST /save-profile`               — register profile↔domain
//! - `POST /agent`                      — 501 (see above)
//! - `GET  /import/discover`            — scan for installed browsers+profiles
//! - `POST /import`                     — import cookies into an amux profile
//! - anything else                      — the route CATALOG as a 404 (ported:
//!   two sessions guessed /status for /state and read a bare "not found" as
//!   "the browser API is down")

use super::AppState;
use crate::integrations::browser as chrome;
use crate::integrations::browser_input;
use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

mod ios;

pub fn routes() -> Router<AppState> {
    Router::new()
        .nest("/ios", ios::routes())
        .nest("/routing", super::browser_routing::routes())
        .route("/start", post(start))
        .route("/status", get(status))
        .route("/stop", post(stop))
        .route("/identify", post(identify))
        .route("/profiles", get(profiles))
        .route("/profile/list", get(profiles))
        .route("/profile-access", get(super::browser_scope::profile_access))
        .route("/profile/create", post(profile_create))
        .route("/profile/combine", post(profile_combine))
        .route("/profile/{name}", delete(profile_delete))
        // Plural spelling, by analogy with GET /profiles: mixpeek-finances got
        // a 404 deleting a dead profile on 2026-10-07 and the profile stayed.
        .route("/profiles/{name}", delete(profile_delete))
        .route("/profile-for", get(profile_for))
        .route("/profile/meta", post(profile_meta))
        .route("/sync-logins", post(sync_logins))
        .route("/login-where", get(login_where))
        .route("/sync-site", post(sync_site))
        .route("/login-check", post(login_check))
        .route("/navigate", post(navigate))
        .route("/screenshot", get(screenshot))
        .route("/screenshot/file", get(screenshot_file))
        .route("/state", get(state_verb))
        .route("/keepalive", post(keepalive))
        .route("/hold", post(hold))
        .route("/live", get(super::browser_live::live))
        .route("/control", get(super::browser_takeover::get_control).post(super::browser_takeover::post_control))
        .route("/action", post(action))
        // Verb routes agents guess before reading the catalog (/eval, /click and
        // /resize each 404'd in the last 7 days). Each is /action with that verb.
        .route("/eval", post(|s, h, b| action_as("eval", s, h, b)))
        .route("/click", post(|s, h, b| action_as("click", s, h, b)))
        .route("/type", post(|s, h, b| action_as("type", s, h, b)))
        .route("/key", post(|s, h, b| action_as("key", s, h, b)))
        .route("/scroll", post(|s, h, b| action_as("scroll", s, h, b)))
        .route("/wait", post(|s, h, b| action_as("wait", s, h, b)))
        .route("/extract", post(|s, h, b| action_as("extract", s, h, b)))
        .route("/back", post(|s, h, b| action_as("back", s, h, b)))
        .route("/resize", post(|s, h, b| action_as("viewport", s, h, b)))
        .route("/inspect", get(inspect))
        .route("/inspect/clear", post(inspect_clear))
        .route("/search", get(search))
        .route("/sessions", get(sessions))
        .route("/history", get(history))
        .route("/trace", get(super::browser_trace::trace))
        .route("/pw-profiles", get(pw_profiles_list))
        .route("/save-profile", post(save_profile))
        .route("/agent", post(agent))
        .nest("/import", super::browser_import::routes())
        .nest("/watch", super::browser_watch::routes())
        // Unknown /api/browser paths answer the route CATALOG (ported from
        // Python). EXPLICIT wildcard routes, not `.fallback()`: in the full
        // composition the static SPA catch-all (`/{*path}`) out-competes a
        // nested fallback and would serve index.html instead (AMUX-2594).
        .route("/", axum::routing::any(catalog_404))
        .route("/{*rest}", axum::routing::any(catalog_404))
}

fn err(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

/// Render an error WITH ITS CAUSES, for any body or log line a human reads.
///
/// AMUX-3886. `with_cause(&e)` on an `anyhow::Error` prints the OUTERMOST frame
/// and silently drops the source chain, and every CDP error in this file was
/// built that way. For the `reqwest` errors underneath `cdp_list` that outer
/// frame carries no diagnosis at all:
///
///   to_string(): error sending request for url (http://127.0.0.1:49731/json/list)
///   {e:#}:       error sending request for url (http://127.0.0.1:49731/json/list): \
///                client error (Connect): tcp connect error: Connection refused (os error 61)
///
/// The first string is what two 502s from `general-canvas-apps` left on record
/// on 2026-08-29, and it is IDENTICAL for a refused connect, a DNS failure and
/// a 3s timeout — three different faults with three different fixes. The cause
/// that separates them was one format specifier away the whole time.
fn with_cause(e: &impl std::fmt::Display) -> String {
    format!("{e:#}")
}

/// Recursively copy a directory tree.
///
/// std has no directory copy, and shelling out to `cp -R` would make the
/// failure a shell exit code instead of the io::Error naming the path that
/// failed — which is the only thing worth reading when a profile copy breaks.
/// Symlinks are followed only for files; a symlinked directory is skipped
/// rather than descended, so a loop cannot hang the request.
fn copy_tree(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let (from, to) = (entry.path(), dst.join(entry.file_name()));
        if ty.is_dir() {
            copy_tree(&from, &to)?;
        } else if ty.is_file() {
            std::fs::copy(&from, &to)?;
        }
        // Anything else (symlink, socket, fifo) is deliberately skipped: a
        // Chrome profile's sockets belong to the process that made them.
    }
    Ok(())
}

/// The ATTRIBUTION resolution: explicit `session` (body/query) →
/// `X-Amux-Session` header → None. No default constant — amux-cloud's
/// validation of the takeover guard caught the harm: a header-less curl's
/// refusal said requested_by:"amux", framing that lane for every anonymous
/// call (AMUX-1768's class), and worse, the guard's same-session shortcut
/// let any TWO anonymous callers stomp each other's browsers because both
/// resolved to the same constant. Ownership records and guard comparisons
/// use THIS; an unattributed caller never matches any owner, its own
/// browsers included — anonymity forfeits the shortcut, and the refusal
/// says "(unattributed)".
fn explicit_session(explicit: Option<&str>, headers: &HeaderMap) -> Option<String> {
    if let Some(s) = explicit {
        let s = s.trim();
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    headers
        .get("x-amux-session")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_string)
}

/// AC-293's resolution order, ported: explicit `session` (body/query) →
/// `X-Amux-Session` header → `"amux"`. The header half is what keeps two
/// well-behaved lanes from silently driving one tab. The `"amux"` default is
/// the shared TAB-BINDING bucket and nothing more — it must never reach an
/// ownership record or an attribution field (see `explicit_session`).
fn resolve_session(explicit: Option<&str>, headers: &HeaderMap) -> String {
    if let Some(s) = explicit {
        let s = s.trim();
        if !s.is_empty() {
            return s.to_string();
        }
    }
    if let Some(h) = headers.get("x-amux-session").and_then(|v| v.to_str().ok()) {
        let h = h.trim();
        if !h.is_empty() {
            return h.to_string();
        }
    }
    "amux".into()
}

fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Durable browser trail
// ---------------------------------------------------------------------------

/// URLs are useful browser evidence, but OAuth callbacks and signed download
/// links routinely carry credentials in their query string. Keep ordinary
/// research parameters while redacting credential-shaped values, userinfo and
/// every fragment (implicit-flow tokens live there). The action trail must be
/// safer than the browser history it replaces, not a second credential store.
pub(crate) fn audit_url(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let Ok(mut url) = reqwest::Url::parse(raw) else {
        return format!("[unparseable URL: {} chars]", raw.chars().count());
    };
    if !matches!(
        url.scheme(),
        "http" | "https" | "about" | "chrome" | "chrome-error"
    ) {
        return format!("{}:[contents withheld]", url.scheme());
    }
    if !url.username().is_empty() {
        let _ = url.set_username("REDACTED");
    }
    if url.password().is_some() {
        let _ = url.set_password(Some("REDACTED"));
    }
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| {
            let key = k.into_owned();
            let lower = key.to_ascii_lowercase();
            let sensitive = [
                "token",
                "secret",
                "password",
                "passwd",
                "credential",
                "auth",
                "session",
                "signature",
                "sig",
                "api_key",
                "apikey",
                "access_key",
                "key",
                "code",
                "state",
                "nonce",
                "assertion",
                "samlresponse",
                "ticket",
            ]
            .iter()
            .any(|needle| lower.contains(needle));
            (
                key,
                if sensitive {
                    "REDACTED".into()
                } else {
                    v.into_owned()
                },
            )
        })
        .collect();
    if url.query().is_some() {
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    if url.fragment().is_some() {
        url.set_fragment(Some("REDACTED"));
    }
    url.to_string().chars().take(2_048).collect()
}

fn action_text_chars(body: &Value, key: &str) -> usize {
    body.get(key)
        .and_then(Value::as_str)
        .map(|s| s.chars().count())
        .unwrap_or(0)
}

/// Describe a browser action without retaining what the user typed, the code
/// they evaluated, or local file paths. Those are precisely the values most
/// likely to contain passwords, tokens, private prompts or customer data.
pub(crate) fn action_audit_fields(body: &Value, page_url: &str) -> Value {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    let mut out = json!({
        "action": action,
        "url": audit_url(page_url),
        "sensitive_values_recorded": false,
    });
    let o = out.as_object_mut().expect("browser action audit object");
    match action {
        "click" | "hover" | "drag" => {
            for k in ["button", "count", "modifiers"] {
                if let Some(v) = body.get(k) { o.insert(k.into(), v.clone()); }
            }
            let target = if let Some(selector) = body.get("selector").and_then(Value::as_str) {
                json!({"kind": "selector", "selector_chars": selector.chars().count()})
            } else if let Some(index) = body.get("index").and_then(Value::as_u64) {
                json!({"kind": "index", "index": index})
            } else {
                json!({
                    "kind": "coordinates",
                    "x": body.get("x").and_then(Value::as_f64),
                    "y": body.get("y").and_then(Value::as_f64),
                })
            };
            o.insert("target".into(), target);
        }
        "type" => {
            o.insert("typed_chars".into(), json!(action_text_chars(body, "text")));
        }
        "input" => {
            o.insert(
                "index".into(),
                body.get("index").cloned().unwrap_or(Value::Null),
            );
            o.insert("typed_chars".into(), json!(action_text_chars(body, "text")));
        }
        "key" => {
            // A single character is typed text: it is counted, never kept.
            let name = crate::integrations::browser_input::parse_key(body.get("key").and_then(Value::as_str).unwrap_or(""))
                .map(|k| k.audit_name()).unwrap_or_else(|_| "(unsupported)".into());
            o.insert("key".into(), json!(name));
        }
        "scroll" => {
            o.insert(
                "dy".into(),
                json!(body.get("dy").and_then(Value::as_i64).unwrap_or(500)),
            );
        }
        "eval" => {
            o.insert(
                "script_chars".into(),
                json!(action_text_chars(body, "script")),
            );
        }
        "files" => {
            o.insert(
                "file_count".into(),
                json!(body
                    .get("files")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0)),
            );
        }
        "wait" => {
            if let Some(selector) = body.get("selector").and_then(Value::as_str) {
                o.insert(
                    "wait_for".into(),
                    json!({"kind": "selector", "selector_chars": selector.chars().count()}),
                );
            } else {
                o.insert(
                    "wait_for".into(),
                    json!({
                        "kind": "text",
                        "text_chars": action_text_chars(body, "text"),
                    }),
                );
            }
        }
        "viewport" => {
            o.insert(
                "device".into(),
                body.get("device").cloned().unwrap_or(Value::Null),
            );
            o.insert(
                "width".into(),
                body.get("width").cloned().unwrap_or(Value::Null),
            );
            o.insert(
                "height".into(),
                body.get("height").cloned().unwrap_or(Value::Null),
            );
        }
        _ => {}
    }
    out
}

/// Append to the existing session ledger: browser work is part of a worker's
/// history, not a ninth storage primitive. A failed audit write cannot undo a
/// browser action, but it is WARNed with a machine-readable verdict so the log
/// sweep catches the missing record instead of silently claiming completeness.
pub(crate) async fn record_browser_event(
    state: &AppState,
    actor: Option<&str>,
    binding_session: &str,
    suffix: &str,
    mut data: Value,
) {
    let actor = actor.unwrap_or("").trim().to_string();
    let event_type = format!("browser.{suffix}");
    if let Some(o) = data.as_object_mut() {
        o.insert("binding_session".into(), json!(binding_session));
        o.insert("attributed".into(), json!(!actor.is_empty()));
        o.insert("schema".into(), json!(1));
    }
    let event_for_write = event_type.clone();
    let actor_for_write = actor.clone();
    let result = state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO session_events (ts, session, type, data, source) VALUES (?1,?2,?3,?4,'browser-api')",
                rusqlite::params![
                    crate::config::now_f64(),
                    actor_for_write,
                    event_for_write,
                    data.to_string(),
                ],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    match result {
        Ok(_) => tracing::info!(
            target: "amux::browser_audit",
            session = %actor,
            binding_session,
            event = %event_type,
            verdict = "recorded",
            "browser audit event recorded"
        ),
        Err(error) => tracing::warn!(
            target: "amux::browser_audit",
            session = %actor,
            binding_session,
            event = %event_type,
            verdict = "dropped",
            error = %error,
            "browser action completed but its durable audit event could not be written"
        ),
    }
}

/// What a triage needs beside the action: the page it ended on (`url` is the
/// page it started on) and how long it took. Bounded to two seconds so a
/// wedged page cannot hold the response.
///
/// A step that can change the page also gets a picture of where it left the
/// page (`screenshot`), for the worker's Browser tab (api/browser_trace.rs).
/// `latency_ms` is measured before the capture, so it stays the action's own.
/// Steps whose record is still being written, by session.
static CLOSING: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, tokio::task::JoinHandle<()>>>> =
    std::sync::LazyLock::new(Default::default);

/// Write the step's record. The trace picture takes as long as a small step
/// does, so a step that takes one answers its worker first and is recorded
/// behind it; `action_closed` keeps the session's next step from changing the
/// page before the picture of this one is taken.
async fn close_action(
    state: &AppState,
    actor: Option<&str>,
    session: &str,
    mut cdp: chrome::CdpClient,
    mut audit: Value,
    started: std::time::Instant,
    status: StatusCode,
) {
    let pictured = super::browser_trace::wants_shot(audit.get("action").and_then(Value::as_str).unwrap_or(""));
    let (state, actor, name) = (state.clone(), actor.map(str::to_string), session.to_string());
    let write = async move {
        finish_action_audit(&mut cdp, &mut audit, started, actor.as_deref().unwrap_or(&name)).await;
        record_action_response(&state, actor.as_deref(), &name, audit, status).await;
    };
    if !pictured {
        return write.await;
    }
    let task = tokio::spawn(write);
    CLOSING.lock().unwrap_or_else(|p| p.into_inner()).insert(session.to_string(), task);
}

/// Wait for the last step's picture, which is itself bounded (6 s at worst).
pub(crate) async fn action_closed(session: &str) {
    let task = CLOSING.lock().unwrap_or_else(|p| p.into_inner()).remove(session);
    if let Some(t) = task {
        if let Err(e) = t.await {
            tracing::warn!(session, error = %e, measured = true, n_considered = 1, verdict = "browser_step_record_lost",
                "the record of a browser step was not written");
        }
    }
}

async fn finish_action_audit(cdp: &mut chrome::CdpClient, audit: &mut Value, started: std::time::Instant, worker: &str) {
    let latency = started.elapsed().as_millis() as u64;
    let after = cdp.eval("location.href", 2).await.ok().and_then(|v| v.as_str().map(audit_url));
    let action = audit.get("action").and_then(Value::as_str).unwrap_or("").to_string();
    let shot = if super::browser_trace::wants_shot(&action) {
        super::browser_trace::capture(cdp, worker).await
    } else {
        None
    };
    if let Some(o) = audit.as_object_mut() {
        o.insert("url_before".into(), o.get("url").cloned().unwrap_or(Value::Null));
        o.insert("url_after".into(), after.map(Value::from).unwrap_or(Value::Null));
        o.insert("latency_ms".into(), json!(latency));
        if let Some(p) = shot {
            o.insert("screenshot".into(), json!(p));
        }
    }
}

pub(crate) async fn record_action_response(
    state: &AppState,
    actor: Option<&str>,
    binding_session: &str,
    mut data: Value,
    status: StatusCode,
) {
    if let Some(o) = data.as_object_mut() {
        o.insert("http_status".into(), json!(status.as_u16()));
        o.insert("http_success".into(), json!(status.is_success()));
        // This deliberately says only what the audit layer can prove. In
        // particular, action:wait returns HTTP 200 with ok:false on timeout;
        // calling every 2xx a completed page action would be a lie.
        o.insert("completion".into(), json!("response_returned"));
    }
    record_browser_event(state, actor, binding_session, "action", data).await;
}

/// The takeover refusal, with enough evidence to JUDGE it (AMUX-3610).
///
/// THE REPORT: mvs-research hit `a browser is already running under session
/// '(unattributed)'`, declined the takeover — correctly — and was left with no
/// non-destructive move. Measured at the time: pid alive for 18.5 hours, ZERO
/// tabs open, `started_by` empty. The process being alive rules out a crashed
/// lock, so nobody could justify a takeover on those grounds; zero tabs for
/// eighteen hours says it is almost certainly abandoned. Nothing in the API
/// distinguished those two states, so every caller had to choose between
/// blocking forever and destroying possibly-live state including staged logins.
/// A shared single-instance resource whose only escape hatch is destructive is
/// ethos rule 6, and the same shape as the gate whose only exit was `force`.
///
/// TWO OF THE CARD'S FOUR FIXES WERE ALREADY DONE, which is worth recording so
/// nobody re-does them: `started_by` IS written from the resolved attribution
/// (see the `chrome::start` call below), and the refusal HAS named the owner
/// since AMUX-3063. The field was empty because the CALLER sent no
/// `X-Amux-Session`, not because the server drops it. That is a doc defect in
/// the browser example, and it belongs to the file's owner.
///
/// AN EMPTY OWNER AND AN EMPTY-NAMED SESSION READ IDENTICALLY, so `attribution`
/// says which out loud. A machine consumer reading `started_by: ""` cannot tell
/// "nobody claimed this" from "a session whose name is the empty string", and an
/// absent attribution that announces itself is actionable where an empty string
/// is not.
///
/// IT DOES NOT DECIDE THE TAKEOVER. The card asks whether an unattributed holder
/// should be reapable by default; making that automatic would have amux destroy
/// a browser's state — possibly a staged login — on its own judgment, which is
/// rule 8. So this reports and recommends, and the caller still has to say
/// `takeover: true` out loud.
/// The real PAGES behind a CDP target list, as (title, host).
///
/// AMUX-3711. `cdp_list` returns every target, and most of them are not tabs a
/// human would recognise: the specimen was 4 targets — two `browser_ui` omnibox
/// popups, one `iframe`, and ONE page, which was a live Google sign-in. Saying
/// "4 tab(s)" both overstated the activity and hid the one item that mattered.
///
/// HOST ONLY, NEVER THE FULL URL. A sign-in URL carries its `continue=` and
/// state parameters, which are credentials-adjacent, and this string is going
/// into an error body that gets logged and pasted around. The host plus the tab
/// TITLE is everything a reader needs to judge, and neither is a secret.
///
/// Deliberately NOT a sign-in classifier. A keyword list would be a stop-gap
/// that goes stale and that a better model does not need: "Sign in - Google
/// Accounts (accounts.google.com)" is self-explanatory to whoever reads it, and
/// reporting the page rather than a verdict about the page keeps this useful for
/// the cases nobody thought to enumerate.
fn summarize_pages(targets: &[Value]) -> Vec<(String, String)> {
    targets
        .iter()
        .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
        .map(|t| {
            let title = t
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let url = t.get("url").and_then(Value::as_str).unwrap_or("");
            // Host only. Parsing by hand rather than pulling a URL crate in for
            // one field; anything unrecognisable degrades to the scheme-ish
            // prefix rather than leaking the query string.
            let host = url
                .split_once("://")
                .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or("").to_string())
                .unwrap_or_else(|| url.split(['/', '?', '#']).next().unwrap_or("").to_string());
            let title = if title.is_empty() {
                "(untitled)".to_string()
            } else {
                title
            };
            (title, host)
        })
        .collect()
}

/// What the request log could say about an UNATTRIBUTED holder's start (AF-183).
///
/// 83% of `/api/browser/start` calls carry no `X-Amux-Session` (373 of 447
/// all-time), so for most collisions the refusal's whole safety property —
/// naming the owner you are about to destroy — is unavailable and the caller
/// is handed "(unattributed)", which names nobody and supports no decision.
///
/// But the facts are not gone, they are one table away: `_amux_request_log`
/// records `client_ip` and `user_agent` on every request, and BOTH are present
/// on all 447 of those rows. That is enough to separate the two cases that
/// matter and currently look identical:
///
///   127.0.0.1    + curl/8.7.1                    -> an agent or script on this box
///   100.66.26.84 + Mozilla/5.0 (Macintosh; ...)  -> a HUMAN at a browser
///
/// Both are real rows from the live log. The second is exactly the case this
/// entry's COST names — an agent silently destroying a human's signed-in
/// session — and under "(unattributed)" it is indistinguishable from the first.
///
/// THREE STATES, NOT TWO, because "we looked and found nothing" and "we did not
/// look" must not collapse into the same silence. That collapse is the failure
/// the `attribution` field below already exists to prevent, one level up.
enum StartOrigin {
    /// A start row matched: the caller can be described even if not named.
    Found { ip: String, ua: String },
    /// The lookup RAN against the request log and matched no row.
    NotFound,
    /// No lookup was attempted — the holder is named, or the store was
    /// unavailable. Never rendered as "no origin".
    NotLooked,
}

impl StartOrigin {
    /// How the refusal sentence should describe the holder. Returns None only
    /// for `NotLooked`, where the caller keeps its existing wording.
    fn clause(&self) -> Option<String> {
        match self {
            StartOrigin::Found { ip, ua } => {
                let ua_short: String = ua.chars().take(48).collect();
                // The JUDGEMENT, not just the fields. A caller reading an IP and
                // a user-agent still has to decide what they mean, and the whole
                // point of this refusal is that it is asked to decide under time
                // pressure. Loopback plus a CLI agent is the cheap case; anything
                // from another host in a real browser is a person.
                let loopback = ip.starts_with("127.") || ip == "::1";
                let browser_ua =
                    ua.contains("Mozilla") || ua.contains("Safari") || ua.contains("Chrome");
                let verdict = if !loopback && browser_ua {
                    ", which is a REAL BROWSER on another host and so very probably a PERSON: a takeover destroys a human's session and reopening the tab does not undo it"
                } else if loopback {
                    ", i.e. loopback and a scripted client, so very probably an agent on this box"
                } else {
                    ""
                };
                Some(format!(
                    "an UNATTRIBUTED holder, started from {ip} by {ua_short}{verdict}"
                ))
            }
            StartOrigin::NotFound => Some(
                "an UNATTRIBUTED holder whose origin the request log cannot recover either (no matching start row)"
                    .to_string(),
            ),
            StartOrigin::NotLooked => None,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            StartOrigin::Found { .. } => "request-log start row",
            StartOrigin::NotFound => "none — no matching row in the request log",
            StartOrigin::NotLooked => "not looked up",
        }
    }
}

/// Find the `POST /api/browser/start` row that most likely began this holder.
///
/// Matched on the row nearest at-or-before `started_at`, within a 120s window:
/// the holder's `started_at` is stamped when Chrome comes up, which is after
/// the request row is written, and a launch has never taken anywhere near two
/// minutes. A wider window would start attributing one holder's start to an
/// earlier unrelated call, which is worse than saying nothing.
fn lookup_start_origin(store: &crate::db::SharedStore, started_at: i64) -> StartOrigin {
    let Ok(conn) = store.read() else {
        return StartOrigin::NotLooked;
    };
    // AF-419: ONLY ROWS THAT WERE THEMSELVES UNATTRIBUTED CAN BE THIS HOLDER'S.
    //
    // This function is called for an UNATTRIBUTED holder and nowhere else (the
    // call site gates on `r_owner.trim().is_empty()`). A holder is unattributed
    // exactly when its start carried no session — neither a body/query `session`
    // nor an `X-Amux-Session` header, since `explicit_session` reads both. The
    // log stores the raw header, so that start's row MUST have an empty
    // `amux_session`. A row carrying a session therefore cannot be the one that
    // began this holder, whatever its timestamp.
    //
    // Without this clause the nearest-row rule can hand an unattributed holder
    // the ip and user-agent of a DIFFERENT lane's start, and the refusal then
    // describes the wrong caller with full confidence — the wrong-but-confident
    // attribution class of AF-411, AF-179 and AMUX-3954. Measured live: 115 of
    // 265 all-time start rows are unattributed, and 5 windows exist where an
    // attributed start falls within 120s after an unattributed one (e.g.
    // 2026-08-29 09:08:10 unattributed, ai-video-editor 20.0s later).
    //
    // NOT PROVEN TO HAVE FIRED. `started_at` is not in the log, so I can show
    // the windows exist and not that a wrong answer was produced. The clause is
    // worth it anyway because it makes the wrong answer UNREACHABLE rather than
    // unlikely, and it costs one predicate.
    let row = conn.query_row(
        "SELECT COALESCE(client_ip,''), COALESCE(user_agent,'')          FROM _amux_request_log          WHERE path = '/api/browser/start' AND method = 'POST'            AND COALESCE(amux_session,'') = ''            AND ts <= ?1 AND ts >= ?1 - 120          ORDER BY ts DESC LIMIT 1",
        [started_at as f64],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    );
    match row {
        Ok((ip, ua)) if !ip.is_empty() || !ua.is_empty() => StartOrigin::Found { ip, ua },
        Ok(_) => StartOrigin::NotFound,
        Err(rusqlite::Error::QueryReturnedNoRows) => StartOrigin::NotFound,
        // A BROKEN LOOKUP IS NOT AN ABSENT ROW. Reporting "no origin" here would
        // let a schema change or a locked db read as evidence about the holder.
        Err(_) => StartOrigin::NotLooked,
    }
}

#[cfg(test)]
mod af419_start_origin_tests {
    use super::*;

    fn store_with(rows: &[(f64, &str, &str, &str)]) -> crate::db::SharedStore {
        let dir = crate::test_tempdirs::keep(tempfile::tempdir().unwrap());
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        let owned: Vec<(f64, String, String, String)> = rows
            .iter()
            .map(|(t, i, u, s)| (*t, (*i).to_string(), (*u).to_string(), (*s).to_string()))
            .collect();
        store
            .write(move |conn| {
                for (ts, ip, ua, sess) in &owned {
                    conn.execute(
                        "INSERT INTO _amux_request_log \
                         (ts, method, path, family, status, latency_ms, client_ip, user_agent, amux_session, answered_by) \
                         VALUES (?1,'POST','/api/browser/start','/api/browser',200,1.0,?2,?3,?4,'native')",
                        rusqlite::params![ts, ip, ua, sess],
                    )?;
                }
                Ok(crate::db::WriteOutcome { applied: false, events: vec![] })
            })
            .unwrap();
        store
    }

    /// THE CARD'S NAMED CHECK. Two starts inside one 120s window from different
    /// callers: an UNATTRIBUTED one, then an ATTRIBUTED one that is NEARER to
    /// the holder's started_at. The holder is unattributed, so only the first
    /// can be its start — and the nearest-row rule alone would pick the second.
    #[test]
    fn an_unattributed_holder_is_never_described_by_an_attributed_start() {
        let s = store_with(&[
            (1000.0, "100.66.26.84", "Mozilla/5.0 (Macintosh)", ""),
            (1050.0, "127.0.0.1", "curl/8.7.1", "ai-video-editor"),
        ]);
        match lookup_start_origin(&s, 1060) {
            StartOrigin::Found { ip, ua } => {
                assert_eq!(
                    ip, "100.66.26.84",
                    "must be the UNATTRIBUTED row, not the nearer one"
                );
                assert!(ua.contains("Mozilla"), "got {ua}");
            }
            other => panic!("expected the unattributed row, got {}", other.label()),
        }
    }

    /// CONTROL, and the one that makes this honest: with ONLY an attributed row
    /// in the window there is no candidate at all, and the answer must be
    /// NotFound rather than a confident description of the wrong caller.
    /// Without this cell, "return the oldest row" would pass the test above.
    #[test]
    fn only_attributed_rows_in_the_window_means_no_candidate() {
        let s = store_with(&[(1050.0, "127.0.0.1", "curl/8.7.1", "ai-video-editor")]);
        assert!(
            matches!(lookup_start_origin(&s, 1060), StartOrigin::NotFound),
            "an attributed row cannot describe an unattributed holder"
        );
    }

    /// CONTROL: the ordinary case still works — nearest unattributed row wins
    /// among several, so the fix narrows the candidates without inverting them.
    #[test]
    fn among_unattributed_rows_the_nearest_still_wins() {
        let s = store_with(&[
            (1000.0, "10.0.0.1", "old-client", ""),
            (1055.0, "10.0.0.2", "new-client", ""),
        ]);
        match lookup_start_origin(&s, 1060) {
            StartOrigin::Found { ip, .. } => assert_eq!(ip, "10.0.0.2"),
            other => panic!("expected the nearer row, got {}", other.label()),
        }
    }

    /// CONTROL: the 120s window is still enforced — an unattributed row older
    /// than the window must not be adopted just because it is the only one.
    #[test]
    fn the_window_still_bounds_the_search() {
        let s = store_with(&[(900.0, "10.0.0.1", "too-old", "")]);
        assert!(matches!(
            lookup_start_origin(&s, 1060),
            StartOrigin::NotFound
        ));
    }
}

#[cfg(test)]
mod launch_latency_tests {
    /// AMUX-3832: `profile/create` with a `url` spawns a HEADED Chrome and
    /// waits for CDP. Seconds is the work, not a fault — its entire purpose is
    /// opening a window for a human to sign in. A flat 10s threshold filed one
    /// such request at 10.5s under 1.09x host load.
    ///
    /// Same seam as AMUX-3818, and the same rule: PER REQUEST, not per route.
    #[test]
    fn only_a_create_the_launch_dominated_declares_itself_slow() {
        use crate::api::dominated_by_external;
        // The filed specimen: 10.5s, essentially all of it Chrome starting.
        assert!(dominated_by_external(10_489, 10_300));

        // CONTROL 1 — a create with NO url launches nothing, so launch_ms is 0
        // and it can never qualify however slow it is. If profile creation
        // itself starts taking ten seconds, that is amux and must file.
        assert!(
            !dominated_by_external(10_489, 0),
            "no launch means no excuse"
        );

        // CONTROL 2 — a fast launch inside a slow request leaves time that is
        // amux's own. Without this the declaration is a route exemption wearing
        // a per-request header.
        assert!(!dominated_by_external(11_000, 200));
    }
}

#[cfg(test)]
mod idle_takeover_tests {
    /// The auto-takeover predicate, as a table (owner, 2026-08-28).
    ///
    /// He hit the refusal twice in twenty minutes on a browser held 18h with
    /// ZERO tabs. "Nothing to lose" must not be a conflict — but every other
    /// case must still refuse, and those are what this pins.
    fn auto_takes(pages_empty: bool, cdp_answered: bool, held_s: i64, grace_s: i64) -> bool {
        pages_empty && cdp_answered && held_s > grace_s
    }

    #[test]
    fn only_an_idle_browser_with_no_real_pages_is_taken_without_asking() {
        // The owner's case: 18.4h, zero real pages, CDP answered.
        assert!(auto_takes(true, true, 66_240, 600));

        // CONTROL 1 — a single real page is STATE. The refusal's own history is
        // that "4 tabs" was two omnibox popups, an iframe, and one live Google
        // sign-in; destroying that is not recoverable by reopening a tab.
        assert!(
            !auto_takes(false, true, 66_240, 600),
            "an open page must still refuse"
        );

        // CONTROL 2 — CDP SILENCE IS NOT ZERO. This file draws that distinction
        // deliberately ("that is not the same as zero"); unknown must refuse.
        assert!(
            !auto_takes(true, false, 66_240, 600),
            "unknown tab count must still refuse"
        );

        // CONTROL 3 — the grace window. A browser started seconds ago has not
        // opened its first tab yet; without this, two concurrent starts resolve
        // by stomping each other.
        assert!(
            !auto_takes(true, true, 30, 600),
            "inside the grace window must still refuse"
        );
        assert!(
            !auto_takes(true, true, 600, 600),
            "at the boundary, not past it"
        );
        assert!(auto_takes(true, true, 601, 600), "one second past is past");
    }
}

#[cfg(test)]
mod takeover_wording_tests {
    use super::*;

    /// The refusal must not claim something the code cannot do (owner, 2026-08-28).
    ///
    /// It used to say a start "would DESTROY its state (staged logins
    /// included)". A completed staged login lives on disk under
    /// `playwright-auth/profiles/<name>/` and survives both a stop (SIGTERM, so
    /// storage flushes) and a takeover — the only `remove_dir_all` on a profile
    /// is the explicit `delete_profile` verb. The owner hit that sentence on a
    /// browser held 18.1h with ZERO tabs, which is how a guard teaches people to
    /// stop reading guards.
    #[test]
    fn the_refusal_names_what_a_takeover_actually_destroys() {
        let v = takeover_refusal(
            "default",
            "tailspin",
            1_000,
            42,
            Some(0),
            &[],
            1_000 + 65_160,
            Some("amux"),
            StartOrigin::NotLooked,
        );
        let err = v["error"].as_str().unwrap_or_default();
        assert!(
            !err.contains("staged logins"),
            "the headline must not claim on-disk logins are lost: {err}"
        );
        assert!(
            err.contains("OPEN TABS"),
            "it must name what IS lost: {err}"
        );
        // CONTROLS: the refusal still refuses, and still carries the evidence
        // that makes it judgeable. A fix that softened it into an approval, or
        // dropped the idle facts, would pass the assertions above.
        assert!(
            err.contains("already running"),
            "it must still refuse: {err}"
        );
        assert!(
            err.contains("ZERO tabs"),
            "and still carry the evidence: {err}"
        );
        assert!(
            err.contains("takeover"),
            "and still name the deliberate escape: {err}"
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn takeover_refusal(
    profile: &str,
    owner: &str,
    started_at: i64,
    pid: u32,
    tabs: Option<usize>,
    pages: &[(String, String)],
    now: i64,
    requested_by: Option<&str>,
    origin: StartOrigin,
) -> Value {
    let held_s = (now - started_at).max(0);
    let held_h = held_s as f64 / 3600.0;
    let named = !owner.trim().is_empty();
    // The evidence sentence, built only from facts actually in hand. `tabs:
    // None` means CDP did not answer within 3s, which is itself worth saying:
    // silence there is a DIFFERENT state from "zero tabs" and collapsing them
    // would recreate the ambiguity this whole card is about.
    // WHAT IS OPEN, not how many targets exist (AMUX-3711). The count alone
    // pointed the wrong way on the specimen: "4 tab(s)" was two omnibox popups,
    // an iframe, and one live Google sign-in, and "0.0h" read as brand new. Both
    // numbers argued for takeover while the thing at risk was the single most
    // costly thing to destroy — which the headline could only gesture at in the
    // abstract and could not point to. (That headline no longer claims staged
    // logins are lost; they are on disk and survive. See the note at the
    // refusal itself.)
    let page_list = pages
        .iter()
        .map(|(t, h)| {
            let t: String = t.chars().take(60).collect();
            if h.is_empty() {
                format!("\"{t}\"")
            } else {
                format!("\"{t}\" ({h})")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let idle = match tabs {
        None => format!(
            "held {held_h:.1}h; its CDP port did not answer within 3s, so the tab count is \
             unknown (that is not the same as zero)"
        ),
        // Kept verbatim from AMUX-3610: with no targets at all there is nothing
        // to describe, and this is the abandoned-holder wording that card's
        // reporter needed to see.
        Some(0) => format!("held {held_h:.1}h with ZERO tabs open"),
        Some(n) if pages.is_empty() => format!(
            "held {held_h:.1}h with {n} CDP target(s) but ZERO real pages open — all of them are \
             chrome-internal, so there is no page state to lose"
        ),
        Some(n) => format!(
            "held {held_h:.1}h with {} page(s) open: {page_list}. READ THOSE TITLES BEFORE YOU \
             DECIDE — a takeover destroys them, and an auth flow mid-completion is not \
             recoverable by reopening the tab. ({n} CDP targets in total; the rest are \
             chrome-internal)",
            pages.len()
        ),
    };
    let options: Vec<String> = if named {
        vec![
            format!("message the holder: amux send {owner} --stdin"),
            "drive the running browser via the session-scoped verbs instead of starting your own"
                .into(),
            "if they agree, or you judge the risk acceptable: {\"takeover\": true}".into(),
        ]
    } else {
        vec![
            "the holder CANNOT be messaged: it sent no X-Amux-Session, so there is no session \
             to ask. That is the whole reason this refusal now carries the idle evidence above."
                .into(),
            "drive the running browser via the session-scoped verbs instead of starting your own"
                .into(),
            // SYMMETRIC (AMUX-3711). This used to name only the abandoned case,
            // so the single recommendation on offer always argued FOR the
            // destructive action — including on the specimen, an unattributed
            // holder two minutes old with a live Google sign-in. Advice that can
            // only point one way is not advice. (It also said "tabes".)
            "judge from the evidence above, then say it out loud: {\"takeover\": true}. An \
             unattributed holder with zero pages for hours is very likely abandoned. An \
             unattributed holder with pages open, however recently it started, is somebody \
             mid-task — a fresh start is the WEAKER reason to take over, not the stronger \
             one, because nothing has been finished yet. Either way the call is YOURS, not \
             amux's."
                .into(),
        ]
    };
    json!({
        // THE ESCAPE STAYS IN THE SENTENCE, not only in `your_options`. Plenty
        // of callers print `.error` and nothing else, so moving `takeover` into
        // a sibling field would hide the one documented exit behind a field
        // nobody reads — the ethos rule 6 shape, introduced by a change made to
        // fix ethos rule 6. `cross_session_start_refuses_without_takeover_naming_the_owner`
        // caught exactly that in the first draft of this function.
        // THE FACTS GO IN THE SENTENCE, not only in the body (AF-183). Plenty
        // of callers print `.error` and nothing else — the same reason the
        // takeover escape stays here — and "(unattributed)" alone names nobody,
        // supports no decision, and reads identically whether the holder is a
        // script on this box or a person signed in from another host.
        //
        // NAMES WHAT IS ACTUALLY AT RISK (owner, 2026-08-28). This used to say
        // "would DESTROY its state (staged logins included)", which is wrong on
        // its most alarming term and fired regardless of the evidence below it.
        // A COMPLETED staged login lives on disk in
        // `playwright-auth/profiles/<name>/` — 24M for `atlas` — and survives
        // both a stop and a takeover: `stop_as` sends SIGTERM specifically so
        // storage flushes, SIGKILL is a last resort, and the ONLY
        // `remove_dir_all` on a profile is the explicit `delete_profile` verb.
        // Nothing on the start path touches it.
        //
        // What a takeover does destroy is open tabs and an auth flow that has
        // not persisted a cookie yet, which is exactly what the `idle` sentence
        // already says correctly. The headline overstating it is how a guard
        // trains people to ignore guards: The owner hit this on a browser held 18.1h
        // with ZERO tabs and was told staged logins were at stake.
        //
        // The refusal itself is UNCHANGED and still fires. Only the claim is
        // now one the code can support.
        "error": format!(
            "a browser is already running under {} — starting yours would replace it, losing \
             its OPEN TABS and any auth flow mid-completion. It is {idle}. Pass \
             {{\"takeover\": true}} to replace it deliberately, or drive the running one via \
             session-scoped verbs; `your_options` below spells out the non-destructive moves.",
            if named {
                format!("session '{owner}'")
            } else {
                origin.clause().unwrap_or_else(|| "session '(unattributed)'".to_string())
            }
        ),
        "running": {
            "profile": profile,
            "started_by": owner,
            // The one-output-two-states fix. Never infer this from the emptiness
            // of `started_by`, which is exactly the read that fails.
            "attribution": if named {
                "session".to_string()
            } else {
                "none — the holder sent no X-Amux-Session header, so it cannot be identified \
                 or messaged".to_string()
            },
            // WHERE IT CAME FROM, and whether we could tell (AF-183). `origin`
            // is never absent-by-omission: `origin_source` says which of the
            // three states produced it, so "we looked and found nothing" cannot
            // be read as "we did not look".
            "origin": origin.clause(),
            "origin_source": origin.label(),
            "started_at": started_at,
            "held_secs": held_s,
            "held_h": (held_h * 10.0).round() / 10.0,
            // `tabs_open` counts CDP TARGETS and always has; keeping it stable
            // rather than silently redefining it, because a consumer comparing
            // across versions would never see the change. `pages_open` is the
            // number a human means by "tabs" (AMUX-3711: 4 targets, 1 page).
            "tabs_open": tabs,
            "pages_open": pages.len(),
            "pages": pages.iter().map(|(t, h)| json!({"title": t, "host": h}))
                .collect::<Vec<_>>(),
            "pages_note": "host only, never the full URL: a sign-in URL carries its continue= \
                           and state parameters, and this body gets logged",
            "pid": pid,
        },
        "requested_by": requested_by.unwrap_or("(unattributed)"),
        "your_options": options,
    })
}

/// Map driver-layer failures: NotRunning is the caller's fixable state (409
/// + the fix), CDP trouble is the browser misbehaving (502).
pub(crate) fn driver_err(e: chrome::DriverError) -> Response {
    match e {
        chrome::DriverError::NotRunning => {
            // WHY it is gone and how to get it back, beside the refusal: a bare
            // "not running" after a reap or a restart sent a worker to debug
            // its connection (NetSuite, 2026-10-26).
            let last = chrome::LAST_EXIT.lock().ok().and_then(|g| g.clone())
                .or_else(|| chrome::persisted_last_exit(&chrome::amux_home()));
            let why = last.as_ref().and_then(|v| v.get("reason")).and_then(Value::as_str).map(str::to_owned);
            let profile = last.as_ref().and_then(|v| v.get("profile")).and_then(Value::as_str).unwrap_or("<profile>").to_owned();
            err(
                StatusCode::CONFLICT,
                json!({
                    "error": match &why {
                        Some(w) => format!("the browser is closed ({w}); start it again: POST /api/browser/start {{\"profile\":\"{profile}\"}} (amux browser start {profile})"),
                        None => "no amux-launched browser is running — POST /api/browser/start {\"profile\":\"...\",\"url\":\"...\"} first".to_string(),
                    },
                    "closed_because": why,
                    "last_exit": last,
                    "restart": format!("POST /api/browser/start {{\"profile\":\"{profile}\"}}  (logins on the profile survive)"),
                    "hint": "native driver verbs operate the Chrome started by /api/browser/start; \
                             GET /api/browser/status shows what is running. They never attach to a \
                             browser this server did not launch. `amux browser hold <profile> --for 2h` keeps one open for a long task.",
                }),
            )
        }
        chrome::DriverError::Cdp(e) => err(cdp_status(&e), json!({ "error": with_cause(&e) })),
    }
}

/// Relaunch `session`'s browser if the reaper released it recently.
///
/// `None`: nothing to resume, so the caller answers the usual 409. `Some(Ok)`:
/// relaunched, resolve again. `Some(Err)`: a relaunch was attempted and failed,
/// and the 409 says why. Never takes over a profile another lane now holds, and
/// re-checks profile scope, since the release may predate a scope change.
async fn relaunch_released(session: &str) -> Option<Result<(), Response>> {
    use crate::runtime_jobs::browser_reaper as reaper;
    let home = chrome::amux_home();
    let now = now_epoch();
    let rec = reaper::resumable(&reaper::read_released(&home), session, now, reaper::relaunch_window_s())?;
    if chrome::running_snapshot_for(&rec.profile).is_some() {
        tracing::info!(session, profile = %rec.profile, verdict = "browser_auto_relaunch_skipped",
            reason = "profile_now_running", measured = true, n_considered = 1,
            "browser: not resuming a released browser; its profile is running again");
        return None;
    }
    if let Err(denied) = super::browser_scope::profile_allowed(session, &rec.profile) {
        reaper::take_released(&home, session);
        return Some(Err(denied.response()));
    }
    let url = if rec.url.is_empty() { "about:blank" } else { rec.url.as_str() };
    match chrome::start(&home, &rec.profile, url, session, session, true).await {
        Ok(_) => {
            reaper::take_released(&home, session);
            tracing::info!(session, profile = %rec.profile, released_s_ago = now - rec.released_at,
                released_by = %rec.reason, verdict = "browser_auto_relaunched", measured = true,
                n_considered = 1, "browser: relaunched a released browser for its owner's next verb");
            Some(Ok(()))
        }
        Err(e) => {
            tracing::warn!(session, profile = %rec.profile, error = %e,
                verdict = "browser_auto_relaunch_failed", measured = true, n_considered = 1,
                "browser: could not relaunch a released browser");
            Some(Err(err(
                StatusCode::CONFLICT,
                json!({
                    "error": "your browser was released for inactivity and relaunching it failed",
                    "relaunch_error": with_cause(&e),
                    "profile": rec.profile,
                    "hint": "POST /api/browser/start {\"profile\":\"...\",\"url\":\"...\"} to start it yourself",
                }),
            )))
        }
    }
}

/// 504 for a CDP call that never answered, 400 for a page-side exception
/// (AMUX-98), 502 for everything else — a real transport/protocol failure
/// (AMUX-3672).
///
/// All three used to be 502, and `/api/logs/analyze` groups by (status,
/// method, target) — so "the browser is WEDGED", "the browser REJECTED our
/// call", and "the CALLER'S OWN SELECTOR was malformed" landed in the same
/// row and only the error body separated them. A wedged browser means
/// something else is wrong (a contended profile, a hung tab); a protocol
/// error usually means the caller asked for something impossible; a page
/// exception from a bad selector (e.g. Playwright-style `text=...` syntax
/// reaching a native `querySelector`) is a plain caller mistake — the same
/// class `click_outcome`'s NOELEMENT/NOTVISIBLE/STALE sentinels already
/// answer 400 for, just arriving as an exception instead of a string.
/// Splitting all three into different status codes makes them different
/// groups in every log view, for free.
///
/// Decided on the TYPE, never by matching the message: a status code that
/// depends on error wording breaks the first time someone rephrases it.
fn cdp_status(e: &anyhow::Error) -> StatusCode {
    // A pop-up holds the page: not a fault, and the caller can answer it.
    if e.downcast_ref::<crate::integrations::browser_keeper::DialogOpen>().is_some() {
        return StatusCode::CONFLICT;
    }
    if e.downcast_ref::<chrome::CdpTimeout>().is_some() {
        StatusCode::GATEWAY_TIMEOUT
    } else if e.downcast_ref::<chrome::PageException>().is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::BAD_GATEWAY
    }
}

/// The reply when a page is showing a pop-up: what it says and how to answer it.
fn dialog_reply(dialog: crate::integrations::browser_keeper::Dialog, during: bool) -> Response {
    let shown = dialog.json();
    let e = crate::integrations::browser_keeper::DialogOpen { dialog, during };
    err(StatusCode::CONFLICT, json!({
        "error": with_cause(&e), "dialog": shown,
        "code": if during { "dialog_open" } else { "dialog_blocking" },
    }))
}

/// Resolve session → page → connected CDP client, or the mapped error. A page
/// showing a pop-up answers nothing, so that is an error here; only the
/// `dialog` action goes on ([`connect_session_any`]).
pub(crate) async fn connect_session(
    session: &str,
    create_url: Option<&str>,
) -> Result<(chrome::DriverPage, chrome::CdpClient), Response> {
    let (page, cdp) = connect_session_any(session, create_url).await?;
    match crate::integrations::browser_keeper::dialog(&page.ws_url) {
        Some(d) => Err(dialog_reply(d, false)),
        None => Ok((page, cdp)),
    }
}

async fn connect_session_any(
    session: &str,
    create_url: Option<&str>,
) -> Result<(chrome::DriverPage, chrome::CdpClient), Response> {
    // A server restart leaves the browser running and the in-process handle
    // empty (AC-325). Re-adopt lazily HERE, on the path every verb takes, so a
    // sequence that spans a rebuild continues instead of reporting "no
    // amux-launched browser is running" about a browser that is right there.
    chrome::adopt_if_orphaned(&chrome::amux_home()).await;
    // PROFILE SCOPE (AMUX-5307). A lane that started nothing still drives the
    // one running browser (`port_for_session` rule 2), which may be on a
    // profile it may not use. `"amux"` and `"search"` are the anonymous tab
    // buckets, not a worker identity, so they are not checked here.
    if session != "amux" && session != "search" {
        if let Some(profile) = chrome::profile_for_session(session) {
            if let Err(denied) = super::browser_scope::profile_allowed(session, &profile) {
                return Err(denied.response());
            }
        }
    }
    let page = match chrome::resolve_page(session, create_url).await {
        Ok(p) => p,
        // RESUME A RELEASED BROWSER. The reaper closes a lane's browser after
        // 5 quiet minutes; the lane's next verb used to get this 409 (93 in 7
        // days). The login is on disk, so relaunch the same profile on the page
        // it was on, then carry on.
        Err(chrome::DriverError::NotRunning) => match relaunch_released(session).await {
            Some(Ok(())) => chrome::resolve_page(session, create_url).await.map_err(driver_err)?,
            Some(Err(resp)) => return Err(resp),
            None => return Err(driver_err(chrome::DriverError::NotRunning)),
        },
        Err(e) => return Err(driver_err(e)),
    };
    let first = match chrome::CdpClient::connect(&page.ws_url).await {
        Ok(cdp) => {
            crate::integrations::browser_keeper::keep(&page.ws_url).await;
            chrome::keep_awake(&page.ws_url);
            return Ok((page, cdp));
        }
        Err(e) => e,
    };
    // ONE retry, against a DIFFERENT target (AMUX-3708).
    //
    // A socket that will not open on a target Chrome is still listing means the
    // renderer is wedged, which `resolve_page` cannot see: it reads
    // `/json/list`, and a wedged tab is listed exactly like a healthy one. The
    // failing caller is the only thing in the system that knows which target is
    // bad, so it is the only thing that can say so.
    //
    // Bounded at one attempt on purpose. The recovery is "pick another tab, or
    // open one", and if THAT socket also fails the fault is Chrome or the CDP
    // port, which retrying cannot fix and which a 502 should report honestly
    // rather than hide behind a loop.
    let retried = chrome::resolve_page_avoiding(session, create_url, Some(&page.target_id)).await;
    if let Ok(p2) = retried {
        if p2.target_id != page.target_id {
            if let Ok(cdp) = chrome::CdpClient::connect(&p2.ws_url).await {
                crate::integrations::browser_keeper::keep(&p2.ws_url).await;
                chrome::keep_awake(&p2.ws_url);
                return Ok((p2, cdp));
            }
        }
    }
    // Report the FIRST error, not the retry's. The original names what actually
    // went wrong with the session's own tab; a second failure on a freshly
    // opened tab would describe a different target and send the reader after the
    // wrong one.
    tracing::warn!(
        "[browser] session {session:?} could not open a CDP socket on target {} and the rebind \
         did not recover: {first}",
        page.target_id
    );
    Err(err(
        StatusCode::BAD_GATEWAY,
        json!({ "error": with_cause(&first) }),
    ))
}

// ---------------------------------------------------------------------------
// Launch / lifecycle (native since RR-0092)
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct StartBody {
    #[serde(default)]
    profile: String,
    /// Why a route cannot do the job, if the caller wants the CDP port
    /// (cdp_proxy.rs). Without it `cdp_port` is withheld.
    #[serde(default)]
    cdp_reason: Option<String>,
    #[serde(default)]
    url: String,
    /// Same resolution as every driver verb. `start` needs it for the reason
    /// AC-336 exists: the tab Chrome opens for `url` has to be OWNED by the
    /// caller, or a peer adopts it.
    #[serde(default)]
    session: Option<String>,
    /// Viewport at launch (AMUX-3403). Both start-time guesses a caller
    /// naturally makes now work: `device` (same preset table as the viewport
    /// action) or `width`+`height`. Applied right after the tab opens, so
    /// start-at-phone-width is one call instead of start-then-action.
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    /// AMUX-3508: launch with no window (`--headless=new`), same profile
    /// dirs — log in headfully once, reuse the cookies headlessly forever.
    /// Omission defaults to headless so automation cannot steal desktop focus;
    /// an explicit false requests a headed (normally minimized) browser.
    #[serde(default)]
    headless: Option<bool>,
    /// Explicit consent to replace ANOTHER session's running browser
    /// (AMUX-3063). The browser is a machine singleton, so start stomps
    /// whoever staged it — on 2026-08-20 an unattributed default-profile
    /// start killed amux-gtm's staged NetSuite login mid-handoff. Without
    /// this flag, a cross-session start refuses and names the owner.
    #[serde(default)]
    takeover: bool,
    /// When another session already runs this profile, open a tab of the
    /// caller's own in that browser instead of refusing (or taking over).
    /// Non-destructive: the owner's tabs and browser are untouched, and a
    /// joiner's stop closes only its tab. The shared route asks for this so a
    /// busy profile no longer drops workers onto the stale CDP copy.
    #[serde(default)]
    join: bool,
    /// Close the caller's own browser on this profile and launch a new Chrome.
    /// Without it a start goes to `url` in the browser already open.
    #[serde(default)]
    fresh: bool,
    /// Every unknown field lands here and is echoed back as
    /// `ignored_fields` (the board API's pattern). Silently swallowing a
    /// misspelled or misplaced field manufactured "the feature does not
    /// work" evidence: two AF-18 validation probes measured a default
    /// viewport against ok:true responses whose viewport request had been
    /// dropped on the floor (AMUX-3403).
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}

// `HeaderMap` before `Json` — axum requires the body extractor last.
async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<StartBody>>,
) -> Response {
    let reason = body.as_ref().and_then(|Json(b)| b.cdp_reason.clone());
    let session = explicit_session(body.as_ref().and_then(|Json(b)| b.session.as_deref()), &headers)
        .unwrap_or_else(|| "owner".to_string());
    let mut body = body;
    let no_window = body.as_mut().is_some_and(|Json(b)| {
        let worker = explicit_session(b.session.as_deref(), &headers).unwrap_or_default();
        !worker.trim().is_empty() && keep_off_owner_screen(&worker, &b.profile, &mut b.headless)
    });
    let resp = start_inner(State(state.clone()), headers, body).await;
    let (parts, b) = resp.into_parts();
    let bytes = axum::body::to_bytes(b, 16 << 20).await.unwrap_or_default();
    let Ok(mut v) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    if let (true, Some(o)) = (no_window && parts.status.is_success(), v.as_object_mut()) {
        o.insert("window_note".into(), json!(format!("No window was opened: a worker's window would land on the owner's screen. \
            The page runs without one. To sign in, the owner uses the dashboard Browser tab (#browser={session}). \
            A page that needs a real window goes to the computer: {}", super::browser_next::TO_COMPUTER)));
    }
    super::cdp_proxy::gate(&state, &session, reason.as_deref(), &mut v, &[("/cdp_port", "/profile")]).await;
    (parts.status, Json(v)).into_response()
}

async fn start_inner(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<StartBody>>,
) -> Response {
    let Json(mut body) = body.unwrap_or_default();
    if let Some(r) = super::browser_takeover::gate(&headers, &resolve_session(body.session.as_deref(), &headers), "start", "") {
        return r;
    }
    // NO PROFILE NAMED -> THE DEFAULT IDENTITY, said out loud (2026-10-07).
    // Before, an empty name launched the grab-bag `default` profile, which is
    // how a lane paying a vendor landed on Brex's login page. Resolved before
    // the scope check, so a worker barred from the default is refused for it
    // rather than handed it.
    let mut profile_chosen_by: Option<&'static str> = None;
    if body.profile.trim().is_empty() {
        let worker = explicit_session(body.session.as_deref(), &headers).unwrap_or_default();
        let (p, why) = default_browser_profile(&worker);
        body.profile = p;
        profile_chosen_by = Some(why);
    }
    // Viewport request validated BEFORE launching — a 400 must not cost a
    // Chrome start, and the contract wording matches the viewport action's.
    let dev = body.device.as_deref().unwrap_or("").trim().to_lowercase();
    let named = VIEWPORT_DEVICES
        .iter()
        .find(|(n, ..)| *n == dev)
        .map(|(_, w, h)| (*w, *h));
    if !dev.is_empty() && named.is_none() {
        let mut names: Vec<&str> = VIEWPORT_DEVICES.iter().map(|(n, ..)| *n).collect();
        names.sort_unstable();
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("unknown device {dev:?} (one of {})", names.join(", ")) }),
        );
    }
    if body.width.is_some() != body.height.is_some() {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "width and height go together" }),
        );
    }
    let viewport_wh = named.or(match (body.width, body.height) {
        (Some(w), Some(h)) => Some((w, h)),
        _ => None,
    });
    let home = chrome::amux_home();
    let session = resolve_session(body.session.as_deref(), &headers);
    // ATTRIBUTION is explicit-only (amux-cloud's validation catch): the
    // tab-binding default must never become an ownership record or a
    // same-session match, or two anonymous callers stomp each other freely
    // and every anonymous refusal frames the default lane.
    let attrib = explicit_session(body.session.as_deref(), &headers);
    // PROFILE SCOPE (AMUX-5307). Checked before the takeover guard and before
    // any launch: a refused profile must not cost a Chrome start or displace a
    // running browser. Owner requests (no attribution) are always allowed.
    if let Err(denied) =
        super::browser_scope::profile_allowed(attrib.as_deref().unwrap_or(""), &body.profile)
    {
        return denied.response();
    }
    // A CHROME-SYNCED PROFILE NEEDS THE REAL KEYCHAIN (#568). Its copied
    // cookies are encrypted with the owner's "Chrome Safe Storage" key. Chrome
    // in --headless=new on macOS uses a mock keychain, cannot read them, drops
    // them on load and writes the emptied jar back: 7, 40 and 58 cookies became
    // 0, 0 and 1 after one headless start, signing out every worker on the
    // profile. Such a start launches headed and minimized to the Dock instead
    // (the publisher's way, never on the owner's screen), and is refused with
    // the way that works when a minimized window is not available.
    let asked_headless = body.headless.unwrap_or(true);
    let keychain = keychain_launch(
        asked_headless,
        crate::integrations::browser_login_sync::synced_from_chrome(&chrome::registry_load(&home), &body.profile),
        cfg!(target_os = "macos"),
        chrome::start_minimized_by_default(),
        chrome::headed_unavailable_reason().is_some(),
    );
    match keychain {
        KeychainLaunch::AsAsked => {}
        KeychainLaunch::HeadedMinimized => tracing::info!(profile = %body.profile,
            session = attrib.as_deref().unwrap_or(""), measured = true, n_considered = 1,
            verdict = "browser_synced_profile_headed_minimized",
            "browser: a Chrome-synced profile launches headed and minimized so its copied logins decrypt"),
        KeychainLaunch::Refuse => {
            tracing::warn!(profile = %body.profile, session = attrib.as_deref().unwrap_or(""), measured = true,
                n_considered = 1, verdict = "browser_synced_profile_headless_refused",
                "browser: a headless start of a Chrome-synced profile would delete its copied logins; refused");
            return err(StatusCode::CONFLICT, json!({
                "ok": false, "code": "synced_profile_needs_keychain",
                "error": format!("'{}' holds logins copied from the owner's Chrome. A headless Chrome on this host \
                    cannot decrypt them and deletes them on load, signing out every worker on the profile.", body.profile),
                "next": "Turn minimized starts back on (AMUX_BROWSER_START_MINIMIZED=1, so the profile opens headed and \
                    minimized to the Dock), start it headed from the dashboard Browser tab, or use a profile that is not \
                    synced from Chrome.",
            }));
        }
    }
    let launch_headless = asked_headless && keychain != KeychainLaunch::HeadedMinimized;
    // TAKEOVER GUARD (AMUX-3063). One browser per machine means start REPLACES
    // whatever is running — including another session's staged, logged-in
    // page. Refuse a cross-session replace unless the caller says takeover
    // out loud, and name the owner in the refusal so the caller knows whose
    // work they are about to destroy. Adopt first so a browser surviving a
    // server restart is guarded too, not just one this process spawned.
    chrome::adopt_if_orphaned(&home).await;
    // THIS PROFILE ONLY (AMUX-3828). A browser on a different profile is a
    // legitimate neighbour: two workers on two profiles must both run, which is
    // the whole point. The conflict question is per user_data_dir, never global.
    let want_profile = body.profile.clone();
    if let Some((r_profile, r_owner, r_started, r_pid, r_port)) =
        chrome::running_snapshot_for(&want_profile)
    {
        // Same-session requires BOTH sides attributed and equal. An
        // unattributed caller matches nothing — anonymity forfeits the
        // shortcut, including against an unattributed owner (two anonymous
        // callers are not one session).
        let same = attrib
            .as_deref()
            .is_some_and(|a| !r_owner.is_empty() && a == r_owner);
        if !same && !body.takeover && body.join {
            if let Some(joiner) = attrib.as_deref() {
                return match chrome::join_running(joiner, &r_profile, "about:blank").await {
                    Ok(page) => {
                    // Navigate through CDP and wait for the page to settle, as
                    // a normal start does: a URL handed to /json/new left the
                    // joined tab on about:blank (found by browser-goal-e2e).
                    let mut url_now = body.url.clone();
                    if !body.url.is_empty() {
                        match connect_session(joiner, None).await {
                            Ok((_, mut cdp)) => {
                                if let Err(e) = chrome::navigate_and_settle(&mut cdp, &body.url).await {
                                    tracing::warn!(session = joiner, url = %body.url, error = %e, verdict = "browser_join_navigate_failed",
                                        measured = true, n_considered = 1, "joined tab opened but its first navigation failed");
                                    url_now = "about:blank".into();
                                }
                            }
                            Err(_) => url_now = "about:blank".into(),
                        }
                    }
                    Json(json!({
                        "ok": true, "joined": true, "profile": r_profile, "owner": r_owner,
                        "cdp_port": page.cdp_port, "target": page.target_id, "url": url_now,
                        "note": "joined the browser already running this profile, in a tab of your own; stop closes only that tab",
                    })).into_response()
                    }
                    Err(e) => {
                        let e = match e { chrome::DriverError::NotRunning => "the browser stopped before the join".to_string(), chrome::DriverError::Cdp(c) => c.to_string() };
                        tracing::warn!(session = joiner, profile = %r_profile, error = %e, measured = true, n_considered = 1,
                            verdict = "browser_join_failed", "could not join the running browser; falling back to the takeover refusal");
                        err(StatusCode::CONFLICT, json!({
                            "error": format!("this profile is running under session {r_owner:?} and joining it failed: {e}"),
                            "running": {"profile": r_profile, "started_by": r_owner, "pid": r_pid},
                            "join_failed": true,
                        }))
                    }
                };
            }
        }
        if !same && !body.takeover {
            // ASK THE BROWSER WHAT IT IS DOING (AMUX-3610). The refusal used to
            // name an owner and stop, which leaves a caller facing an
            // unattributed holder with no non-destructive move at all: block
            // forever, or destroy state nobody can vouch for. `cdp_list` has its
            // own 3s timeout, and a failure degrades the FIELD to null rather
            // than the refusal — a wedged CDP must not turn a 409 into a hang.
            let listed = chrome::cdp_list(r_port).await.ok();
            let tabs = listed.as_ref().and_then(|v| v.as_array().map(|a| a.len()));
            // KEEP THE ARRAY (AMUX-3711). This used to take `.len()` here and
            // drop the rest, which threw away the only evidence that can decide
            // the question a line before building the refusal that asks it.
            let pages = listed
                .as_ref()
                .and_then(|v| v.as_array())
                .map(|a| summarize_pages(a))
                .unwrap_or_default();
            // NOTHING TO LOSE IS NOT A CONFLICT (owner, 2026-08-28 12:39: "the
            // browser shit needs to be more intuitive"). He hit this refusal
            // TWICE in twenty minutes against a browser held 18+ hours with
            // ZERO tabs, and the second time the wording was already accurate.
            // Accuracy was not the problem: being made to read a paragraph and
            // adjudicate a judgement call, to open a browser, when the honest
            // answer to "what would this destroy" is NOTHING.
            //
            // The evidence to decide is already in hand three lines up, and
            // this file already draws the conclusion in prose — the Some(n)
            // arm of the refusal says "ZERO real pages open ... so there is no
            // page state to lose". It said it and then refused anyway.
            //
            // So: no real pages, CDP answered, and held past the grace window
            // -> take it over and SAY SO, rather than asking a human to
            // approve the obvious. Every condition is load-bearing:
            //   pages.is_empty() — a single real page is state, and the
            //     tab-count arm of the refusal exists because "4 tabs" was
            //     once one live Google sign-in.
            //   tabs.is_some()   — CDP silence is NOT zero (this file's own
            //     distinction). Unknown means refuse, as before.
            //   held > grace     — a browser started seconds ago by another
            //     lane has not opened its first tab yet; without this, a race
            //     between two starts resolves by stomping.
            let grace_s = std::env::var("AMUX_BROWSER_IDLE_TAKEOVER_S")
                .ok()
                .and_then(|v| v.trim().parse::<i64>().ok())
                .unwrap_or(600);
            let held_s = (now_epoch() - r_started).max(0);
            if pages.is_empty() && tabs.is_some() && held_s > grace_s {
                tracing::info!(
                    profile = %r_profile, owner = %r_owner, held_s, pid = r_pid,
                    requested_by = attrib.as_deref().unwrap_or("(unattributed)"),
                    "browser: auto-takeover — holder had ZERO real pages and was past the \
                     idle grace window, so the start proceeded without asking (AMUX-3828)"
                );
            } else {
                return err(
                    StatusCode::CONFLICT,
                    takeover_refusal(
                        &r_profile,
                        &r_owner,
                        r_started,
                        r_pid,
                        tabs,
                        &pages,
                        now_epoch(),
                        attrib.as_deref(),
                        // Only for an UNATTRIBUTED holder. A named one is already
                        // messageable, so a db read there would buy nothing and the
                        // NotLooked state says exactly that rather than implying a
                        // lookup came back empty.
                        if r_owner.trim().is_empty() {
                            lookup_start_origin(&state.store, r_started)
                        } else {
                            StartOrigin::NotLooked
                        },
                    ),
                );
            }
        }
        if !same {
            tracing::warn!(
                requested_by = %attrib.as_deref().unwrap_or("(unattributed)"),
                owner = %r_owner, profile = %r_profile, pid = r_pid,
                "browser TAKEOVER: replacing another session's running browser (explicit takeover flag)"
            );
        }
    }
    let mine = attrib.as_deref().is_some_and(|a| {
        chrome::running_snapshot_for(&body.profile).is_some_and(|(_, owner, ..)| owner == a)
    });
    let open = if mine && !body.fresh {
        chrome::reuse(&body.profile, &body.url, &session, launch_headless).await
    } else {
        None
    };
    let started = match open {
        Some(info) => Ok(info),
        None => chrome::start(&home, &body.profile, &body.url, &session, attrib.as_deref().unwrap_or(""), launch_headless).await,
    };
    match started {
        Ok(info) => {
            let mut v = serde_json::to_value(&info).unwrap_or_else(|_| json!({}));
            v["ok"] = json!(true);
            v["headless"] = json!(launch_headless);
            if keychain == KeychainLaunch::HeadedMinimized {
                v["headless_overridden"] = json!({
                    "why": "this profile holds logins copied from the owner's Chrome, and a headless Chrome on this host cannot decrypt them",
                    "launched": "headed, minimized to the Dock",
                });
            }
            // Apply the requested viewport to the tab start just opened —
            // same CDP call as the viewport action. A failure here degrades
            // the FIELD (`viewport_error`), never the start: the browser is
            // up either way, and the caller can retry via the action.
            if let Some((w, h)) = viewport_wh {
                match connect_session(&session, None).await {
                    Ok((page, mut cdp)) => {
                        match crate::integrations::browser_keeper::set_size(&page.ws_url, w, h).await {
                            Ok(_) => {
                                let seen = cdp
                                    .eval("({w:window.innerWidth,h:window.innerHeight})", 10)
                                    .await
                                    .unwrap_or(Value::Null);
                                v["viewport"] = json!({ "w": w, "h": h, "measured": seen });
                            }
                            Err(e) => v["viewport_error"] = json!(e),
                        }
                    }
                    Err(_) => {
                        v["viewport_error"] =
                            json!("could not attach to the started tab to apply the viewport — retry with the viewport action")
                    }
                }
            }
            // MINIMISED BY DEFAULT (AMUX-4357): chrome::start fires a background
            // task that minimises the window right after CDP answers, so it is
            // off the owner's screen a beat after it appears. Off with
            // AMUX_BROWSER_START_MINIMIZED=0. The pointer notes it so a caller
            // that wants the window can raise it with `amux browser identify`.
            let headless = launch_headless;
            let minimized = !headless && chrome::start_minimized_by_default();
            v["desktop"] = json!(start_desktop(headless, minimized));
            if let Some(p) = headed_launch_pointer(headless, minimized, &body.profile) {
                v["tell_the_human"] = json!(p);
            }
            // Echo what was dropped (AMUX-3403): an accepted-and-ignored
            // field reads as "the feature does not work" to every caller who
            // guessed the contract. Same pattern as the board API's
            // ignored_fields.
            if !body.extra.is_empty() {
                v["ignored_fields"] = json!(body.extra.keys().collect::<Vec<_>>());
                v["ignored_note"] = json!(
                    "not part of POST /api/browser/start and did nothing; viewport at start is device or width+height"
                );
            }
            if body.headless == Some(false) {
                if let Some(why) = chrome::headed_unavailable_reason() {
                    v["headless_fallback"] = json!({
                        "why": why,
                        "sign_in_via": "dashboard Browser tab live view (headless page, same profile dir)",
                    });
                }
            }
            record_browser_event(
                &state,
                attrib.as_deref(),
                &session,
                "started",
                json!({
                    "profile": body.profile,
                    "requested_url": audit_url(&body.url),
                    "url": v.get("launch_url").and_then(Value::as_str).map(audit_url),
                    "headless": launch_headless,
                    "pid": v.get("pid"),
                    "cdp_port": v.get("cdp_port"),
                }),
            )
            .await;
            if let (Some(why), Some(o)) = (profile_chosen_by, v.as_object_mut()) {
                o.insert("profile".into(), json!(body.profile));
                o.insert("profile_chosen_by".into(), json!(why));
            }
            Json(v).into_response()
        }
        Err(e) => {
            let (status, body) = start_failure(&e);
            err(status, body)
        }
    }
}

/// 409 for a launch the CALLER can resolve, 502 for one that genuinely failed.
///
/// AF-381: `start` mapped every launch failure to 502, so "another Chrome
/// already holds this --user-data-dir" — whose own hint says "Try again, or GET
/// /api/browser/status and stop it first" — went out as "the upstream is broken,
/// your request was fine". A client that retries on 5xx retries a conflict that
/// will not clear itself, and 5xx is what alerting keys on, so a resolvable
/// state inflated the error budget of a server behaving correctly.
///
/// 409 rather than 400 because it matches the taxonomy this file already has:
/// `driver_err` answers 409 for `NotRunning`, the other state the caller fixes
/// by acting on the browser rather than by changing the request.
///
/// Decided on the TYPE, exactly as `cdp_status` above states and for the same
/// reason: this error's message is a hint someone will reword, and a status that
/// depends on wording breaks the first time they do.
fn start_status(e: &anyhow::Error) -> StatusCode {
    if e.downcast_ref::<chrome::ProfileDelegated>().is_some()
        || e.downcast_ref::<chrome::ExternalProfileInUse>().is_some()
    {
        StatusCode::CONFLICT
    } else if e.downcast_ref::<chrome::ProfileMissing>().is_some() {
        // AMUX-4638: the request named a profile that does not exist. The
        // caller fixes that by changing the request, so it is a 404, and a 5xx
        // here sent a typo to every error sweep as a broken browser.
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_GATEWAY
    }
}

/// Status plus machine-readable launch verdict. The external-profile conflict
/// is the one state where an undifferentiated error string is actively unsafe:
/// retrying it opens another tab in the human's Chrome. Keep the ordinary
/// failure shape unchanged; enrich only the typed pre-spawn refusal.
fn start_failure(e: &anyhow::Error) -> (StatusCode, Value) {
    start_failure_in(e, &chrome::amux_home())
}

fn start_failure_in(e: &anyhow::Error, home: &std::path::Path) -> (StatusCode, Value) {
    let status = start_status(e);
    let mut body = json!({ "error": with_cause(e) });
    // GitHub #468: a missing profile named no way forward, so one worker
    // retried the same start 132 times in a week. Name the profiles that exist.
    if let Some(missing) = e.downcast_ref::<chrome::ProfileMissing>() {
        let names: Vec<String> = chrome::list_profiles(home, false).into_iter().map(|p| p.name).collect();
        tracing::warn!(target: "browser", profile = %missing.profile, n_profiles = names.len(),
            verdict = "browser_profile_missing", measured = true, n_considered = names.len(),
            "browser start named a profile with no directory; the refusal lists the ones that exist");
        body["error_code"] = json!("browser_profile_missing");
        body["retryable"] = json!(false);
        body["profile"] = json!(missing.profile);
        body["profiles"] = json!(names);
        body["pick_with"] = json!("amux browser for <url> names the one profile for a site");
    }
    if let Some(conflict) = e.downcast_ref::<chrome::ExternalProfileInUse>() {
        body["error_code"] = json!("human_chrome_profile_in_use");
        body["retryable"] = json!(false);
        body["spawned"] = json!(false);
        body["profile"] = json!(conflict.profile);
        body["lock_owner_pid"] = json!(conflict.owner_pid);
        body["user_data_dir"] = json!(conflict.user_data_dir.display().to_string());
        body["use_instead"] = json!({
            "live_browser": "/chrome-cdp after enabling chrome://inspect/#remote-debugging",
            "saved_profile": "fully quit Chrome, then retry POST /api/browser/start once"
        });
    }
    (status, body)
}

/// `cdp_port` here is gated (cdp_proxy.rs): withheld unless the caller says
/// why a route cannot do the job, and then a logged proxy port. The rest of
/// the status is unchanged.
async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let resp = status_inner().await;
    let (parts, b) = resp.into_parts();
    let bytes = axum::body::to_bytes(b, 16 << 20).await.unwrap_or_default();
    let Ok(mut v) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    let reason = q.get("cdp_reason").cloned();
    let session = explicit_session(None, &headers).unwrap_or_else(|| "owner".to_string());
    let n = v.get("browsers").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    let ptrs: Vec<(String, String)> = std::iter::once(("/cdp_port".to_string(), "/profile".to_string()))
        .chain((0..n).map(|i| (format!("/browsers/{i}/cdp_port"), format!("/browsers/{i}/profile"))))
        .collect();
    let refs: Vec<(&str, &str)> = ptrs.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    super::cdp_proxy::gate(&state, &session, reason.as_deref(), &mut v, &refs).await;
    (parts.status, Json(v)).into_response()
}

async fn status_inner() -> Response {
    // Adopt BEFORE reading (AMUX-3414): status is the first place anyone looks
    // after a death, and it was the one verb that never ran the adopt — so a
    // browser surviving a restart read as "running": false here while every
    // driver verb would have found it, and a browser that DIED with the old
    // server left its corpse-record untriggered because nothing on the
    // observability path opened the running-file.
    chrome::adopt_if_orphaned(&chrome::amux_home()).await;
    // Read the registry under the lock, then drop it before any await —
    // holding a std::sync::Mutex across an await point deadlocks the runtime.
    // EVERY BROWSER (AMUX-3828). `browsers` is the real answer now; the
    // top-level single-browser fields below are kept and describe the FIRST
    // one, because the SPA and the CLI read them and a shape change would break
    // both. `browser_count` is what tells a reader the top level is a summary
    // rather than the whole truth (ethos rule 4: an omission announces itself).
    let all = chrome::running_all();
    let snapshot = all
        .first()
        .map(|(p, o, st, _pid, port, _lv)| (p.clone(), *port, *st, o.clone()));
    // AMUX-3414: why the LAST browser is gone. In-memory, so a server restart
    // clears it — absent means "no exit recorded by this process", not "no
    // exit happened"; the field's note says so rather than letting the two
    // read identically.
    // AF-378: fall back to the PERSISTED record when this process has none.
    //
    // The in-memory one is correct and short-lived. The commonest death is
    // "killed alongside a server restart", which the adopt path records in the
    // NEW process, so the record survives the restart that caused the death and
    // is then erased by the NEXT one. On this box the builder swaps the server on
    // every commit, so the explanation usually evaporates before anyone asks.
    // Reported by tailspin: two browsers dying minutes apart, and all they saw
    // was ConnectionRefusedError on the CDP socket.
    //
    // The disk copy is tagged `from_disk` by `persisted_last_exit`, so a record
    // THIS server observed stays distinguishable from one it inherited.
    let last_exit = chrome::LAST_EXIT
        .lock()
        .expect("last-exit poisoned")
        .clone()
        .or_else(|| chrome::persisted_last_exit(&chrome::amux_home()));
    let Some((profile, cdp_port, started_at, started_by)) = snapshot else {
        return Json(json!({
            "running": false,
            "last_exit": last_exit,
            "last_exit_note": "in-memory first, then the persisted copy (tagged from_disk); null means no exit has been recorded at all",
            // THE COUNTERS BELONG HERE TOO (AMUX-3886 follow-up). Both used to
            // appear only in the running branch, so they vanished in exactly
            // the state they describe: a browser that died leaves `running:
            // false`, and "how many times did a verb find a corpse" is the
            // question you ask AFTER that, not during. Found by reading the
            // live endpoint for the evidence on this card's own close and
            // getting three keys back.
            "stale_binding_recoveries":
                chrome::STALE_BINDING_RECOVERIES.load(std::sync::atomic::Ordering::Relaxed),
            "dead_browser_recoveries":
                chrome::DEAD_BROWSER_RECOVERIES.load(std::sync::atomic::Ordering::Relaxed),
            "recoveries_note": "in-memory; a server restart resets both to 0, so 0 means \
                                \"none since this process started\", not \"never\"",
        }))
        .into_response();
    };
    // Tabs are best-effort: a hung Chrome should degrade the field, not the
    // endpoint. `tabs: null` + `tabs_error` says "could not ask", which is a
    // different fact from "no tabs" (ethos rule 4).
    let (tabs, tabs_error) = match chrome::cdp_list(cdp_port).await {
        Ok(t) => (t, Value::Null),
        Err(e) => (Value::Null, json!(with_cause(&e))),
    };
    // THE REAP COUNTDOWN, VISIBLE (AMUX-3829, second pass). It used to live only
    // in the reaper's process memory, so a reaper about to fire and one that
    // could never fire looked identical from outside — which is exactly how the
    // in-memory clock's restart bug survived being shipped.
    let idle = crate::runtime_jobs::browser_reaper::idle_ages(
        &chrome::amux_home(),
        crate::config::now_f64(),
    );
    let reap_after = crate::runtime_jobs::browser_reaper::reap_after_s();
    let ttl = crate::runtime_jobs::browser_reaper::ttl_s();
    let now_f = crate::config::now_f64();
    // Per-browser rows, so two workers can each see their own.
    let mut browsers: Vec<Value> = Vec::new();
    for (p, o, st, pid, port, last_verb) in &all {
        let t = chrome::cdp_list(*port).await.ok();
        let closes = crate::runtime_jobs::browser_reaper::closes_at(&chrome::amux_home(), p, *st, *last_verb);
        let age_s = now_f - *st as f64;
        let since_verb_s = now_f - *last_verb as f64;
        let ttl_remaining_s = if ttl > 0 {
            let r = ttl as f64 - age_s;
            if r > 0.0 {
                Some(r.round())
            } else {
                Some(0.0)
            }
        } else {
            None
        };
        let activity_reap = crate::runtime_jobs::browser_reaper::activity_reap_s();
        let activity_reap_val = if activity_reap == 0 {
            Value::Null
        } else {
            json!(activity_reap)
        };
        browsers.push(json!({
            "profile": p,
            "started_by": o,
            "started_at": st,
            "age_s": age_s.round(),
            "pid": pid,
            "cdp_port": port,
            "tabs": t.clone().unwrap_or(Value::Null),
            "tab_count": t.as_ref().and_then(|v| v.as_array().map(|a| a.len())),
            // Absent (null) when the profile is not currently empty, which is a
            // different fact from "empty for 0 seconds" and the one a reader
            // needs: null here means nothing is counting down.
            "idle_s": idle.get(p).map(|v| v.round()),
            "reap_after_s": if reap_after == 0 { Value::Null } else { json!(reap_after) },
            // TTL countdown: how many seconds until the hard TTL fires.
            // Null when AMUX_BROWSER_TTL_S=0 (TTL arm disabled).
            "ttl_remaining_s": ttl_remaining_s,
            "ttl_s": if ttl == 0 { Value::Null } else { json!(ttl) },
            // How long since any verb (navigate/screenshot/action) was called.
            "since_verb_s": since_verb_s.round(),
            "activity_reap_s": activity_reap_val,
            // WHEN amux will close it, and why: the soonest arm, or a hold
            // (`amux browser hold`). Null when no arm can close it.
            "closes_at": closes.0,
            "closes_in_s": closes.0.map(|t| (t - now_f as i64).max(0)),
            "closes_because": if closes.0.is_some() { json!(closes.1) } else { Value::Null },
            "held_until": crate::runtime_jobs::browser_reaper::hold_until(&chrome::amux_home(), p).filter(|u| *u as f64 > now_f),
        }));
    }
    Json(json!({
        "running": true,
        "browsers": browsers,
        "browser_count": all.len(),
        "profile": profile,
        "cdp_port": cdp_port,
        "started_at": started_at,
        "started_by": started_by,
        "tabs": tabs,
        "tabs_error": tabs_error,
        "last_exit": last_exit,
        // AMUX-3708. A wedged renderer leaves a target that `/json/list` still
        // reports as healthy, so nothing in `tabs` above can express it and the
        // recovery is invisible: the request that hit it 502s, the next one
        // succeeds, and the pair reads as a transient blip. Counting it makes a
        // browser that keeps wedging self-announcing instead of arriving as an
        // autofix card twice a week. In-memory, so a restart clears it — zero
        // means "none since this process started", which is why the note says so
        // rather than letting the two read identically.
        "stale_binding_recoveries":
            chrome::STALE_BINDING_RECOVERIES.load(std::sync::atomic::Ordering::Relaxed),
        "stale_binding_recoveries_note":
            "tabs Chrome still listed whose CDP socket would not open, so the session was \
             rebound. In-memory; a server restart resets it to 0.",
        // AMUX-3886. The other half of the same blindness: a browser whose
        // PROCESS is gone while the registry still names it. The exit monitor
        // polls at 5s, so every verb in that gap used to 502 with a cause-free
        // reqwest string; now the verb itself clears the corpse and counts it.
        // Read it BESIDE `last_exit`: a non-zero count with a `found dead on a
        // verb` reason means the monitor was not the thing that noticed.
        "dead_browser_recoveries":
            chrome::DEAD_BROWSER_RECOVERIES.load(std::sync::atomic::Ordering::Relaxed),
        "dead_browser_recoveries_note":
            "verbs that found the registry naming a browser whose process was gone, cleared it, \
             and answered 409 rather than 502. In-memory; a server restart resets it to 0.",
        // AMUX-5021: the SIBLING case, published beside it rather than folded in.
        // A wedged browser is ALIVE and unresponsive, which is the distinction
        // AMUX-3886 drew; one counter for both would erase it here, where a
        // reader goes to check which of the two happened.
        "wedged_browser_recoveries":
            chrome::WEDGED_BROWSER_RECOVERIES.load(std::sync::atomic::Ordering::Relaxed),
        "wedged_browser_recoveries_note":
            "verbs that found a browser ALIVE but with a dead CDP port, stopped it (SIGTERM \
             first, so the profile's cookies survive), and answered with the fixable state \
             rather than a 502 telling the operator to stop and start it themselves. \
             In-memory; a server restart resets it to 0.",
    }))
    .into_response()
}

/// What the lane that just started a browser should tell the human (AF-496).
///
/// amux launches Chrome into its OWN `--user-data-dir`, so a headed start puts a
/// SECOND, visually identical Chrome beside the human's — same icon, same frame,
/// no badge. Measured in a live onboarding session (2026-09-04): the user signed
/// into the wrong window, was corrected three times, and asked the question the
/// product could not answer ("it does look like two different browsers").
///
/// It goes in the reply to `start` because that is the moment the caller is
/// about to write "please log in" to a person, and it is the surface every
/// caller already reads without opting in (ethos rule 1).
///
/// Which desktop a browser ran on, named in every start and route result.
pub(crate) const DESKTOP_HEADLESS: &str = "headless: no window";
pub(crate) const DESKTOP_OWNER_SCREEN: &str = "owner screen";
pub(crate) const DESKTOP_OWNER_SCREEN_MINIMIZED: &str = "owner screen, minimized window";
pub(crate) const DESKTOP_SANDBOX: &str = "sandbox desktop (amux computer)";
/// The scoped switch that lets one worker open a visible window.
pub(crate) const OWNER_SCREEN_KEY: &str = "AMUX_BROWSER_OWNER_SCREEN";

/// How a start launches, given whether its profile holds logins copied from
/// the owner's Chrome (#568).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeychainLaunch {
    /// Launch the way the caller asked.
    AsAsked,
    /// Asked headless, launched headed and minimized, so the real keychain
    /// decrypts the copied cookies.
    HeadedMinimized,
    /// Asked headless, and no minimized window is available: refused, since a
    /// headless launch would delete the copied logins.
    Refuse,
}

/// Pure, so every arm is tested without a Chrome. `mock_keychain_headless`
/// is true where a headless Chrome cannot use the real keychain (macOS).
pub(crate) fn keychain_launch(
    headless: bool,
    synced_from_chrome: bool,
    mock_keychain_headless: bool,
    minimized_available: bool,
    headed_unavailable: bool,
) -> KeychainLaunch {
    if !headless || !synced_from_chrome || !mock_keychain_headless {
        KeychainLaunch::AsAsked
    } else if minimized_available && !headed_unavailable {
        KeychainLaunch::HeadedMinimized
    } else {
        KeychainLaunch::Refuse
    }
}

pub(crate) fn start_desktop(headless: bool, minimized: bool) -> &'static str {
    match (headless, minimized) {
        (true, _) => DESKTOP_HEADLESS,
        (false, true) => DESKTOP_OWNER_SCREEN_MINIMIZED,
        (false, false) => DESKTOP_OWNER_SCREEN,
    }
}

/// NEVER ON THE OWNER'S SCREEN BY DEFAULT (owner, 12-11: "worker clicks and
/// typing never land on the screen the owner is using"). A worker's start that
/// asks for a window runs without one, unless the owner switched that worker
/// on (AMUX_BROWSER_OWNER_SCREEN=1). True when a window was asked for and not
/// given. This was a 403 until 2026-12-24: 376 of 1,450 starts in 14 days, 323
/// of them followed by the same start again.
fn keep_off_owner_screen(worker: &str, profile: &str, headless: &mut Option<bool>) -> bool {
    // The server's own publisher (social posts through a signed-in page) is
    // not a worker: it needs a real, headed Chrome, because a page that reads
    // "HeadlessChrome" in the user agent gets a sign-in challenge (LinkedIn
    // signed the owner out on 2026-12-15). Its window launches minimized to
    // the Dock, so it is never on the owner's screen.
    let server_minimized = SERVER_DRIVE.try_with(|_| ()).is_ok() && chrome::start_minimized_by_default();
    if server_minimized && *headless == Some(false) {
        tracing::info!(session = worker, profile, measured = true, n_considered = 1,
            verdict = "browser_server_publisher_minimized",
            "browser: the server's own publisher opens a headed window, minimized to the Dock");
    }
    let off = window_off(headless, server_minimized, || owner_screen_allowed(&chrome::amux_home(), worker));
    if off {
        tracing::warn!(worker, profile, measured = true, n_considered = 1, verdict = "browser_window_not_opened",
            "browser: a worker asked for a visible window; started without one");
    }
    off
}

/// Pure half: turns a worker's window request into a start with no window,
/// unless it is the server's minimized publisher or a worker the owner
/// switched on for his screen.
fn window_off(headless: &mut Option<bool>, server_minimized: bool, owner_screen: impl FnOnce() -> bool) -> bool {
    let off = *headless == Some(false) && !server_minimized && !owner_screen();
    if off {
        *headless = Some(true);
    }
    off
}

/// Process env first, then worker > group > global, like every scoped switch.
fn owner_screen_allowed(home: &std::path::Path, worker: &str) -> bool {
    crate::environment::resolve_in(home, crate::environment::Scope::Lane(worker), OWNER_SCREEN_KEY,
        crate::environment::process(OWNER_SCREEN_KEY).as_deref())
        .map(|r| matches!(r.value.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

/// `None` for a headless launch: there is no window, so the sentence would be a
/// lie about the one state where it is easiest to believe.
fn headed_launch_pointer(headless: bool, minimized: bool, profile: &str) -> Option<String> {
    if headless {
        return None;
    }
    let opened = if minimized {
        "This opened a SECOND Chrome window and minimised it to the Dock (AMUX-4357), so it is \
         not on their screen; raised, it looks identical to their own."
    } else {
        "This opened a SECOND Chrome window beside their own and the two look identical."
    };
    Some(format!(
        "{opened} Before asking anyone to sign in, run `amux browser identify` (or POST \
         /api/browser/identify) — it raises the amux window and draws a blue bar across it \
         naming profile {profile:?}. A Chrome window WITHOUT that bar is theirs."
    ))
}

#[cfg(test)]
mod headed_pointer_tests {
    use super::*;

    #[test]
    fn a_headed_start_is_told_how_to_point_at_the_window_it_opened() {
        let p =
            headed_launch_pointer(false, false, "hubspot").expect("a headed start opens a window");
        assert!(
            p.contains("amux browser identify"),
            "the pointer names no verb: {p}"
        );
        assert!(
            p.contains("hubspot"),
            "the pointer does not name the profile: {p}"
        );
        assert!(
            p.contains("WITHOUT that bar is theirs"),
            "the pointer never says what an unlabelled window means, which is the answer"
        );
    }

    /// #568: a headless start of a Chrome-synced profile on macOS never
    /// launches headless, because that deletes the copied logins. It opens
    /// headed and minimized, or is refused when that is not available.
    #[test]
    fn a_chrome_synced_profile_never_launches_headless_where_that_drops_its_logins() {
        use KeychainLaunch::*;
        // (headless, synced, mac, minimized, no display) -> launch
        assert_eq!(keychain_launch(true, true, true, true, false), HeadedMinimized);
        assert_eq!(keychain_launch(true, true, true, false, false), Refuse, "minimized off: refuse, never headless");
        assert_eq!(keychain_launch(true, true, true, true, true), Refuse, "no display: refuse, never headless");
        assert_eq!(keychain_launch(false, true, true, true, false), AsAsked, "headed already uses the real keychain");
        assert_eq!(keychain_launch(true, false, true, true, false), AsAsked, "a profile not synced from Chrome is unchanged");
        assert_eq!(keychain_launch(true, true, false, true, false), AsAsked, "a host whose headless reads the keychain");
        let reg: serde_json::Map<String, Value> = serde_json::from_value(json!({
            "ethan": {"sync": {"from": "chrome", "sites": ["github.com"]}},
            "work": {"sync": {"from": "file"}},
            "plain": {},
        })).unwrap();
        use crate::integrations::browser_login_sync::synced_from_chrome;
        assert!(synced_from_chrome(&reg, "ethan"));
        assert!(!synced_from_chrome(&reg, "work") && !synced_from_chrome(&reg, "plain") && !synced_from_chrome(&reg, "missing"));
    }

    /// The one cell that can catch this being pasted everywhere: a headless
    /// launch has no window at all, and "run identify to see it" would be a
    /// confident instruction to look at nothing.
    #[test]
    fn a_headless_start_is_told_nothing_because_there_is_no_window() {
        let omitted: StartBody = serde_json::from_str("{}").unwrap();
        assert!(omitted.headless.unwrap_or(true));
        let headed: StartBody = serde_json::from_str(r#"{"headless":false}"#).unwrap();
        assert!(!headed.headless.unwrap_or(true));
        assert_eq!(headed_launch_pointer(true, false, "hubspot"), None);
    }
}

/// Which running browsers an `identify` addresses (AF-496).
///
/// Pure, because the interesting failure is the CHOICE, not the CDP call: a
/// caller with three browsers running and no profile named must not get one
/// arbitrary window raised, and a caller naming a profile that is not running
/// must be told WHICH are, or the refusal sends them back to the same two
/// identical windows they could not tell apart.
#[derive(Debug, PartialEq)]
pub(crate) enum IdentifyScope {
    /// No amux browser is running at all — so every Chrome on screen is the
    /// human's own, which is itself the answer.
    NothingRunning,
    /// A named profile that IS running: label it and raise it.
    Named(String),
    /// A named profile that is not running, plus what is.
    NotRunning { asked: String, running: Vec<String> },
    /// No profile named: label them ALL, so the windows sort themselves out by
    /// elimination. Raise only when there is exactly one — raising three in
    /// sequence leaves the LAST one in front, which answers the question
    /// wrongly rather than not answering it.
    All { profiles: Vec<String>, raise: bool },
}

fn identify_scope(asked: Option<&str>, running: &[String]) -> IdentifyScope {
    let asked = asked.map(str::trim).filter(|s| !s.is_empty());
    if running.is_empty() {
        return IdentifyScope::NothingRunning;
    }
    match asked {
        Some(a) if running.iter().any(|r| r == a) => IdentifyScope::Named(a.to_string()),
        Some(a) => IdentifyScope::NotRunning {
            asked: a.to_string(),
            running: running.to_vec(),
        },
        None => IdentifyScope::All {
            profiles: running.to_vec(),
            raise: running.len() == 1,
        },
    }
}

#[cfg(test)]
mod identify_scope_tests {
    use super::*;

    fn v(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn nothing_running_is_its_own_answer_and_never_an_error() {
        assert_eq!(identify_scope(None, &[]), IdentifyScope::NothingRunning);
        assert_eq!(
            identify_scope(Some("default"), &[]),
            IdentifyScope::NothingRunning
        );
    }

    #[test]
    fn a_named_running_profile_is_the_one_addressed() {
        assert_eq!(
            identify_scope(Some("hubspot"), &v(&["default", "hubspot"])),
            IdentifyScope::Named("hubspot".into())
        );
    }

    /// The refusal has to carry the inventory. Doron's whole problem was that
    /// he could not name the window; "no such profile" alone hands him back the
    /// same question.
    #[test]
    fn a_named_profile_that_is_not_running_still_names_what_is() {
        assert_eq!(
            identify_scope(Some("hubspot"), &v(&["default"])),
            IdentifyScope::NotRunning {
                asked: "hubspot".into(),
                running: v(&["default"])
            }
        );
    }

    #[test]
    fn one_browser_and_no_name_is_labelled_and_raised() {
        assert_eq!(
            identify_scope(None, &v(&["default"])),
            IdentifyScope::All {
                profiles: v(&["default"]),
                raise: true
            }
        );
    }

    /// THE CELL THIS FUNCTION EXISTS FOR. With several running, raising one is
    /// worse than raising none: the human asked "which is amux's" and a raise
    /// asserts a single answer to a question that has three. Label them all and
    /// let the unlabelled window be the human's by elimination.
    #[test]
    fn several_browsers_and_no_name_labels_every_one_and_raises_none() {
        assert_eq!(
            identify_scope(None, &v(&["default", "hubspot", "gmail"])),
            IdentifyScope::All {
                profiles: v(&["default", "hubspot", "gmail"]),
                raise: false
            }
        );
    }

    /// A blank or whitespace `profile` is "no profile", not a profile named "".
    /// A JSON client that sends `{"profile": ""}` for "unset" would otherwise
    /// get the NotRunning refusal every time.
    #[test]
    fn a_blank_profile_reads_as_unset() {
        assert_eq!(
            identify_scope(Some("   "), &v(&["default"])),
            IdentifyScope::All {
                profiles: v(&["default"]),
                raise: true
            }
        );
    }
}

/// The one-line answer, computed from what actually HAPPENED (AF-496).
///
/// Every argument is an outcome. The first live call of this endpoint said "the
/// amux window is now in front" over a raise that had failed with a real error,
/// because the verdict read the REQUEST (`raise` was asked for) rather than the
/// RESULT (`raised` came back 0). A summary a reader takes as the result of the
/// lines above must be computed from those lines, or it is an independent claim
/// sitting beside them that cannot disagree with them.
fn identify_verdict(
    labeled: usize,
    browsers: usize,
    raised: usize,
    raise_attempted: bool,
) -> String {
    if labeled == 0 {
        return "no window could be labelled — read `errors` on each browser below".into();
    }
    let bar = if browsers == 1 {
        "the amux window now carries a blue bar naming its profile".to_string()
    } else {
        format!("all {browsers} amux windows now carry a blue bar naming their profile")
    };
    let tail = "; a Chrome window WITHOUT one is your own";
    match (raise_attempted, raised) {
        (false, _) => format!("{bar}{tail}"),
        (true, 0) => format!(
            "{bar}{tail}. It could NOT be brought to the front — see `raise_error`; \
             find it by the bar instead"
        ),
        (true, n) => format!("{bar}{tail}. {n} of them raised to the front"),
    }
}

#[cfg(test)]
mod identify_verdict_tests {
    use super::*;

    /// THE CELL THIS FUNCTION EXISTS FOR, and the bug it was written over: the
    /// verdict must not claim a window is in front when the raise failed. The
    /// endpoint shipped saying exactly that, over a `raise_error` in the same
    /// payload.
    #[test]
    fn a_failed_raise_is_never_reported_as_a_window_in_front() {
        let v = identify_verdict(1, 1, 0, true);
        assert!(!v.contains("in front,"), "{v}");
        assert!(v.contains("could NOT be brought to the front"), "{v}");
        assert!(
            v.contains("raise_error"),
            "the reader is not told where the reason is: {v}"
        );
    }

    #[test]
    fn a_raise_that_worked_says_so() {
        let v = identify_verdict(1, 1, 1, true);
        assert!(v.contains("raised to the front"), "{v}");
        assert!(!v.contains("could NOT"), "{v}");
    }

    /// The multi-window case never attempts a raise, so its verdict must not
    /// mention one either way — the bar and the elimination rule ARE the answer.
    #[test]
    fn several_windows_are_answered_by_the_bar_and_the_elimination_rule() {
        let v = identify_verdict(3, 3, 0, false);
        assert!(v.contains("all 3 amux windows"), "{v}");
        assert!(v.contains("WITHOUT one is your own"), "{v}");
        assert!(
            !v.contains("front"),
            "no raise was attempted, so none should be mentioned: {v}"
        );
    }

    #[test]
    fn labelling_nothing_points_at_the_errors_rather_than_claiming_success() {
        let v = identify_verdict(0, 2, 0, false);
        assert!(v.contains("no window could be labelled"), "{v}");
        assert!(v.contains("errors"), "{v}");
    }
}

#[derive(Deserialize, Default)]
struct IdentifyBody {
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    session: Option<String>,
}

/// POST /api/browser/identify — make the amux window say that it is the amux
/// window (AF-496).
async fn identify(headers: HeaderMap, body: Option<Json<IdentifyBody>>) -> Response {
    let body = body.map(|Json(v)| v).unwrap_or_default();
    let asked_by = resolve_session(body.session.as_deref(), &headers);
    // Same reason `status` adopts first: a browser that survived a server
    // restart is not in this process's registry until something adopts it, and
    // "no browser is running" is the single most misleading answer this verb
    // could give a human looking straight at one.
    chrome::adopt_if_orphaned(&chrome::amux_home()).await;
    let all = chrome::running_all();
    let profiles: Vec<String> = all.iter().map(|(p, ..)| p.clone()).collect();
    let scope = identify_scope(body.profile.as_deref(), &profiles);

    let (targets, raise) = match &scope {
        IdentifyScope::NothingRunning => {
            return Json(json!({
                "ok": true,
                "identified": [],
                "running": 0,
                "verdict": "no amux browser is running, so every Chrome window on screen is your \
                            own. POST /api/browser/start {\"profile\":\"...\"} opens one.",
            }))
            .into_response();
        }
        IdentifyScope::NotRunning { asked, running } => {
            return err(
                StatusCode::NOT_FOUND,
                json!({
                    "error": format!("no amux browser is running on profile {asked:?}"),
                    "running_profiles": running,
                    "hint": "POST with no profile to label every amux window at once",
                }),
            );
        }
        IdentifyScope::Named(p) => (vec![p.clone()], true),
        IdentifyScope::All { profiles, raise } => (profiles.clone(), *raise),
    };

    let mut identified = Vec::new();
    for name in &targets {
        let Some((_, started_by, _, pid, port, _)) = all.iter().find(|(p, ..)| p == name).cloned()
        else {
            continue;
        };
        identified.push(chrome::identify_one(name, &started_by, pid, port, raise).await);
    }
    let labeled: usize = identified.iter().map(|i| i.labeled).sum();
    let pages: usize = identified.iter().map(|i| i.pages).sum();
    let raised: usize = identified.iter().filter(|i| i.raised).count();
    tracing::info!(
        asked_by,
        browsers = identified.len(),
        labeled,
        pages,
        raise_attempted = raise,
        raised,
        "browser: identify labelled the amux window(s) (AF-496)"
    );
    Json(json!({
        "ok": true,
        "identified": identified,
        "running": all.len(),
        // The number is the claim; `pages` is the denominator that says whether
        // it could have been higher (ethos rule 4). `labeled: 0, pages: 0` is a
        // browser with no page tab, which is a different fact from every tab
        // refusing the banner.
        "labeled": labeled,
        "pages": pages,
        // ATTEMPT AND OUTCOME, NAMED APART. The first live call of this endpoint
        // returned `raised: true` beside a per-browser `raised: false` and a
        // real `raise_error`, because the top-level field carried the REQUEST
        // and the nested one carried the RESULT under one name. Same word, same
        // payload, opposite meanings.
        "raise_attempted": raise,
        "raised": raised,
        "verdict": identify_verdict(labeled, identified.len(), raised, raise),
        "banner_ms": chrome::identify_banner_ms(),
    }))
    .into_response()
}

/// Which running browser a `/stop` request names (MHC-816).
///
/// Returns `(profile, started_by, pid)`, or None when the request does not
/// resolve to exactly one — in which case the caller must stop NOTHING.
///
/// A pure function over the registry snapshot so the selection can be tested
/// without killing a process: the defect was entirely in the selection, and a
/// test that had to spawn browsers to reach it would never have been written.
///
/// Order is most-specific first. `session` resolves only when that lane owns
/// exactly ONE browser; two browsers on one lane is the ambiguity this bug fed
/// on, so it is left unresolved rather than settled by picking either.
fn resolve_stop_target(
    running: &[(String, String, i64, u32, u16, i64)],
    want_profile: Option<&str>,
    want_pid: Option<u32>,
    want_session: Option<&str>,
) -> Option<(String, String, u32)> {
    let hit = running
        .iter()
        .find(|(p, _, _, _, _, _)| want_profile.is_some() && Some(p.as_str()) == want_profile)
        .or_else(|| {
            running
                .iter()
                .find(|(_, _, _, pid, _, _)| want_pid.is_some() && Some(*pid) == want_pid)
        })
        .or_else(|| {
            let mut owned = running.iter().filter(|(_, by, _, _, _, _)| {
                want_session.is_some() && Some(by.as_str()) == want_session
            });
            match (owned.next(), owned.next()) {
                (Some(one), None) => Some(one),
                _ => None,
            }
        })
        // A bare stop is unambiguous only when there is exactly one browser.
        .or_else(|| {
            if running.len() == 1 {
                running.first()
            } else {
                None
            }
        })?;
    Some((hit.0.clone(), hit.1.clone(), hit.3))
}

async fn stop(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let binding_session = resolve_session(body.get("session").and_then(Value::as_str), &headers);
    if let Some(r) = super::browser_takeover::gate(&headers, &binding_session, "stop", "") {
        return r;
    }
    // Explicit attribution only — the tab-binding default must not sign the
    // stop record as "amux" for an anonymous caller (amux-cloud's catch).
    let attrib = explicit_session(body.get("session").and_then(Value::as_str), &headers);
    let actor = attrib.as_deref().unwrap_or("(unattributed)");
    // A JOINED session owns a tab, not the browser: close that tab and stop
    // there. Checked before target resolution so a joiner's stop can never
    // resolve to (and kill) the owner's browser.
    if let Some(joiner) = attrib.as_deref() {
        if chrome::joined_profile(joiner).is_some() {
            if let Some((profile, tab)) = chrome::leave_joined(joiner).await {
                return Json(json!({
                    "ok": true, "stopped": true, "joined": true, "profile": profile, "closed_tab": tab,
                    "browser_left_running": true,
                })).into_response();
            }
        }
    }
    let home = chrome::amux_home();
    // RESOLVE THE TARGET FROM THE REQUEST (MHC-816).
    //
    // This handler used to read `running_all().into_iter().next()` purely to
    // LABEL the response, then call `stop_as`, which stops the OLDEST browser.
    // `running_all` is sorted NEWEST first. So the label and the kill were
    // sorted in opposite directions and, with more than one browser running,
    // were guaranteed to name different ones. The body's `pid`, `profile` and
    // `session` were never read at all.
    //
    // mixpeek-homepage-claude measured it twice on 2026-09-14: it stopped
    // another lane's browser while the caller's stayed alive, and the second
    // time the body named the caller's own pid and profile and it still killed
    // the other one. Victims were tailspin and ai-for-smbs.
    //
    // `stop_as`'s own doc says "The API layer always names one; this arm exists
    // for internal callers and tests". That was not true of this caller, which
    // is why the fallback arm was doing the fleet's stopping.
    let running = chrome::running_all();
    let want_profile = body
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let want_pid = body.get("pid").and_then(Value::as_u64).map(|p| p as u32);
    let want_session = body
        .get("session")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let target = resolve_stop_target(&running, want_profile, want_pid, want_session);

    let Some((profile, owner_of_target, target_pid)) = target else {
        // NOTHING IS STOPPED HERE, deliberately. Guessing is what killed two
        // lanes' browsers; an unresolvable stop names the candidates and lets
        // the caller say which. A bare stop with exactly one browser running is
        // still unambiguous and handled above.
        let candidates: Vec<Value> = running
            .iter()
            .map(|(p, by, _, pid, _, _)| json!({"profile": p, "started_by": by, "pid": pid}))
            .collect();
        tracing::warn!(
            stopped_by = %actor, n_running = running.len(),
            measured = true, n_considered = running.len(),
            verdict = "browser_stop_target_unresolved",
            "browser: stop names no resolvable target; stopping nothing (MHC-816)"
        );
        return err(
            StatusCode::CONFLICT,
            json!({
                "ok": false,
                "error": if running.is_empty() { "no browser is running" }
                         else { "several browsers are running and the request names none of them" },
                "code": "browser_stop_target_unresolved",
                "stopped": false,
                "candidates": candidates,
                "how_to_fix": "name one: {\"profile\": \"<profile>\"} or {\"pid\": <pid>}",
            }),
        );
    };

    // Route cleanup is conditional ownership, unlike an explicit operator stop.
    // A reaped browser may have been replaced by another lane during a cold build.
    if let Some(expected) = body.get("expected_started_by").and_then(Value::as_str) {
        if owner_of_target != expected || want_profile.is_some_and(|p| p != profile) {
            tracing::warn!(stopped_by=%actor, expected_started_by=%expected,
                actual_started_by=%owner_of_target, profile=%profile,
                verdict="browser_stop_ownership_changed", measured=true, n_considered=1,
                "browser: conditional route cleanup preserved a replaced browser");
            return err(StatusCode::CONFLICT, json!({"ok":false,"stopped":false,
                "code":"browser_stop_ownership_changed",
                "error":"the requested browser no longer belongs to this route"}));
        }
    }

    // Cross-session stop stays PERMITTED (a wedged browser must be cleanable
    // by whoever notices) but LOUD: the log and the response both name owner
    // and actor, so an anonymous stop can no longer read as a mystery death
    // (AMUX-3063's other half — the 09:05 stop had no actor on record). The
    // owner named here is now the owner of the browser actually being stopped.
    // An ANONYMOUS stop of a browser some lane owns is refused unless forced.
    // In the last log window four such stops closed other lanes' live browsers
    // (gs12-spend twice): a bare curl with no X-Amux-Session cannot be a
    // considered cleanup, it is a script that forgot who it is.
    let forced = body.get("force").and_then(Value::as_bool).unwrap_or(false);
    if !owner_of_target.is_empty() && attrib.is_none() && !forced {
        tracing::warn!(
            owner = %owner_of_target, profile = %profile, pid = target_pid,
            verdict = "browser_stop_unattributed_refused", measured = true, n_considered = 1,
            "browser: refused an unattributed stop of another lane's browser"
        );
        return err(
            StatusCode::CONFLICT,
            json!({
                "ok": false,
                "code": "browser_stop_unattributed",
                "error": format!("this browser belongs to {owner_of_target}; an unattributed stop would close it"),
                "stopped": false,
                "how_to_fix": "send X-Amux-Session: <your session> (or use `amux browser stop`), or add \"force\": true to stop it anyway",
            }),
        );
    }
    // AN ATTRIBUTED STOP OF ANOTHER LANE'S BROWSER NEEDS `force` TOO
    // (2026-11-03). amux joined mixpeek-homepage-claude's `ethan` browser in a
    // tab of its own; a deploy restarted the server, the in-memory join
    // registry was empty after it, and amux's stop of "its tab" fell through
    // to here and closed the owner's whole browser. A lane that means to clean
    // up a wedged browser it does not own says so with force.
    if !owner_of_target.is_empty() && attrib.is_some() && attrib.as_deref() != Some(owner_of_target.as_str()) && !forced {
        tracing::warn!(
            stopped_by = %actor, owner = %owner_of_target, profile = %profile, pid = target_pid,
            verdict = "browser_stop_not_owner_refused", measured = true, n_considered = 1,
            "browser: refused a stop of another lane's browser without force"
        );
        return err(
            StatusCode::CONFLICT,
            json!({
                "ok": false,
                "code": "browser_stop_not_owner",
                "error": format!("this browser belongs to {owner_of_target}, and {actor} has no joined tab in it (a joined tab is forgotten when the server restarts); stopping would close {owner_of_target}'s browser"),
                "stopped": false,
                "how_to_fix": "leave it running, or add \"force\": true to stop another lane's browser on purpose",
            }),
        );
    }
    let owner = Some(owner_of_target);
    if let Some(o) = owner.as_deref() {
        if attrib.as_deref() != Some(o) {
            tracing::warn!(
                stopped_by = %actor, owner = %o, profile = %profile, pid = target_pid,
                "browser: cross-session STOP of another session's browser"
            );
        }
    }
    let report = chrome::stop_profile_as(&home, &profile, attrib.as_deref().unwrap_or("")).await;
    let mut v = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
    v["ok"] = json!(true);
    v["stopped_by"] = json!(actor);
    if let Some(o) = owner {
        v["owner"] = json!(o);
    }
    record_browser_event(
        &state,
        attrib.as_deref(),
        &binding_session,
        "stopped",
        json!({
            "stopped": v.get("stopped").and_then(Value::as_bool).unwrap_or(false),
            "profile": v.get("profile"),
            "clean_exit": v.get("clean_exit"),
            "owner": v.get("owner"),
        }),
    )
    .await;
    Json(v).into_response()
}

#[derive(Deserialize, Default)]
struct ProfilesQuery {
    #[serde(default)]
    sizes: Option<String>,
}

/// What a profile actually HOLDS, read from its own cookie jar.
///
/// The owner, 2026-09-11: "the problem is the profiles are hard to know which to
/// use and how to use which". Measured that day: of 27 profiles, 7 had a label
/// and 6 had domains. Everything else was a bare name, so the only way to learn
/// what a profile was for was to launch it and look — which is also the one
/// thing that makes a profile unsafe to poke at, since a launch mutates the jar
/// and can log you out.
///
/// Hand-maintained metadata was already available and stayed empty for 20 of
/// 27, so asking people to fill it in harder is not the fix. These fields are
/// DERIVED on read: the jar is the ground truth about which sites a profile can
/// reach, it needs nobody to remember anything, and it cannot drift from what
/// the profile actually contains.
///
/// Read-only and copy-first: the live DB is never opened in place, because a
/// listing must not be able to disturb a login.
pub(crate) fn profile_contents(dir: &std::path::Path) -> (Option<i64>, Vec<String>) {
    let Some(rows) = jar_rows(dir) else {
        // Absent, not zero: an unreadable jar is not an empty one, and the two
        // must not render the same (ethos rule 4).
        return (None, Vec::new());
    };
    let mut by_host: std::collections::BTreeMap<&str, usize> = Default::default();
    for r in rows.iter() {
        *by_host.entry(&r.host).or_default() += 1;
    }
    let mut hosts: Vec<_> = by_host.into_iter().collect();
    hosts.sort_by_key(|h| std::cmp::Reverse(h.1));
    let hosts = hosts.into_iter().take(12).map(|(h, _)| h.trim_start_matches('.').to_string()).collect();
    (Some(rows.len() as i64), hosts)
}

/// The jar's live cookies and logins (integrations::browser_logins). None when
/// the jar exists but cannot be read.
pub(crate) fn profile_jar(dir: &std::path::Path) -> Option<crate::integrations::browser_logins::JarSummary> {
    jar_rows(dir).map(|r| crate::integrations::browser_logins::summarize(&r, chrono::Utc::now().timestamp()))
}

/// Every site this profile keeps when more sign-ins are added to it. `signed_in_to` names only
/// sites with a domain; a sign-in at localhost or an address is as much the profile's, so any
/// cookie there keeps it.
pub(crate) fn kept_sites(dir: &std::path::Path) -> Option<Vec<String>> {
    use crate::integrations::browser_logins::{site_of, summarize};
    let (rows, now) = (jar_rows(dir)?, chrono::Utc::now().timestamp());
    let bare = rows.iter().filter(|r| r.live(now) && site_of(&r.host).is_none()).map(|r| r.host.trim_start_matches('.').to_ascii_lowercase());
    let all: std::collections::BTreeSet<String> = summarize(&rows, now).signed_in_to().into_iter().chain(bare).collect();
    Some(all.into_iter().collect())
}

type JarRows = std::sync::Arc<Vec<crate::integrations::browser_logins::CookieRow>>;
/// When a jar was last written and its size: the same pair means the same rows.
type JarStamp = (std::time::SystemTime, u64);
static JARS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, (JarStamp, JarRows)>>> =
    std::sync::LazyLock::new(Default::default);

/// A profile's cookie rows (hosts, names and expiry; never a value), read again
/// only after the jar changed. Listing 334 profiles copied and opened each jar
/// twice per request: 12 to 17 s on the owner's Mac at every visit to the Browser
/// tab, and the profile picker stood blank meanwhile (2026-12-25).
fn jar_rows(dir: &std::path::Path) -> Option<JarRows> {
    let Some(db) = profile_cookie_db(dir) else {
        return Some(JarRows::default());
    };
    let stamp = std::fs::metadata(&db).and_then(|m| Ok((m.modified()?, m.len()))).ok()?;
    let jars = || JARS.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, rows)) = jars().get(&db).filter(|(s, _)| *s == stamp) {
        return Some(rows.clone());
    }
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // A name of its own: two listings at once shared one path and could read each other's jar.
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("amux-profile-jar-{}-{n}.sqlite", std::process::id()));
    let copied = std::fs::copy(&db, &tmp);
    let rows = copied.map_err(|e| with_cause(&e)).and_then(|_| crate::integrations::browser_logins::read_rows(&tmp).map_err(|e| with_cause(&e)));
    if let Err(e) = std::fs::remove_file(&tmp) {
        tracing::debug!(error = %e, "browser: the copy of a cookie jar was already gone");
    }
    match rows {
        Ok(rows) => {
            let rows = JarRows::new(rows);
            jars().insert(db, (stamp, rows.clone()));
            Some(rows)
        }
        Err(e) => {
            tracing::info!(jar = %db.display(), error = %e, measured = true, n_considered = 1, verdict = "browser_jar_unreadable",
                "browser: a profile's cookie jar could not be read; it is listed as unmeasured");
            None
        }
    }
}

/// (profile, why) for a worker that names none: the scoped setting
/// AMUX_BROWSER_DEFAULT_PROFILE (process env, then worker > group > global),
/// else the registry's primary profile, else `default`.
pub(crate) fn default_browser_profile(worker: &str) -> (String, &'static str) {
    let scoped = crate::environment::resolve(crate::environment::Scope::Lane(worker), "AMUX_BROWSER_DEFAULT_PROFILE");
    let reg = chrome::registry_load(&chrome::amux_home());
    crate::integrations::browser_logins::default_profile_for(scoped, &reg)
}

#[derive(Deserialize)]
struct ProfileForQuery {
    #[serde(default)]
    url: String,
    #[serde(default)]
    site: String,
    #[serde(default)]
    worker: Option<String>,
    #[serde(default)]
    identity: Option<String>,
    #[serde(default)]
    role: Option<String>,
}

/// GET /profile-for?url=... — the ONE profile a worker should use for a site,
/// whether it is signed in there, and why (2026-10-07). Answers for the
/// calling worker's scope (X-Amux-Session, or ?worker= for the owner asking
/// on a worker's behalf).
/// The profile for `site` as `worker` should use it: the selector behind both
/// `amux browser for` and a browser route started without a profile, so the
/// two can never disagree. Blocking (reads every profile's cookie jar).
/// Returns (choice, candidates considered, selection cards).
pub(crate) fn site_choice(
    worker: &str,
    site: &str,
    identity: Option<&str>,
    role: Option<&str>,
) -> (crate::integrations::browser_logins::Choice, usize, Vec<Value>) {
    use crate::integrations::browser_logins as bl;
    let home = chrome::amux_home();
    let list = chrome::list_profiles(&home, false);
    let chrome_dir = chrome::chrome_user_data_dir();
    let cands: Vec<bl::Candidate> = list
        .iter()
        .filter(|p| p.on_disk)
        .filter(|p| identity.is_none_or(|id| p.identity.eq_ignore_ascii_case(id)))
        .filter(|p| role.map_or(!matches!(p.role.as_str(), "test" | "deprecated"), |r| p.role == r))
        .map(|p| bl::Candidate {
            name: p.name.clone(),
            role: p.role.clone(),
            domains: p.domains.clone(),
            allowed: worker.is_empty() || super::browser_scope::profile_allowed(worker, &p.name).is_ok(),
            jar: profile_jar(&crate::integrations::browser::resolve_profile_dir(&home, &chrome_dir, &p.name)).unwrap_or_default(),
        })
        .collect();
    let (default_profile, _) = default_browser_profile(worker);
    let allowed: Vec<_> = cands.iter().filter(|c| c.allowed).collect();
    let default_profile = allowed.iter().find(|c| c.name == default_profile).or_else(|| allowed.first()).map(|c| c.name.as_str()).unwrap_or("");
    let choice = bl::resolve_for_site(site, &cands, default_profile);
    let cards: Vec<Value> = list.iter().filter(|p| cands.iter().any(|c| c.name == p.name)).map(profile_selection_card).collect();
    (choice, cands.len(), cards)
}

/// Registered profiles that match an explicit identity or role but hold no
/// browser data on this machine, so `site_choice` cannot offer them. Without
/// this the refusal said nothing matched while the registry named the exact
/// identity (personal@example.com -> ethan-personal, 2026-10-18).
fn unsynced_matches(list: &[chrome::BrowserProfile], identity: Option<&str>, role: Option<&str>) -> Vec<String> {
    if identity.is_none() && role.is_none() {
        return Vec::new();
    }
    list.iter()
        .filter(|p| !p.on_disk)
        .filter(|p| identity.is_none_or(|id| p.identity.eq_ignore_ascii_case(id)))
        .filter(|p| role.is_none_or(|r| p.role == r))
        .map(|p| p.name.clone())
        .collect()
}

/// `site_choice` for a URL, or None when the URL names no public site.
pub(crate) fn profile_for_url(worker: &str, url: &str) -> Option<crate::integrations::browser_logins::Choice> {
    let host = reqwest::Url::parse(url).ok()?.host_str()?.to_string();
    let site = crate::integrations::browser_logins::site_of(&host)?;
    Some(site_choice(worker, &site, None, None).0)
}

async fn profile_for(headers: HeaderMap, Query(q): Query<ProfileForQuery>) -> Response {
    use crate::integrations::browser_logins as bl;
    let raw = if q.site.trim().is_empty() { q.url.trim().to_string() } else { q.site.trim().to_string() };
    let host = reqwest::Url::parse(&raw)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| raw.split('/').next().unwrap_or("").to_string());
    let Some(site) = bl::site_of(&host) else {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "pass ?url=<https://...> or ?site=<domain> naming a public site" }),
        );
    };
    let worker = q.worker.clone().filter(|w| !w.trim().is_empty()).or_else(|| explicit_session(None, &headers)).unwrap_or_default();
    let home = chrome::amux_home();
    let w2 = worker.clone();
    let identity=q.identity.clone();
    let role=q.role.clone();
    if role.as_ref().is_some_and(|r|!bl::ROLES.contains(&r.as_str())) {return err(StatusCode::BAD_REQUEST,json!({"error":"unknown profile role"}));}
    let _ = home;
    let out = tokio::task::spawn_blocking(move || {
        let (choice, n, cards) = site_choice(&w2, &site, identity.as_deref(), role.as_deref());
        let unsynced = if choice.profile.is_empty() {
            unsynced_matches(&chrome::list_profiles(&chrome::amux_home(), false), identity.as_deref(), role.as_deref())
        } else {
            Vec::new()
        };
        (choice, site, n, cards, unsynced)
    })
    .await;
    match out {
        Ok((choice, site, n, cards, unsynced)) => {
            if choice.profile.is_empty() {
                if unsynced.is_empty() {
                    return err(StatusCode::NOT_FOUND, json!({"error":"no allowed profile matches the requested identity and role","measured":true,"n_considered":n,"choices":cards,"unsynced":unsynced}));
                }
                tracing::warn!(target: "amux::browser", site = %site, worker = %worker, unsynced = ?unsynced,
                    verdict = "browser_profile_unsynced", "the profile for this identity has no browser data on this machine");
                let names = unsynced.join(", ");
                return err(StatusCode::NOT_FOUND, json!({
                    "error": format!("{names} matches the requested identity and role but has no saved browser data on this machine, so it cannot be opened"),
                    "hint": format!("Do not substitute another identity. Ask the owner to sync or sign in {names} (amux browser create {} <url>), then retry.", unsynced[0]),
                    "measured": true, "n_considered": n, "choices": cards, "unsynced": unsynced}));
            }
            let api = bl::amux_api_for(&host);
            tracing::info!(target: "amux::browser", site = %site, worker = %worker, profile = %choice.profile,
                signed_in = choice.signed_in, measured = true, n_considered = n, amux_api = api.map(|a| a.0).unwrap_or(""),
                verdict = if api.is_some() { "browser_profile_resolved_api_named" } else { "browser_profile_resolved" },
                "browser profile chosen for a site");
            let mut v = serde_json::to_value(&choice).unwrap_or(Value::Null);
            if let Some(o) = v.as_object_mut() {
                if let Some((product, call)) = api {
                    o.insert("amux_api".into(), json!({"product": product, "use": call}));
                    o.insert("why".into(), json!(format!("{product} needs no browser: use {call}. {}", choice.why)));
                }
                o.insert("selection".into(),cards.iter().find(|c|c["name"]==choice.profile).cloned().unwrap_or(Value::Null));
                o.insert("choices".into(),json!(cards));
                o.insert("verified_live".into(),json!(false));
                o.insert("site".into(), json!(site));
                o.insert("worker".into(), json!(worker));
                o.insert("measured".into(), json!(true));
                o.insert("n_considered".into(), json!(n));
            }
            Json(v).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": with_cause(&e) })),
    }
}

#[derive(Deserialize)]
struct ProfileMetaBody {
    #[serde(alias = "profile")]
    name: String,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    identity: Option<String>,
    #[serde(default)]
    label: Option<String>,
    /// Replaces the registered domains when given.
    #[serde(default)]
    domains: Option<Vec<String>>,
    /// Opt into the login sync: {"from":"chrome","chrome_identity":"...",
    /// "sites":[...]}; `null` removes it. Only listed sites are ever copied.
    #[serde(default)]
    sync: Option<Value>,
}

/// POST /profile/meta — set a profile's declared role, identity, label and
/// domains in the registry. The derived fields (logins, signed_in_to) need no
/// maintenance; these are the ones a human decides.
async fn profile_meta(headers: HeaderMap, Json(b): Json<ProfileMetaBody>) -> Response {
    use crate::integrations::browser_logins as bl;
    let name = b.name.trim().to_string();
    if name.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "name is required" }));
    }
    if let Some(r) = b.role.as_deref() {
        if !bl::ROLES.contains(&r) {
            return err(StatusCode::BAD_REQUEST, json!({ "error": format!("role must be one of {:?}", bl::ROLES) }));
        }
    }
    let home = chrome::amux_home();
    let mut reg = chrome::registry_load(&home);
    let mut entry = match reg.get(&name) {
        Some(Value::Object(m)) => m.clone(),
        _ => serde_json::Map::new(),
    };
    entry.entry("domains").or_insert_with(|| json!([]));
    entry.entry("label").or_insert_with(|| json!(""));
    if let Some(r) = b.role { entry.insert("role".into(), json!(r)); }
    if let Some(i) = b.identity { entry.insert("identity".into(), json!(i.trim())); }
    if let Some(l) = b.label { entry.insert("label".into(), json!(l.trim())); }
    if let Some(sy) = b.sync {
        if sy.is_null() {
            entry.remove("sync");
        } else {
            let from_ok = sy.get("from").and_then(Value::as_str) == Some("chrome");
            let sites_ok = sy.get("sites").and_then(Value::as_array).is_some_and(|a| !a.is_empty() && a.iter().all(Value::is_string));
            let src_ok = sy.get("chrome_identity").and_then(Value::as_str).is_some()
                || sy.get("chrome_profile").and_then(Value::as_str).is_some();
            if !(from_ok && sites_ok && src_ok) {
                return err(StatusCode::BAD_REQUEST, json!({
                    "error": "sync must be {\"from\":\"chrome\", \"chrome_identity\" or \"chrome_profile\", \"sites\": [non-empty list]}",
                }));
            }
            entry.insert("sync".into(), sy);
        }
    }
    if let Some(d) = b.domains {
        let d: Vec<String> = d.into_iter().map(|x| x.trim().to_lowercase()).filter(|x| !x.is_empty()).collect();
        entry.insert("domains".into(), json!(d));
    }
    entry.insert("updated".into(), json!(chrono::Utc::now().timestamp()));
    let by = explicit_session(None, &headers).unwrap_or_else(|| "owner".into());
    entry.insert("updated_by".into(), json!(by));
    let v = Value::Object(entry);
    reg.insert(name.clone(), v.clone());
    if let Err(e) = chrome::registry_save(&home, &reg) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": with_cause(&e) }));
    }
    tracing::info!(target: "amux::browser", profile = %name, by = %by, role = v["role"].as_str().unwrap_or(""),
        measured = true, n_considered = 1, verdict = "browser_profile_meta_set", "browser profile metadata set");
    Json(json!({ "ok": true, "name": name, "entry": v })).into_response()
}

pub(crate) fn profile_selection_card(p:&chrome::BrowserProfile)->Value {
    let avoid=match p.role.as_str(){"test"=>"Synthetic QA only; never choose for real work", "deprecated"=>"Recovery or migration only; prefer a current identity", "personal"=>"Personal work only; do not substitute for the work identity", "restricted"=>"Use only for this task's explicitly authorized restricted accounts", "customer"=>"Only for this customer's work; never substitute for another customer",_=>"Confirm the account identity and site access before acting"};
    json!({"name":p.name,"identity":p.identity,"role":p.role,"use_for":p.label,"registered_sites":p.domains,"avoid":avoid,"on_disk":p.on_disk,"scope":"Use access.allowed_for_you; a descriptive label does not grant access"})
}

#[derive(Deserialize, Default)]
struct SyncLoginsBody {
    #[serde(default)]
    profile: Option<String>,
}

/// POST /sync-logins {profile?} — run the browser login sync now (the same
/// pass the background job runs), for one profile or all that opt in.
async fn sync_logins(body: Option<Json<SyncLoginsBody>>) -> Response {
    let only = body.and_then(|Json(b)| b.profile).filter(|p| !p.trim().is_empty());
    // Spawned, so a caller that hangs up does not stop a pass between the copy
    // and the check.
    match tokio::spawn(async move { crate::runtime_jobs::browser_login_sync::run_pass(only.as_deref()).await }).await {
        Ok(reports) => Json(json!({ "ok": true, "measured": true, "n_considered": reports.len(), "profiles": reports })).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": with_cause(&e) })),
    }
}

#[derive(Deserialize, Default)]
struct LoginWhereQuery {
    #[serde(default)]
    url: String,
}

/// GET /login-where?url= : which browser and profile holds a login for this
/// URL (AF-1947). Every Chrome profile and every saved amux profile, by
/// cookie names and counts; values are never read out.
async fn login_where(headers: HeaderMap, Query(q): Query<LoginWhereQuery>) -> Response {
    let url = q.url.clone();
    let Ok(Some((host, holders))) = tokio::task::spawn_blocking(move || crate::runtime_jobs::browser_login_sync::locate(&url)).await else {
        return err(StatusCode::BAD_REQUEST, json!({"error": "url must be an http(s) URL", "measured": false}));
    };
    let worker = explicit_session(None, &headers).unwrap_or_default();
    let (profile, _) = default_browser_profile(&worker);
    let reg = chrome::registry_load(&chrome::amux_home());
    let identity = reg.get(&profile).and_then(|e| e["sync"]["chrome_identity"].as_str().or(e["identity"].as_str())).map(str::to_string);
    let chrome_with: Vec<&crate::integrations::browser_login_sync::LoginHolder> = holders.iter().filter(|h| h.browser == "chrome" && h.login).collect();
    let amux_with: Vec<&crate::integrations::browser_login_sync::LoginHolder> = holders.iter().filter(|h| h.browser == "amux" && h.login).collect();
    let (verdict, advice) = if !chrome_with.is_empty() {
        ("login_in_chrome", format!(
            "Chrome profile {} holds login cookies for {host}. Copy it into the amux profile and prove it: amux browser sync {}",
            chrome_with.iter().map(|h| format!("{}{}", h.profile, h.account.as_deref().map(|a| format!(" ({a})")).unwrap_or_default())).collect::<Vec<_>>().join(", "),
            q.url))
    } else if !amux_with.is_empty() {
        ("login_in_amux_profile", format!(
            "amux profile {} holds login cookies for {host} (cookie names only; the page decides). Try: amux browser route start '{{\"profile\":\"{}\",\"url\":\"{}\"}}'",
            amux_with.iter().map(|h| h.profile.as_str()).collect::<Vec<_>>().join(", "), amux_with[0].profile, q.url))
    } else {
        ("no_login_anywhere", crate::runtime_jobs::browser_login_sync::where_to_sign_in(&holders, identity.as_deref(), &host))
    };
    tracing::info!(target: "amux::browser", host = %host, worker = %worker, verdict, chrome_with = chrome_with.len(), amux_with = amux_with.len(),
        measured = true, n_considered = holders.len(), "browser_login_where");
    Json(json!({
        "measured": true, "n_considered": holders.len(), "host": host, "verdict": verdict, "advice": advice,
        "evidence": "unexpired cookie names a browser would send to this host; only a page load proves a login",
        "holders": holders.iter().filter(|h| h.login).collect::<Vec<_>>(),
        "checked": holders,
    })).into_response()
}

/// Who may act on a browser profile's logins. A request naming no worker is
/// read as the owner downstream (AccessIndex with no worker allows every
/// profile), so it must carry the owner's proof. A request naming a worker
/// whose minted token is missing or wrong is refused here even while the
/// identity middleware only reports, since copying or loading the owner's
/// logins is the step a borrowed name would be used for.
pub(crate) fn unproven_caller_refusal(state: &AppState, headers: &HeaderMap, uri: &axum::http::Uri, worker: &str, what: &str) -> Option<Response> {
    if worker.trim().is_empty() {
        return super::land_approvals::owner_only(state, headers, uri, "browser_login_owner_only", what).err().map(|r| *r);
    }
    let token = headers.get(super::worker_identity::TOKEN_HEADER).and_then(|v| v.to_str().ok());
    if super::worker_identity::check(&crate::config::amux_home(), worker, token) == super::worker_identity::Check::Invalid {
        return Some(err(StatusCode::FORBIDDEN, json!({"ok": false, "verdict": "worker_unproven",
            "error": format!("this request names {worker} without {worker}'s worker token; send it with the amux CLI")})));
    }
    None
}

#[derive(Deserialize, Default)]
struct LoginCheckBody {
    #[serde(default)]
    url: String,
    #[serde(default)]
    profile: Option<String>,
}

/// POST /login-check {url, profile?} : load the URL in the amux profile and
/// say whether its session there is live (AF-1947). Cached 10 minutes.
async fn login_check(State(state): State<AppState>, OriginalUri(uri): OriginalUri, headers: HeaderMap, Json(b): Json<LoginCheckBody>) -> Response {
    let worker = explicit_session(None, &headers).unwrap_or_default();
    if let Some(refused) = unproven_caller_refusal(&state, &headers, &uri, &worker, "check a browser profile's login") {
        return refused;
    }
    let profile = b.profile.clone().filter(|p| !p.trim().is_empty()).unwrap_or_else(|| default_browser_profile(&worker).0);
    // The page loads with this profile's cookies, so a worker checks only a
    // profile it may use, as sync_url already requires for a copy.
    let access = super::browser_scope::AccessIndex::build(&super::session_verbs::home(), Some(worker.as_str()).filter(|w| !w.is_empty()));
    if access.for_profile(&profile)["allowed_for_you"] == json!(false) {
        return err(StatusCode::FORBIDDEN, json!({"ok": false, "verdict": "profile_not_allowed", "profile": profile,
            "error": format!("{worker} may not use amux profile {profile}")}));
    }
    let out = crate::runtime_jobs::browser_login_sync::check_live(&profile, &b.url).await;
    let code = if out["verdict"] == "bad_url" { StatusCode::BAD_REQUEST } else { StatusCode::OK };
    (code, Json(out)).into_response()
}

#[derive(Deserialize, Default)]
struct SyncSiteBody {
    #[serde(default)]
    url: String,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

/// POST /sync-site {url, profile?, from?, reason} : copy this URL's login from
/// the owner's Chrome into an amux profile now and load the page to prove it
/// (AF-1947). For the moment the owner says "I signed in to X", which the 6 h
/// pass of listed sites never reached.
async fn sync_site(State(state): State<AppState>, OriginalUri(uri): OriginalUri, headers: HeaderMap, Json(b): Json<SyncSiteBody>) -> Response {
    let worker = explicit_session(None, &headers).unwrap_or_default();
    if let Some(refused) = unproven_caller_refusal(&state, &headers, &uri, &worker, "copy a login from the owner's Chrome") {
        return refused;
    }
    let reason = b.reason.clone().unwrap_or_default();
    if reason.trim().len() < 12 {
        return err(StatusCode::BAD_REQUEST, json!({"error": "say why (reason, 12+ characters), such as the owner's message saying he signed in; it is logged with the copy", "verdict": "reason_required"}));
    }
    let profile = b.profile.clone().filter(|p| !p.trim().is_empty()).unwrap_or_else(|| default_browser_profile(&worker).0);
    let out = crate::runtime_jobs::browser_login_sync::sync_url(&profile, &b.url, b.from.as_deref(), &worker, reason.trim()).await;
    let code = match out["verdict"].as_str() {
        Some("bad_url") => StatusCode::BAD_REQUEST,
        Some("profile_not_allowed") | Some("held_for_scope") | Some("session_bound") => StatusCode::FORBIDDEN,
        Some("profile_running") => StatusCode::CONFLICT,
        _ => StatusCode::OK,
    };
    (code, Json(out)).into_response()
}

async fn profiles(headers: HeaderMap, Query(q): Query<ProfilesQuery>) -> Response {
    let with_sizes = q
        .sizes
        .as_deref()
        .is_some_and(|s| !s.is_empty() && s != "0");
    let home = chrome::amux_home();
    // Size walks touch a few hundred files per profile — off the runtime.
    let list =
        match tokio::task::spawn_blocking(move || {
            let list = chrome::list_profiles(&home, with_sizes);
            // The jars too, so the rows below only read what is remembered.
            let user_data = chrome::chrome_user_data_dir();
            for p in &list {
                jar_rows(&chrome::resolve_profile_dir(&home, &user_data, &p.name));
            }
            list
        }).await {
            Ok(l) => l,
            Err(e) => {
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": with_cause(&e) }),
                )
            }
        };
    let chrome_profiles = chrome::list_chrome_profiles();
    // THE TTL AND THE COUNTDOWN, BESIDE THE THING THEY DELETE. A reaper whose
    // only trace is a log line is one nobody knows about until a profile is
    // gone; `reap_in_days` on each row makes the schedule readable before it
    // fires, the same reason the idle arm publishes `idle_s`/`reap_after_s`.
    // Null means exempt, and `reap_exempt_reason` says which of the three
    // reasons applies rather than leaving the reader to infer it.
    let ttl_days = crate::runtime_jobs::browser_reaper::profile_ttl_days();
    let running: std::collections::HashSet<String> =
        chrome::running_all().into_iter().map(|(p, ..)| p).collect();
    let now = crate::config::now_f64();
    // WHO CAN USE EACH PROFILE (AMUX-5307). Discovery stays open to everyone;
    // this only annotates. `allowed_for_you` answers for the calling worker
    // (true for the owner, who is never refused).
    let you = explicit_session(None, &headers);
    let access = super::browser_scope::AccessIndex::build(
        &crate::api::session_verbs::home(),
        you.as_deref(),
    );
    let rows: Vec<Value> = list
        .iter()
        .map(|p| {
            let age_days = p.last_used.map(|lu| (now - lu as f64) / 86_400.0);
            let is_running = running.contains(&p.name);
            let exempt = if ttl_days == 0 {
                Some("ttl disabled (AMUX_PROFILE_TTL_DAYS=0)")
            } else if p.registered {
                Some("registered — a deliberate save, exempt at any age")
            } else if is_running {
                Some("a browser is running on this profile")
            } else if p.name == "default" {
                Some("the default profile is never deleted")
            } else if age_days.is_none() {
                Some("last-used time could not be read, so age is unknown")
            } else {
                None
            };
            let mut v = serde_json::to_value(p).unwrap_or(Value::Null);
            if let Some(o) = v.as_object_mut() {
                o.insert(
                    "age_days".into(),
                    json!(age_days.map(|d| (d * 10.0).round() / 10.0)),
                );
                o.insert("reap_exempt_reason".into(), json!(exempt));
                o.insert("access".into(), access.for_profile(&p.name));
                // `owner`/`description` only when a human recorded one in the
                // registry; `summary` below is the derived description.
                o.insert("owner".into(), json!(p.owner));
                // DERIVED, so discovery never depends on anyone having
                // remembered to describe a profile.
                let dir = crate::integrations::browser::resolve_profile_dir(
                    &chrome::amux_home(),
                    &chrome::chrome_user_data_dir(),
                    &p.name,
                );
                let (cookies, hosts) = profile_contents(&dir);
                let jar = profile_jar(&dir);
                // `signed_in_to` is the sites with a LIVE LOGIN cookie, not
                // every host with any cookie: a tracker and a dead session
                // used to read as signed in (mixpeek-finances, Brex, 2026-10-07).
                let cookies = jar.as_ref().map(|j| j.cookies).or(cookies);
                o.insert("cookies".into(), json!(cookies));
                o.insert("cookies_measured".into(), json!(cookies.is_some()));
                o.insert("cookies_expired".into(), json!(jar.as_ref().map(|j| j.cookies_expired)));
                o.insert("selection".into(),profile_selection_card(p));
                o.insert("authentication".into(),json!({"evidence":"unexpired_cookie_names","verified_live":false,"note":"Cookie names and expiry cannot prove that the site accepts the session."}));
                o.insert("signed_in_to".into(), json!(jar.as_ref().map(|j| j.signed_in_to()).unwrap_or_default()));
                o.insert("logins".into(), json!(jar.as_ref().map(|j| j.logins.clone()).unwrap_or_default()));
                o.insert("cookie_hosts".into(), json!(hosts));
                o.insert("empty".into(), json!(cookies == Some(0)));
                // One sentence a human can read in a list, without launching
                // anything. The label stays authoritative when somebody set
                // one; this only fills the silence.
                o.insert(
                    "summary".into(),
                    json!(match (cookies, hosts.first()) {
                        (Some(0), _) => "empty — no logins, nothing to reuse".to_string(),
                        (None, _) => "could not read this profile's cookie jar".to_string(),
                        (Some(n), Some(top)) => match jar.as_ref().map(|j| j.logins.len()) {
                            Some(0) => format!("{n} cookie(s), no live login (mainly {top})"),
                            Some(l) => format!("login-cookie candidates for {l} site(s): {}", jar.as_ref().map(|j| j.signed_in_to().into_iter().take(6).collect::<Vec<_>>().join(", ")).unwrap_or_default()),
                            None => format!("{n} cookie(s) across {} site(s); mainly {top}", hosts.len()),
                        },
                        (Some(n), None) => format!("{n} cookie(s), no host could be read"),
                    }),
                );
                o.insert(
                    "reap_in_days".into(),
                    json!(match (exempt, age_days) {
                        (None, Some(d)) =>
                            json!(((ttl_days as f64 - d).max(0.0) * 10.0).round() / 10.0),
                        _ => Value::Null,
                    }),
                );
            }
            v
        })
        .collect();
    // Best role first, deprecated last, so the first rows ARE the answer.
    let mut rows = rows;
    rows.sort_by(|a, b| {
        let ra = crate::integrations::browser_logins::role_rank(a["role"].as_str().unwrap_or(""));
        let rb = crate::integrations::browser_logins::role_rank(b["role"].as_str().unwrap_or(""));
        ra.cmp(&rb).then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
    });
    let (default_profile, default_why) = default_browser_profile(you.as_deref().unwrap_or(""));
    Json(json!({
        "profiles": rows,
        "default_profile": default_profile,
        "default_profile_chosen_by": default_why,
        "how_to_choose": "GET /api/browser/profile-for?url=<url> (or `amux browser for <url>`) names the one profile to use for a site, whether it is signed in there, and why. With no profile, /api/browser/start uses default_profile.",
        "backends": ["native"],
        "chrome_profiles": chrome_profiles,
        "profile_ttl_days": ttl_days,
        "profile_ttl_note": "unregistered profiles unused for this many days are deleted by the \
                             reaper. Registered profiles (a deliberate save with domains/label) \
                             are exempt at any age, as is any profile with a browser running on \
                             it. 0 disables the arm.",
        "field_note": "`signed_in_to` lists sites with a live LOGIN cookie (an unexpired session or \
                       auth cookie; trackers and expired sessions do not count) and `logins` gives \
                       each one's expiry. `signed_in_to`, `logins`, `cookies`, `empty` and \
                       `summary` are DERIVED from each \
                       profile's cookie jar on every read — they need no maintenance and cannot \
                       drift from what the profile holds. `label` and `domains` are what a human \
                       chose to record and stay authoritative where present. `cookies_measured` \
                       is false when the jar could not be read, which is not the same as empty.",
    }))
    .into_response()
}

#[derive(Deserialize)]
struct CreateBody {
    // `profile` is what callers send by analogy with /start (2 refusals in 7 days).
    #[serde(alias = "profile")]
    name: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    session: Option<String>,
}

#[derive(serde::Deserialize)]
struct CombineBody {
    name: String,
    #[serde(default)]
    sources: Vec<String>,
    #[serde(default)]
    label: String,
    #[serde(default)]
    overwrite: bool,
}

/// The cookie DB inside a Chrome user-data-dir, or None when the profile has
/// never been opened (a created-but-unused profile has no `Default/`).
fn profile_cookie_db(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let c = dir.join("Default").join("Cookies");
    if c.is_file() {
        Some(c)
    } else {
        None
    }
}

/// POST /profile/combine — build ONE profile carrying several profiles' logins.
///
/// WHY THIS IS POSSIBLE AT ALL, because it is the non-obvious part. Chrome
/// encrypts cookie values with a key held in the OS keychain ("Chrome Safe
/// Storage" on macOS), and every amux profile on this host shares that one
/// key. So an encrypted cookie blob copied between profiles ON THE SAME HOST
/// still decrypts. Across hosts it would not, which is why this endpoint is
/// local-only by construction and never ships a profile anywhere.
///
/// The first source is copied WHOLE, because a Chrome user-data-dir is more
/// than its cookies — it carries `Local State`, preferences and the profile
/// skeleton, and a hand-assembled directory does not reliably start. Every
/// later source contributes its cookie rows on top. Later sources win on a
/// conflicting (host, name, path); that is stated in the response rather than
/// left for the caller to discover.
async fn profile_combine(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CombineBody>,
) -> Response {
    let _ = &state;
    let name = body.name.trim().to_string();
    // PROFILE SCOPE (AMUX-5307): combining copies every source's logins into
    // the new profile, so it is a USE of each source and of the result.
    let actor = explicit_session(None, &headers).unwrap_or_default();
    for p in body.sources.iter().map(|s| s.trim()).chain([name.as_str()]) {
        if let Err(denied) = super::browser_scope::profile_allowed(&actor, p) {
            return denied.response();
        }
    }
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "profile name must be [A-Za-z0-9._-]+" }),
        );
    }
    if name == "default" {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "refusing to overwrite 'default' — combine into a new name" }),
        );
    }
    let sources: Vec<String> = body
        .sources
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if sources.len() < 2 {
        return err(
            StatusCode::BAD_REQUEST,
            json!({
                "error": "combine needs at least 2 source profiles",
                "got": sources.len(),
                "hint": "POST {\"name\":\"work\",\"sources\":[\"a\",\"b\"]}",
            }),
        );
    }
    if sources.contains(&name) {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "a profile cannot be one of its own sources", "name": name }),
        );
    }
    let home = chrome::amux_home();
    let chrome_dir = chrome::chrome_user_data_dir();

    // A live browser holds its SQLite open with a WAL; copying it mid-write
    // yields a profile that looks fine and has lost rows. Refuse instead.
    {
        let running = chrome::RUNNING.lock().expect("browser registry poisoned");
        let busy: Vec<String> = running
            .keys()
            .filter(|k| k.as_str() == name || sources.iter().any(|s| s == *k))
            .cloned()
            .collect();
        if !busy.is_empty() {
            return err(
                StatusCode::CONFLICT,
                json!({
                    "error": "stop the browser on these profiles first — copying a live cookie DB loses rows",
                    "running": busy,
                }),
            );
        }
    }

    let mut resolved = Vec::new();
    for src in &sources {
        let d = crate::integrations::browser::resolve_profile_dir(&home, &chrome_dir, src);
        if !d.is_dir() {
            return err(
                StatusCode::NOT_FOUND,
                json!({ "error": format!("source profile '{src}' does not exist"), "looked_in": d.display().to_string() }),
            );
        }
        resolved.push((src.clone(), d));
    }

    let dest = home.join("playwright-auth").join("profiles").join(&name);
    if dest.exists() {
        if !body.overwrite {
            return err(
                StatusCode::CONFLICT,
                json!({ "error": format!("profile '{name}' already exists"), "hint": "pass overwrite:true to rebuild it" }),
            );
        }
        if let Err(e) = std::fs::remove_dir_all(&dest) {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": with_cause(&e) }),
            );
        }
    }

    let dest2 = dest.clone();
    let resolved2 = resolved.clone();
    let joined = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let (first_name, first_dir) = &resolved2[0];
        copy_tree(first_dir, &dest2)?;
        let mut report = vec![json!({
            "source": first_name,
            "role": "base",
            "detail": "copied whole (Local State, preferences and cookies)",
        })];
        let dest_cookies = dest2.join("Default").join("Cookies");
        for (src_name, src_dir) in resolved2.iter().skip(1) {
            let Some(src_cookies) = profile_cookie_db(src_dir) else {
                report.push(json!({
                    "source": src_name, "role": "merged", "cookies_merged": 0,
                    "detail": "no Default/Cookies — this profile has never been opened, so it carries no logins",
                }));
                continue;
            };
            if !dest_cookies.is_file() {
                report.push(json!({
                    "source": src_name, "role": "merged", "cookies_merged": 0,
                    "detail": "base profile has no cookie DB to merge into (it has never been opened)",
                }));
                continue;
            }
            // Copy aside first: ATTACHing another profile's live-ish DB can
            // trip its WAL, and a merge must never mutate a SOURCE.
            let tmp = dest2.join(format!(".merge-{src_name}.sqlite"));
            std::fs::copy(&src_cookies, &tmp)?;
            let conn = rusqlite::Connection::open(&dest_cookies)?;
            conn.execute("ATTACH DATABASE ?1 AS src", [tmp.to_string_lossy().as_ref()])?;
            let before: i64 =
                conn.query_row("SELECT COUNT(*) FROM cookies", [], |r| r.get(0))?;
            let available: i64 =
                conn.query_row("SELECT COUNT(*) FROM src.cookies", [], |r| r.get(0))?;
            // Column sets must match or INSERT..SELECT * silently misaligns.
            // Same Chrome build across amux profiles, so this is a guard, not
            // a migration: say so rather than writing scrambled rows.
            // `PRAGMA main.table_info(cookies)`, NOT `table_info(main.cookies)`.
            // The schema qualifier goes on the PRAGMA, and the other spelling
            // is a syntax error rather than a silent wrong answer — which is
            // the only reason this was caught on the first live run.
            let cols = |schema: &str| -> anyhow::Result<Vec<String>> {
                let mut st = conn.prepare(&format!("PRAGMA {schema}.table_info(cookies)"))?;
                let v = st
                    .query_map([], |r| r.get::<_, String>(1))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(v)
            };
            let (dc, sc) = (cols("main")?, cols("src")?);
            if dc != sc {
                conn.execute_batch("DETACH DATABASE src").ok();
                let _ = std::fs::remove_file(&tmp);
                anyhow::bail!(
                    "cookie schema differs between '{src_name}' and the base profile                      ({} vs {} columns) — they were written by different Chrome builds,                      so merging would misalign every row",
                    sc.len(),
                    dc.len()
                );
            }
            // A HOST'S JAR MUST COME FROM ONE PROFILE.
            //
            // Merging at the (host, name, path) level unions two accounts for
            // the same site, and the union is a valid session for NEITHER:
            // whichever names both profiles share get the later value while the
            // names only the earlier one had stay behind, so the jar is a
            // mixture no server issued. Chrome then discards it.
            //
            // Measured 2026-09-10 consolidating 18 profiles: 9 of them claimed
            // .google.com and 11 claimed .mixpeek.com. The result held 229
            // cookies, and Chrome dropped 35 of them on first launch —
            // accounts.google.com went from 7 names to 0 and the account was
            // signed out. A two-source combine whose sources shared no
            // contested host kept 76 of 76 and stayed signed in.
            //
            // So a source takes a host WHOLE: its rows for that host replace
            // everything already there for it. Later sources still win, but
            // they win a whole site instead of a scattering of names.
            let hosts_taken = conn.execute(
                "DELETE FROM main.cookies WHERE host_key IN (SELECT DISTINCT host_key FROM src.cookies)",
                [],
            )?;
            conn.execute_batch("INSERT INTO main.cookies SELECT * FROM src.cookies")?;
            let after: i64 = conn.query_row("SELECT COUNT(*) FROM cookies", [], |r| r.get(0))?;
            let hosts: i64 = conn
                .query_row("SELECT COUNT(DISTINCT host_key) FROM src.cookies", [], |r| r.get(0))?;
            conn.execute_batch("DETACH DATABASE src").ok();
            drop(conn);
            let _ = std::fs::remove_file(&tmp);
            report.push(json!({
                "source": src_name,
                "role": "merged",
                // Four numbers, because "merged 10" alone cannot tell an add
                // from a replace, and the difference is whose login wins.
                // `cookies_displaced` is rows this source EVICTED by taking
                // their host whole — the count of other profiles' logins for
                // sites this one also has.
                "cookies_offered": available,
                "cookies_added": after - before,
                "cookies_displaced": hosts_taken,
                "hosts_taken_whole": hosts,
            }));
        }
        Ok(Value::Array(report))
    })
    .await;

    let report = match joined {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            let _ = std::fs::remove_dir_all(&dest);
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "error": with_cause(&e) }),
            );
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dest);
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": with_cause(&e) }),
            );
        }
    };

    // Register it: a combined profile is a deliberate artifact and the reaper
    // exempts registered profiles at any age. An unregistered one would be
    // deleted after the TTL, taking the merge with it.
    let label = if body.label.trim().is_empty() {
        format!("combined: {}", sources.join(" + "))
    } else {
        body.label.trim().to_string()
    };
    let registered = chrome::registry_register(&home, &name, "", &label).is_ok();

    Json(json!({
        "ok": true,
        "name": name,
        "dir": dest.display().to_string(),
        "sources": sources,
        "registered": registered,
        "label": label,
        "merged": report,
        "conflict_rule": "a source takes each of its hosts WHOLE; later sources win an entire site, never a mixture of two accounts' cookies",
    }))
    .into_response()
}

/// Whether a new profile's sign-in page opens in the Browser tab's live view
/// instead of a window: yes for a worker's request, no for the owner's own.
fn opens_in_live_view(worker: Option<&str>) -> bool {
    worker.is_some()
}

async fn profile_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateBody>,
) -> Response {
    let started = std::time::Instant::now();
    let name = body.name.trim().to_string();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "profile name must be [A-Za-z0-9._-]+" }),
        );
    }
    if name == "default" {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "'default' already exists" }),
        );
    }
    // PROFILE SCOPE (AMUX-5307): create opens a sign-in window on the profile.
    if let Err(denied) = super::browser_scope::profile_allowed(
        &explicit_session(body.session.as_deref(), &headers).unwrap_or_default(),
        &name,
    ) {
        return denied.response();
    }
    let home = chrome::amux_home();
    // Create in the amux-owned location so create-path == use-path (the L7
    // mismatch this subsystem exists to end). resolve_profile_dir will find
    // it here from now on because the dir exists.
    let dir = home.join("playwright-auth").join("profiles").join(&name);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": with_cause(&e) }),
        );
    }
    // A sign-in URL means "open a headed window on the new profile so a
    // human can log in" — same intent as the Python create flow.
    let mut launched = false;
    let mut launch_error = Value::Null;
    // TIME THE LAUNCH SEPARATELY FROM THE REQUEST (AMUX-3832, the AMUX-3818
    // pattern). With a `url` this endpoint's work IS spawning a HEADED Chrome
    // and waiting for CDP — seconds, by construction, since its entire purpose
    // is opening a window for a human to sign in. A flat 10s threshold files
    // that as a defect: one such request was reported at 10.5s under 1.09x host
    // load, which is the work, not a fault.
    let mut launch_ms: u128 = 0;
    // A window on the owner's screen is for the owner, who asks from the
    // dashboard and names no worker. A worker's page opens without one, and
    // the owner signs in through the Browser tab's live view.
    let in_live_view = opens_in_live_view(explicit_session(body.session.as_deref(), &headers).as_deref());
    if !body.url.trim().is_empty() {
        let session = resolve_session(body.session.as_deref(), &headers);
        let attrib = explicit_session(body.session.as_deref(), &headers);
        let launch_started = std::time::Instant::now();
        match chrome::start(
            &home,
            &name,
            body.url.trim(),
            &session,
            attrib.as_deref().unwrap_or(""),
            in_live_view,
        )
        .await
        {
            Ok(_) => launched = true,
            Err(e) => launch_error = json!(with_cause(&e)),
        }
        launch_ms = launch_started.elapsed().as_millis();
    }
    // A requested sign-in window that never opened is a failure, not a 200
    // with `launched:false` beside `ok:true` (contoso.amux.io, 2026-10-06: a
    // caller reading `ok` was told the window it asked for existed).
    let wants_launch = !body.url.trim().is_empty();
    let ok = !wants_launch || launched;
    // On a display-less host chrome::start launched it headless; the human
    // signs in through the dashboard Browser tab's live view instead.
    let headless_fallback = if wants_launch && launched && !in_live_view {
        chrome::headed_unavailable_reason().map(|why| {
            json!({
                "why": why,
                "sign_in_via": "dashboard Browser tab live view (headless page, same profile dir)",
            })
        })
    } else {
        None
    };
    let note = if in_live_view {
        "no window opened on the owner's screen: the owner signs in from the dashboard Browser tab (Take over on this worker's page), then POST /api/browser/stop to flush the profile"
    } else if headless_fallback.is_some() {
        "no display on this host: open the dashboard Browser tab, sign in through the live view, then POST /api/browser/stop to flush the profile"
    } else {
        "sign in through the opened window, then POST /api/browser/stop to flush the profile"
    };
    let body_json = json!({
        "ok": ok,
        "profile": name,
        "path": dir.display().to_string(),
        "launched": launched,
        "launch_ms": launch_ms,
        "launch_error": launch_error,
        "headless_fallback": headless_fallback,
        "live_view": wants_launch && launched && in_live_view,
        "note": note,
    });
    let binding_session = resolve_session(body.session.as_deref(), &headers);
    let actor = explicit_session(body.session.as_deref(), &headers);
    record_browser_event(
        &state,
        actor.as_deref(),
        &binding_session,
        "profile_created",
        json!({
            "profile": name,
            "requested_url": audit_url(&body.url),
            "launched": launched,
            "launch_error": !launch_error.is_null(),
        }),
    )
    .await;
    if !ok {
        tracing::warn!(verdict = "profile_create_launch_failed", profile = %name, "profile/create: sign-in browser did not launch");
        return err(StatusCode::BAD_GATEWAY, body_json);
    }
    let body_v = Json(body_json).into_response();
    // Declare the wait as the LAUNCH's only when the launch dominated it. A
    // create that took 11s around a 200ms launch is amux being slow and must
    // still file — which is what keeps this a per-request declaration rather
    // than a route exemption. A create with no `url` launches nothing, so
    // `launch_ms` is 0 and it can never qualify.
    let total_ms = started.elapsed().as_millis();
    if crate::api::dominated_by_external(total_ms, launch_ms) {
        return crate::api::slow_ok(body_v, &format!("chrome-launch {launch_ms}ms"));
    }
    body_v
}

async fn profile_delete(Path(name): Path<String>) -> Response {
    // Python's route regex admits [A-Za-z0-9._-]+ only; anything else falls
    // through to its catalog 404. Same here.
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return catalog_body(&format!("/api/browser/profile/{name}"));
    }
    match chrome::delete_profile(&chrome::amux_home(), &name) {
        Ok(v) => Json(v).into_response(),
        Err((code, v)) => err(
            StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            v,
        ),
    }
}

// ---------------------------------------------------------------------------
// Driver verbs (native since AMUX-2598)
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct NavigateBody {
    // 22 navigates in 7 days failed "url required"; accept the obvious synonyms.
    #[serde(default, alias = "href", alias = "link")]
    url: String,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    profile: Option<String>,
}

async fn navigate(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<NavigateBody>>,
) -> Response {
    let Json(b) = body.unwrap_or_default();
    let url = b.url.trim().to_string();
    if url.is_empty() {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "url required", "example": {"url": "https://example.com"} }));
    }
    let session = resolve_session(b.session.as_deref(), &headers);
    if let Some(r) = super::browser_takeover::gate(&headers, &session, "navigate", "") {
        return r;
    }
    let actor = explicit_session(b.session.as_deref(), &headers);
    if actor.is_some() && super::outbound_form::sends_by_address(&url) {
        tracing::warn!(session = %session, measured = true, n_considered = 1, verdict = "outbound_form_by_address_refused",
            "a worker tried to send a form by opening its address");
        return err(StatusCode::FORBIDDEN, json!({"ok": false, "code": "form_by_address",
            "error": "opening this address sends a form to someone outside; open the form, fill it in and submit it, so it can be approved"}));
    }
    action_closed(&session).await;
    let (page, mut cdp) = match connect_session(&session, Some(&url)).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    match chrome::navigate_and_settle(&mut cdp, &url).await {
        Ok(mut v) => {
            crate::integrations::browser::touch_verb_for_session(&session);
            if let Some(o) = v.as_object_mut() {
                o.insert("backend".into(), json!("native"));
                o.insert("session".into(), json!(session));
                o.insert("target".into(), json!(page.target_id));
                // Name the ignored field rather than dropping it silently
                // (the cold-outbound `ignored_fields` lesson, ethos rule 7).
                if b.profile.as_deref().is_some_and(|p| !p.trim().is_empty()) {
                    o.insert(
                        "profile_note".into(),
                        json!("profile is chosen at POST /api/browser/start; /navigate drives the already-started browser"),
                    );
                }
            }
            // Where the navigation landed, for the worker's Browser tab.
            let shot = super::browser_trace::capture(&mut cdp, actor.as_deref().unwrap_or(&session)).await;
            record_browser_event(
                &state,
                actor.as_deref(),
                &session,
                "navigated",
                json!({
                    "requested_url": audit_url(&url),
                    "url": v.get("url").and_then(Value::as_str).map(audit_url),
                    "ready_state": v.get("ready_state"),
                    "nav_failed": v.get("nav_failed").and_then(Value::as_bool).unwrap_or(false),
                    "screenshot": shot,
                }),
            )
            .await;
            Json(v).into_response()
        }
        Err(e) => err(StatusCode::BAD_GATEWAY, json!({ "error": with_cause(&e) })),
    }
}

#[derive(Deserialize, Default)]
struct ShotQuery {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

async fn screenshot(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<ShotQuery>) -> Response {
    let session = resolve_session(q.session.as_deref(), &headers);
    let actor = explicit_session(q.session.as_deref(), &headers);
    let (page, mut cdp) = match connect_session(&session, None).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if let Some(u) = q.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        if let Err(e) = chrome::navigate_and_settle(&mut cdp, u).await {
            // Log signal (two-fixes rule): a wedged navigation / capture shows as
            // a blank live view in the dashboard with no other trace. Surface it
            // so a log sweep / /api/logs catches "browser session X can't render"
            // without a human noticing the empty viewport first.
            tracing::warn!("[browser] navigate failed for session {session:?} → {u}: {e}");
            return err(StatusCode::BAD_GATEWAY, json!({ "error": with_cause(&e) }));
        }
    }
    match chrome::screenshot_to_file(&mut cdp, &chrome::amux_home(), &session).await {
        Ok((path, size)) => {
            crate::integrations::browser::touch_verb_for_session(&session);
            let url = cdp
                .eval("location.href", 10)
                .await
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or(page.url);
            // A screenshot the worker took is a step it looked at: keep a copy
            // in its trace (the file above is overwritten by the next one).
            let worker = actor.clone().unwrap_or_else(|| session.clone());
            let kept = match tokio::fs::read(&path).await {
                Ok(bytes) => super::browser_trace::save(&super::browser_trace::shot_dir(), &worker, &bytes, "png").await,
                Err(_) => None,
            };
            record_browser_event(
                &state,
                actor.as_deref(),
                &session,
                "screenshot",
                json!({ "url": audit_url(&url), "screenshot": kept, "size": size }),
            )
            .await;
            Json(json!({
                "ok": true,
                // WHICH SESSION'S BINDING THIS IS (AMUX-3834, tailspin).
                // `resolve_session` falls back explicit-param -> X-Amux-Session
                // -> "amux", silently. A caller who omits the header on ONE verb
                // drives a different binding than their other calls and has no
                // way to see it: tailspin spent a session on "screenshot and
                // eval are on different targets" that was two SESSIONS, not two
                // resolvers, and only found it by curling both ways side by
                // side. Echoing the resolved name makes the next occurrence
                // self-evident from a single response.
                "session": session,
                "backend": "native",
                "path": path.display().to_string(),
                "size": size,
                "url": url,
                // `path` is a SERVER-machine filesystem path (Python returns
                // only that; its dashboard bridges it via /api/file/raw). A
                // remote viewer cannot read it directly, so the bytes are
                // also served through this family:
                "serve": format!("/api/browser/screenshot/file?session={}", urlenc(&session)),
            }))
            .into_response()
        }
        Err(e) => {
            // e.g. "CDP Page.captureScreenshot timed out after 30s" (amux-gtm,
            // 2026-08-13) — the tab wedged and the viewport went blank. WARN so
            // the failure is visible in the logs, not only as an empty view.
            tracing::warn!("[browser] screenshot capture failed for session {session:?}: {e}");
            err(StatusCode::BAD_GATEWAY, json!({ "error": with_cause(&e) }))
        }
    }
}

/// GET /api/browser/screenshot/file?session= — the screenshot BYTES, served
/// through the API. The dashboard may be a phone across the network; a bare
/// filesystem path only resolves on the server machine (where the browser
/// and this file both live, per the server-machine invariant), so the API
/// itself serves the image for remote viewers.
async fn screenshot_file(headers: HeaderMap, Query(q): Query<SessionQuery>) -> Response {
    let session = resolve_session(q.session.as_deref(), &headers);
    let file = chrome::amux_home()
        .join("browser-screenshots")
        .join(format!(
            "native-{}.png",
            chrome::safe_file_component(&session)
        ));
    match tokio::fs::read(&file).await {
        Ok(bytes) => (
            [
                (axum::http::header::CONTENT_TYPE, "image/png"),
                (axum::http::header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => err(
            StatusCode::NOT_FOUND,
            json!({
                "error": format!("no native screenshot for session {session:?} — GET /api/browser/screenshot first"),
                "path": file.display().to_string(),
            }),
        ),
    }
}

#[derive(Deserialize, Default)]
struct SessionQuery {
    #[serde(default)]
    session: Option<String>,
}

/// The state payload both `/state` and `action:extract` serve: url/title/
/// viewport/indexed elements plus capped page text.
pub(crate) async fn state_payload(cdp: &mut chrome::CdpClient, session: &str) -> Result<Value, Response> {
    let mut v = cdp
        .eval(&chrome::state_js(), 20)
        .await
        .map_err(|e| err(StatusCode::BAD_GATEWAY, json!({ "error": with_cause(&e) })))?;
    let text = v
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(o) = v.as_object_mut() {
        o.insert(
            "text".into(),
            json!(chrome::obs_cap(&text, chrome::obs_state_cap())),
        );
        o.insert("ok".into(), json!(true));
        o.insert("backend".into(), json!("native"));
        o.insert("session".into(), json!(session));
        if let Some(tabs) = super::browser_tabs::listed(session) { o.insert("tabs".into(), tabs); }
    }
    Ok(v)
}

/// POST /api/browser/keepalive: "I am driving this over raw CDP" (AMUX-4685).
///
/// The activity arm reaps a profile with no amux verb for
/// `AMUX_BROWSER_ACTIVITY_REAP_S` (300 by default). A session driving the same
/// tab over raw CDP, which is what `/chrome-cdp` and
/// `skills/chrome-cdp/scripts/cdp.mjs` do, sends no verb, so a browser under
/// continuous use reads as idle and is closed. Measured 2026-09-15: three kills
/// while driving dashboard overlays for AMUX-4684, one mid-sweep with results
/// half-collected.
///
/// THE REAPER CANNOT LEARN THIS BY LOOKING. The card's first proposal was to
/// poll the profile's own cdp_port, and it does not work: Chrome's HTTP
/// endpoints expose no attachment state. Verified on an isolated headless
/// Chrome with a debugger attached AND executing `Runtime.evaluate`, `/json/list`
/// still reports `webSocketDebuggerUrl` on the driven target and `/json/version`
/// carries version strings only. Identical output attached and detached, so no
/// polling interval would help.
///
/// So the driver has to say so, and this is the cheapest thing it can say. It
/// touches the same `last_verb` the activity arm reads and answers with the
/// seconds remaining, so a caller can see the window rather than guess it.
///
/// `cdp.mjs` sends this on EVERY command, best-effort. A keepalive a caller must
/// remember is opt-in, and the population that needs it is every CDP driver
/// (ethos rule 1). Nobody should have to know this route exists.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HoldBody {
    /// A browser profile, or `route:<dir>` for a route's Chrome. Empty: the
    /// browser this session started.
    #[serde(default)]
    profile: String,
    /// How long to keep it open, in seconds. 0 releases the hold.
    for_s: i64,
    #[serde(default)]
    session: Option<String>,
}

/// Keep a browser open for a long task (`amux browser hold <profile> --for 2h`).
/// No reaper arm closes it until the hold ends; a hold is capped at
/// AMUX_BROWSER_HOLD_MAX_S (24h). A worker may hold only a profile it may use.
async fn hold(headers: HeaderMap, Json(b): Json<HoldBody>) -> Response {
    let session = resolve_session(b.session.as_deref(), &headers);
    let profile = if b.profile.trim().is_empty() {
        match chrome::running_all().into_iter().find(|r| r.1 == session) {
            Some(r) => r.0,
            None => return (StatusCode::BAD_REQUEST, Json(json!({"error": "no profile named and this session has no browser running",
                "hint": "amux browser hold <profile> --for 2h"}))).into_response(),
        }
    } else {
        b.profile.trim().to_string()
    };
    if !profile.starts_with("route:") && !session.is_empty() {
        if let Err(denied) = super::browser_scope::profile_allowed(&session, &profile) {
            return denied.response();
        }
    }
    if b.for_s < 0 {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "for_s must be 0 (release) or more"}))).into_response();
    }
    let now = chrome::now_secs_i64();
    let until = crate::runtime_jobs::browser_reaper::set_hold(&chrome::amux_home(), &profile, b.for_s, now);
    tracing::info!(profile = %profile, session = %session, for_s = b.for_s, until = ?until, verdict = if until.is_some() { "browser_held" } else { "browser_hold_released" },
        "browser: hold {}", if until.is_some() { "set" } else { "released" });
    Json(json!({
        "ok": true,
        "profile": profile,
        "held_until": until,
        "held_for_s": until.map(|u| u - now),
        "capped": until.is_some_and(|u| u - now < b.for_s),
        "running": chrome::running_snapshot_for(&profile).is_some(),
    }))
    .into_response()
}

async fn keepalive(headers: HeaderMap, Query(q): Query<SessionQuery>) -> Response {
    let session = resolve_session(q.session.as_deref(), &headers);
    crate::integrations::browser::touch_verb_for_session(&session);
    // REPORT WHAT WAS ACTUALLY TOUCHED, never just "ok". `touch_verb_for_session`
    // prefers the browser this session owns and falls back to the only running
    // one; a bare 200 cannot tell "your browser is now safe" from "you have no
    // browser and nothing happened", and those need different actions from the
    // caller.
    let window = crate::runtime_jobs::browser_reaper::activity_reap_s();
    let now = crate::integrations::browser::now_secs_i64();
    let touched: Vec<Value> = crate::integrations::browser::running_all()
        .into_iter()
        .filter(|(_, owner, _, _, _, last_verb)| {
            (owner == &session || session.is_empty()) && now - last_verb <= 2
        })
        .map(|(profile, owner, _, _, _, last_verb)| {
            json!({
                "profile": profile,
                "started_by": owner,
                "seconds_since_verb": now - last_verb,
                "reaped_in_s": if window == 0 { Value::Null } else { json!(window as i64 - (now - last_verb)) },
            })
        })
        .collect();
    Json(json!({
        "ok": true,
        "session": session,
        "measured": true,
        "n_considered": crate::integrations::browser::running_all().len(),
        "touched": touched,
        "activity_window_s": if window == 0 { Value::Null } else { json!(window) },
        "note": if window == 0 {
            "the activity arm is disabled (AMUX_BROWSER_ACTIVITY_REAP_S=0), so nothing reaps on inactivity"
        } else if touched.is_empty() {
            "NO BROWSER WAS TOUCHED: this session owns none and there is not exactly one running"
        } else {
            "the activity reaper's clock is reset for the browser(s) named above"
        },
    }))
    .into_response()
}

async fn state_verb(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<SessionQuery>,
) -> Response {
    let session = resolve_session(q.session.as_deref(), &headers);
    let actor = explicit_session(q.session.as_deref(), &headers);
    let (_page, mut cdp) = match connect_session(&session, None).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    crate::integrations::browser::touch_verb_for_session(&session);
    match state_payload(&mut cdp, &session).await {
        Ok(v) => {
            record_browser_event(
                &state,
                actor.as_deref(),
                &session,
                "observed",
                json!({
                    "observation": "state",
                    "url": v.get("url").and_then(Value::as_str).map(audit_url),
                    "title_chars": v.get("title").and_then(Value::as_str).map(|s| s.chars().count()).unwrap_or(0),
                    "text_chars": v.get("text").and_then(Value::as_str).map(|s| s.chars().count()).unwrap_or(0),
                    "element_count": v.get("elements").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
                }),
            )
            .await;
            Json(v).into_response()
        }
        Err(r) => r,
    }
}

/// Python's viewport device table, same names and dimensions (AF-18).
const VIEWPORT_DEVICES: &[(&str, u32, u32)] = &[
    ("iphone", 390, 844),
    ("iphone-se", 375, 667),
    ("ipad", 820, 1180),
    ("desktop", 1280, 900),
];

// Keep the file schema independent of CDP: positive schema controls must not
// attach their fixture to whichever real browser happens to be running.
fn validate_file_action(body: &Value) -> Result<(), String> {
    if body
        .get("selector")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        return Err("files needs a selector for the <input type=file>".into());
    }
    let paths = body.get("files").and_then(Value::as_array);
    let Some(paths) = paths.filter(|a| !a.is_empty()) else {
        return Err("files needs a non-empty `files` array of absolute paths".into());
    };
    for p in paths {
        let Some(p) = p.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err("every entry in `files` must be a non-empty string path".into());
        };
        // CDP resolves relative paths against the browser's working directory.
        if !std::path::Path::new(p).is_absolute() {
            return Err(format!(
                "file path must be absolute, got {p:?} — CDP resolves a relative \
                 path against the browser's working directory, not yours, so it \
                 would silently attach the wrong file"
            ));
        }
        // CDP reports success even when the path has no bytes to attach.
        if !std::path::Path::new(p).exists() {
            return Err(format!(
                "no such file: {p:?} (resolved on the machine running Chrome). \
                 setFileInputFiles reports success for a missing path, so this is \
                 refused here rather than surfacing later as a broken upload"
            ));
        }
    }
    Ok(())
}

/// Records WHICH action ran, then delegates (AMUX-4779).
///
/// `POST /api/browser/action` is one route over seven verbs with wildly
/// different costs: measured over 7 days, n=2027, p50 9ms and p99 12698ms. A
/// `click` is the 9ms case; a `wait` polls to a caller-chosen budget. The
/// request log stored only the path, so the latency detector grouped them into
/// one target and no reader could split them afterwards either. Quoting a slow
/// `wait` beside a `click`'s baseline sends the reader at the wrong verb, which
/// is the same defect `autofix.rs` already documents for the wildcard target
/// `/api/sessions/{name}/{*verb}`.
///
/// A WRAPPER, NOT A HEADER PER ARM. The inner handler returns from a dozen
/// `audited_return!` sites, one per verb and several per error path. Stamping
/// each one is how you end up stamping most of them: this file's neighbour
/// already shipped a marker set on one `Ok` arm and missing from the other.
/// Setting it once around the call covers every path that exists today and
/// every one added later.
///
/// Rides the SAME mechanism as `x-amux-command-kind` and `x-amux-slow-ok`: the
/// handler sets a response header and `request_log`'s middleware lifts it into
/// `req_meta`. No schema change, and nothing new to keep in sync.
async fn action(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let verb = body
        .as_ref()
        .and_then(|Json(v)| v.get("action"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut res = if matches!(verb.trim().to_ascii_lowercase().as_str(), "navigate" | "goto" | "open" | "go") {
        let to = body.and_then(|Json(v)| serde_json::from_value::<NavigateBody>(v).ok());
        navigate(State(state), headers, to.map(Json)).await
    } else {
        action_inner(State(state), headers, body).await
    };
    // An empty or absurd verb is still worth recording as what the caller sent:
    // "unknown action: dance" is a 400 the log should be able to group.
    if let Ok(v) = axum::http::HeaderValue::from_str(&crate::api::truncate_verb(&verb)) {
        res.headers_mut().insert("x-amux-action", v);
    }
    res
}

/// `/api/browser/<verb>` is `/api/browser/action` with `action: <verb>`. An
/// explicit `action` in the body wins, so a caller is never silently rerouted.
async fn action_as(
    verb: &'static str,
    state: State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let mut v = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    if let Some(o) = v.as_object_mut() {
        o.entry("action").or_insert_with(|| json!(verb));
    }
    action(state, headers, Some(Json(v))).await
}

/// Every action `/api/browser/action` (and `amux browser route action`) runs.
/// `help`, an empty action and an unknown one answer with this list
/// (NetSuite, 2026-10-26: "unknown action: help" listed nothing).
pub(crate) const BROWSER_ACTIONS: &[(&str, &str)] = &[
    ("click", "ref + observation_id from state, or selector, index, or x,y; optional button (left, right, middle), count (2 = double click), modifiers [shift, cmd, ctrl, alt]; aliases double_click, right_click"),
    ("hover", "ref, selector, index, or x,y: moves the pointer there and leaves it"),
    ("drag", "from ref, selector, index, or x,y; to: {ref, selector or x,y}, or {dx,dy} from where it starts"),
    ("input", "ref, index or selector + text: REPLACES the field's contents; alias fill"),
    ("type", "text, at the caret; with a selector it replaces the field unless append:true; replace:true clears the focused field first"),
    ("key", "key: Enter, Tab, Escape, Backspace, Delete, Home, End, PageUp, PageDown, arrows, F1-F12, one character, or a combination such as shift+Tab or cmd+a"),
    ("scroll", "dy (or amount), dx: scrolls the page, or the pane at ref, selector or x,y, and says how far it moved; ref or selector alone brings that element into view"),
    ("eval", "script: a JavaScript EXPRESSION, its value is returned; aliases evaluate, js; script may also be named expression or code"),
    ("wait", "selector or text"),
    ("extract", "page text and elements"),
    ("navigate", "url: goes to that address in the same tab; aliases goto, open, go"),
    ("back", ""),
    ("forward", ""),
    ("reload", "loads the page again"),
    ("dialog", "accept: true or false, optional text for a prompt: answers the pop-up (alert, confirm, prompt, leave page) the page is showing"),
    ("tab", "the page's own windows (a pop-up sign-in, a link that opens a new tab): alone it lists them; tab: an id from the list, new (the latest) or first, goes there and returns that page. A window that closes puts you back on the page that opened it"),
    ("viewport", "width+height, or device=iphone|iphone-se|ipad|desktop"),
    ("files", "selector + files[]: absolute paths for an <input type=file>"),
    ("download", "url (absolute or relative), optional filename: fetched with the page's cookies, saved under ~/.amux/downloads/<session>/, path returned"),
];

/// Names and parameter spellings a caller reasonably tries, mapped onto the
/// ones the handlers take, so `evaluate` is not an "unknown action" (NetSuite,
/// 2026-10-26: with no way to run JavaScript the worker wrote its own CDP
/// client, which the reaper could not see). Returns the canonical action.
pub(crate) fn normalize_action_body(body: &mut Value) -> String {
    let Some(o) = body.as_object_mut() else { return String::new() };
    let raw = o.get("action").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
    let canon = match raw.as_str() {
        "evaluate" | "js" | "javascript" | "run" => "eval",
        "fill" => "input",
        "press" => "key",
        "tabs" | "switch_tab" | "select_tab" | "window" => "tab",
        "double_click" | "doubleclick" | "dblclick" => {
            o.insert("count".into(), json!(2));
            "click"
        }
        "right_click" | "rightclick" | "context_click" => {
            o.insert("button".into(), json!("right"));
            "click"
        }
        other => other,
    }
    .to_string();
    if canon == "eval" && o.get("script").and_then(Value::as_str).is_none_or(|s| s.trim().is_empty()) {
        for k in ["expression", "code", "js"] {
            if let Some(v) = o.get(k).and_then(Value::as_str).map(str::to_owned) {
                o.insert("script".into(), json!(v));
                break;
            }
        }
    }
    o.insert("action".into(), json!(canon));
    canon
}

/// A safe file name for a download: the caller's, else Content-Disposition's,
/// else the URL's last segment. No directories, no dot-files.
pub(crate) fn download_file_name(asked: Option<&str>, disposition: &str, url: &str) -> String {
    let from_cd = disposition.split(';').find_map(|p| {
        let p = p.trim();
        p.strip_prefix("filename*=UTF-8''").or_else(|| p.strip_prefix("filename=")).map(|v| v.trim_matches('"').to_string())
    });
    let from_url = url.split(['?', '#']).next().and_then(|u| u.rsplit('/').next()).map(str::to_string);
    let raw = asked.map(str::to_string).filter(|s| !s.trim().is_empty()).or(from_cd).or(from_url).unwrap_or_default();
    let raw = raw.replace("%20", " ");
    let clean: String = raw.rsplit(['/', '\\']).next().unwrap_or("").chars()
        .map(|c| if c.is_alphanumeric() || " ._-()".contains(c) { c } else { '_' }).collect();
    let clean = clean.trim().trim_start_matches('.').to_string();
    if clean.is_empty() { format!("download-{}", now_epoch()) } else { clean.chars().take(150).collect() }
}

/// Select element `e`'s contents (JS, `e` in scope), so typed text replaces them.
const SELECT_E_CONTENTS: &str = "if(typeof e.select==='function'&&('value' in e)){e.select();}\
else{var r=document.createRange();r.selectNodeContents(e);var s=getSelection();s.removeAllRanges();s.addRange(r);}";
/// True when typed text would be lost: what has focus takes none. A frame, an
/// embed or a closed shadow root cannot be looked into, so it is let through.
const NOTHING_TO_TYPE_IN: &str = "(function(){var e=document.activeElement;\
     while(e&&e.shadowRoot&&e.shadowRoot.activeElement)e=e.shadowRoot.activeElement;\
     if(document.designMode==='on')return false;\
     e=e||document.body;if(!e)return true;\
     return !(e.isContentEditable||/^(INPUT|TEXTAREA|IFRAME|FRAME|EMBED|OBJECT)$/.test(e.tagName)||(e.tagName.indexOf('-')>0&&!e.shadowRoot));})()";
/// The same as SELECT_E_CONTENTS for whatever is focused (`type` with replace:true).
const SELECT_FOCUSED_CONTENTS: &str = "(function(){var e=document.activeElement;if(!e||e===document.body)return false;\
if(typeof e.select==='function'&&('value' in e)){e.select();return true}\
if(e.isContentEditable){var r=document.createRange();r.selectNodeContents(e);var s=getSelection();s.removeAllRanges();s.addRange(r);return true}return false})()";

pub(crate) fn actions_help(asked: &str) -> Value {
    json!({
        "error": if asked.is_empty() || asked == "help" { Value::Null } else { json!(format!("unknown action: {asked}")) },
        "actions": BROWSER_ACTIONS.iter().map(|(n, d)| json!({"action": n, "takes": d})).collect::<Vec<_>>(),
        "eval_contract": "script must be a bare EXPRESSION; a `return` statement yields null",
    })
}

/// Drive the browser from server code, as `session`: `start` (StartBody),
/// `navigate` (NavigateBody) or any action (the body of POST /action). The
/// same handlers the HTTP routes run, so ownership, scope and audit apply
/// unchanged. Returns the reply body, or its error text for a non-2xx reply.
pub(crate) async fn drive(state: &AppState, session: &str, verb: &str, body: Value) -> Result<Value, String> {
    drive_status(state, session, verb, body).await.map_err(|(_, e)| e)
}

tokio::task_local! {
    /// Set while the server drives the browser itself ([`drive_status`]), so
    /// the outbound gate can tell its own publishers from a worker's request.
    static SERVER_DRIVE: ();
}

/// [`drive`] with the reply's status kept beside the error, so a caller can
/// pass a refusal on as one (a 409 for a profile another session holds)
/// instead of reporting it as amux failing (AF-1065). A failure before any
/// reply carries 502.
pub(crate) async fn drive_status(state: &AppState, session: &str, verb: &str, body: Value)
    -> Result<Value, (StatusCode, String)> {
    SERVER_DRIVE.scope((), drive_status_inner(state, session, verb, body)).await
}

async fn drive_status_inner(state: &AppState, session: &str, verb: &str, body: Value)
    -> Result<Value, (StatusCode, String)> {
    let bad = |e: String| (StatusCode::BAD_GATEWAY, e);
    let mut headers = HeaderMap::new();
    if let Ok(v) = axum::http::HeaderValue::from_str(session) {
        headers.insert("x-amux-session", v);
    }
    let resp = match verb {
        "start" => {
            let b: StartBody = serde_json::from_value(body).map_err(|e| bad(format!("start body: {e}")))?;
            start(State(state.clone()), headers, Some(Json(b))).await
        }
        "navigate" => {
            let b: NavigateBody = serde_json::from_value(body).map_err(|e| bad(format!("navigate body: {e}")))?;
            navigate(State(state.clone()), headers, Some(Json(b))).await
        }
        "stop" => stop(State(state.clone()), headers, Some(Json(body))).await,
        _ => {
            let mut b = body;
            b["action"] = json!(verb);
            action_inner(State(state.clone()), headers, Some(Json(b))).await
        }
    };
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20).await.map_err(|e| bad(with_cause(&e)))?;
    let v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({"text": String::from_utf8_lossy(&bytes)}));
    if status.is_success() {
        Ok(v)
    } else {
        Err((status, format!("browser {verb}: HTTP {status}: {}", v["error"].as_str().map(String::from).unwrap_or_else(|| v.to_string()))))
    }
}

/// One verb of a route that is on the amux browser, answered without the Node
/// driver. The same handlers the driver reaches over HTTP, called with the
/// same identity, so every check in them (profile scope, the outbound
/// approval, the take over) and every audit event is the same one. `None`
/// means the driver must serve it. Keep in step with `native()` in
/// scripts/browser-route-driver.mjs; tests/fixtures/route-parity.json pins both.
pub(crate) async fn serve_for_route(state: &AppState, session: &str, pass: Option<&str>, verb: &str, body: &Value) -> Option<Response> {
    let mut headers = HeaderMap::new();
    headers.insert("x-amux-session", axum::http::HeaderValue::from_str(session).ok()?);
    if let Some(p) = pass {
        headers.insert(super::browser_takeover::PASS_HEADER, axum::http::HeaderValue::from_str(p).ok()?);
    }
    let own = Some(session.to_string());
    let st = || State(state.clone());
    let mut body = if body.is_null() { json!({}) } else { body.clone() };
    body.as_object_mut()?.insert("session".into(), json!(session));
    Some(match verb {
        "state" => state_verb(st(), headers, Query(SessionQuery { session: own })).await,
        "screenshot" => screenshot(st(), headers, Query(ShotQuery { session: own, url: None })).await,
        "status" => status(st(), headers, Query(Default::default())).await,
        "inspect" => inspect(headers, Query(InspectQuery::default())).await,
        "inspect/clear" => inspect_clear(headers, Some(Json(body))).await,
        "keepalive" => keepalive(headers, Query(SessionQuery::default())).await,
        "navigate" => navigate(st(), headers, Some(Json(serde_json::from_value(body).ok()?))).await,
        "action" => {
            // The driver turns a selector click into the point it is at.
            let selector = body.get("selector").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
            if let (Some("click"), Some(sel)) = (body.get("action").and_then(Value::as_str), selector) {
                let script = chrome::selector_point_js(&sel);
                let seen = action(st(), headers.clone(), Some(Json(json!({"action": "eval", "script": script, "session": session})))).await;
                if !seen.status().is_success() {
                    return Some(seen);
                }
                let bytes = axum::body::to_bytes(seen.into_body(), 1 << 20).await.ok()?;
                let v: Value = serde_json::from_slice(&bytes).ok()?;
                if v.get("error").is_some_and(|e| !e.is_null()) {
                    return Some(Json(v).into_response());
                }
                let what = format!("selector {sel:?}");
                let at = v.pointer("/data/result").cloned().unwrap_or(Value::Null);
                if let Some((code, v)) = chrome::ground_refusal(&at, &what) {
                    return Some(err(StatusCode::from_u16(code).unwrap_or(StatusCode::CONFLICT), v));
                }
                let forced = body.get("force") == Some(&json!(true));
                if let (Some(by), false) = (at.get("obscured_by").and_then(Value::as_str), forced) {
                    return Some(err(StatusCode::CONFLICT, chrome::obscured_refusal(&what, by)));
                }
                let o = body.as_object_mut()?;
                o.insert("x".into(), at["x"].clone());
                o.insert("y".into(), at["y"].clone());
                o.remove("selector");
            }
            action(st(), headers, Some(Json(body))).await
        }
        _ => return None,
    })
}

async fn action_inner(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let mut body = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let canon = normalize_action_body(&mut body);
    if canon.is_empty() || canon == "help" {
        return Json(actions_help(&canon)).into_response();
    }
    let body = body;
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let session = resolve_session(body.get("session").and_then(Value::as_str), &headers);
    let actor = explicit_session(body.get("session").and_then(Value::as_str), &headers);

    let get_str = |k: &str| body.get(k).and_then(Value::as_str).map(str::to_string);
    let get_f64 = |k: &str| body.get(k).and_then(Value::as_f64);
    let get_usize = |k: &str| body.get(k).and_then(Value::as_u64).map(|v| v as usize);

    // -- Request-shape validation FIRST: a 400 must not depend on whether a
    //    browser happens to be running (and the schema stays testable
    //    without Chrome). Messages match the Python handler's.
    let mut viewport_wh: Option<(u32, u32)> = None;
    match action.as_str() {
        "click" => {
            if get_str("ref").is_none()
                && get_str("selector").is_none()
                && get_usize("index").is_none()
                && !(get_f64("x").is_some() && get_f64("y").is_some())
            {
                return err(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "click needs ref (from GET /api/browser/state), selector, index, or x,y" }),
                );
            }
            if let Some(r) = get_str("ref") {
                if chrome::parse_ref(&r).is_none() {
                    return err(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": format!("ref {r:?} is not an element ref; refs look like e12 and come from GET /api/browser/state") }),
                    );
                }
            }
            if let Some(e) = body.get("expect") {
                if let Err(error) = chrome::validate_expect(e) {
                    return err(StatusCode::BAD_REQUEST, json!({ "error": error }));
                }
            }
        }
        "eval" => {
            if get_str("script")
                .map(|s| s.trim().is_empty())
                .unwrap_or(true)
            {
                return err(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "script required" }),
                );
            }
        }
        "input" => {
            let has_ref = get_str("ref").and_then(|r| chrome::parse_ref(&r)).is_some();
            let named = has_ref || get_usize("index").is_some() || get_str("selector").is_some_and(|s| !s.trim().is_empty());
            if !named || get_str("text").is_none() {
                return err(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "input needs ref, index or selector, and text" }),
                );
            }
        }
        "viewport" => {
            let dev = get_str("device").unwrap_or_default().trim().to_lowercase();
            let named = VIEWPORT_DEVICES
                .iter()
                .find(|(n, ..)| *n == dev)
                .map(|(_, w, h)| (*w, *h));
            let explicit = match (
                body.get("width").and_then(Value::as_u64),
                body.get("height").and_then(Value::as_u64),
            ) {
                (Some(w), Some(h)) => Some((w as u32, h as u32)),
                _ => None,
            };
            viewport_wh = named.or(explicit);
            if viewport_wh.is_none() {
                let mut names: Vec<&str> = VIEWPORT_DEVICES.iter().map(|(n, ..)| *n).collect();
                names.sort_unstable();
                return err(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": format!("viewport needs width+height, or device (one of {})", names.join(", ")) }),
                );
            }
        }
        "wait" => {
            let has = |k: &str| get_str(k).map(|s| !s.trim().is_empty()).unwrap_or(false);
            if !has("selector") && !has("text") {
                return err(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "wait needs selector or text" }),
                );
            }
        }
        "files" => {
            if let Err(error) = validate_file_action(&body) {
                tracing::warn!(
                    verdict = "browser_files_schema_rejected",
                    measured = true,
                    n_considered = 1,
                    "{error}"
                );
                return err(StatusCode::BAD_REQUEST, json!({ "error": error }));
            }
        }
        "download" => {
            if get_str("url").map(|u| u.trim().is_empty()).unwrap_or(true) {
                return err(StatusCode::BAD_REQUEST, json!({ "error": "download needs url (absolute, or relative to the page)" }));
            }
        }
        "dialog" => {
            if body.get("accept").and_then(Value::as_bool).is_none() {
                return err(StatusCode::BAD_REQUEST, json!({ "error": "dialog needs accept: true (OK) or false (Cancel)" }));
            }
        }
        "type" | "key" | "scroll" | "back" | "forward" | "reload" | "extract" | "hover" | "drag" | "tab" => {}
        other => return err(StatusCode::BAD_REQUEST, actions_help(other)),
    }

    if let Err(error) = browser_input::check(&action, &body) {
        return err(StatusCode::BAD_REQUEST, json!({ "error": error }));
    }

    if let Some(r) = super::browser_takeover::gate(&headers, &session, "action", &action) {
        return r;
    }
    action_closed(&session).await;
    if action == "tab" {
        // Before connecting: the page it leaves may be stopped by a pop-up.
        let to = ["tab", "id", "to"].into_iter().find_map(&get_str).unwrap_or_default();
        return super::browser_tabs::act(&state, actor.as_deref(), &session, &to).await;
    }
    let windows_before = crate::integrations::browser_windows::mark();
    let connected = if action == "dialog" {
        connect_session_any(&session, None).await
    } else {
        connect_session(&session, None).await
    };
    let (page, mut cdp) = match connected {
        Ok(x) => x,
        Err(r) => return r,
    };
    // A worker's write into a site that messages people outside needs the
    // owner's approval of that message first (api/outbound.rs). The server's
    // own publishers (drive) hold their own approval.
    if SERVER_DRIVE.try_with(|_| ()).is_err() {
        if let Some(worker) = headers.get("x-amux-session").and_then(|v| v.to_str().ok()).map(str::trim).filter(|w| !w.is_empty()) {
            if let Some(refused) = super::outbound::browser_gate(&state, worker, &page.url, &action, &body) {
                return refused;
            }
            // Submitting a website form is a message too (api/outbound_form.rs).
            if let Some(js) = super::outbound_form::probe(&page.url, &action, &body) {
                let form = cdp.eval(&js, 5).await.unwrap_or_else(|e| json!({"form": false, "error": with_cause(&e)}));
                if let Some(refused) = super::outbound_form::gate(&state, worker, &page.url, &action, &form).await {
                    return refused;
                }
            }
        }
    }
    crate::integrations::browser::touch_verb_for_session(&session);
    let ten = Duration::from_secs(10);
    let audit = action_audit_fields(&body, &page.url);
    let action_started = std::time::Instant::now();

    macro_rules! audited_return {
        ($response:expr) => {{
            let response = $response;
            let status = response.status();
            close_action(&state, actor.as_deref(), &session, cdp, audit, action_started, status).await;
            return response;
        }};
    }

    // More than a plain left click takes the real pointer path.
    let pointer = matches!(action.as_str(), "hover" | "drag") || matches!(browser_input::click_how(&body), Ok(Some(_)));
    let response = match action.as_str() {
        "click" | "hover" | "drag" => {
            // GROUNDED path: a ref (or an index carrying its observation_id)
            // gets the stale check, the stability/hit test and a real pointer
            // click. The legacy selector/index/x,y paths keep their behaviour
            // but now report what the click did, too.
            let obs = get_str("observation_id");
            let grounded_index = get_str("ref")
                .and_then(|r| chrome::parse_ref(&r))
                .or_else(|| obs.as_ref().and(get_usize("index")));
            let expect = body.get("expect").cloned();
            let pre = cdp.eval(chrome::EFFECT_PRE_JS, 10).await.unwrap_or(Value::Null);
            let dispatched: Result<Result<Value, (u16, Value)>, anyhow::Error> = if pointer {
                browser_input::pointer(&mut cdp, &action, &body).await
            } else if let Some(i) = grounded_index {
                let what = match get_str("ref") { Some(r) => format!("ref {r}"), None => format!("element index {i}") };
                chrome::click_grounded(
                    &mut cdp, i, obs.as_deref(),
                    body.get("force").and_then(Value::as_bool).unwrap_or(false), &what,
                ).await.map(|r| r.map(|clicked| json!({ "ok": true, "dispatched": true, "method": "pointer", "clicked": clicked })))
            } else {
                let out = if let Some(sel) = get_str("selector") {
                    chrome::click_selector(&mut cdp, &sel).await
                } else if let Some(i) = get_usize("index") {
                    chrome::click_index(&mut cdp, i).await
                } else {
                    let (x, y) = (get_f64("x").unwrap_or(0.0), get_f64("y").unwrap_or(0.0));
                    chrome::click_xy(&mut cdp, x, y)
                        .await
                        .map(|()| json!({ "ok": true, "clicked": { "x": x, "y": y } }))
                };
                out.map(|v| if v.get("error").is_some() { Err((400, v)) } else {
                    let mut v = v;
                    v["dispatched"] = json!(true);
                    v["method"] = json!(if get_str("selector").is_some() || get_usize("index").is_some() { "element.click" } else { "pointer" });
                    Ok(v)
                })
            };
            match dispatched {
                Ok(Ok(mut v)) => {
                    let verify = chrome::verify_effect(&mut cdp, &pre, expect.as_ref(), grounded_index.or(get_usize("index"))).await;
                    let mut effect = verify["observed_effect"].clone();
                    let windows = super::browser_tabs::opened(&page.target_id, windows_before);
                    if !windows.is_empty() {
                        effect["none_observed"] = json!(false);
                        effect["opened_window"] = json!(true);
                        v["opened_tabs"] = json!(windows);
                        v["hint"] = json!(super::browser_tabs::HINT);
                    }
                    let met = verify.pointer("/expect/met").and_then(Value::as_bool);
                    v["observed_effect"] = effect.clone();
                    v["waited_ms"] = verify["waited_ms"].clone();
                    if let Some(e) = verify.get("expect") { v["expect"] = e.clone(); }
                    let kind = if effect["navigated"] == json!(true) { "navigated" }
                        else if effect["url_changed"] == json!(true) { "url_changed" }
                        else if effect["opened_window"] == json!(true) { "opened_window" }
                        else if effect["none_observed"] == json!(true) { "none_observed" }
                        else if effect["navigating"] == json!(true) { "navigating" }
                        else { "dom_changed" };
                    let method = v["method"].as_str().unwrap_or("").to_string();
                    tracing::info!(session = %session, verdict = "browser_act", action = %action, method = %method,
                        effect = kind, expect_met = ?met, measured = true, n_considered = 1,
                        "browser {action} dispatched; effect {kind}");
                    if body.get("observe_after").and_then(Value::as_bool).unwrap_or(false) {
                        if let Ok(next) = state_payload(&mut cdp, &session).await { v["next"] = next; }
                    }
                    if met == Some(false) {
                        v["ok"] = json!(false);
                        v["error"] = v.pointer("/expect/timeout_reason").cloned().unwrap_or(json!("expectation not met"));
                        let unmet = v.pointer("/expect/unmet").cloned().unwrap_or_default().to_string();
                        tracing::warn!(session = %session, verdict = "browser_expect_unmet", measured = true, n_considered = 1,
                            unmet = %unmet, "click dispatched but its stated postcondition did not hold");
                        err(StatusCode::UNPROCESSABLE_ENTITY, v)
                    } else {
                        Json(v).into_response()
                    }
                }
                Ok(Err((code, v))) => {
                    let refusal = v.get("code").and_then(Value::as_str).unwrap_or("error").to_string();
                    tracing::warn!(session = %session, verdict = "browser_act_refused", code = %refusal,
                        measured = true, n_considered = 1, "browser click refused before dispatch");
                    err(StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST), v)
                }
                Err(e) => err(cdp_status(&e), json!({ "error": with_cause(&e) })),
            }
        }
        "type" => {
            let text = get_str("text").unwrap_or_default();
            // Text typed while a button, a box or nothing has focus goes nowhere,
            // and Chrome still answers ok.
            if cdp.eval(NOTHING_TO_TYPE_IN, 10).await.ok() == Some(json!(true)) {
                tracing::warn!(session = %session, verdict = "browser_act_refused", code = "no_focus",
                    measured = true, n_considered = 1, "browser type refused: what has focus takes no text");
                audited_return!(err(StatusCode::BAD_REQUEST, json!({ "code": "no_focus",
                    "error": "no field has focus, so the text would go nowhere; nothing was typed",
                    "hint": "click the field first, or use input with its ref to fill it in one step" })));
            }
            // replace:true clears the focused field first (select its contents,
            // so the text replaces them through the browser's own input path).
            if body.get("replace").and_then(Value::as_bool) == Some(true) {
                let _ = cdp.eval(SELECT_FOCUSED_CONTENTS, 10).await;
            }
            match cdp
                .call("Input.insertText", json!({ "text": text }), ten)
                .await
            {
                Ok(_) => {
                    // What the focused field holds now, so typing into a
                    // pre-filled field shows the doubled value in this very
                    // reply (2026-10-26) instead of six steps later. A
                    // secret field (SECRET_FIELD_JS) reports its length only.
                    let back = cdp
                        .eval(&format!("(function(){{{}\nvar e=document.activeElement;if(!e||!('value' in e))return null;\
                               return amuxSecret(e)?{{length:String(e.value).length}}:{{value:String(e.value).slice(0,500)}};}})()",
                               chrome::SECRET_FIELD_JS), 10)
                        .await
                        .ok()
                        .filter(|v| !v.is_null());
                    Json(json!({ "ok": true, "typed": text.chars().count(), "backend": "native",
                        "field_after": back,
                        "note": "type inserts at the caret; to replace a field's contents use input (or type with replace:true)" }))
                        .into_response()
                }
                Err(e) => err(cdp_status(&e), json!({ "error": with_cause(&e) })),
            }
        }
        "input" => {
            let idx = get_str("ref")
                .and_then(|r| chrome::parse_ref(&r))
                .or(get_usize("index"))
                .unwrap_or(0);
            let by_list = get_str("ref").is_some() || get_usize("index").is_some();
            let selector = get_str("selector").filter(|_| !by_list);
            let (field, what) = match &selector {
                Some(s) => (chrome::query_js(s), format!("selector {s:?}")),
                None => (format!("(window.__amux_els||[])[{idx}]"), format!("element index {idx}")),
            };
            let text = get_str("text").unwrap_or_default();
            // Same staleness rule as a grounded click: an observation_id that
            // no longer describes this document's list is refused, not guessed.
            if let Some(obs) = get_str("observation_id") {
                let check = format!(
                    "(function(){{var w={o},g=window.__amux_gen||'',c=window.__amux_obs||'';\
                     if(String(w).split('.')[0]!==g)return {{code:'STALE_DOCUMENT',current:c}};\
                     if(w!==c)return {{code:'STALE_OBSERVATION',current:c}};return {{code:'OK'}};}})()",
                    o = json!(obs)
                );
                match cdp.eval(&check, 10).await {
                    Ok(g) => {
                        if let Some((code, v)) = chrome::ground_refusal(&g, &format!("element e{idx}")) {
                            audited_return!(err(StatusCode::from_u16(code).unwrap_or(StatusCode::CONFLICT), v));
                        }
                    }
                    Err(e) => audited_return!(err(cdp_status(&e), json!({ "error": with_cause(&e) }))),
                }
            }
            // Focus element[idx] of the /state list and SELECT what it holds,
            // so the typed text replaces it. `e.value=''` was not enough: a
            // framework-controlled field (React) puts its own value back and
            // the text was appended to it ("Kayla@…comKayla@…com", NetSuite,
            // 2026-10-26). Typing over a selection goes through the browser's
            // own input path, which every framework hears.
            let js = format!(
                "(function(){{var e={field};\
                 if(!e)return 'NOELEMENT';if(!e.isConnected)return 'STALE';\
                 e.scrollIntoView({{block:'center'}});e.focus();\
                 {sel}return 'FOCUSED';}})()",
                sel = SELECT_E_CONTENTS,
            );
            let raw = match cdp.eval(&js, 20).await {
                Ok(r) => r,
                Err(e) => audited_return!(err(cdp_status(&e), json!({ "error": with_cause(&e) }),)),
            };
            if raw.as_str() != Some("FOCUSED") {
                let v = chrome::click_outcome(
                    &raw,
                    &what,
                    "refs and selectors come from GET /api/browser/state; fetch it again",
                );
                audited_return!(err(StatusCode::BAD_REQUEST, v));
            }
            match cdp
                .call("Input.insertText", json!({ "text": text }), ten)
                .await
            {
                Ok(_) => {
                    // VERIFY, do not assume: a framework can reject or rewrite
                    // what was typed (masking, maxlength, a controlled input
                    // that resets). Read the field back and say whether it holds
                    // the text.
                    let back = cdp
                        .eval(&format!("(function(){{var e={field};return e&&('value' in e)?String(e.value):(e?String(e.innerText||''):null);}})()"), 10)
                        .await
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string));
                    let holds = back.as_deref().map(|b| b.contains(&text));
                    if holds == Some(false) {
                        tracing::warn!(session = %session, verdict = "browser_input_not_held", measured = true, n_considered = 1,
                            "typed into {what} but the field does not contain the text afterwards");
                    }
                    let mut done = json!({ "ok": true, "typed": text.chars().count(),
                                 "observed_effect": { "value_holds_text": holds,
                                     "value_chars": back.as_ref().map(|b| b.chars().count()) } });
                    match &selector {
                        Some(s) => done["selector"] = json!(s),
                        None => {
                            done["index"] = json!(idx);
                            done["ref"] = json!(format!("e{idx}"));
                        }
                    }
                    Json(done).into_response()
                }
                Err(e) => err(cdp_status(&e), json!({ "error": with_cause(&e) })),
            }
        }
        "key" => {
            let k = get_str("key").unwrap_or_default();
            let pressed = match browser_input::parse_key(&k) {
                Ok(combo) => browser_input::press(&mut cdp, &combo).await,
                Err(e) => Err(anyhow::anyhow!(e)),
            };
            match pressed {
                Ok(()) => Json(json!({ "ok": true, "key": k })).into_response(),
                Err(e) => err(cdp_status(&e), json!({ "error": with_cause(&e) })),
            }
        }
        "scroll" => match browser_input::scroll(&mut cdp, &body).await {
            Ok(Ok(v)) => Json(v).into_response(),
            Ok(Err((code, v))) => err(StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST), v),
            Err(e) => err(cdp_status(&e), json!({ "error": with_cause(&e) })),
        },
        "eval" => {
            let script = get_str("script").unwrap_or_default();
            // `focused`: the page believes its window has focus while this
            // script runs. A minimized window has none, and an editor that
            // commits only while focused drops what a script types into it.
            // The override ends with this connection.
            if body.get("focused").and_then(Value::as_bool).unwrap_or(false) {
                if let Err(e) = cdp.call("Emulation.setFocusEmulationEnabled", json!({ "enabled": true }), ten).await {
                    tracing::warn!(session = %session, error = %with_cause(&e), measured = true, n_considered = 1,
                        verdict = "browser_focus_emulation_failed", "a focused eval runs without focus: the page may drop typed text");
                }
            }
            match cdp.eval(&script, 30).await {
                Ok(mut result) => {
                    // AMUX-3062: an eval result over the cap was truncated with the
                    // notice appended INTO the string while the envelope still read
                    // {ok:true} — silent data loss that reads as success (amux-gtm
                    // scraped a 10589-char page, got 23 of 34 records, and the run
                    // would have passed review). Surface the cut in the ENVELOPE so
                    // a run/reviewer detects it structurally, not by substring match.
                    let mut cut: Option<(usize, usize)> = None; // (full_len, cap)
                    if let Some(s) = result.as_str() {
                        let cap = chrome::obs_eval_cap();
                        cut = chrome::obs_truncation(s, cap).map(|full| (full, cap));
                        result = json!(chrome::obs_cap(s, cap));
                    }
                    // `data.result` mirrors the browser-use CLI shape some
                    // dashboard readers still consume (viewport probe).
                    let mut env = json!({
                        "ok": true,
                        "result": result,
                        "data": { "result": result },
                        "backend": "native",
                    });
                    if let Some((full, cap)) = cut {
                        // Two-fixes log signal: the next silent truncation is now
                        // visible in the request log without comparing to a direct
                        // fetch — grep "browser eval truncated".
                        tracing::warn!(
                            session = %session, full_length = full, cap,
                            "browser eval truncated at the cap — {} chars past the cap are NOT in the result (AMUX-3062); envelope carries truncated=true",
                            full - cap
                        );
                        env["truncated"] = json!(true);
                        env["full_length"] = json!(full);
                        env["eval_cap"] = json!(cap);
                    }
                    Json(env).into_response()
                }
                // Page exceptions AND transport failures both answer 400
                // with the description — Python's eval contract.
                Err(e) => err(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": with_cause(&e), "backend": "native" }),
                ),
            }
        }
        // TSPIN-2343: attach local files to an <input type=file>.
        //
        // Every other action here drives the page through `Runtime.evaluate`,
        // and this one CANNOT: `input.files` is not assignable from page script
        // by design — that restriction is the browser's file-upload security
        // model, not an oversight to work around. So the only route is the one
        // the debugger protocol reserves for a driver,
        // `DOM.setFileInputFiles`, which is also what page.setInputFiles is
        // built on in Playwright.
        //
        // Consequence for the reader: this is the one action whose paths are
        // resolved on the machine running CHROME, not by the page. Both
        // validations above (absolute, exists) are about that seam.
        "download" => {
            // The page's own fetch, so the file comes with the profile's
            // cookies and the page's origin, as a click on the link would
            // (NetSuite, 2026-10-26: no way to download a file through a
            // profile, so the worker wrote export scripts). The bytes go to
            // disk; the reply carries the path, never the content.
            let url = get_str("url").unwrap_or_default();
            let max: usize = 50 * 1024 * 1024;
            let js = format!(
                "(async()=>{{const r=await fetch({u},{{credentials:'include'}});const b=new Uint8Array(await r.arrayBuffer());\
                 if(b.length>{max})return {{error:'larger than 50 MB',size:b.length,status:r.status}};let s='';\
                 for(let i=0;i<b.length;i+=32768)s+=String.fromCharCode.apply(null,b.subarray(i,i+32768));\
                 return {{status:r.status,url:r.url,type:r.headers.get('content-type')||'',disposition:r.headers.get('content-disposition')||'',size:b.length,b64:btoa(s)}};}})()",
                u = json!(url)
            );
            let r = match cdp.eval(&js, 120).await {
                Ok(v) => v,
                Err(e) => audited_return!(err(cdp_status(&e), json!({ "error": with_cause(&e) }))),
            };
            if let Some(e) = r.get("error") {
                audited_return!(err(StatusCode::PAYLOAD_TOO_LARGE, json!({ "error": e, "size": r.get("size") })));
            }
            use base64::Engine as _;
            let bytes = match base64::engine::general_purpose::STANDARD.decode(r["b64"].as_str().unwrap_or("")) {
                Ok(b) => b,
                Err(e) => audited_return!(err(StatusCode::BAD_GATEWAY, json!({ "error": format!("the page returned unreadable bytes: {e}") }))),
            };
            let name = download_file_name(get_str("filename").as_deref(), r["disposition"].as_str().unwrap_or(""), r["url"].as_str().unwrap_or(&url));
            let dir = chrome::amux_home().join("downloads").join(if session.is_empty() { "anonymous" } else { session.as_str() });
            let path = dir.join(&name);
            if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, &bytes)) {
                audited_return!(err(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": format!("could not save {}: {e}", path.display()) })));
            }
            let status = r["status"].as_u64().unwrap_or(0);
            tracing::info!(session = %session, bytes = bytes.len(), status, verdict = "browser_download_saved", "browser: saved a download from the page's session (content not logged)");
            Json(json!({
                "ok": (200..300).contains(&status),
                "path": path,
                "size": bytes.len(),
                "http_status": status,
                "content_type": r["type"],
                "url": r["url"],
                "note": if (200..300).contains(&status) { Value::Null } else { json!("the server answered with an error status; the saved file is that answer (often a sign-in page)") },
            }))
            .into_response()
        }
        "files" => {
            let selector = get_str("selector").unwrap_or_default();
            let files: Vec<String> = body
                .get("files")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            match chrome::set_input_files(&mut cdp, &selector, &files).await {
                Ok(v) if v.get("error").is_some() => err(StatusCode::BAD_REQUEST, v),
                Ok(v) => Json(v).into_response(),
                // Same AMUX-98 class as "click": set_input_files' own probe
                // interpolates the caller's selector into a querySelector
                // eval, so a malformed one throws here too.
                Err(e) => err(cdp_status(&e), json!({ "error": with_cause(&e) })),
            }
        }
        "dialog" => {
            let accept = body.get("accept").and_then(Value::as_bool).unwrap_or(false);
            match crate::integrations::browser_keeper::answer(&page.ws_url, accept, get_str("text").as_deref()).await {
                Ok(d) => Json(json!({ "ok": true, "accepted": accept, "dialog": d.json() })).into_response(),
                Err(e) => err(StatusCode::CONFLICT, json!({ "error": e, "code": "no_dialog" })),
            }
        }
        "back" | "forward" | "reload" => match cdp.eval(match action.as_str() {
            "back" => "history.back()",
            "forward" => "history.forward()",
            _ => "location.reload()",
        }, 10).await {
            Ok(_) => Json(json!({ "ok": true })).into_response(),
            Err(e) => err(cdp_status(&e), json!({ "error": with_cause(&e) })),
        },
        "extract" => match state_payload(&mut cdp, &session).await {
            Ok(v) => Json(v).into_response(),
            Err(r) => r,
        },
        "wait" => {
            let timeout_ms = body
                .get("timeout")
                .and_then(Value::as_u64)
                .unwrap_or(5000)
                .min(60_000);
            let (what, probe) =
                if let Some(sel) = get_str("selector").filter(|s| !s.trim().is_empty()) {
                    (
                        format!("selector {sel:?}"),
                        format!("!!document.querySelector({})", json!(sel)),
                    )
                } else {
                    let text = get_str("text").unwrap_or_default();
                    (
                        format!("text {text:?}"),
                        format!(
                            "(((document.body&&document.body.innerText)||'').indexOf({}) !== -1)",
                            json!(text)
                        ),
                    )
                };
            let started = std::time::Instant::now();
            let deadline = started + Duration::from_millis(timeout_ms);
            // Declares requested-wait semantics to the request log
            // (AMUX-3513): a wait's latency is the CALLER's budget, and a
            // timed-out wait is a 200 at exactly that budget — twelve of
            // those read as a 7.1x /api/browser p95 regression to the
            // latency detector, which now skips rows carrying this marker.
            let slow_ok = [("x-amux-slow-ok", "wait-budget")];
            loop {
                match cdp.eval(&probe, 10).await {
                    Ok(v) if v.as_bool() == Some(true) => {
                        audited_return!((
                            slow_ok,
                            Json(json!({
                                "ok": true,
                                "found": what,
                                "waited_ms": started.elapsed().as_millis() as u64,
                            })),
                        )
                            .into_response());
                    }
                    Ok(_) => {}
                    // AMUX-98: `probe` interpolates the caller's own
                    // selector when one was given (the text-search branch
                    // above has no selector to be malformed), so this is
                    // the same class of caller mistake as "click".
                    Err(e) => {
                        audited_return!(err(cdp_status(&e), json!({ "error": with_cause(&e) }),))
                    }
                }
                if std::time::Instant::now() >= deadline {
                    // A timeout is an OUTCOME, not a malformed request: 200
                    // with ok:false, like the CLI shape Python relays.
                    audited_return!((
                        slow_ok,
                        Json(json!({
                            "ok": false,
                            "error": format!("timed out after {timeout_ms}ms waiting for {what}"),
                        })),
                    )
                        .into_response());
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        "viewport" => {
            let (w, h) = viewport_wh.unwrap_or((1280, 900));
            match crate::integrations::browser_keeper::set_size(&page.ws_url, w, h).await {
                Ok(_) => {
                    let seen = cdp
                        .eval("({w:window.innerWidth,h:window.innerHeight})", 10)
                        .await
                        .unwrap_or(Value::Null);
                    Json(json!({ "ok": true, "viewport": { "w": w, "h": h }, "measured": seen }))
                        .into_response()
                }
                Err(e) => err(StatusCode::BAD_GATEWAY, json!({ "error": e })),
            }
        }
        _ => unreachable!("validated above"),
    };
    // A pop-up this step opened is the thing to know, whatever the handler
    // made of the call it cut short.
    let response = match crate::integrations::browser_keeper::dialog(&page.ws_url) {
        Some(d) => dialog_reply(d, true),
        None => response,
    };
    let status = response.status();
    close_action(&state, actor.as_deref(), &session, cdp, audit, action_started, status).await;
    response
}

#[derive(Deserialize, Default)]
struct InspectQuery {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    clear: Option<String>,
    #[serde(default)]
    limit: Option<String>,
    #[serde(default, rename = "type")]
    type_: Option<String>,
}

async fn inspect(headers: HeaderMap, Query(q): Query<InspectQuery>) -> Response {
    let session = resolve_session(q.session.as_deref(), &headers);
    let clear = matches!(q.clear.as_deref(), Some("1") | Some("true") | Some("yes"));
    let limit = q
        .limit
        .as_deref()
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, 500);
    let (_page, mut cdp) = match connect_session(&session, None).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    match inspect_payload(&mut cdp, clear, limit).await {
        Ok(data) => {
            // `type` filter, ported: keep url/installed/counts + one bucket.
            let tf = q.type_.as_deref().unwrap_or("all");
            if matches!(tf, "console" | "network" | "errors" | "resources") {
                return Json(json!({
                    "url": data.get("url"),
                    "installed": data.get("installed"),
                    tf: data.get(tf),
                    "counts": data.get("counts"),
                }))
                .into_response();
            }
            Json(data).into_response()
        }
        Err(r) => r,
    }
}

async fn inspect_payload(
    cdp: &mut chrome::CdpClient,
    clear: bool,
    limit: usize,
) -> Result<Value, Response> {
    // Install the capture shim first (idempotent per page) so counts start
    // accruing from the first inspect even when nobody navigated natively;
    // Resource Timing back-fills earlier requests either way.
    let _ = cdp.eval(chrome::CAPTURE_JS, 15).await;
    cdp.eval(&chrome::inspect_js(limit, clear), 15)
        .await
        .map_err(|e| err(StatusCode::BAD_GATEWAY, json!({ "error": with_cause(&e) })))
}

async fn inspect_clear(headers: HeaderMap, body: Option<Json<Value>>) -> Response {
    let body = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let session = resolve_session(body.get("session").and_then(Value::as_str), &headers);
    let (_page, mut cdp) = match connect_session(&session, None).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    match inspect_payload(&mut cdp, true, 1).await {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

#[derive(Deserialize, Default)]
struct SearchQuery {
    #[serde(default)]
    q: Option<String>,
}

/// Python's google-scrape search, mechanically: navigate the dedicated
/// `search` session's tab, settle, scrape result cards.
async fn search(Query(sq): Query<SearchQuery>) -> Response {
    let Some(q) = sq.q.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
        return err(StatusCode::BAD_REQUEST, json!({ "error": "q required" }));
    };
    let url = format!("https://www.google.com/search?q={}", urlenc(&q));
    let (_page, mut cdp) = match connect_session("search", Some(&url)).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if let Err(e) = chrome::navigate_and_settle(&mut cdp, &url).await {
        return err(StatusCode::BAD_GATEWAY, json!({ "error": with_cause(&e) }));
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let scrape = r#"
        Array.from(document.querySelectorAll('div.g')).slice(0,8).map(el => ({
            title: (el.querySelector('h3') || {}).textContent || '',
            url: (el.querySelector('a') || {}).href || '',
            snippet: (el.querySelector('.VwiC3b, [data-sncf]') || {}).textContent || ''
        })).filter(r => r.title)
    "#;
    match cdp.eval(scrape, 30).await {
        Ok(v) if v.is_array() => Json(json!({ "results": v })).into_response(),
        Ok(v) => Json(json!({ "results": [], "raw": v, "note": "scrape matched nothing — google may be showing a consent/challenge page" })).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, json!({ "error": with_cause(&e) })),
    }
}

fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn sessions() -> Response {
    let bindings = chrome::session_bindings().await;
    Json(json!({
        "sessions": bindings
            .into_iter()
            .map(|(name, target, alive)| json!({
                "name": name,
                "status": if alive { "active" } else { "closed" },
                "target": target,
            }))
            .collect::<Vec<_>>(),
    }))
    .into_response()
}

/// GET /api/browser/history — the durable browser subset of `session_events`.
///
/// The generic `amux why session <name>` view also sees these rows, but a
/// first-class route keeps the Browser UI and API callers from reverse-
/// engineering the shared ledger. Counts sit beside the bounded result so an
/// empty page means "measured and empty", while `truncated` names a partial
/// answer instead of letting LIMIT masquerade as the whole history.
async fn history(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    const KNOWN: [&str; 4] = ["session", "event", "limit", "since_h"];
    let mut unknown: Vec<&str> = q
        .keys()
        .map(String::as_str)
        .filter(|k| !KNOWN.contains(k))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return err(
            StatusCode::BAD_REQUEST,
            json!({
                "error": format!("unknown query param(s): {}", unknown.join(", ")),
                "accepted": KNOWN,
            }),
        );
    }
    let session = resolve_session(q.get("session").map(String::as_str), &headers);
    let limit = match q.get("limit") {
        Some(raw) => match raw.parse::<i64>() {
            Ok(n) if n > 0 => n.min(500),
            _ => {
                return err(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "limit must be a positive integer (maximum 500)" }),
                )
            }
        },
        None => 100,
    };
    let since_h = match q.get("since_h") {
        Some(raw) => match raw.parse::<f64>() {
            Ok(n) if n >= 0.0 && n.is_finite() => n,
            _ => {
                return err(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "since_h must be a non-negative number" }),
                )
            }
        },
        None => 0.0,
    };
    let since_epoch = if since_h == 0.0 {
        0.0
    } else {
        crate::config::now_f64() - since_h * 3_600.0
    };
    let event = q.get("event").map(|v| v.trim()).unwrap_or("");
    if !event.is_empty()
        && !event
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return err(
            StatusCode::BAD_REQUEST,
            json!({ "error": "event must contain only letters, digits, dot, underscore, or dash" }),
        );
    }
    let event_type = if event.is_empty() {
        String::new()
    } else if event.starts_with("browser.") {
        event.to_string()
    } else {
        format!("browser.{event}")
    };

    let store = state.store.clone();
    let session_for_query = session.clone();
    let event_for_query = event_type.clone();
    let joined = tokio::task::spawn_blocking(move || -> anyhow::Result<(i64, Vec<Value>)> {
        let conn = store.read()?;
        let total: i64 = conn.query_row(
            "SELECT COUNT(*) FROM session_events
             WHERE session=?1 AND type LIKE 'browser.%'
               AND (?2='' OR type=?2) AND ts>=?3",
            rusqlite::params![session_for_query, event_for_query, since_epoch],
            |r| r.get(0),
        )?;
        let mut stmt = conn.prepare(
            "SELECT id, ts, type, data, source FROM session_events
             WHERE session=?1 AND type LIKE 'browser.%'
               AND (?2='' OR type=?2) AND ts>=?3
             ORDER BY id DESC LIMIT ?4",
        )?;
        let rows = stmt
            .query_map(
                rusqlite::params![session_for_query, event_for_query, since_epoch, limit],
                |r| {
                    let id: i64 = r.get(0)?;
                    let ts: f64 = r.get(1)?;
                    let event: String = r.get(2)?;
                    let raw: Option<String> = r.get(3)?;
                    let source: String = r.get(4)?;
                    let data = raw
                        .as_deref()
                        .and_then(|v| serde_json::from_str::<Value>(v).ok())
                        .unwrap_or(Value::Null);
                    let at = chrono::DateTime::from_timestamp(ts as i64, 0).map(|v| v.to_rfc3339());
                    Ok(json!({
                        "id": id,
                        "ts": ts,
                        "at": at,
                        "event": event,
                        "data": data,
                        "source": source,
                    }))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((total, rows))
    })
    .await;
    match joined {
        Ok(Ok((total, events))) => Json(json!({
            "session": session,
            "event": if event_type.is_empty() { Value::Null } else { json!(event_type) },
            "since_h": since_h,
            "measured": true,
            "n_considered": total,
            "returned": events.len(),
            "truncated": total > events.len() as i64,
            "sensitive_values_recorded": false,
            "events": events,
        }))
        .into_response(),
        Ok(Err(error)) => {
            tracing::warn!(
                target: "amux::browser_audit",
                session,
                verdict = "history_query_failed",
                error = %error,
                "browser audit history could not be read"
            );
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": with_cause(&error), "measured": false, "n_considered": 0 }),
            )
        }
        Err(error) => {
            tracing::warn!(
                target: "amux::browser_audit",
                session,
                verdict = "history_join_failed",
                error = %error,
                "browser audit history task failed"
            );
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": with_cause(&error), "measured": false, "n_considered": 0 }),
            )
        }
    }
}

async fn pw_profiles_list() -> Response {
    Json(json!({ "profiles": chrome::pw_profiles(&chrome::amux_home()) })).into_response()
}

#[derive(Deserialize, Default)]
struct SaveProfileBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

async fn save_profile(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<SaveProfileBody>>,
) -> Response {
    let Json(b) = body.unwrap_or_default();
    let session = resolve_session(b.session.as_deref(), &headers);
    let actor = explicit_session(b.session.as_deref(), &headers);
    let mut name = b.name.unwrap_or_default().trim().to_string();
    if name.is_empty() {
        // Python defaults to the session's active profile; natively the one
        // running browser's profile IS that (or 'default' with none running).
        name = {
            // The SESSION'S browser, not "the" browser (AMUX-3828): with
            // several running, saving the wrong profile would write one
            // worker's auth state under another's name.
            let guard = chrome::RUNNING.lock().expect("browser registry poisoned");
            guard
                .values()
                .find(|r| !session.is_empty() && r.started_by == session)
                .or_else(|| {
                    if guard.len() == 1 {
                        guard.values().next()
                    } else {
                        None
                    }
                })
                .map(|r| r.profile.clone())
                .unwrap_or_default()
        };
        if name.trim().is_empty() {
            name = "default".into();
        }
    }
    let label = b.label.unwrap_or_default().trim().to_string();
    let mut host = b.host.unwrap_or_default().trim().to_lowercase();
    if host.is_empty() {
        // Best-effort: derive from the session's current page. No browser →
        // the registration still succeeds with no domain, like Python when
        // its eval fails.
        if let Ok(page) = chrome::resolve_page(&session, None).await {
            if let Ok(mut cdp) = chrome::CdpClient::connect(&page.ws_url).await {
                if let Ok(v) = cdp.eval("location.hostname", 10).await {
                    host = v.as_str().unwrap_or("").trim().to_lowercase();
                }
            }
        }
    }
    match chrome::registry_register(&chrome::amux_home(), &name, &host, &label) {
        Ok(entry) => {
            record_browser_event(
                &state,
                actor.as_deref(),
                &session,
                "profile_saved",
                json!({
                    "profile": name,
                    "domain_count": entry.get("domains").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
                }),
            )
            .await;
            Json(json!({
                "success": true,
                "profile": name,
                "host": host,
                "domains": entry.get("domains").cloned().unwrap_or_else(|| json!([])),
                "label": entry.get("label").cloned().unwrap_or_else(|| json!("")),
            }))
            .into_response()
        }
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": with_cause(&e) }),
        ),
    }
}

/// POST /api/browser/agent — an honest 501, deliberately NOT a port. The
/// Python endpoint runs a server-side model loop (Computer Use driving
/// browser-use). A model + prompt loop pinned inside the harness is the
/// D1/D3 shape: it cannot improve as models improve, and it spends the
/// harness's judgment where the WORKER's model should spend its own. The
/// exit is the amux worker driving the browser itself through the native
/// verbs below — capability that compounds with the model.
async fn agent() -> Response {
    err(
        StatusCode::NOT_IMPLEMENTED,
        json!({
            "error": "the model-driven browser agent loop is not implemented on this server",
            "capability": "POST /api/browser/agent — server-side vision/act loop over the page",
            "use_instead": [
                "POST /api/browser/start", "POST /api/browser/navigate",
                "GET /api/browser/state (indexed elements)", "GET /api/browser/screenshot",
                "POST /api/browser/action (click/type/input/key/scroll/eval/wait/viewport)",
                "GET /api/browser/inspect",
            ],
            "why": "a server-side agent loop pins a model + prompt inside the harness; the \
                    session's own model drives the browser through the native verbs instead, \
                    so browsing capability compounds as models improve (ethos D1/D3)",
        }),
    )
}

async fn catalog_404(uri: OriginalUri) -> Response {
    catalog_body(uri.0.path())
}

/// Name the routes (ported from Python): two sessions independently guessed
/// /api/browser/status for /state and read the bare "not found" as "the
/// browser API is down" — an error that sends you chasing the wrong cause is
/// the bug, not the typo.
fn catalog_body(path: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "error": format!("browser route not found: {path}"),
            "routes": [
                "GET /api/browser/status", "GET /api/browser/state", "GET /api/browser/screenshot",
                "GET /api/browser/profiles", "GET /api/browser/profile-access?level=&name=",
                "GET /api/browser/pw-profiles", "GET /api/browser/sessions",
                "GET /api/browser/history (durable redacted action trail)",
                "GET /api/browser/ios/targets (local iOS Simulator runtime/device inventory)",
                "POST /api/browser/ios/start (session, udid, url); /ios/{status,state,screenshot,action,stop} (explicit session required)",
                "GET /api/browser/inspect", "GET /api/browser/search",
                "POST /api/browser/start (profile, url, session; viewport at launch via device or width+height)",
                "POST /api/browser/navigate", "POST /api/browser/action",
                "POST /api/browser/stop", "POST /api/browser/inspect/clear",
                "POST /api/browser/keepalive (I am driving this over raw CDP; resets the activity reaper)",
                "POST /api/browser/save-profile", "POST /api/browser/profile/create",
                "DELETE /api/browser/profile/{name}",
                "POST /api/browser/agent (answers 501 — the session's model drives the native verbs)",
                "GET /api/browser/import/discover (scan for installed browsers and their profiles)",
                "POST /api/browser/import (import cookies from a browser profile)",
            ],
            "actions": ["click (ref + observation_id from /state [grounded pointer click], or selector|index|x,y; optional expect, force, observe_after)",
                        "type", "input (ref or index, + text; reads the field back)", "key",
                        "scroll", "eval", "wait", "extract", "back",
                        "viewport (width+height, or device=iphone|iphone-se|ipad|desktop)",
                        "files (selector + files[]: absolute paths, sets an <input type=file>)"],
            "eval_contract": "script must be a bare EXPRESSION; a `return` statement yields null",
            "grounded_act": "GET /api/browser/state returns observation_id and elements with ref, role, name, frame, rect and state. \
POST /api/browser/action {action:click, ref, observation_id, expect:{url_contains|url_changed|text|text_gone|selector|value, timeout_ms}} \
refuses a stale ref (409 stale_document/stale_observation), a disabled or covered element (409 disabled/obscured; force:true clicks the point anyway), \
sends a real pointer click, and reports dispatched separately from observed_effect. An unmet expect is a 422 naming what did not hold.",
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Tests — schema + routing only (live CDP paths need a real Chrome; the
// gated e2e lives in integrations::browser's #[ignore]d test + AMUX-2598's
// scripted run).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod unsynced_tests {
    use super::*;

    fn profile(name: &str, identity: &str, role: &str, on_disk: bool) -> chrome::BrowserProfile {
        chrome::BrowserProfile {
            name: name.into(), path: String::new(), last_used: None, size_mb: None, domains: Vec::new(),
            label: String::new(), role: role.into(), identity: identity.into(), registered: true, on_disk, owner: None,
        }
    }

    #[test]
    fn a_registered_identity_with_no_data_on_disk_is_named_rather_than_reported_missing() {
        let list = vec![
            profile("owner", "owner@mixpeek.com", "primary", true),
            profile("owner-personal", "personal@example.com", "personal", false),
            profile("owner-money", "owner@mixpeek.com", "restricted", false),
        ];
        assert_eq!(unsynced_matches(&list, Some("personal@example.com"), None), vec!["owner-personal"]);
        assert_eq!(unsynced_matches(&list, Some("owner@mixpeek.com"), Some("restricted")), vec!["owner-money"]);
        assert!(unsynced_matches(&list, Some("nobody@example.com"), None).is_empty(), "an unknown identity is still a plain miss");
        assert!(unsynced_matches(&list, Some("owner@mixpeek.com"), Some("primary")).is_empty(), "a profile on disk is not unsynced");
        assert!(unsynced_matches(&list, None, None).is_empty(), "no filter, nothing to explain");
    }
}

#[cfg(test)]
pub(crate) mod tests {
    /// MHC-816, reported by mixpeek-homepage-claude with two measured incidents
    /// on 2026-09-14: `/api/browser/stop` killed another lane's browser while
    /// the caller's stayed alive, and the second time the body named the
    /// caller's OWN pid and profile and it still killed the other one.
    ///
    /// The mechanism: the handler labelled the response from
    /// `running_all().into_iter().next()` (sorted NEWEST first) and then called
    /// `stop_as`, which stops the OLDEST. Two orderings in opposite directions,
    /// so with more than one browser running they could not agree. The body's
    /// pid/profile/session reached neither.
    ///
    /// The fixture is two browsers on two lanes, which is the smallest shape
    /// that can expose it — with one running, every wrong policy looks right.
    #[test]
    fn a_stop_targets_the_browser_the_request_names_and_refuses_to_guess() {
        // (profile, started_by, started_at, pid, cdp_port, last_verb_at).
        // beta is NEWER than alpha, so "newest" and "oldest" disagree here.
        let running = vec![
            (
                "alpha".to_string(),
                "tailspin".to_string(),
                100i64,
                111u32,
                9001u16,
                0i64,
            ),
            (
                "beta".to_string(),
                "mixpeek-homepage-claude".to_string(),
                200i64,
                222u32,
                9002u16,
                0i64,
            ),
        ];

        // BY PROFILE: the caller's own, not the other lane's.
        let got = super::resolve_stop_target(&running, Some("beta"), None, None);
        assert_eq!(
            got,
            Some(("beta".into(), "mixpeek-homepage-claude".into(), 222)),
            "a named profile must select that browser"
        );

        // BY PID: the exact failure reported — body named the caller's own pid.
        let got = super::resolve_stop_target(&running, None, Some(222), None);
        assert_eq!(
            got,
            Some(("beta".into(), "mixpeek-homepage-claude".into(), 222)),
            "a named pid must select that browser, not the oldest"
        );

        // The other lane is still reachable ON PURPOSE: a wedged browser must
        // be cleanable by whoever notices. What changed is that it happens only
        // when asked for by name.
        let got = super::resolve_stop_target(&running, Some("alpha"), None, None);
        assert_eq!(got, Some(("alpha".into(), "tailspin".into(), 111)));

        // BY SESSION, when that lane owns exactly one.
        let got = super::resolve_stop_target(&running, None, None, Some("tailspin"));
        assert_eq!(got, Some(("alpha".into(), "tailspin".into(), 111)));

        // AMBIGUOUS: two running, nothing named. Stopping nothing is the whole
        // fix; the old code stopped the oldest and told the caller it had
        // stopped the newest's owner.
        assert_eq!(
            super::resolve_stop_target(&running, None, None, None),
            None,
            "a bare stop with two browsers running must resolve to nothing"
        );

        // AMBIGUOUS: one lane owns both. Picking either is what the bug did.
        let two_on_one = vec![
            (
                "alpha".to_string(),
                "same-lane".to_string(),
                100i64,
                111u32,
                9001u16,
                0i64,
            ),
            (
                "beta".to_string(),
                "same-lane".to_string(),
                200i64,
                222u32,
                9002u16,
                0i64,
            ),
        ];
        assert_eq!(
            super::resolve_stop_target(&two_on_one, None, None, Some("same-lane")),
            None,
            "a lane owning two browsers does not name one of them"
        );

        // A name that matches nothing resolves to nothing, rather than falling
        // through to some other browser.
        assert_eq!(
            super::resolve_stop_target(&running, Some("ghost"), None, None),
            None
        );
        assert_eq!(
            super::resolve_stop_target(&running, None, Some(999), None),
            None
        );

        // A BARE stop with exactly one running is still unambiguous.
        let one = vec![(
            "solo".to_string(),
            "lane".to_string(),
            1i64,
            7u32,
            9000u16,
            0i64,
        )];
        assert_eq!(
            super::resolve_stop_target(&one, None, None, None),
            Some(("solo".into(), "lane".into(), 7))
        );
        assert_eq!(
            super::resolve_stop_target(&[], None, None, None),
            None,
            "nothing running resolves to nothing"
        );
    }

    use super::*;
    use std::sync::Arc;
    use tower::ServiceExt;

    pub(crate) fn test_state() -> AppState {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        crate::test_tempdirs::keep(dir);
        AppState {
            store,
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    fn app() -> Router {
        Router::new()
            .nest("/api/browser", routes())
            .with_state(test_state())
    }

    /// Owner, 12-11: worker clicks never land on the owner's screen. A worker
    /// asking for a visible window gets the page without one.
    #[test]
    fn a_workers_visible_window_never_opens() {
        let run = |asked: Option<bool>, publisher: bool, switched_on: bool| {
            let mut h = asked;
            let off = window_off(&mut h, publisher, || switched_on);
            (off, h)
        };
        assert_eq!(run(Some(false), false, false), (true, Some(true)), "a worker's window becomes headless");
        assert_eq!(run(Some(true), false, false), (false, Some(true)));
        assert_eq!(run(None, false, false), (false, None), "unset already launches headless");
        assert_eq!(run(Some(false), false, true), (false, Some(false)), "a worker the owner switched on");
        assert_eq!(run(Some(false), true, false), (false, Some(false)), "the server's minimized publisher");
        assert_eq!(start_desktop(true, false), DESKTOP_HEADLESS);
        assert_eq!(start_desktop(false, true), DESKTOP_OWNER_SCREEN_MINIMIZED);
        if std::env::var(OWNER_SCREEN_KEY).is_err() {
            let mut h = Some(false);
            assert!(keep_off_owner_screen("owner-screen-test-worker", "owner-screen-test", &mut h));
            assert_eq!(h, Some(true), "through the scoped switch too");
        }
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<&str>,
    ) -> (StatusCode, Value, bool) {
        let mut req = axum::http::Request::builder().method(method).uri(uri);
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                axum::body::Body::from(b.to_string())
            }
            None => axum::body::Body::empty(),
        };
        let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = res.status();
        let proxied = res.headers().get("x-amux-answered-by").is_some();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, v, proxied)
    }

    /// The owner 2026-10-02 ("make amux browser more robust"): the verb routes
    /// agents guess reach the action handler instead of the 404 catalog, and the
    /// guessed list route answers.
    #[tokio::test]
    async fn guessed_verb_routes_and_profile_list_are_served() {
        let _reg = crate::integrations::browser::TEST_REGISTRY.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        chrome::test_clear_running();
        let app = app();
        for path in ["/api/browser/eval", "/api/browser/click", "/api/browser/resize"] {
            let (status, v, _) = send(&app, "POST", path, Some(r#"{"session":"w1"}"#)).await;
            assert_ne!(status, StatusCode::NOT_FOUND, "{path} fell to the catalog: {v}");
            assert!(v.get("actions").is_none(), "{path} answered the catalog: {v}");
        }
        let (status, v, _) = send(&app, "GET", "/api/browser/profile/list", None).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        // `href` is accepted for `url`: no browser runs, so the answer is the
        // not-running 409, never "url required".
        let (status, v, _) =
            send(&app, "POST", "/api/browser/navigate", Some(r#"{"href":"https://example.com","session":"w1"}"#)).await;
        assert_ne!(v["error"], "url required", "{status} {v}");
    }

    /// A lane that is not the owner (here: a joiner whose join a restart
    /// forgot) may not close another lane's browser unless it forces it.
    #[tokio::test]
    async fn another_lanes_stop_without_force_leaves_the_browser_running() {
        let _reg = crate::integrations::browser::TEST_REGISTRY.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        chrome::test_clear_running();
        chrome::test_seed_running("p-owned", "lane-a", 4_000_002);
        let app = app();
        let (status, v, _) = send(&app, "POST", "/api/browser/stop", Some(r#"{"profile":"p-owned","session":"lane-b"}"#)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        assert_eq!(v["code"], "browser_stop_not_owner", "{v}");
        assert!(chrome::running_snapshot_for("p-owned").is_some(), "nothing was stopped");
        chrome::test_clear_running();
    }

    /// An unattributed stop may not close a browser another lane owns.
    #[tokio::test]
    async fn an_unattributed_stop_of_a_lanes_browser_is_refused() {
        let _reg = crate::integrations::browser::TEST_REGISTRY.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        chrome::test_clear_running();
        chrome::test_seed_running("p-owned", "lane-a", 4_000_001);
        let app = app();
        let (status, v, _) = send(&app, "POST", "/api/browser/stop", Some(r#"{"profile":"p-owned"}"#)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        assert_eq!(v["code"], "browser_stop_unattributed", "{v}");
        assert!(chrome::running_snapshot_for("p-owned").is_some(), "nothing was stopped");
        chrome::test_clear_running();
    }

    /// A lane whose browser the reaper released gets it back on its next verb
    /// instead of "no amux-launched browser is running". Exercised through the
    /// one branch that needs no Chrome: the released profile is now out of the
    /// lane's scope, so the relaunch is consulted and refused with the scope
    /// answer. Without the relaunch hook this is the generic not-running 409.
    #[tokio::test]
    async fn a_released_browser_is_consulted_on_the_owners_next_verb() {
        let _reg = crate::integrations::browser::TEST_REGISTRY.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        chrome::test_clear_running();
        let h = dir.path();
        std::fs::write(h.join("amux.env"), "AMUX_BROWSER_PROFILES_DENY=netsuite\n").unwrap();
        std::fs::create_dir_all(h.join("sessions")).unwrap();
        std::fs::write(h.join("sessions/w2.env"), "").unwrap();
        crate::runtime_jobs::browser_reaper::put_released(
            h,
            "w2",
            crate::runtime_jobs::browser_reaper::Released {
                profile: "netsuite".into(),
                url: "https://example.com".into(),
                released_at: now_epoch(),
                reason: "activity".into(),
            },
        );
        let app = app();
        let (status, v, _) = send(&app, "GET", "/api/browser/state?session=w2", None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
        assert_eq!(v["code"], "profile_not_in_scope", "{v}");
        // Another lane's verb does not inherit w2's released browser.
        std::fs::write(h.join("sessions/w3.env"), "").unwrap();
        crate::runtime_jobs::browser_reaper::put_released(
            h,
            "w2",
            crate::runtime_jobs::browser_reaper::Released {
                profile: "netsuite".into(),
                url: String::new(),
                released_at: now_epoch(),
                reason: "activity".into(),
            },
        );
        let (status, v, _) = send(&app, "GET", "/api/browser/state?session=w3", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
    }

    /// AMUX-5307 through the real routes, over a hermetic home. The refusal
    /// happens before any launch, so no Chrome is spawned by the denied start.
    #[tokio::test]
    async fn profile_scope_refuses_a_worker_start_with_a_useful_body() {
        let _reg = crate::integrations::browser::TEST_REGISTRY.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        chrome::test_clear_running();
        let h = dir.path();
        std::fs::write(h.join("amux.env"), "AMUX_BROWSER_PROFILES_DENY=netsuite\n").unwrap();
        std::fs::create_dir_all(h.join("sessions")).unwrap();
        std::fs::write(h.join("sessions/w1.env"), "CC_TAGS=gtm\n").unwrap();
        std::fs::create_dir_all(h.join("env")).unwrap();
        std::fs::write(h.join("env/gtm.env"), "AMUX_BROWSER_PROFILES_ALLOW=persona-*\n").unwrap();
        for p in ["netsuite", "persona-a", "owner-tailspin"] {
            std::fs::create_dir_all(h.join("playwright-auth/profiles").join(p)).unwrap();
        }
        let app = app();

        // Group allow list replaces the global default: netsuite is refused at
        // the GROUP scope (the global deny is never reached).
        let (status, v, _) = send(
            &app,
            "POST",
            "/api/browser/start",
            Some(r#"{"profile":"netsuite","session":"w1"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
        assert_eq!(v["code"], "profile_not_in_scope", "{v}");
        assert_eq!(v["rule"]["scope"], "group:gtm", "{v}");
        assert_eq!(v["rule"]["key"], "AMUX_BROWSER_PROFILES_ALLOW", "{v}");
        assert_eq!(v["allowed_profiles"], json!(["persona-a"]), "{v}");
        assert!(chrome::running_snapshot_for("netsuite").is_none(), "nothing launched");

        // A worker outside the group hits the global deny.
        std::fs::write(h.join("sessions/w2.env"), "").unwrap();
        let (status, v, _) = send(
            &app,
            "POST",
            "/api/browser/start",
            Some(r#"{"profile":"netsuite","session":"w2"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
        assert_eq!(v["rule"]["scope"], "global", "{v}");
        assert_eq!(v["rule"]["key"], "AMUX_BROWSER_PROFILES_DENY", "{v}");

        // create and combine are uses too.
        let (status, v, _) = send(
            &app,
            "POST",
            "/api/browser/profile/create",
            Some(r#"{"name":"owner-new","session":"w1"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{v}");

        // A driver verb that would drive the ONE running browser (started by
        // someone else, on a profile w1 may not use) is refused too.
        chrome::test_seed_running("netsuite", "amux-gtm", 424243);
        let (status, v, _) = send(
            &app,
            "POST",
            "/api/browser/navigate",
            Some(r#"{"url":"https://example.com","session":"w1"}"#),
        )
        .await;
        chrome::test_clear_running();
        assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
        assert_eq!(v["profile"], "netsuite", "{v}");

        // The level view the Scope tab renders.
        let (status, v, _) = send(
            &app,
            "GET",
            "/api/browser/profile-access?level=group&name=gtm",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["set_here"]["allow"], "persona-*", "{v}");
        assert_eq!(v["n_allowed"], 1, "{v}");

        // Discovery stays open: the listing still shows all three, annotated.
        let (status, v, _) = send(&app, "GET", "/api/browser/profiles", None).await;
        assert_eq!(status, StatusCode::OK);
        let rows = v["profiles"].as_array().unwrap();
        let ns = rows.iter().find(|r| r["name"] == "netsuite").unwrap();
        assert_eq!(ns["access"]["all_workers"], json!(false), "{ns}");
        assert_eq!(ns["access"]["allowed_for_you"], json!(true), "owner sees it usable");
        assert!(rows.len() >= 3);
    }

    /// `/keepalive` resets the activity clock, and SAYS WHICH BROWSER (AMUX-4685).
    ///
    /// A bare 200 here would be the worst possible answer: the two states a
    /// caller must tell apart are "your browser is safe for another N seconds"
    /// and "you have no browser and nothing happened", and they need different
    /// actions. `touch_verb_for_session` prefers the browser this session owns
    /// and falls back to the only running one, so silence is genuinely ambiguous.
    #[tokio::test(flavor = "current_thread")]
    async fn keepalive_resets_the_activity_clock_and_names_what_it_touched() {
        let _reg = crate::integrations::browser::TEST_REGISTRY.lock().await;
        crate::integrations::browser::test_clear_running();
        crate::integrations::browser::test_seed_running("hubspot", "lane-a", 4242);
        let app = app();

        let (st, v, _) = send(&app, "POST", "/api/browser/keepalive?session=lane-a", None).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["ok"], json!(true), "{v}");
        let touched = v["touched"].as_array().cloned().unwrap_or_default();
        assert_eq!(touched.len(), 1, "it must name the browser it touched: {v}");
        assert_eq!(touched[0]["profile"], json!("hubspot"), "{v}");
        assert_eq!(touched[0]["started_by"], json!("lane-a"), "{v}");
        // The seed stamps last_verb_at = 0, so a clock that did not move would
        // report an age of ~now rather than ~0. This is the assertion that the
        // route DID something.
        let age = touched[0]["seconds_since_verb"]
            .as_i64()
            .unwrap_or(i64::MAX);
        assert!(
            age <= 2,
            "the activity clock was not reset: age {age} in {v}"
        );
        assert!(v["n_considered"].as_u64().unwrap_or(0) >= 1, "{v}");

        // A LANE WITH NO BROWSER MUST NOT READ AS PROTECTED. Two running
        // browsers defeat the single-browser fallback, so this session owns
        // neither and nothing should be claimed.
        crate::integrations::browser::test_clear_running();
        crate::integrations::browser::test_seed_running_port("a", "lane-a", 1, 1);
        crate::integrations::browser::test_seed_running_port("b", "lane-b", 2, 2);
        let (st, v, _) = send(&app, "POST", "/api/browser/keepalive?session=lane-z", None).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert!(
            v["touched"].as_array().is_none_or(|t| t.is_empty()),
            "lane-z owns no browser and there is not exactly one: {v}"
        );
        assert!(
            v["note"]
                .as_str()
                .unwrap_or_default()
                .contains("NO BROWSER WAS TOUCHED"),
            "the answer must say nothing happened: {v}"
        );
        crate::integrations::browser::test_clear_running();
    }

    /// The route is in the catalog. An unknown /api/browser path answers with the
    /// route list, and that list is the only place a caller who is not reading
    /// source finds out this exists. A verb nobody can name is a verb nobody has.
    #[tokio::test(flavor = "current_thread")]
    async fn the_catalog_names_the_keepalive_verb() {
        let app = app();
        let (st, v, _) = send(&app, "GET", "/api/browser/definitely-not-a-route", None).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{v}");
        let routes = v["routes"].as_array().cloned().unwrap_or_default();
        assert!(
            routes.iter().any(|r| r
                .as_str()
                .unwrap_or_default()
                .contains("/api/browser/keepalive")),
            "the catalog must name it: {v}"
        );
    }

    #[test]
    fn browser_audit_urls_keep_research_params_but_redact_credentials() {
        let got = audit_url(
            "https://alice:pw@example.com/callback?q=browser+agents&access_token=sekret&code=abc#bearer-token",
        );
        assert!(
            got.contains("q=browser+agents") || got.contains("q=browser%20agents"),
            "{got}"
        );
        assert!(got.contains("access_token=REDACTED"), "{got}");
        assert!(got.contains("code=REDACTED"), "{got}");
        assert!(got.contains("REDACTED:REDACTED@"), "{got}");
        assert!(got.ends_with("#REDACTED"), "{got}");
        for secret in ["alice", "pw@", "sekret", "code=abc", "bearer-token"] {
            assert!(!got.contains(secret), "audit URL leaked {secret:?}: {got}");
        }
        assert_eq!(
            audit_url("data:text/plain,customer-secret"),
            "data:[contents withheld]"
        );
        assert_eq!(
            audit_url("not a URL customer-secret"),
            "[unparseable URL: 25 chars]"
        );
    }

    #[test]
    fn browser_action_audit_omits_typed_eval_and_file_contents() {
        let specimens = [
            json!({"action":"type", "text":"raw-password-value"}),
            json!({"action":"input", "index":7, "text":"private customer prompt"}),
            json!({"action":"eval", "script":"document.cookie + 'private-code'"}),
            json!({"action":"files", "selector":"input[type=file]", "files":["/private/customer.csv"]}),
            json!({"action":"wait", "text":"private response body"}),
            json!({"action":"click", "selector":"input[value='selector-secret']"}),
        ];
        let rendered: Vec<String> = specimens
            .iter()
            .map(|body| action_audit_fields(body, "https://example.com/private").to_string())
            .collect();
        let all = rendered.join("\n");
        for secret in [
            "raw-password-value",
            "private customer prompt",
            "document.cookie",
            "private-code",
            "/private/customer.csv",
            "private response body",
            "selector-secret",
        ] {
            assert!(
                !all.contains(secret),
                "action audit leaked {secret:?}: {all}"
            );
        }
        assert!(
            rendered[0].contains("typed_chars"),
            "type length must remain inspectable"
        );
        assert!(
            rendered[2].contains("script_chars"),
            "eval length must remain inspectable"
        );
        assert!(
            rendered[3].contains("file_count"),
            "file count must remain inspectable"
        );
        assert!(
            rendered[4].contains("text_chars"),
            "wait shape must remain inspectable"
        );
    }

    #[tokio::test]
    async fn browser_history_is_attributed_bounded_and_reports_measurement() {
        let state = test_state();
        record_browser_event(
            &state,
            Some("research-lane"),
            "research-lane",
            "action",
            action_audit_fields(
                &json!({"action":"type", "text":"never-store-me"}),
                "https://example.com/?q=kept&token=drop-me",
            ),
        )
        .await;
        record_browser_event(
            &state,
            Some("other-lane"),
            "other-lane",
            "action",
            json!({"action":"back"}),
        )
        .await;
        let app = Router::new()
            .nest("/api/browser", routes())
            .with_state(state);
        let (status, v, _) = send(
            &app,
            "GET",
            "/api/browser/history?session=research-lane&event=action&limit=1",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["measured"], true);
        assert_eq!(v["n_considered"], 1);
        assert_eq!(v["returned"], 1);
        assert_eq!(v["truncated"], false);
        assert_eq!(v["sensitive_values_recorded"], false);
        assert_eq!(v["events"][0]["event"], "browser.action");
        assert_eq!(v["events"][0]["data"]["attributed"], true);
        assert_eq!(v["events"][0]["data"]["binding_session"], "research-lane");
        let rendered = v.to_string();
        assert!(
            !rendered.contains("never-store-me"),
            "typed text leaked: {rendered}"
        );
        assert!(
            !rendered.contains("drop-me"),
            "URL credential leaked: {rendered}"
        );
        assert!(
            !rendered.contains("other-lane"),
            "session filter leaked a peer: {rendered}"
        );
    }

    #[tokio::test]
    async fn browser_history_rejects_unknown_filters_instead_of_ignoring_them() {
        let (status, v, _) = send(
            &app(),
            "GET",
            "/api/browser/history?sesion=misspelled",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(v["error"].as_str().unwrap_or("").contains("sesion"), "{v}");
        assert!(v["accepted"].as_array().is_some(), "{v}");
    }

    /// AMUX-3886. `with_cause` is the renderer every error body in this file
    /// goes through, and the ONLY thing it has to do is not drop the chain.
    ///
    /// `tests/browser_errors_carry_cause.rs` proves the call sites USE it. This
    /// proves it is worth using: without this, `with_cause` could be rewritten
    /// to `format!("{e}")` and every check in the pair would stay green while
    /// the 502 went back to being undiagnosable.
    #[test]
    fn a_profile_describes_itself_without_being_launched() {
        use rusqlite::Connection;
        let tmp = tempfile::tempdir().unwrap();

        // A profile that has never been opened: no Default/, so no jar.
        let fresh = tmp.path().join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        let (c, hosts) = super::profile_contents(&fresh);
        assert_eq!(c, Some(0), "a never-opened profile holds nothing");
        assert!(hosts.is_empty());

        // A profile with logins reports them, ranked, WITHOUT launching Chrome
        // — launching is what a listing must never do, since it mutates the jar.
        let used = tmp.path().join("used");
        std::fs::create_dir_all(used.join("Default")).unwrap();
        let conn = Connection::open(used.join("Default").join("Cookies")).unwrap();
        conn.execute_batch(
            "CREATE TABLE cookies(host_key TEXT, name TEXT, path TEXT, value TEXT);",
        )
        .unwrap();
        for (host, n) in [
            (".netsuite.com", 5),
            (".google.com", 2),
            (".example.test", 1),
        ] {
            for i in 0..n {
                conn.execute(
                    "INSERT INTO cookies VALUES(?1,?2,'/','v')",
                    rusqlite::params![host, format!("c{i}")],
                )
                .unwrap();
            }
        }
        drop(conn);
        let (count, hosts) = super::profile_contents(&used);
        assert_eq!(count, Some(8));
        // Ranked by cookie count, so the FIRST host is the profile's main use —
        // that ordering is what makes the summary line meaningful.
        assert_eq!(hosts.first().map(String::as_str), Some("netsuite.com"));
        assert!(hosts.contains(&"google.com".to_string()));
        // The leading dot is a cookie-domain detail, not something a human
        // picking a profile should have to read past.
        assert!(
            hosts.iter().all(|h| !h.starts_with('.')),
            "hosts must be presented plainly"
        );

        // Remembered while the jar is unchanged, and read again once Chrome writes it.
        let first = super::jar_rows(&used).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &super::jar_rows(&used).unwrap()), "an unchanged jar is not read twice");
        let jar = used.join("Default").join("Cookies");
        Connection::open(&jar).unwrap().execute("DELETE FROM cookies WHERE host_key LIKE '%google%'", []).unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(&jar).unwrap().set_modified(later).unwrap();
        let (count, hosts) = super::profile_contents(&used);
        assert!(count < Some(8) && !hosts.contains(&"google.com".to_string()), "a changed jar is read again");
        let left = count.unwrap();

        // The source jar is untouched: a listing must never disturb a login.
        let after = Connection::open(used.join("Default").join("Cookies")).unwrap();
        let still: i64 = after
            .query_row("SELECT COUNT(*) FROM cookies", [], |r| r.get(0))
            .unwrap();
        assert_eq!(still, left, "reading a profile must not mutate it");

        // Unreadable is NOT empty. A corrupt jar must report absence so the
        // caller cannot mistake it for "no logins here".
        let broken = tmp.path().join("broken");
        std::fs::create_dir_all(broken.join("Default")).unwrap();
        std::fs::write(broken.join("Default").join("Cookies"), b"not a database").unwrap();
        assert_eq!(
            super::profile_contents(&broken).0,
            None,
            "an unreadable jar must report absence, never a comfortable zero"
        );
    }

    #[test]
    fn combining_profiles_copies_the_tree_and_merges_cookie_rows() {
        use rusqlite::Connection;
        let tmp = tempfile::tempdir().unwrap();
        let (a, b, dest) = (
            tmp.path().join("a"),
            tmp.path().join("b"),
            tmp.path().join("dest"),
        );

        // Two profiles shaped like Chrome user-data-dirs.
        for (dir, host) in [(&a, "alpha.test"), (&b, "beta.test")] {
            std::fs::create_dir_all(dir.join("Default")).unwrap();
            std::fs::write(dir.join("Local State"), b"{}").unwrap();
            let c = Connection::open(dir.join("Default").join("Cookies")).unwrap();
            c.execute_batch(
                "CREATE TABLE cookies(host_key TEXT, name TEXT, path TEXT, value TEXT,                  PRIMARY KEY(host_key,name,path));",
            )
            .unwrap();
            c.execute(
                "INSERT OR REPLACE INTO cookies VALUES(?1,'sid','/',?2)",
                rusqlite::params![host, format!("from-{host}")],
            )
            .unwrap();
            // A row both profiles carry, to prove the conflict rule.
            c.execute(
                "INSERT OR REPLACE INTO cookies VALUES('shared.test','sid','/',?1)",
                rusqlite::params![format!("from-{host}")],
            )
            .unwrap();
        }

        // The base is copied WHOLE: a merge that only moved cookies would lose
        // `Local State` and the result would not start.
        super::copy_tree(&a, &dest).unwrap();
        assert!(
            dest.join("Local State").is_file(),
            "base profile skeleton must be copied"
        );
        assert!(super::profile_cookie_db(&dest).is_some());
        assert!(
            super::profile_cookie_db(&tmp.path().join("never-opened")).is_none(),
            "a profile with no Default/ carries no logins and must report so"
        );

        let dc = Connection::open(dest.join("Default").join("Cookies")).unwrap();
        let before: i64 = dc
            .query_row("SELECT COUNT(*) FROM cookies", [], |r| r.get(0))
            .unwrap();
        dc.execute(
            "ATTACH DATABASE ?1 AS src",
            [b.join("Default").join("Cookies").to_string_lossy().as_ref()],
        )
        .unwrap();
        // The shipped statements: a source takes each of its hosts WHOLE.
        // Merging name-by-name instead unions two accounts on a shared host
        // and produces a jar that is a session for neither — measured
        // 2026-09-10, Chrome discarded 35 such cookies on first launch.
        let shared_probe = dc
            .execute(
                "DELETE FROM main.cookies WHERE host_key IN (SELECT DISTINCT host_key FROM src.cookies)",
                [],
            )
            .unwrap();
        dc.execute_batch("INSERT INTO main.cookies SELECT * FROM src.cookies")
            .unwrap();
        let after: i64 = dc
            .query_row("SELECT COUNT(*) FROM cookies", [], |r| r.get(0))
            .unwrap();

        // alpha's own row survives, beta's is added: that is the point of
        // combining, and a copy alone would not do it.
        assert_eq!(after - before, 1, "beta's distinct host is added");
        let _ = &shared_probe;
        let alpha: String = dc
            .query_row(
                "SELECT value FROM cookies WHERE host_key='alpha.test'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            alpha, "from-alpha.test",
            "the base profile keeps its own login"
        );
        let beta: String = dc
            .query_row(
                "SELECT value FROM cookies WHERE host_key='beta.test'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            beta, "from-beta.test",
            "the merged profile's login is present"
        );
        // The documented conflict rule, asserted rather than described.
        let shared: String = dc
            .query_row(
                "SELECT value FROM cookies WHERE host_key='shared.test'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            shared, "from-beta.test",
            "later sources win a contested host"
        );
        assert_eq!(
            dc.query_row(
                "SELECT COUNT(*) FROM cookies WHERE host_key='shared.test'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1,
            "a contested host must hold ONE profile's jar, not a union of two"
        );
        assert_eq!(
            shared_probe, 1,
            "taking a host whole must evict the rows it replaces"
        );
    }

    #[test]
    fn with_cause_keeps_the_whole_chain_and_plain_display_does_not() {
        let e = anyhow::anyhow!("tcp connect error: Connection refused (os error 61)")
            .context("client error (Connect)")
            .context("error sending request for url (http://127.0.0.1:49731/json/list)");

        let rendered = with_cause(&e);
        for frame in [
            "error sending request for url",
            "client error (Connect)",
            "Connection refused (os error 61)",
        ] {
            assert!(
                rendered.contains(frame),
                "with_cause dropped {frame:?}: {rendered}"
            );
        }
        // CONTROL: the thing this replaced keeps ONLY the outermost frame. If
        // this stops holding, plain Display started carrying causes and the
        // assertions above no longer distinguish the two renderers.
        let plain = e.to_string();
        assert!(
            !plain.contains("Connection refused"),
            "the control has stopped holding: plain Display now carries the cause ({plain})"
        );
        assert!(
            rendered.len() > plain.len(),
            "the chain must ADD to the message"
        );
    }

    /// AMUX-3672. A wedged browser and a rejected call must not share a status,
    /// because `/api/logs/analyze` groups by (status, method, target) and would
    /// otherwise fold two different faults into one row.
    ///
    /// The specimen: `Emulation.setDeviceMetricsOverride timed out after 10s`
    /// on 2026-08-24 15:57, which was five Chromes contending one profile
    /// (AMUX-3674). Diagnosing it needed the error BODY off the card, because
    /// the grouping could not say "this one is a hang".
    ///
    /// This citation read AMUX-3669 until AMUX-3688. That card is an autofix
    /// LATENCY report about `/api/sessions-git`; the stray-Chrome work is
    /// AMUX-3674. Six comments across three files carried the wrong id, all from
    /// writing it into prose before the card existed. AMUX-3669's own body
    /// records the slip. Commits 02197674 and a19bedbf still quote the wrong id
    /// in their subjects and cannot be rewritten.
    #[test]
    fn a_cdp_timeout_is_504_and_a_protocol_error_is_502() {
        let timeout = anyhow::Error::new(chrome::CdpTimeout {
            method: "Emulation.setDeviceMetricsOverride".into(),
            secs: 10,
        });
        assert_eq!(cdp_status(&timeout), StatusCode::GATEWAY_TIMEOUT);
        // The wording is quoted in existing card bodies and the AMUX-3207
        // notes, so it must not drift — but nothing about the STATUS depends on
        // it any more, which is the point of deciding on the type.
        assert_eq!(
            timeout.to_string(),
            "CDP Emulation.setDeviceMetricsOverride timed out after 10s"
        );

        // CONTROL: an ordinary CDP failure stays 502. A change that answered
        // 504 for everything would pass the assertion above and relabel every
        // browser fault as a hang — the same row-folding defect, new status.
        let protocol = anyhow::anyhow!("CDP websocket closed during Page.navigate");
        assert_eq!(cdp_status(&protocol), StatusCode::BAD_GATEWAY);

        // CONTROL: a timeout wrapped in CONTEXT is still a timeout. `?` adds
        // context freely on this path, and a downcast inspecting only the
        // outermost error would silently regress to 502 the first time someone
        // wrote `.context(...)`.
        let wrapped = anyhow::Error::new(chrome::CdpTimeout {
            method: "X".into(),
            secs: 1,
        })
        .context("while resizing the viewport");
        assert_eq!(cdp_status(&wrapped), StatusCode::GATEWAY_TIMEOUT);
    }

    /// AF-381: a launch the CALLER can resolve is 409, not 502.
    ///
    /// `start` mapped every launch failure to BAD_GATEWAY, so "another Chrome
    /// already holds this --user-data-dir" — whose own hint says "Try again, or
    /// GET /api/browser/status and stop it first" — went out as "the upstream is
    /// broken, your request was fine". Measured live on 2026-09-03: 3 such 502s
    /// in a 24h window carrying that exact body.
    #[test]
    fn a_delegated_launch_is_409_and_a_real_launch_failure_stays_502() {
        let msg = "Chrome (pid Some(33823)) exited exit status: 0 before CDP on port 64178 \
                   came up — exit 0 is the delegation signature: another Chrome already holds \
                   this --user-data-dir.";
        let delegated = anyhow::Error::new(chrome::ProfileDelegated(msg.into()));
        assert_eq!(start_status(&delegated), StatusCode::CONFLICT);

        // CONTROL 1, and the one that matters: a launch that genuinely failed
        // must stay 502. A classifier answering 409 for everything passes the
        // assertion above and hides every real browser fault behind a status
        // nothing alerts on — the inverse of the bug being fixed.
        let real = anyhow::anyhow!(
            "Chrome (pid Some(41)) exited exit status: 1 before CDP on port 9 came up"
        );
        assert_eq!(start_status(&real), StatusCode::BAD_GATEWAY);

        // CONTROL 2: wrapped in CONTEXT it is still delegated. `?` adds context
        // freely on this path and a downcast reading only the outermost error
        // regresses to 502 the first time someone writes `.context(...)` —
        // exactly the trap cdp_status's own third control names.
        let wrapped = anyhow::Error::new(chrome::ProfileDelegated(msg.into()))
            .context("while starting the browser");
        assert_eq!(start_status(&wrapped), StatusCode::CONFLICT);

        // CONTROL 3: the MESSAGE is unchanged. The body is quoted in AF-443's
        // card, in the log-sweep contract's cleared AMUX-3689 line, and in the
        // hint callers read. Typing the error must not reword it.
        assert_eq!(delegated.to_string(), msg);

        // MO-3146: the PRE-SPAWN version of the conflict is also 409, and its
        // body is explicit that retrying is unsafe. This is what prevents an
        // agent's retry watcher from turning one locked profile into dozens of
        // user-visible tabs.
        let external = anyhow::Error::new(chrome::ExternalProfileInUse {
            profile: "owner-tailspin".into(),
            user_data_dir: "/Users/owner/Library/Application Support/Google/Chrome".into(),
            owner_pid: 97230,
        });
        let (status, body) = start_failure(&external);
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error_code"], "human_chrome_profile_in_use");
        assert_eq!(body["retryable"], false);
        assert_eq!(body["spawned"], false);
        assert_eq!(body["lock_owner_pid"], 97230);
        assert_eq!(body["profile"], "owner-tailspin");
        assert!(body["use_instead"]["live_browser"]
            .as_str()
            .unwrap()
            .contains("/chrome-cdp"));
        let error = body["error"].as_str().unwrap();
        assert!(
            error.contains("every retry would open another tab"),
            "{error}"
        );
        assert!(error.contains("Do not retry"), "{error}");
    }

    /// AMUX-4638: a named profile with no source directory is 404. Built
    /// through the real import function rather than a hand-made value, so a
    /// construction site that stops producing `ProfileMissing` fails here too,
    /// the seam `exit_zero_before_cdp...` closes for delegation.
    #[test]
    fn a_missing_named_profile_is_404_and_keeps_its_message() {
        let home = tempfile::tempdir().unwrap();
        let chrome_dir = home.path().join("chrome-udd");
        std::fs::create_dir_all(&chrome_dir).unwrap();
        let missing =
            chrome::import_chrome_profile(home.path(), &chrome_dir, "no-such-profile").unwrap_err();
        assert_eq!(start_status(&missing), StatusCode::NOT_FOUND);
        let message = missing.to_string();
        assert!(
            message.starts_with("Chrome profile \"no-such-profile\" does not exist at "),
            "{message}"
        );
        assert!(
            message.ends_with(
                "; create an amux profile with POST /api/browser/profile/create instead"
            ),
            "{message}"
        );
        // GitHub #468: the refusal names the profiles that do exist.
        std::fs::create_dir_all(home.path().join("playwright-auth/profiles/owner")).unwrap();
        let (status, body) = start_failure_in(&missing, home.path());
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error_code"], "browser_profile_missing");
        assert_eq!(body["retryable"], false);
        assert_eq!(body["profile"], "no-such-profile");
        assert_eq!(body["profiles"], json!(["owner"]));
        let wrapped = chrome::import_chrome_profile(home.path(), &chrome_dir, "no-such-profile")
            .unwrap_err()
            .context("while starting the browser");
        assert_eq!(start_status(&wrapped), StatusCode::NOT_FOUND);
        // CONTROL: the decision is on the type. The same words in an untyped
        // error stay 502, so rewording the message cannot change the status.
        let untyped = anyhow::anyhow!("{message}");
        assert_eq!(start_status(&untyped), StatusCode::BAD_GATEWAY);
    }

    /// The SEAM between "what Chrome did" and "which error type gets built".
    ///
    /// `a_delegated_launch_is_409...` pins the classifier and this pins the
    /// decision that feeds it. Neither reaches the other: mutating the
    /// construction site to never build `ProfileDelegated` passed the entire
    /// suite, because the classifier's test hands it a value the launch loop
    /// never had to produce. Same shape as AF-438, closed the same way.
    #[cfg(unix)]
    #[test]
    fn exit_zero_before_cdp_is_delegation_and_any_other_code_is_a_real_failure() {
        use std::os::unix::process::ExitStatusExt;
        let code = |c: i32| std::process::ExitStatus::from_raw(c << 8);
        assert!(
            chrome::is_delegation_exit(&code(0)),
            "exit 0 before CDP is the delegation signature — another Chrome took the URL"
        );
        // The CONTROL: a real launch failure must not read as delegation, or
        // every broken start answers 409 and stops alerting.
        assert!(
            !chrome::is_delegation_exit(&code(1)),
            "exit 1 is a genuine launch failure"
        );
        assert!(
            !chrome::is_delegation_exit(&code(127)),
            "exit 127 is a genuine launch failure"
        );
    }

    /// AMUX-4939. The two causes behind "Chrome died before CDP" need OPPOSITE
    /// responses, so the verdict a log sweep groups on has to separate them.
    ///
    /// The specimen: two launches SIGKILLed 7s apart on 2026-09-22, each
    /// answering its caller 502, with not one line from the browser module all
    /// day. macOS `amfid` had failed code-signature validation at exec, hours
    /// after a Chrome self-update — a HOST fault amux cannot fix. Folded in
    /// with Chrome refusing its own flags, every reader goes looking in amux.
    #[cfg(unix)]
    #[test]
    fn a_signalled_chrome_and_a_refusing_chrome_get_different_verdicts() {
        use std::os::unix::process::ExitStatusExt;
        let signalled = |s: i32| std::process::ExitStatus::from_raw(s);
        let code = |c: i32| std::process::ExitStatus::from_raw(c << 8);

        assert_eq!(
            chrome::classify_launch_death(&signalled(9)),
            "killed_by_signal",
            "SIGKILL is somebody else killing Chrome — the HOST is what to go read"
        );
        assert_eq!(chrome::classify_launch_death(&signalled(11)), "killed_by_signal");
        // The CONTROL: Chrome refusing what amux asked for must NOT read as an
        // external kill, or a defect amux owns gets filed against the machine.
        assert_eq!(
            chrome::classify_launch_death(&code(1)),
            "exited_nonzero",
            "a non-zero exit is Chrome refusing amux's own flags"
        );
        assert_eq!(chrome::classify_launch_death(&code(127)), "exited_nonzero");
    }

    /// AMUX-4932. A CDP helper that decodes a body nobody status-checked
    /// reports serde's "expected value at line 1 column 1" and nothing else.
    ///
    /// The specimen reached a caller as a bare 502 after 12.1s on 2026-09-21
    /// carrying nothing to investigate. An empty body and an HTML error page
    /// produce that identical sentence, and they send an investigator to
    /// opposite places: one is Chrome closing the connection without
    /// answering, the other is Chrome answering something that is not CDP.
    #[test]
    fn a_cdp_body_that_is_not_json_names_the_endpoint_status_and_body() {
        let empty = chrome::decode_cdp_json(200, "", "CDP /json/new on port 9222")
            .unwrap_err()
            .to_string();
        assert!(empty.contains("<empty>"), "an empty body must SAY it was empty: {empty}");
        assert!(empty.contains("200"), "the HTTP status is half the diagnosis: {empty}");
        assert!(empty.contains("/json/new"), "the endpoint must be named: {empty}");

        // The OTHER fault: Chrome answered, just not with JSON. The head has to
        // travel or this stays indistinguishable from the empty case above.
        let html =
            chrome::decode_cdp_json(403, "<html>Forbidden</html>", "CDP /json/list on port 9222")
                .unwrap_err()
                .to_string();
        assert!(html.contains("Forbidden"), "the body head must travel: {html}");
        assert!(html.contains("403"), "the status must travel: {html}");
        assert!(!html.contains("<empty>"), "a non-empty body must not read as empty: {html}");

        // CONTROL: the happy path still decodes. Without this, a helper that
        // always errored would satisfy every assertion above while breaking
        // every working CDP call.
        let ok = chrome::decode_cdp_json(200, r#"{"id":"A","url":"about:blank"}"#, "CDP /json/list")
            .expect("valid JSON must still decode");
        assert_eq!(ok["id"], "A");
    }

    /// AMUX-98. A malformed selector (Playwright-style `text=...` syntax
    /// reaching a native `document.querySelector`) throws INSIDE the page,
    /// which `CdpClient::eval` now carries as a `PageException` rather than
    /// a bare anyhow message — the caller's own mistake, same class as the
    /// NOELEMENT/NOTVISIBLE/STALE sentinels `click_outcome` already answers
    /// 400 for, not amux's infrastructure failing (502).
    #[test]
    fn a_page_exception_is_400_not_502() {
        let page_ex = anyhow::Error::new(chrome::PageException(
            "SyntaxError: Failed to execute 'querySelector' on 'Document': \
             'text=Create credentials' is not a valid selector."
                .into(),
        ));
        assert_eq!(cdp_status(&page_ex), StatusCode::BAD_REQUEST);
        // Message text is unchanged from the old bail!("eval: {desc}") this
        // replaced, so nothing reading the error body sees a diff.
        assert!(page_ex.to_string().starts_with("eval: SyntaxError"));

        // CONTROL: a real transport failure is untouched by this change —
        // still 502, not folded into the new 400 case.
        let protocol = anyhow::anyhow!("CDP websocket closed during Page.navigate");
        assert_eq!(cdp_status(&protocol), StatusCode::BAD_GATEWAY);

        // CONTROL: a timeout still wins over both of the above.
        let timeout = anyhow::Error::new(chrome::CdpTimeout {
            method: "Y".into(),
            secs: 2,
        });
        assert_eq!(cdp_status(&timeout), StatusCode::GATEWAY_TIMEOUT);

        // CONTROL: a PageException wrapped in CONTEXT is still a
        // PageException — same reasoning as the CdpTimeout control above.
        let wrapped = anyhow::Error::new(chrome::PageException("boom".into()))
            .context("while clicking a selector");
        assert_eq!(cdp_status(&wrapped), StatusCode::BAD_REQUEST);
    }

    /// AMUX-3403: an unknown field posted to start is CAPTURED, not silently
    /// dropped — the serde seam that feeds `ignored_fields`. Both of the wrong
    /// guesses that motivated the card land in `extra`; the fields that
    /// became real ones do not.
    #[test]
    fn start_body_captures_unknown_fields_and_owns_viewport_params() {
        let b: StartBody = serde_json::from_str(
            r#"{"profile":"default","url":"x","viewport":"iphone","emulate":"ipad","device":"iphone"}"#,
        )
        .unwrap();
        let mut extras: Vec<&String> = b.extra.keys().collect();
        extras.sort();
        assert_eq!(
            extras,
            ["emulate", "viewport"],
            "unknown fields must be captured for echo"
        );
        assert_eq!(
            b.device.as_deref(),
            Some("iphone"),
            "device is a real start field now"
        );
    }

    /// AMUX-3063 incident replay: the EXACT anonymous curl that destroyed
    /// amux-gtm's staged NetSuite login on 2026-08-20 09:24:57 — POST /start
    /// {"profile":"default"}, no session header, while another session's
    /// browser was running — must now refuse, naming the owner, and must
    /// refuse BEFORE any Chrome is touched (hermetic: seeded registry, temp
    /// home, no launch). Takeover by the OWNER's own session passes the guard
    /// (their browser, their restart).
    /// AMUX-3610, built from mvs-research's MEASURED specimen rather than a
    /// convenient one: pid alive 18.5h, ZERO tabs, `started_by` empty.
    ///
    /// They declined the takeover, correctly, and had no non-destructive move.
    /// The process being alive rules out a crashed lock, so nobody could justify
    /// a takeover on those grounds; zero tabs for eighteen hours says abandoned.
    /// Nothing in the API separated those two states.
    ///
    /// THE THIRD CELL IS THE ONE THAT KEEPS THIS HONEST. `tabs: None` (CDP did
    /// not answer) must NOT render as zero. Collapsing "I asked and got nothing"
    /// into "there are no tabs" rebuilds the exact ambiguity this card is about,
    /// one field further down, and it is the reading that would let a caller
    /// destroy a live browser on the strength of a timeout.
    /// AMUX-3711: the refusal must name WHAT is open, because the counts pointed
    /// the wrong way.
    ///
    /// THE SPECIMEN IS THE FIXTURE, exactly as the owner hit it on 2026-08-25. The
    /// refusal said "held 0.0h with 4 tab(s) open" while GET /api/browser/status
    /// showed those four targets were two `browser_ui` omnibox popups, one
    /// `iframe`, and ONE page: a live Google sign-in on the
    /// `hello-at-amux-io-google` profile. Both reported numbers argued for
    /// takeover ("0.0h" reads brand new, "4 tabs" reads trivial) while the thing
    /// at risk was the single most costly thing to destroy — the exact hazard
    /// the refusal's own first sentence names in the abstract and could not
    /// point at. `cdp_list` had the titles in hand and `.len()` threw them away.
    #[test]
    fn the_refusal_names_the_pages_it_is_protecting_not_just_a_target_count() {
        // The four targets Chrome actually reported, verbatim in shape.
        let targets = vec![
            json!({"type":"browser_ui","title":"Omnibox Popup","url":"chrome://omnibox-popup.top-chrome/"}),
            json!({"type":"browser_ui","title":"Omnibox Popup","url":"chrome://omnibox-popup.top-chrome/omnibox_popup_aim.html"}),
            json!({"type":"page","title":"Sign in - Google Accounts","url":"https://accounts.google.com/v3/signin/identifier?continue=https%3A%2F%2Fmail.google.com%2F&state=SECRET"}),
            json!({"type":"iframe","title":"check","url":"https://accounts.youtube.com/accounts/CheckConnection?pmpo=h"}),
        ];
        let pages = summarize_pages(&targets);
        assert_eq!(pages.len(), 1, "4 targets, 1 real page: {pages:?}");
        assert_eq!(pages[0].0, "Sign in - Google Accounts");
        assert_eq!(pages[0].1, "accounts.google.com");

        let started = 1_787_674_083i64;
        let v = takeover_refusal(
            "hello-at-amux-io-google",
            "",
            started,
            9999,
            Some(4),
            &pages,
            started + 120, // 0.0h, as reported
            Some("amux"),
            StartOrigin::NotLooked,
        );
        let e = v["error"].as_str().unwrap();
        assert!(
            e.contains("Sign in - Google Accounts") && e.contains("accounts.google.com"),
            "the sentence a caller prints must name the sign-in it is about to destroy: {e}"
        );
        assert!(
            e.contains("1 page(s)"),
            "1 page is the honest number; '4 tab(s)' overstated it three-fold: {e}"
        );

        // NEVER THE FULL URL. This body is logged and pasted around, and a
        // sign-in URL carries continue= and state=. The host answers the
        // question; the query string only leaks.
        let whole = serde_json::to_string(&v).unwrap();
        assert!(
            !whole.contains("SECRET"),
            "the state parameter must not reach the body: {whole}"
        );
        // Scoped to the `pages` array and the sentence, NOT the whole body: the
        // first draft asserted on the whole body and went red against correct
        // code, because `pages_note` says the words "continue=" while EXPLAINING
        // that it omits them. A probe that cannot tell a leak from a note about
        // leaks reports working code as broken.
        let rendered = format!(
            "{}{}",
            serde_json::to_string(&v["running"]["pages"]).unwrap(),
            e
        );
        for leak in ["continue=", "state=", "?", "/v3/signin"] {
            assert!(
                !rendered.contains(leak),
                "{leak:?} reached the page evidence — host and title only: {rendered}"
            );
        }

        // The recommendation must not be one-directional. Before this card the
        // only advice offered was "very likely abandoned", i.e. the sole
        // recommendation always argued for the destructive action.
        let opts = serde_json::to_string(&v["your_options"]).unwrap();
        assert!(
            opts.contains("mid-task"),
            "the live-work case has to be named too, or the advice can only ever point at \
             takeover: {opts}"
        );
        assert!(!opts.contains("tabes"), "typo: {opts}");

        // AND the abandoned case must still read as abandoned, or this fix would
        // just have inverted the bias instead of removing it.
        let abandoned = takeover_refusal(
            "default",
            "",
            started,
            9999,
            Some(4),
            &[],
            started + 66_600,
            None,
            StartOrigin::NotLooked,
        );
        let ae = abandoned["error"].as_str().unwrap();
        assert!(
            ae.contains("ZERO real pages") && ae.contains("no page state to lose"),
            "4 chrome-internal targets and nothing else is a browser nobody is using: {ae}"
        );
    }

    #[test]
    fn an_unattributed_holder_is_described_from_the_request_log_when_it_cannot_be_named() {
        let started = 1_700_000_000;
        let now = started + 600;

        // THE CASE THIS ENTRY'S COST IS ABOUT: a real browser on another host,
        // i.e. a person. Under "(unattributed)" it is indistinguishable from a
        // curl on loopback, and the caller is asked to decide anyway.
        let human = takeover_refusal(
            "default",
            "",
            started,
            7623,
            Some(2),
            &[("Sign in".into(), "accounts.google.com".into())],
            now,
            Some("amux"),
            StartOrigin::Found {
                ip: "100.66.26.84".into(),
                ua: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)".into(),
            },
        );
        let e = human["error"].as_str().unwrap();
        // IN THE SENTENCE, which is the entry's actual ask — plenty of callers
        // print `.error` and nothing else.
        assert!(
            e.contains("100.66.26.84") && e.contains("Mozilla/5.0"),
            "the recoverable facts must reach the sentence, not just the body: {e}"
        );
        assert!(
            e.contains("PERSON"),
            "an IP and a user-agent still leave the caller to judge; the refusal is asked \
             to decide under time pressure, so it must say what they MEAN: {e}"
        );
        assert!(
            !e.contains("(unattributed)"),
            "'(unattributed)' names nobody and supports no decision — it must be replaced \
             once the origin is known: {e}"
        );

        // The cheap case must read differently, or the verdict is decoration.
        let agent = takeover_refusal(
            "default",
            "",
            started,
            7623,
            Some(0),
            &[],
            now,
            Some("amux"),
            StartOrigin::Found {
                ip: "127.0.0.1".into(),
                ua: "curl/8.7.1".into(),
            },
        );
        let ae = agent["error"].as_str().unwrap();
        assert!(
            ae.contains("127.0.0.1") && ae.contains("agent on this box") && !ae.contains("PERSON"),
            "loopback plus a scripted client is the OTHER verdict; if both render the same \
             the classification cannot inform anything: {ae}"
        );
    }

    #[test]
    fn a_failed_origin_lookup_is_not_reported_as_an_absent_one() {
        let started = 1_700_000_000;
        let now = started + 600;
        // THREE STATES, and this is the pair that collapses. "we looked and
        // found nothing" is evidence about the holder; "we did not look" is
        // evidence about us. Rendering both as no-origin is the one-output-
        // two-states failure the `attribution` field already guards one level up.
        let missing = takeover_refusal(
            "default",
            "",
            started,
            7623,
            Some(0),
            &[],
            now,
            None,
            StartOrigin::NotFound,
        );
        let absent = takeover_refusal(
            "default",
            "",
            started,
            7623,
            Some(0),
            &[],
            now,
            None,
            StartOrigin::NotLooked,
        );

        assert_ne!(
            missing["running"]["origin_source"], absent["running"]["origin_source"],
            "a lookup that RAN and found nothing must not read the same as one that never ran"
        );
        assert_eq!(absent["running"]["origin"], json!(null));
        assert!(
            missing["error"]
                .as_str()
                .unwrap()
                .contains("no matching start row"),
            "when the log cannot recover the origin the refusal says so, rather than \
             falling back to a bare '(unattributed)' that hides which of the two happened"
        );
        // And the not-looked path must still be honest rather than silent.
        assert_eq!(absent["running"]["origin_source"], json!("not looked up"));
    }

    #[test]
    fn an_unattributed_holder_is_judgeable_from_the_refusal() {
        let started = 1_787_494_071i64; // 2026-08-23T10:07:51, the reported hold
        let now = started + 66_600; // 18.5h later
        let v = takeover_refusal(
            "default",
            "",
            started,
            7623,
            Some(0),
            &[],
            now,
            None,
            StartOrigin::NotLooked,
        );

        assert_eq!(v["running"]["tabs_open"], json!(0));
        assert_eq!(v["running"]["held_h"], json!(18.5), "{v}");
        let e = v["error"].as_str().unwrap();
        assert!(
            e.contains("18.5h") && e.contains("ZERO tabs"),
            "the idle evidence must be in the SENTENCE — a caller who prints only .error \
                 is the caller who filed this: {e}"
        );
        assert!(
            e.contains("takeover"),
            "the escape must survive in the sentence too: {e}"
        );

        // ONE OUTPUT, TWO STATES. An empty `started_by` reads identically to a
        // session whose name is empty; `attribution` has to say which.
        let attr = v["running"]["attribution"].as_str().unwrap();
        assert!(
            attr.contains("no X-Amux-Session"),
            "an absent attribution must announce itself, or a consumer cannot tell 'nobody \
             claimed this' from 'a session named \"\"': {attr}"
        );
        let opts = serde_json::to_string(&v["your_options"]).unwrap();
        assert!(
            opts.contains("CANNOT be messaged"),
            "with no owner there is nobody to ask, and saying so IS the actionable part: {opts}"
        );

        // NAMED HOLDER: the normal fleet path exists and must be offered.
        let named = takeover_refusal(
            "default",
            "mvs-research",
            started,
            7623,
            Some(3),
            &[("Docs".into(), "docs.example.com".into())],
            now,
            Some("amux"),
            StartOrigin::NotLooked,
        );
        assert_eq!(named["running"]["attribution"], json!("session"));
        let nopts = serde_json::to_string(&named["your_options"]).unwrap();
        assert!(
            nopts.contains("amux send mvs-research"),
            "naming the holder turns a dead end into 'go message that session': {nopts}"
        );
        // The PROPERTY, not the wording: the tab evidence has to reach the
        // sentence a caller prints. This cell pinned the literal "3 tab(s)"
        // until AMUX-3711 replaced the count with the page list, which is a
        // strictly better answer to the same question — a wording pin would
        // have made improving the message look like a regression.
        let ne = named["error"].as_str().unwrap();
        assert!(
            ne.contains("Docs") && ne.contains("docs.example.com"),
            "the sentence must name what is open, not merely how much: {ne}"
        );
        assert_eq!(
            named["running"]["tabs_open"],
            json!(3),
            "the target count is still reported: {named}"
        );
        assert_eq!(
            named["running"]["pages_open"],
            json!(1),
            "1 page out of 3 targets: {named}"
        );

        // CDP SILENT: must not read as zero.
        let quiet = takeover_refusal(
            "default",
            "",
            started,
            7623,
            None,
            &[],
            now,
            None,
            StartOrigin::NotLooked,
        );
        assert!(quiet["running"]["tabs_open"].is_null(), "{quiet}");
        let qe = quiet["error"].as_str().unwrap();
        assert!(
            qe.contains("unknown") && qe.contains("not the same as zero"),
            "an unanswered CDP port is a THIRD state and must say so — reading it as zero is \
             how a caller destroys a live browser on the strength of a timeout: {qe}"
        );
    }

    #[tokio::test]
    async fn cross_session_start_refuses_without_takeover_naming_the_owner() {
        let _reg = crate::integrations::browser::TEST_REGISTRY.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(dir.path());

        // AMUX-3063's incident, and the reason this test changed shape in
        // AMUX-3828: an anonymous `default` start killed amux-gtm's staged
        // NetSuite login. That was possible because the browser was a MACHINE
        // singleton, so any start replaced any browser. It is now impossible by
        // CONSTRUCTION rather than by refusal — `default` and `netsuite` are
        // different profiles and do not touch. Structural beats a guard the
        // caller has to respect.
        chrome::test_seed_running("netsuite", "amux-gtm", 424242);
        let app = app();
        let (status, _v, _) = send(
            &app,
            "POST",
            "/api/browser/start",
            Some(r#"{"profile":"default"}"#),
        )
        .await;
        // The victim is UNHARMED — that is the property AMUX-3063 wanted, and
        // asserting it is worth more than asserting the 409 that used to stand
        // in for it.
        let survivor = chrome::running_snapshot_for("netsuite");
        assert_eq!(
            survivor.as_ref().map(|x| x.1.clone()),
            Some("amux-gtm".to_string()),
            "a start on ANOTHER profile must leave the staged browser alone (status {status})"
        );
        assert_eq!(
            survivor.map(|x| x.3),
            Some(424242),
            "same process, not a replacement"
        );

        // STOP WHAT THIS TEST ACTUALLY STARTED (AMUX-3973).
        //
        // The `default` start above is not a stub. `netsuite` is seeded but
        // `default` is free, so the handler takes the real path and SPAWNS A
        // HEADED CHROME into `<tempdir>/playwright-auth/profile`. Nothing here
        // stopped it, so every `cargo test -p amux-server` on a machine with
        // Chrome installed left one live browser and an ~87 MB profile behind.
        // Measured 2026-08-31: 66 leaked profile dirs, 5.5 GB, oldest a day old,
        // and a dock full of empty windows that the owner reported twice.
        //
        // IT IS HERMETIC ON CI AND NOT ON A LAPTOP, which is why it survived.
        // `chrome_binary()` probes two fixed macOS paths and then PATH; on a
        // Linux runner it returns None, the launch fails, and the assertions
        // above still pass because they only inspect the `netsuite` registry
        // entry. Same shape as AMUX-3962 and AMUX-3969: behaviour that depends
        // on the machine, green in the place nobody watches.
        //
        // Stopping rather than skipping the launch on purpose: the assertions
        // are about what the REAL start path does to a peer's entry, so
        // stubbing the spawn would leave them passing over code that no longer
        // runs. Stop it instead, and the TempDir drop can then remove the
        // profile it was holding open.
        let _ = chrome::stop_profile(dir.path(), "default").await;
        // ASSERTED, not assumed. A cleanup nobody checks is how this started:
        // the launch was already invisible here, and a silent stop would be too.
        assert!(
            chrome::running_snapshot_for("default").is_none(),
            "this test must not leave a browser running on `default`"
        );

        // AND THE SAME-PROFILE CASE STILL REFUSES. This is the cell that keeps
        // the guard honest: two Chromes on one user_data_dir corrupt it, so a
        // cross-session start onto an OCCUPIED profile must still 409 and name
        // the owner and the escape. Without this, "multiple browsers" would
        // have quietly become "no protection at all".
        chrome::test_clear_running();
        chrome::test_seed_running("netsuite", "amux-gtm", 424242);
        let (status, v, _) = send(
            &app,
            "POST",
            "/api/browser/start",
            Some(r#"{"profile":"netsuite"}"#),
        )
        .await;
        chrome::test_clear_running();
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        assert_eq!(v["running"]["started_by"], json!("amux-gtm"), "{v}");
        assert_eq!(v["running"]["profile"], json!("netsuite"), "{v}");
        assert!(
            v["error"].as_str().unwrap_or("").contains("takeover"),
            "the refusal must name the escape: {v}"
        );
    }

    /// AMUX-4779: the VERB reaches the request log, on every return path.
    ///
    /// This drives the real route through the real router, so it exercises the
    /// wrapper rather than a paraphrase of it. The cases below all return from
    /// DIFFERENT `audited_return!` sites inside the handler (schema refusals,
    /// an unknown verb, a missing browser), which is the property the wrapper
    /// exists for: a header stamped per-arm would have covered some of them.
    #[tokio::test]
    async fn the_action_verb_is_recorded_on_every_return_path() {
        let app = app();
        async fn verb_header(app: &Router, body: &str) -> Option<String> {
            let req = axum::http::Request::builder()
                .method("POST")
                .uri("/api/browser/action")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            res.headers()
                .get("x-amux-action")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        }

        // Schema refusals (400), one per verb, each from its own return site.
        for (body, verb) in [
            (r#"{"action":"click"}"#, "click"),
            (r#"{"action":"eval"}"#, "eval"),
            (r#"{"action":"wait"}"#, "wait"),
            (r#"{"action":"viewport"}"#, "viewport"),
        ] {
            assert_eq!(
                verb_header(&app, body).await.as_deref(),
                Some(verb),
                "the log must be able to tell {verb} apart from the other six"
            );
        }

        // An UNKNOWN verb is still what the caller sent, and a 400 the log
        // should be able to group.
        assert_eq!(
            verb_header(&app, r#"{"action":"dance"}"#).await.as_deref(),
            Some("dance")
        );

        // A body with no action at all records an empty verb rather than a
        // stale or invented one. request_log drops the empty value, so the row
        // simply carries no `action` key instead of a wrong one.
        assert_eq!(verb_header(&app, r#"{}"#).await.as_deref(), Some(""));
    }

    /// The verb is caller-supplied, so it is bounded before it becomes a header.
    /// An unbounded value would widen every request-log row it touches, and a
    /// newline in a header value is not representable at all.
    #[test]
    fn a_hostile_verb_cannot_shape_the_header() {
        use crate::api::truncate_verb;
        assert_eq!(truncate_verb("click"), "click");
        assert_eq!(truncate_verb("wait-for_thing"), "wait-for_thing");
        // Assert the PROPERTY, not a golden string: `-` is allowed on purpose
        // (a verb may legitimately contain one), so pinning the exact output
        // here would only re-encode the charset and would fail the next time a
        // character is deliberately permitted. What must hold is that nothing
        // survives which could terminate or extend a header.
        let hostile = truncate_verb("click\r\nX-Injected: 1");
        assert!(
            !hostile
                .chars()
                .any(|c| c.is_control() || c == ':' || c == ' '),
            "a header value cannot carry CR, LF, a colon or a space: {hostile:?}"
        );
        assert!(
            axum::http::HeaderValue::from_str(&hostile).is_ok(),
            "whatever survives must still be a legal header value: {hostile:?}"
        );
        assert_eq!(truncate_verb(&"a".repeat(500)).len(), 32, "capped");
        assert_eq!(truncate_verb(""), "");
    }

    /// The action schema answers 400 for malformed requests BEFORE any
    /// browser state is consulted — hermetic, message parity with Python.
    #[tokio::test]
    async fn action_schema_validates_before_browser_state() {
        let app = app();
        for (body, needle) in [
            (r#"{"action":"click"}"#, "selector, index, or x,y"),
            // Grounded act: a malformed ref and an unknown expect key are
            // caller mistakes named before any browser is touched.
            (r#"{"action":"click","ref":"12"}"#, "not an element ref"),
            (r#"{"action":"click","ref":"e1","expect":{"urlcontains":"x"}}"#, "unknown expect key"),
            (r#"{"action":"click","ref":"e1","expect":{}}"#, "expect is empty"),
            (r#"{"action":"eval"}"#, "script required"),
            (
                r#"{"action":"input","text":"x"}"#,
                "input needs ref, index or selector, and text",
            ),
            (r#"{"action":"key","key":"F13"}"#, "unsupported key"),
            (
                r#"{"action":"viewport"}"#,
                "viewport needs width+height, or device",
            ),
            (r#"{"action":"wait"}"#, "wait needs selector or text"),
            (r#"{"action":"dance"}"#, "unknown action: dance"),
            // TSPIN-2343.
            (
                r#"{"action":"files","files":["/tmp/x"]}"#,
                "files needs a selector",
            ),
            (
                r##"{"action":"files","selector":"#f"}"##,
                "non-empty `files` array",
            ),
            (
                r##"{"action":"files","selector":"#f","files":[]}"##,
                "non-empty `files` array",
            ),
            (
                r##"{"action":"files","selector":"#f","files":[""]}"##,
                "must be a non-empty string",
            ),
            // RELATIVE PATHS ARE REFUSED, and the message says why: CDP
            // resolves them against the BROWSER's cwd, so the attach would
            // silently succeed against the wrong file.
            (
                r##"{"action":"files","selector":"#f","files":["fixture.png"]}"##,
                "must be absolute",
            ),
            (
                r##"{"action":"files","selector":"#f","files":["./fixture.png"]}"##,
                "must be absolute",
            ),
        ] {
            let (status, v, proxied) = send(&app, "POST", "/api/browser/action", Some(body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {v}");
            assert!(!proxied, "{body} must answer natively");
            assert!(
                v["error"].as_str().unwrap_or("").contains(needle),
                "{body}: {v}"
            );
        }
        // A MISSING FILE IS A BAD REQUEST, NOT A BROKEN UPLOAD (TSPIN-2343).
        // `DOM.setFileInputFiles` accepts a path that is not there and reports
        // SUCCESS, leaving the page with an input whose file has no bytes — so
        // the fault surfaces later, inside whatever upload was under test,
        // wearing the shape of a product bug. Refused here instead.
        let fixtures = tempfile::tempdir().expect("fixture directory");
        let missing = fixtures.path().join("missing.png");
        let body = format!(
            r##"{{"action":"files","selector":"#f","files":[{}]}}"##,
            json!(missing.to_string_lossy())
        );
        let (status, v, _) = send(&app, "POST", "/api/browser/action", Some(&body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert!(
            v["error"].as_str().unwrap_or("").contains("no such file"),
            "{v}"
        );

        // CONTROL: exercise the handler's actual schema without connecting to
        // a live browser. A valid request may legitimately receive a later 400
        // for an absent selector; status alone cannot identify the failing layer.
        let present = fixtures.path().join("present.png");
        std::fs::write(&present, b"x").expect("write fixture");
        let body = json!({"action":"files", "selector":"#f", "files":[present]});
        assert_eq!(
            validate_file_action(&body),
            Ok(()),
            "a valid files request must clear the schema without browser I/O"
        );

        // AND THE ACTION IS DISCOVERABLE. An action the contract does not list
        // reaches nobody, which is the gap this card was filed about — the
        // reporter read GET /api/browser, found no file verb, and concluded the
        // upload path could not be driven (ethos rule 1).
        let (_, v, _) = send(&app, "GET", "/api/browser", None).await;
        assert!(
            v["actions"]
                .as_array()
                .map(|a| a
                    .iter()
                    .any(|x| x.as_str().unwrap_or("").starts_with("files")))
                .unwrap_or(false),
            "the contract must list `files`: {v}"
        );

        // start's viewport validation runs BEFORE any Chrome launch (AMUX-3403),
        // so a bad request is hermetic too.
        for (body, needle) in [
            (r#"{"device":"nokia"}"#, "unknown device"),
            (r#"{"width":390}"#, "width and height go together"),
        ] {
            let (status, v, _) = send(&app, "POST", "/api/browser/start", Some(body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {v}");
            assert!(
                v["error"].as_str().unwrap_or("").contains(needle),
                "{body}: {v}"
            );
        }
        // navigate's own required field.
        let (status, v, _) = send(&app, "POST", "/api/browser/navigate", Some("{}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "url required");
        // search's.
        let (status, v, _) = send(&app, "GET", "/api/browser/search", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "q required", "{v}");
    }

    /// Post-cutover invariant: NO browser verb reaches a proxy. With no
    /// amux-launched Chrome the driver verbs answer an honest 409 naming
    /// /start, the catalog 404 answers unknown paths, /agent answers 501 — all
    /// natively, with no `x-amux-answered-by` header anywhere.
    ///
    /// This used to arm a fake python listener and assert it received nothing.
    /// AMUX-2906 deleted the forwarder, so that half could no longer fail and
    /// was removed (ethos rule 7). The `!proxied` assertions below are KEPT:
    /// unlike the fake listener, they would still fail if a proxy hop were
    /// ever reintroduced here, which makes them a live regression guard rather
    /// than theatre.
    #[tokio::test]
    async fn driver_verbs_answer_natively_never_proxy() {
        // AMUX-4718: this test SEEDS NOTHING and still races. It asserts a 409
        // for "no browser running", so a peer test's seed turns it into a 200.
        // The HomeGuard below is not enough, because `RUNNING` is a process
        // global and is not keyed by home.
        let _reg = crate::integrations::browser::TEST_REGISTRY.lock().await;
        // AF-109: this test asserts 409-when-not-running, but connect_session
        // deliberately runs adopt_if_orphaned(&amux_home()) first (AC-325),
        // and with no home guard that probe reaches the DEVELOPER'S REAL
        // ~/.amux — on a machine with an amux-launched Chrome there is
        // genuinely something to adopt, so the test raced the adopt probe and
        // failed ~6.5% of runs (13/200 measured), while staying green in CI
        // where no Chrome exists. The sanctioned fix is the existing
        // HomeGuard: a temp home has no browser-running.json, so the adopt is
        // a deterministic no-op and the 409 is about the fixture, not about
        // whatever the host happens to be running.
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        let app = app();

        for (method, uri, body) in [
            ("GET", "/api/browser/state?session=t1", None),
            ("GET", "/api/browser/screenshot?session=t1", None),
            ("GET", "/api/browser/inspect?session=t1", None),
            ("GET", "/api/browser/search?q=rust", None),
            (
                "POST",
                "/api/browser/action",
                Some(r#"{"action":"click","selector":"a","session":"t1"}"#),
            ),
            (
                "POST",
                "/api/browser/navigate",
                Some(r#"{"url":"https://example.com","session":"t1"}"#),
            ),
            (
                "POST",
                "/api/browser/inspect/clear",
                Some(r#"{"session":"t1"}"#),
            ),
        ] {
            let (status, v, proxied) = send(&app, method, uri, body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{method} {uri}: {v}");
            assert!(!proxied, "{method} {uri} must not proxy");
            assert!(
                v["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("/api/browser/start"),
                "{method} {uri}: 409 must point at /start: {v}"
            );
        }

        // /agent: honest 501 naming the native verbs, never a proxy hop.
        let (status, v, proxied) = send(
            &app,
            "POST",
            "/api/browser/agent",
            Some(r#"{"task":"buy milk"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{v}");
        assert!(!proxied);
        assert!(v["use_instead"].is_array(), "{v}");
        assert!(v["error"].as_str().unwrap().contains("agent loop"), "{v}");

        // Unknown routes: the ported catalog, natively.
        let (status, v, proxied) = send(&app, "GET", "/api/browser/definitely-not", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!proxied);
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .starts_with("browser route not found"),
            "{v}"
        );
        assert!(v["routes"].is_array() && v["actions"].is_array(), "{v}");

        // Local inventory verbs answer without a browser or a proxy.
        let (status, v, proxied) = send(&app, "GET", "/api/browser/sessions", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!proxied);
        assert!(v["sessions"].is_array(), "{v}");
        let (status, v, proxied) = send(&app, "GET", "/api/browser/pw-profiles", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!proxied);
        assert!(v["profiles"].is_array(), "{v}");

        // /status stays native and honest.
        let (status, v, proxied) = send(&app, "GET", "/api/browser/status", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!proxied);
        assert_eq!(v["running"], json!(false));
    }
}

#[cfg(test)]
mod action_names_tests {
    use super::*;

    /// NetSuite, 2026-10-26: `evaluate` was an unknown action, so the worker
    /// wrote its own CDP client. Every reasonable spelling now runs.
    #[test]
    fn evaluate_fill_and_friends_map_onto_the_handlers() {
        let mut b = json!({"action": "evaluate", "expression": "1+1"});
        assert_eq!(normalize_action_body(&mut b), "eval");
        assert_eq!(b["script"], "1+1");
        let mut b = json!({"action": "JS", "code": "document.title"});
        assert_eq!(normalize_action_body(&mut b), "eval");
        assert_eq!(b["script"], "document.title");
        let mut b = json!({"action": "eval", "script": "x", "code": "y"});
        normalize_action_body(&mut b);
        assert_eq!(b["script"], "x", "an explicit script wins");
        let mut b = json!({"action": "fill", "index": 3, "text": "a@b.c"});
        assert_eq!(normalize_action_body(&mut b), "input");
    }

    #[test]
    fn help_and_unknown_actions_list_what_exists() {
        let h = actions_help("help");
        assert!(h["error"].is_null());
        let names: Vec<_> = h["actions"].as_array().unwrap().iter().map(|a| a["action"].as_str().unwrap()).collect();
        for want in ["click", "input", "type", "eval", "key", "scroll", "wait"] {
            assert!(names.contains(&want), "{want} missing from {names:?}");
        }
        let u = actions_help("dance");
        assert_eq!(u["error"], "unknown action: dance");
        assert!(!u["actions"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_download_gets_a_safe_name() {
        assert_eq!(download_file_name(None, "attachment; filename=\"AR Aging.csv\"", "https://x/y?z"), "AR Aging.csv");
        assert_eq!(download_file_name(None, "", "https://x/reports/aging.csv?token=1"), "aging.csv");
        assert_eq!(download_file_name(Some("../../etc/passwd"), "", ""), "passwd");
        assert_eq!(download_file_name(Some(".bashrc"), "", ""), "bashrc");
        assert!(download_file_name(None, "", "https://x/").starts_with("download-"));
    }

    #[test]
    fn input_selects_the_field_so_the_text_replaces_it() {
        // The clear has to go through a selection, not `e.value=''`, which a
        // framework-controlled field undoes (the doubled email).
        assert!(SELECT_E_CONTENTS.contains("e.select()"));
        assert!(SELECT_E_CONTENTS.contains("selectNodeContents(e)"));
        assert!(!SELECT_E_CONTENTS.contains("e.value=''"));
    }
}

#[cfg(test)]
#[path = "browser_gates_indep_tests.rs"]
mod browser_gates_indep_tests;
