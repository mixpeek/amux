//! The owner's request outlives every attempt to deliver it (owner, 2026-12-26: "I issue
//! a request, it gets done no matter what. Scratch workers or named workers").
//!
//! An accepted request is a durable row; an attempt is a process that can die. Until this
//! module nothing owned the time between two attempts: a request queued "for the next boot"
//! waited for a boot nobody had asked for, a message left in the input box went with the CLI
//! that showed it, and a CLI that died in the middle of a turn stayed dead. Durable engines
//! split the same way (the request is kept, a lost attempt is found by looking, and it is
//! tried again with a growing wait); here the queue is `steering_queue` and the attempt is
//! `start_session_as`.
//!
//! Finished work nobody is landing is `runtime_jobs::release_keeper`, which speaks through
//! [`go_on`].
//!
//! Three duties, on the steering loop's tick:
//! - [`requeue_lost_drafts`]: a message amux left in an input box whose CLI ended goes back
//!   in the queue.
//! - [`start_for_waiting`]: a stopped worker holding an owner's request is started, again
//!   and again with a growing wait, until it takes it.
//! - [`resume_cut_off`]: a worker whose CLI died inside a turn is started and told so.
//!
//! DEAD IS NOT PAUSED, STOPPED OR ARCHIVED (owner, 2026-12-26). Only a worker that went down
//! by itself is brought back. A paused or archived worker is never started here, and neither
//! is one a person stopped, until they send it something after the stop. The one exception is
//! an archived scratch terminal with work that is not released ([`wakes_to_land`]). `AMUX_REQUEST_KEEPER=0` turns all of it off (A11);
//! `AMUX_AUTO_RESUME=0` (any scope) turns off the third duty for a worker.

use super::session_verbs as sv;
use super::AppState;
use crate::config::now_f64;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

pub(crate) const KEEPER_KEY: &str = "AMUX_REQUEST_KEEPER";
/// Stamped when a person's stop is accepted, before the process ends: a request sent after
/// it asks for the worker back, one sent before it does not.
pub(crate) const STOP_ASKED_KEY: &str = "stop_asked_at";

/// A send starts its own worker; this long after it, nobody did.
const START_AFTER_S: f64 = 4.0;
/// Waits between two starts for the same worker; the last repeats.
const START_BACKOFF_S: [f64; 7] = [0.0, 15.0, 30.0, 60.0, 180.0, 600.0, 1800.0];
/// A request older than this is not acted on unasked: it stays queued and in sight.
pub(crate) const KEEP_FOR_S: f64 = 3.0 * 86400.0;
/// A turn is called cut off once its CLI has been gone this long.
const CUT_OFF_AFTER_S: f64 = 8.0;
/// Turns resumed for one worker in an hour, so a CLI that dies on its own work stops.
const RESUMES_PER_HOUR: usize = 3;
const CUT_OFF_EVERY_S: f64 = 10.0;
/// A stop's event follows its stamp by at most this long.
const STOP_TAKES_S: f64 = 180.0;

