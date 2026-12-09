//! The CRM's own clock (api/crm_agent.rs): fetch each watched public page that
//! is due (websites, careers pages, RSS and Atom feeds, Google News queries) and emit crm.channel.changed when it shows
//! something new, then attach new mail and LinkedIn messages to the people
//! they are from or to (crm.contact.replied). Every 2 minutes
//! (AMUX_CRM_WATCH_SECS, 0 stops it); off in an isolated (e2e) server. New
//! mail does not wait for this pass: the inbox watcher (email_events.rs) runs
//! the same capture as soon as it writes an email.received event, and this
//! pass captures first, before the page fetches, as the backstop.
//! Verdicts: crm_watch_fetch_failed, crm_capture, crm_capture_failed,
//! crm_event_emitted.

use super::registry::ids;
use crate::api::AppState;

const JOB: &str = ids::CRM_WATCH;
const DEFAULT_SECS: i64 = 120;

/// Whether CRM watching and capture run here: AMUX_CRM_WATCH_SECS is not 0
/// and the server is not isolated. The inbox watcher asks this before it runs
/// the capture itself, so one switch stops both.
pub(crate) fn enabled() -> bool {
    crate::config::env_i64(&super::per_job_disable_var(JOB), DEFAULT_SECS) > 0 && !std::env::var("AMUX_ISOLATED").is_ok_and(|v| v == "1")
}

pub fn spawn(state: AppState) -> super::PeriodicTask {
    super::spawn_periodic(JOB, 60, move || {
        let state = state.clone();
        async move {
            let every = crate::config::env_i64(&super::per_job_disable_var(JOB), DEFAULT_SECS);
            if !enabled() {
                return;
            }
            static LAST: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
            let now = chrono::Utc::now().timestamp();
            if now - LAST.load(std::sync::atomic::Ordering::Relaxed) < every {
                return;
            }
            LAST.store(now, std::sync::atomic::Ordering::Relaxed);
            crate::api::crm_agent::tick(&state).await;
        }
    })
}
