//! Which of several queued Pause and Resume requests for one worker gets to act.
//!
//! Both verbs hold the worker's lifecycle lock for as long as the work takes,
//! so requests pile up behind a slow start. On 2026-12-18 one Resume on
//! mixpeek-frustrations was re-sent 8 times by a dashboard that gave up after
//! 15 s, and one Pause 4 times. Every copy ran, in arrival order: the worker
//! came up and was stopped again, twice, and ended paused.
//!
//! So only the newest request acts. A copy of a request (the same interaction
//! id) keeps the place of the original, however late it arrives.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, OnceLock};

/// Ids remembered per worker, so a late copy is recognised.
const REMEMBERED: usize = 64;

#[derive(Default)]
struct Lane {
    clock: u64,
    seen: VecDeque<(String, u64)>,
    /// (place, attempt, paused) of the newest request.
    newest: Option<(u64, u64, bool)>,
    outstanding: usize,
}

fn lanes() -> &'static Mutex<BTreeMap<String, Lane>> {
    static LANES: OnceLock<Mutex<BTreeMap<String, Lane>>> = OnceLock::new();
    LANES.get_or_init(Mutex::default)
}

fn locked() -> std::sync::MutexGuard<'static, BTreeMap<String, Lane>> {
    lanes().lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Turn {
    Act,
    /// A newer request asked for the same thing, and it will act.
    Joined,
    /// A newer request asked for the opposite.
    Superseded,
}

/// One request's place. The worker reads as pausing or resuming until every
/// request for it is finished; dropping this is what finishes one.
pub(crate) struct Ticket {
    worker: String,
    place: u64,
    attempt: u64,
    paused: bool,
}

impl Ticket {
    pub(crate) fn arrive(worker: &str, id: Option<&str>, paused: bool) -> Self {
        let mut lanes = locked();
        let lane = lanes.entry(worker.to_owned()).or_default();
        lane.clock += 1;
        let attempt = lane.clock;
        let place = match id.and_then(|id| lane.seen.iter().find(|(seen, _)| seen == id)) {
            Some((_, place)) => *place,
            None => {
                if let Some(id) = id {
                    lane.seen.push_back((id.to_owned(), attempt));
                    if lane.seen.len() > REMEMBERED {
                        lane.seen.pop_front();
                    }
                }
                attempt
            }
        };
        if lane.newest.is_none_or(|(newest, ..)| place >= newest) {
            lane.newest = Some((place, attempt, paused));
        }
        lane.outstanding += 1;
        Self { worker: worker.to_owned(), place, attempt, paused }
    }

    /// Asked once this request holds the worker's lifecycle lock.
    pub(crate) fn turn(&self) -> Turn {
        match locked().get(&self.worker).and_then(|lane| lane.newest) {
            Some((place, attempt, paused)) if (place, attempt) != (self.place, self.attempt) => {
                if paused == self.paused { Turn::Joined } else { Turn::Superseded }
            }
            _ => Turn::Act,
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(lane) = locked().get_mut(&self.worker) {
            lane.outstanding -= 1;
        }
        crate::api::sessions_legacy::invalidate_sessions_cache();
    }
}

/// "pausing" or "resuming" while a request for this worker is unfinished.
pub(crate) fn pending(worker: &str) -> Option<&'static str> {
    let lanes = locked();
    let lane = lanes.get(worker).filter(|lane| lane.outstanding > 0)?;
    Some(if lane.newest?.2 { "pausing" } else { "resuming" })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 2026-12-18 order: a Resume re-sent while it runs, then a Pause, then
    /// more copies of the Resume. Only the newest request may act.
    #[test]
    fn copies_of_a_request_do_not_act_after_a_newer_one() {
        let w = "turns-copies";
        let first = Ticket::arrive(w, Some("r"), false);
        assert_eq!(first.turn(), Turn::Act);
        assert_eq!(pending(w), Some("resuming"));
        let copy = Ticket::arrive(w, Some("r"), false);
        let last_copy = Ticket::arrive(w, Some("r"), false);
        assert_eq!(copy.turn(), Turn::Joined, "one copy retries, not all of them");
        assert_eq!(last_copy.turn(), Turn::Act);
        let pause = Ticket::arrive(w, Some("p"), true);
        assert_eq!(pending(w), Some("pausing"));
        let late = Ticket::arrive(w, Some("r"), false);
        assert_eq!(late.turn(), Turn::Superseded, "a late copy keeps its old place");
        assert_eq!(last_copy.turn(), Turn::Superseded);
        assert_eq!(pause.turn(), Turn::Act);
        drop((first, copy, last_copy, pause));
        assert_eq!(pending(w), Some("pausing"), "one request is still unfinished");
        drop(late);
        assert_eq!(pending(w), None);
    }

    #[test]
    fn a_new_press_acts_whatever_came_before_it() {
        let w = "turns-press";
        drop(Ticket::arrive(w, Some("a"), true));
        let resume = Ticket::arrive(w, Some("b"), false);
        assert_eq!(resume.turn(), Turn::Act);
        let anonymous = Ticket::arrive(w, None, true);
        assert_eq!(anonymous.turn(), Turn::Act);
        assert_eq!(resume.turn(), Turn::Superseded);
        assert_eq!(pending("turns-nobody"), None);
    }
}