fn on() -> bool {
    !crate::environment::process(KEEPER_KEY).is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// Is a queued row a person's own words? Peers and producers name themselves; rows from
/// before the sender was recorded carry only the stamp in the text.
pub(crate) fn is_persons_request(guard: &str, sender: &str, text: &str) -> bool {
    guard.is_empty()
        && (sender.is_empty() || sv::speaks_for_owner(sender))
        && (!text.starts_with("[amux-origin:") || text.starts_with("[amux-origin: the owner") || text.starts_with("[amux-origin: member:"))
}

/// May a stopped worker be started for a request that became due at `due`?
pub(crate) fn may_start(due: f64, stop_asked_at: f64, now: f64) -> bool {
    let age = now - due;
    (START_AFTER_S..=KEEP_FOR_S).contains(&age) && due >= stop_asked_at
}

/// The wait after `tries` starts.
pub(crate) fn backoff(tries: usize) -> f64 {
    START_BACKOFF_S[tries.min(START_BACKOFF_S.len() - 1)]
}

pub(crate) fn note_stop_asked(name: &str) {
    sv::update_meta(name, &[(STOP_ASKED_KEY, json!(now_f64()))]);
}

/// When a person last stopped this worker. The stamp is made as the stop is asked for; the
/// event is written once the process has ended, some seconds later, so it counts only for a
/// stop that left no stamp (made before stamps, or by another route).
async fn stop_asked_at(state: &AppState, name: &str) -> f64 {
    let stamp = sv::load_meta(name).get(STOP_ASKED_KEY).and_then(|v| v.as_f64()).unwrap_or(0.0);
    let lane = name.to_string();
    let event = state.store.read_async(move |c| Ok(c.query_row(
        "SELECT COALESCE(MAX(ts),0) FROM session_events WHERE session=?1 AND type='session.stopped' AND source='api-stop'", [lane], |r| r.get::<_, f64>(0))?)).await;
    // Not known is not "never stopped": then nothing is started.
    event.map_or(f64::MAX, |event| stop_time(stamp, event))
}

pub(crate) fn stop_time(stamp: f64, event: f64) -> f64 {
    if event > stamp + STOP_TAKES_S { event } else { stamp }
}

fn left_alone(name: &str) -> bool {
    let env = sv::parse_env(name);
    let is = |k: &str| sv::env_flag_on(env.get(k));
    !sv::env_path(name).exists() || is("CC_PAUSED") || is("CC_ARCHIVED") || !sv::iterm2_id(&env).is_empty()
}

pub(crate) async fn tick(state: &AppState) {
    if !on() {
        return;
    }
    requeue_lost_drafts(state).await;
    start_for_waiting(state).await;
    static LAST: Mutex<f64> = Mutex::new(0.0);
    let due = LAST.lock().map(|mut l| {
        let due = now_f64() - *l >= CUT_OFF_EVERY_S;
        if due { *l = now_f64(); }
        due
    }).unwrap_or(false);
    if due {
        resume_cut_off(state).await;
    }
}

// ── a message that was in the input box when its CLI ended ──

static LOST_DRAFTS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

pub(crate) fn draft_lost(name: &str, text: &str) {
    if let Ok(mut l) = LOST_DRAFTS.lock() {
        l.push((name.to_string(), text.to_string()));
    }
}

async fn requeue_lost_drafts(state: &AppState) {
    let lost = LOST_DRAFTS.lock().map(|mut l| std::mem::take(&mut *l)).unwrap_or_default();
    for (name, text) in lost {
        // Whose words they were is in Messages: only a person's come back by themselves.
        let (lane, sent) = (name.clone(), text.clone());
        let since = (now_f64() * 1000.0) as i64 - 7200 * 1000;
        let row = state.store.read_async(move |c| {
            use rusqlite::OptionalExtension;
            Ok(c.query_row("SELECT id FROM cmd_history WHERE session=?1 AND ts>=?2 AND type='user' AND length(text)>0 \
                AND substr(?3,-length(text))=text ORDER BY id DESC LIMIT 1", rusqlite::params![lane, since, sent], |r| r.get::<_, i64>(0)).optional()?)
        }).await.ok().flatten();
        let Some(row) = row else {
            tracing::warn!(session = %name, measured = true, n_considered = 1, verdict = "lost_draft_not_a_request",
                "a held message went with its CLI; it was not a person's, so it is not sent again");
            continue;
        };
        match sv::steer_enqueue(state, &name, &text, "", "").await {
            Ok(id) => {
                sv::link_queued_message(state, &name, row, &id).await;
                tracing::warn!(session = %name, message = row, queue_id = %id, measured = true, n_considered = 1, verdict = "lost_draft_requeued",
                    "a request was still in the input box when its CLI ended; it is back in the queue");
            }
            Err(why) => tracing::warn!(session = %name, message = row, why, measured = true, n_considered = 1, verdict = "lost_draft_refused",
                "a request that went with its CLI could not be queued again"),
        }
    }
}

// ── a stopped worker with a request waiting ──

#[derive(Default)]
struct Tries { made: usize, next: f64 }

static STARTS: LazyLock<Mutex<HashMap<String, Tries>>> = LazyLock::new(Default::default);
static STARTING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

async fn start_for_waiting(state: &AppState) {
    let now = now_f64();
    let rows: Vec<(String, f64, String, String, String)> = state.store.read_async(move |c| {
        let mut q = c.prepare("SELECT session, MAX(queued_at, COALESCE(deliver_at,0)), COALESCE(guard,''), COALESCE(sender,''), substr(text,1,80) \
            FROM steering_queue WHERE delivering_since IS NULL AND COALESCE(guard,'')='' AND COALESCE(deliver_at,0)<=?1")?;
        let rows = q.query_map([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }).await.unwrap_or_default();
    // The newest request decides: it is the one a stop may have come before.
    let mut newest: HashMap<String, f64> = HashMap::new();
    for (lane, due, guard, sender, text) in rows {
        if is_persons_request(&guard, &sender, &text) {
            let at = newest.entry(lane).or_insert(due);
            *at = at.max(due);
        }
    }
    if let Ok(mut s) = STARTS.lock() {
        s.retain(|n, _| newest.contains_key(n));
    }
    for (name, due) in newest {
        if left_alone(&name) || !may_start(due, stop_asked_at(state, &name).await, now) {
            continue;
        }
        let waits = STARTS.lock().map(|s| s.get(&name).is_some_and(|t| now < t.next)).unwrap_or(true);
        // A start or a stop under way has the lock; it is looked at again on the next tick.
        if waits || sv::session_op_lock(&name).try_lock().is_err() || sv::running_measured(&name).await != Some(false) {
            continue;
        }
        if !STARTING.lock().map(|mut s| s.insert(name.clone())).unwrap_or(false) {
            continue;
        }
        let tries = STARTS.lock().map(|mut s| {
            let t = s.entry(name.clone()).or_default();
            t.made += 1;
            t.next = f64::MAX;
            t.made
        }).unwrap_or(1);
        let st = state.clone();
        crate::db::interactions::spawn(async move {
            let (ok, detail) = sv::start_session_as("waiting-request", &st, &name, "", false).await;
            // Counted from the end of the start, which can itself take a minute.
            if let Ok(mut s) = STARTS.lock() {
                if let Some(t) = s.get_mut(&name) { t.next = now_f64() + backoff(t.made); }
            }
            if let Ok(mut s) = STARTING.lock() { s.remove(&name); }
            tracing::warn!(session = %name, ok, %detail, tries, waited_s = (now_f64() - due) as i64, next_in_s = backoff(tries), measured = true, n_considered = 1,
                verdict = "waiting_request_started_worker", "a stopped worker held a person's request and nobody was starting it");
            if tries == 4 {
                sv::emit_event(&st, &name, "session.start_failed", Some(json!({"message": format!("a request has waited {} s and the worker has not come up in {tries} starts; it is still being tried", (now_f64() - due) as i64)})),
                    None, "request-keeper").await;
            }
        });
    }
}

// ── a CLI that died inside a turn ──

/// The newest thing a worker's CLI reported: was it in a turn, and when.
pub(crate) fn last_report(conn: &rusqlite::Connection, name: &str) -> Option<(bool, f64)> {
    let raw: String = conn.query_row("SELECT data FROM session_events WHERE session=?1 AND type='session.native_status' ORDER BY id DESC LIMIT 1",
        [name], |r| r.get(0)).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    Some((v["state"].as_str() == Some("active"), v["event_ts"].as_f64().or_else(|| v["ts"].as_f64())?))
}

/// Was the turn of a worker that is not running cut off, and not by a person?
pub(crate) fn cut_off(last: Option<(bool, f64)>, stop_asked_at: f64, now: f64) -> Option<f64> {
    let (active, at) = last?;
    (active && at >= stop_asked_at && (CUT_OFF_AFTER_S..=KEEP_FOR_S).contains(&(now - at))).then_some(at)
}

static RESUMED: LazyLock<Mutex<HashMap<String, Vec<f64>>>> = LazyLock::new(Default::default);

async fn resume_cut_off(state: &AppState) {
    let names = sv::all_lane_names();
    let asked = names.clone();
    let last = state.store.read_async(move |c| Ok(asked.iter().map(|n| last_report(c, n)).collect::<Vec<_>>())).await.unwrap_or_default();
    let now = now_f64();
    for (name, last) in names.into_iter().zip(last) {
        // Asked first without the store: nearly every worker is not in a turn.
        if cut_off(last, 0.0, now).is_none() { continue }
        let Some(at) = cut_off(last, stop_asked_at(state, &name).await, now) else { continue };
        // A restart of the machine cuts off the whole fleet and has its own step that says so
        // (`scripts/fleet-boot.sh`, `rmux::tell_cut_off`): two messages would be one too many.
        if crate::boot_time().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).is_some_and(|b| at < b.as_secs_f64()) {
            continue;
        }
        if left_alone(&name) || !sv::auto_resume_enabled(&name) || sv::session_op_lock(&name).try_lock().is_err()
            || sv::running_measured(&name).await != Some(false) || STARTING.lock().map(|s| s.contains(&name)).unwrap_or(true) {
            continue;
        }
        let held = RESUMED.lock().map(|mut r| {
            let t = r.entry(name.clone()).or_default();
            t.retain(|t| now - t < 3600.0);
            let held = t.len() >= RESUMES_PER_HOUR;
            if !held { t.push(now); }
            held
        }).unwrap_or(true);
        if held {
            if crate::log_dedupe::first_this_bucket(&format!("cut-off-held:{name}"), crate::log_dedupe::hour_bucket(now)) {
                tracing::warn!(session = %name, measured = true, n_considered = 1, verdict = "cut_off_turn_held",
                    "a worker's CLI has died inside its turn too often this hour; it is left for a person");
                sv::emit_event(state, &name, "session.start_failed", Some(json!({"message": "the CLI died in the middle of its turn four times within an hour; it is not started again by itself"})), None, "request-keeper").await;
            }
            continue;
        }
        if !STARTING.lock().map(|mut s| s.insert(name.clone())).unwrap_or(false) {
            continue;
        }
        let st = state.clone();
        crate::db::interactions::spawn(async move {
            // Queued first: a server that dies during the start still has it to say.
            let key = format!("died:{}", at as i64);
            let told = tell_cut_off(&st, &name, &key).await;
            let (ok, detail) = sv::start_session_as("cut-off-turn", &st, &name, "", false).await;
            let left_to_start = ok && one_voice(&st, &name, &key, at).await;
            if let Ok(mut s) = STARTING.lock() { s.remove(&name); }
            tracing::warn!(session = %name, ok, told, left_to_start, %detail, gone_s = (now_f64() - at) as i64, measured = true, n_considered = 1, verdict = "cut_off_turn_resumed",
                "a worker's CLI ended in the middle of a turn; it was started again and told to go on");
        });
    }
}

/// The start itself may tell a worker what it lost: it reads the transcript, and knows the
/// background jobs that went too (guard `restart-resume:`). Then this module's words are
/// taken back, so the worker is told once.
async fn one_voice(state: &AppState, name: &str, key: &str, since: f64) -> bool {
    let (lane, id) = (name.to_string(), format!("auto-resume:{name}:{key}"));
    state.store.write_async(move |c| {
        let spoken: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM steering_queue WHERE session=?1 AND guard GLOB 'restart-resume:*' AND queued_at>=?2 \
            UNION ALL SELECT 1 FROM steering_history WHERE session=?1 AND guard GLOB 'restart-resume:*' AND queued_at>=?2)", rusqlite::params![lane, since], |r| r.get(0))?;
        let n = if !spoken { 0 } else {
            c.execute("INSERT OR IGNORE INTO steering_history(id,session,text,queued_at,delivered_at,outcome,guard,sender) \
                SELECT id,session,text,queued_at,?1,'superseded:restart-resume',guard,sender FROM steering_queue WHERE id=?2 AND delivering_since IS NULL",
                rusqlite::params![now_f64(), id])?;
            c.execute("DELETE FROM steering_queue WHERE id=?1 AND delivering_since IS NULL", [&id])?
        };
        Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
    }).await.is_ok_and(|o| o.applied)
}

/// The words a cut-off worker gets. The request goes with them: a CLI that could not take
/// its conversation up again has nothing else to go on.
pub(crate) fn cut_off_words(request: &str) -> String {
    let mut t = String::from("Your CLI ended in the middle of your turn and was started again. A command, a commit or a push from just before may be half done: check, then go on from there. If nothing was left to do, say so in one line.");
    let request = request.trim();
    if !request.is_empty() {
        let cut: String = request.chars().take(4000).collect();
        t.push_str(&format!("\n\nThe request you were on:\n\n{cut}"));
    }
    t
}

async fn tell_cut_off(state: &AppState, name: &str, key: &str) -> bool {
    let lane = name.to_string();
    let request = state.store.read_async(move |c| {
        use rusqlite::OptionalExtension;
        Ok(c.query_row("SELECT text FROM cmd_history WHERE session=?1 AND type='user' ORDER BY id DESC LIMIT 1", [lane], |r| r.get::<_, String>(0)).optional()?)
    }).await.ok().flatten().unwrap_or_default();
    match sv::steer_enqueue_idempotent(state, name, &cut_off_words(&request), &format!("auto-resume:{key}"), "", &format!("auto-resume:{name}:{key}")).await {
        Ok(_) => true,
        Err(why) => {
            tracing::warn!(session = %name, why, measured = true, n_considered = 1, verdict = "cut_off_turn_not_told", "a worker whose turn was cut off could not be told");
            false
        }
    }
}

/// Scratch terminals are set and forget (owner, 2026-12-26: "it should be woken to land
/// because those are set and forget"): archived with work that is not released, one is woken
/// for it. Paused, it is not; nor is any named worker.
pub(crate) fn wakes_to_land(env: &sv::EnvFile) -> bool {
    let is = |k: &str| sv::env_flag_on(env.get(k));
    is("CC_ARCHIVED") && is(super::work::WORK_KEY) && !is("CC_PAUSED")
}

/// Give a worker at rest a continuation of its own work, starting it when it is down. A
/// person's stop after `work_at`, a pause and an archived named worker stand. An archived
/// scratch terminal is woken ([`wakes_to_land`]).
pub(crate) async fn go_on(state: &AppState, name: &str, key: &str, text: &str, work_at: f64) -> bool {
    if !on() || stop_asked_at(state, name).await > work_at {
        return false;
    }
    if wakes_to_land(&sv::parse_env(name)) {
        let woke = sv::wake_verb(state, name).await.status();
        if !woke.is_success() {
            tracing::warn!(session = %name, key, status = woke.as_u16(), measured = true, n_considered = 1, verdict = "go_on_not_woken",
                "a sleeping terminal with unfinished work could not be woken; it is tried again on the next pass");
            return false;
        }
    }
    if left_alone(name) {
        return false;
    }
    if let Err(why) = sv::steer_enqueue_idempotent(state, name, text, &format!("auto-resume:{key}"), "", &format!("auto-resume:{name}:{key}")).await {
        tracing::warn!(session = %name, key, why, measured = true, n_considered = 1, verdict = "go_on_refused", "a worker could not be told to go on with its work");
        return false;
    }
    let mut detail = String::from("running");
    if sv::running_measured(name).await == Some(false) {
        detail = sv::start_session_as("go-on", state, name, "", false).await.1;
    }
    tracing::warn!(session = %name, key, %detail, measured = true, n_considered = 1, verdict = "go_on_told", "a worker at rest was told to go on with work that is not finished");
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_persons_words_start_a_worker() {
        assert!(is_persons_request("", "", "fix the nav"));
        assert!(is_persons_request("", "", "[amux-origin: member:ann@x.co — server-verified]\n\nfix"));
        assert!(!is_persons_request("", "", "[amux-origin: backend — server-verified]\n\nfix"), "a peer's row from before senders were recorded");
        assert!(!is_persons_request("", "backend", "fix"));
        assert!(!is_persons_request("board-drive", "", "fix"));
    }

    #[test]
    fn a_stop_after_the_request_stands_and_one_before_it_does_not() {
        assert!(may_start(100.0, 99.0, 110.0), "asked for after the stop: wanted back");
        assert!(!may_start(100.0, 101.0, 110.0), "stopped after asking: stays stopped");
        assert!(!may_start(100.0, 0.0, 101.0), "the send's own start is still due");
        assert!(!may_start(100.0, 0.0, 100.0 + KEEP_FOR_S + 1.0), "an old request is not acted on unasked");
    }

    #[test]
    fn only_an_archived_scratch_terminal_is_woken_to_land() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let wakes = |env: &str| {
            std::fs::write(home.path().join("sessions/w.env"), env).unwrap();
            wakes_to_land(&sv::parse_env("w"))
        };
        assert!(wakes("CC_WORK=1\nCC_ARCHIVED=1\n"));
        assert!(!wakes("CC_ARCHIVED=1\n"), "a named worker that was archived stays archived");
        assert!(!wakes("CC_WORK=1\nCC_ARCHIVED=1\nCC_PAUSED=1\n"), "paused");
        assert!(!wakes("CC_WORK=1\n"), "it is not asleep");
    }

    #[test]
    fn a_stop_is_known_by_its_stamp_or_its_event() {
        assert_eq!(stop_time(100.0, 104.0), 100.0, "one stop: a request sent at 102 was sent after it");
        assert_eq!(stop_time(0.0, 500.0), 500.0, "stopped before stamps existed");
        assert_eq!(stop_time(100.0, 900.0), 900.0, "a later stop by another route");
        assert!(!may_start(400.0, stop_time(0.0, 500.0), 510.0), "and it stays stopped");
    }

    #[test]
    fn the_wait_grows_and_never_ends() {
        let w: Vec<f64> = (0..12).map(backoff).collect();
        assert!(w.windows(2).all(|p| p[0] <= p[1]) && w[11] == 1800.0, "{w:?}");
    }

    #[test]
    fn a_turn_is_cut_off_only_when_nobody_ended_it() {
        assert_eq!(cut_off(Some((true, 100.0)), 0.0, 120.0), Some(100.0));
        assert_eq!(cut_off(Some((false, 100.0)), 0.0, 120.0), None, "it was idle");
        assert_eq!(cut_off(Some((true, 100.0)), 105.0, 120.0), None, "a person stopped it");
        assert_eq!(cut_off(Some((true, 100.0)), 0.0, 103.0), None, "too soon to say");
        assert_eq!(cut_off(None, 0.0, 120.0), None, "it never reported");
    }

    #[test]
    fn a_cut_off_worker_is_given_its_request() {
        assert!(cut_off_words("ship it").ends_with("ship it"));
        assert!(!cut_off_words(" ").contains("request you were on"));
    }
}
