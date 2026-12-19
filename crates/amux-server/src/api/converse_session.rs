//! One Converse conversation, one sidecar (owner, 2026-12-18: "actions for a worker should be
//! performed via a sidecar. The system should open a sidecar, perform the action through it, and
//! then either close it or keep it open for the duration of the Converse session. When the Converse
//! session ends, the sidecar should close as well").
//!
//! The first thing a conversation asks of its sidecar (`<worker>@converse`) opens it on a fresh
//! provider conversation. It stays open for the call. The call's end stops it, with any turn still
//! running or queued, and stops the named sidecars the voice opened in that call. A call nobody
//! ended (a closed page, a crashed phone) is over after [`IDLE_S`] with no sign of life; a live page
//! or phone asks for the worker's state every 12 seconds, so a long silence is never mistaken for one.
//! Transcripts and screens are kept. First built by amux-cloud on 2026-12-16 (9563596b3).
//!
//! Verdicts: converse_sidecar_opened, converse_sidecar_stopped.

use super::chat_worker as cw;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

pub(crate) const IDLE_S: f64 = 900.0;
/// The companion's own meta: the conversation it is open for, and whether it is.
const CONV: &str = "converse_conversation";
const OPEN: &str = "converse_open";

fn now() -> f64 { crate::config::now_f64() }

fn seen() -> &'static Mutex<HashMap<String, f64>> {
    static S: OnceLock<Mutex<HashMap<String, f64>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

/// Opening and ending are read-then-write on one file.
fn held() -> std::sync::MutexGuard<'static, ()> {
    static L: Mutex<()> = Mutex::new(());
    L.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sign of life: a call on this worker read its state, saved itself or asked its sidecar.
pub(crate) fn touch(worker: &str) {
    seen().lock().unwrap_or_else(|e| e.into_inner()).insert(worker.to_string(), now());
}

/// Has the idle window passed with no sign of life? A server that just started has seen none, so its
/// start counts as one.
fn quiet(worker: &str) -> bool {
    static BOOT: OnceLock<f64> = OnceLock::new();
    let boot = *BOOT.get_or_init(now);
    let last = seen().lock().unwrap_or_else(|e| e.into_inner()).get(worker).copied().unwrap_or(boot);
    now() - last > IDLE_S
}

fn state(worker: &str) -> (bool, String) {
    let m = cw::load_meta(&cw::converse_key(worker));
    (m.get(OPEN).and_then(Value::as_bool).unwrap_or(false), m.get(CONV).and_then(Value::as_str).unwrap_or("").to_string())
}

/// Is Converse's sidecar open now?
pub(crate) fn is_open(worker: &str) -> bool { state(worker).0 }

/// The sidecar is about to be asked something. An older page sends no conversation id; its question
/// belongs to whichever conversation has the sidecar open.
pub(crate) fn used(worker: &str, conversation: Option<&str>) {
    touch(worker);
    let _g = held();
    let (open, had) = state(worker);
    let c = conversation.unwrap_or(if open { had.as_str() } else { "" });
    if open && (c == had || had.is_empty()) {
        if c != had { cw::converse_meta(worker, &[(CONV, json!(c))]); }
        return;
    }
    // The same conversation, resumed, keeps what its sidecar knew.
    let resumed = !c.is_empty() && c == had;
    if !resumed { cw::fresh_conversation(&cw::converse_key(worker)); }
    cw::converse_meta(worker, &[(CONV, json!(c)), (OPEN, json!(true))]);
    tracing::info!(worker, conversation = c, resumed, measured = true, n_considered = 1, verdict = "converse_sidecar_opened",
        "Converse needed its sidecar: open for this conversation");
}

