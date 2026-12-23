//! Messages: posts scheduled for a time go out, and reminders come due.
//!
//! The work is `api/conversations/collab.rs` `run_due`; this is its clock.
//! A pass that did nothing says nothing.
//!
//! Switch: `AMUX_CONVERSATION_SCHEDULE_SECS=0` disables the job.

use crate::api::AppState;

const JOB: &str = super::registry::ids::CONVERSATION_SCHEDULE;
const TICK_S: u64 = 10;

pub fn spawn(state: AppState) -> super::PeriodicTask {
    super::spawn_periodic(JOB, TICK_S, move || {
        let state = state.clone();
        async move {
            let (sent, failed, reminded) =
                crate::api::conversations::collab::run_due(&state, chrono::Utc::now().timestamp_millis()).await;
            if sent + failed + reminded > 0 {
                tracing::info!(sent, failed, reminded, measured = true, n_considered = sent + failed + reminded,
                    verdict = "conversation_schedule_tick", "[messages] scheduled posts and reminders");
            }
        }
    })
}
