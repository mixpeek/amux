//! The owner takes over a worker's browser, and hands it back.
//!
//! While taken over, a verb of the worker's that acts (click, type, navigate,
//! start, stop) is refused with `owner_took_over`; reads still answer, so the
//! worker can see what changed. The same switch exists for the Mac
//! (`integrations/computer_mac.rs` Control). Athena has only a Stop that turns
//! the feature off (research/athena-browser-use-2026-12-23.md section 8C).
//!
//! WHO IS ACTING. The Browser tab's clicks go through the route driver, which
//! signs them with the worker's own name, so the name cannot tell the two
//! apart. The route handler knows the owner by their credential and gives the
//! driver a one-request pass; the action handlers accept only a live pass.
use super::AppState;
use axum::{
    extract::{OriginalUri, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

/// The header a route driver sends when the owner is the one acting.
pub const PASS_HEADER: &str = "x-amux-owner-pass";
/// A take-over nobody uses ends by itself: an owner who closes the tab without
/// handing back would otherwise stop the worker for good.
const IDLE_S: i64 = 30 * 60;
/// How long "is using this page" stays up after the worker's last action.
const BADGE_S: i64 = 6;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Taken {
    #[serde(default)]
    pub since: i64,
}

#[derive(Default)]
struct Live {
    /// When the owner last looked at or drove this session's page.
    owner_at: i64,
    worker_at: i64,
    worker_action: String,
    /// Actions refused since the owner took over; the worker is told on hand back.
    refused: u32,
}

static LIVE: LazyLock<Mutex<HashMap<String, Live>>> = LazyLock::new(Default::default);
static PASSES: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
static FILE: Mutex<()> = Mutex::new(());

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn path(home: &Path) -> PathBuf {
    home.join("browser-routing").join("takeover.json")
}

fn load(home: &Path) -> BTreeMap<String, Taken> {
    std::fs::read(path(home)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save(home: &Path, all: &BTreeMap<String, Taken>) -> std::io::Result<()> {
    let p = path(home);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(all).unwrap_or_default())?;
    std::fs::rename(&tmp, &p)
}

fn live<T>(session: &str, f: impl FnOnce(&mut Live) -> T) -> T {
    f(LIVE.lock().unwrap_or_else(|p| p.into_inner()).entry(session.to_string()).or_default())
}

/// Is this session's browser the owner's right now?
fn taken_at(home: &Path, session: &str, now: i64) -> Option<Taken> {
    let t = load(home).remove(session)?;
    let seen = live(session, |l| l.owner_at).max(t.since);
    if now - seen <= IDLE_S {
        return Some(t);
    }
    tracing::warn!(session, idle_s = now - seen, measured = true, n_considered = 1, verdict = "browser_takeover_lapsed",
        "the owner has not used this browser for {} minutes, so it is the worker's again", (now - seen) / 60);
    if let Err(e) = set(home, session, false) {
        tracing::warn!(session, error = %e, measured = true, n_considered = 1, verdict = "browser_takeover_lapse_not_saved",
            "the lapsed takeover could not be removed from disk; it is ignored now and removed at the next look");
    }
    None
}

/// Take over or hand back. Returns how many of the worker's actions were refused meanwhile.
fn set(home: &Path, session: &str, on: bool) -> std::io::Result<u32> {
    let _g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    let mut all = load(home);
    let changed = if on {
        !all.contains_key(session) && all.insert(session.to_string(), Taken { since: now() }).is_none()
    } else {
        all.remove(session).is_some()
    };
    if !changed {
        return Ok(0);
    }
    save(home, &all)?;
    let refused = live(session, |l| std::mem::take(&mut l.refused));
    tracing::warn!(session, refused, measured = true, n_considered = 1,
        verdict = if on { "browser_taken_over" } else { "browser_handed_back" },
        "[browser] the owner {} this worker's browser", if on { "took over" } else { "handed back" });
    Ok(refused)
}

/// Verbs that only read. Everything else acts, `eval` included: a script can click.
fn reads(verb: &str, action: &str) -> bool {
    match verb {
        "action" => matches!(action, "wait" | "extract"),
        "state" | "screenshot" | "status" | "keepalive" | "inspect" => true,
        _ => false,
    }
}

/// A pass for one owner request; it ends when this is dropped.
pub struct Pass(pub String);
impl Default for Pass {
    fn default() -> Self {
        let t = format!("{}{}", ulid::Ulid::new(), ulid::Ulid::new());
        PASSES.lock().unwrap_or_else(|p| p.into_inner()).insert(t.clone());
        Pass(t)
    }
}
impl Drop for Pass {
    fn drop(&mut self) {
        PASSES.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.0);
    }
}

fn has_pass(headers: &HeaderMap) -> bool {
    headers.get(PASS_HEADER).and_then(|v| v.to_str().ok())
        .is_some_and(|p| PASSES.lock().unwrap_or_else(|e| e.into_inner()).contains(p))
}

/// The refusal for a worker's action while the owner has its browser, or None.
/// Called by the route handler and by the native verbs it reaches.
pub fn gate(headers: &HeaderMap, session: &str, verb: &str, action: &str) -> Option<Response> {
    if has_pass(headers) || super::standing_approvals::is_owner_request(headers) {
        live(session, |l| l.owner_at = now());
        return None;
    }
    if reads(verb, action) {
        return None;
    }
    let what = if verb == "action" { action } else { verb };
    if taken_at(&crate::config::amux_home(), session, now()).is_none() {
        live(session, |l| {
            l.worker_at = now();
            l.worker_action = what.to_string();
        });
        return None;
    }
    let refused = live(session, |l| {
        l.refused += 1;
        l.refused
    });
    tracing::info!(session, action = what, refused, measured = true, n_considered = 1, verdict = "browser_owner_took_over",
        "the owner has this browser; the worker's action was not run");
    Some((StatusCode::CONFLICT, Json(json!({
        "ok": false, "code": "owner_took_over", "action": what,
        "error": "the owner took over this browser; nothing was sent to the page",
        "next": "Do not start another browser for this. Reading (state, screenshot, extract) still works. You get a message when the owner hands it back; read the page again before acting.",
    }))).into_response())
}

/// The owner has this session's page open.
pub fn owner_is_here(session: &str) {
    live(session, |l| l.owner_at = now());
}

/// What the Browser tab shows for one session.
pub fn view(session: &str) -> Value {
    let taken = taken_at(&crate::config::amux_home(), session, now());
    live(session, |l| json!({
        "session": session, "taken_over": taken.is_some(), "since": taken.map(|t| t.since),
        "worker_active": l.worker_at > 0 && now() - l.worker_at <= BADGE_S,
        "worker_action": l.worker_action, "refused": l.refused,
    }))
}

/// `GET /api/browser/control[?session=]`: the switch, and every open page with whose it is.
pub async fn get_control(Query(q): Query<HashMap<String, String>>) -> Response {
    // Titles and addresses are the tabs' names; an address keeps no credential.
    let open: Vec<Value> = crate::integrations::browser::open_pages().await.into_iter().map(|p| {
        let v = view(&p.session);
        json!({ "session": p.session, "profile": p.profile, "title": p.title, "url": super::browser::audit_url(&p.url),
            "worker_active": v["worker_active"], "taken_over": v["taken_over"] })
    }).collect();
    let control = q.get("session").map(|s| s.trim()).filter(|s| !s.is_empty()).map(view);
    Json(json!({ "measured": true, "n_considered": open.len(), "control": control, "open": open })).into_response()
}

#[derive(Deserialize)]
pub struct ControlBody {
    session: String,
    taken_over: bool,
}

/// `POST /api/browser/control {session, taken_over}`. Owner only: a worker must
/// never hand its browser back to itself.
pub async fn post_control(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Json(b): Json<ControlBody>,
) -> Response {
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "browser_control_refused", "take over or hand back a worker's browser") {
        return *r;
    }
    let session = b.session.trim();
    if session.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": "session required" }))).into_response();
    }
    let refused = match set(&crate::config::amux_home(), session, b.taken_over) {
        Ok(n) => n,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": format!("could not save it: {e}") }))).into_response(),
    };
    live(session, |l| l.owner_at = now());
    super::browser::record_browser_event(&state, Some("owner"), session, if b.taken_over { "taken_over" } else { "handed_back" },
        json!({ "refused": refused })).await;
    // Only a worker that was stopped by it needs to hear.
    let mut told = None;
    if !b.taken_over && refused > 0 {
        let d = super::session_verbs::deliver_automated(&state, session,
            "The owner handed your browser back. The page may have changed: read it again (state or screenshot), then go on with what you were doing.",
            "browser-handed-back").await;
        tracing::info!(session, refused = d.refused, detail = %d.message, measured = true, n_considered = 1,
            verdict = "browser_hand_back_told", "told the worker its browser is back");
        told = Some(!d.refused);
    }
    Json(json!({ "ok": true, "control": view(session), "told_worker": told })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_pass_and_everything_that_can_change_the_page_acts() {
        for (v, a) in [("state", ""), ("screenshot", ""), ("inspect", ""), ("action", "extract"), ("action", "wait")] {
            assert!(reads(v, a), "{v} {a}");
        }
        for (v, a) in [("start", ""), ("stop", ""), ("navigate", ""), ("goal", ""), ("advance", ""),
            ("action", "click"), ("action", "type"), ("action", "eval"), ("action", "dialog"), ("action", "scroll")] {
            assert!(!reads(v, a), "{v} {a}");
        }
    }

    #[test]
    fn a_take_over_lasts_while_it_is_used_and_lapses_when_forgotten() {
        let d = tempfile::tempdir().unwrap();
        let (h, s) = (d.path(), "takeover-lapse-test");
        assert!(taken_at(h, s, now()).is_none());
        set(h, s, true).unwrap();
        assert!(taken_at(h, s, now()).is_some());
        assert!(taken_at(h, "another-worker", now()).is_none(), "only this worker's browser");
        live(s, |l| l.owner_at = now() + IDLE_S);
        assert!(taken_at(h, s, now() + IDLE_S + 60).is_some(), "the owner is still on the page");
        assert!(taken_at(h, s, now() + 3 * IDLE_S).is_none(), "forgotten");
        assert!(load(h).is_empty(), "and the worker has it again");
    }

    #[test]
    fn hand_back_reports_what_was_refused_once() {
        let d = tempfile::tempdir().unwrap();
        let (h, s) = (d.path(), "takeover-refused-test");
        set(h, s, true).unwrap();
        live(s, |l| l.refused = 3);
        assert_eq!(set(h, s, true).unwrap(), 0, "taking over twice changes nothing");
        assert_eq!(set(h, s, false).unwrap(), 3);
        assert_eq!(set(h, s, false).unwrap(), 0);
    }

    #[test]
    fn a_pass_works_for_its_own_request_only() {
        let mut h = HeaderMap::new();
        h.insert("x-amux-session", "w".parse().unwrap());
        assert!(!has_pass(&h));
        let p = Pass::default();
        h.insert(PASS_HEADER, p.0.parse().unwrap());
        assert!(has_pass(&h));
        drop(p);
        assert!(!has_pass(&h), "a kept pass is worth nothing");
    }
}