/// The conversation is over: stop its sidecar and the named ones it opened.
pub(crate) async fn over(worker: &str, conversation: &str, why: &'static str) {
    let mine = {
        let _g = held();
        let (open, had) = state(worker);
        let mine = open && (had.is_empty() || had == conversation);
        if mine { cw::converse_meta(worker, &[(OPEN, json!(false))]); }
        mine
    };
    if mine {
        let turn_stopped = cw::stop_lane(&cw::converse_key(worker));
        tracing::info!(worker, conversation, why, turn_stopped, measured = true, n_considered = 1, verdict = "converse_sidecar_stopped",
            "a Converse conversation ended and its sidecar stopped");
    }
    super::sidecars::conversation_over(worker, conversation, why).await;
}

/// End what nobody ended. Returns how many conversations were ended.
pub(crate) async fn sweep() -> usize {
    let mut due: Vec<(String, String)> = super::sidecars::voice_opened();
    for worker in cw::converse_workers() {
        let (open, c) = state(&worker);
        if open { due.push((worker, c)); }
    }
    due.sort();
    due.dedup();
    due.retain(|(w, _)| quiet(w) && !cw::lane_busy(&cw::converse_key(w)));
    for (w, c) in &due { over(w, c, "no_sign_of_life").await; }
    due.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> (tempfile::TempDir, crate::api::settings::test_env::HomeGuard) {
        let d = tempfile::tempdir().unwrap();
        let g = crate::api::settings::test_env::set_home(d.path());
        std::fs::create_dir_all(d.path().join("sessions")).unwrap();
        (d, g)
    }

    fn thread(w: &str) -> String {
        cw::load_meta(&cw::converse_key(w)).get("cc_conversation_id").and_then(Value::as_str).unwrap_or("").to_string()
    }

    #[tokio::test]
    async fn a_conversation_opens_one_sidecar_and_its_end_stops_it() {
        let (_d, _g) = home();
        let w = "cvs-one";
        assert!(!is_open(w), "nothing is open before the first question");
        used(w, Some("conv-aaa"));
        assert!(is_open(w));
        cw::converse_meta(w, &[("cc_conversation_id", json!("t1"))]);
        used(w, Some("conv-aaa"));
        used(w, None);
        assert_eq!(thread(w), "t1", "the same call keeps its sidecar's conversation");
        over(w, "conv-zzz", "test").await;
        assert!(is_open(w), "another conversation's end does not stop it");
        over(w, "conv-aaa", "test").await;
        assert!(!is_open(w));
        used(w, Some("conv-aaa"));
        assert_eq!(thread(w), "t1", "a resumed call picks its sidecar up again");
        over(w, "conv-aaa", "test").await;
        used(w, Some("conv-bbb"));
        assert_eq!(thread(w), "", "a new call starts a new one");
    }

    #[tokio::test]
    async fn only_a_call_with_no_sign_of_life_is_swept() {
        let (_d, _g) = home();
        let w = "cvs-two";
        used(w, Some("conv-aaa"));
        sweep().await;
        assert!(is_open(w), "a live call is left alone");
        seen().lock().unwrap().insert(w.to_string(), now() - IDLE_S - 1.0);
        sweep().await;
        assert!(!is_open(w), "a call nobody ended is ended");
    }

    #[tokio::test]
    async fn a_named_sidecar_is_stopped_only_by_the_call_that_opened_it() {
        let (d, _g) = home();
        let w = "cvs-three";
        std::fs::create_dir_all(d.path().join("sidecars")).unwrap();
        std::fs::write(d.path().join(format!("sidecars/{w}.json")), json!({"sidecars": [
            {"id": "aaaaaa", "name": "by voice", "conversation": "conv-aaa"}, {"id": "bbbbbb", "name": "the owner's"}]}).to_string()).unwrap();
        assert_eq!(super::super::sidecars::voice_opened(), vec![(w.to_string(), "conv-aaa".to_string())]);
        over(w, "conv-aaa", "test").await;
        assert!(super::super::sidecars::voice_opened().is_empty(), "ended once, so a later restart by the owner is left alone");
    }
}
