//! A worker that was mid-work when its CLI died gets one resume prompt when
//! it comes back (MSG-167612).
//!
//! # Why this exists
//!
//! The Mac rebooted at 03:45 local on 2026-12-26. `scripts/fleet-boot.sh`
//! brought the fleet back with `amux start-all`, and every Claude worker came
//! up resumed (`--resume <conversation>`) at an empty composer. Nothing told
//! any of them to continue. The board drive re-steers a worker only for an
//! exact claimed card, and never an isolated one
//! (`isolated_resume_context_suppressed`), so a worker like want-audit-ydkx,
//! whose last turn ended "Once it opens, I'll resubmit ..." with five
//! background shell tasks still running, sat idle under Claude Code's line
//! "5 background shell command tasks didn't finish before the previous
//! session ended" until the owner typed "continue". The owner: "these should
//! all resume automatically".
//!
//! # What counts as mid-work
//!
//! Computed from the provider's own transcript, as it stood before this
//! launch (ethos rule 2), never from the pane:
//!
//! - `unfinished_turn`: the last turn has no final assistant statement (it
//!   stopped mid-tool, or a prompt or notification was never answered);
//! - `background_tasks_lost`: the turn ended, but a `run_in_background` Bash
//!   or a Monitor it started had not reported back. The worker was waiting on
//!   it, and the restart killed it.
//!
//! Everything else is left alone, and each start says why in one line
//! (`verdict="restart_resume_skipped" reason=...`): the turn had finished, the
//! owner interrupted it, the owner stopped the worker, the board drive is
//! already re-steering its claimed card, the start carries its own message,
//! the transcript is older than a day, or this exact state was already
//! resumed once. A resume is a model turn (ethos rule 9), so it goes only to
//! a worker that was working, once per transcript state.
//!
//! # Isolated workers
//!
//! The owner asked for this on an isolated worker, so it reaches isolated
//! workers as the owner's standing instruction, like a schedule or the goal
//! keeper: the guard `restart-resume:<uuid>` is owner configuration to the
//! isolation gate (`is_owner_configured_guard`). A paused worker is still
//! refused at the queue. `AMUX_RESTART_RESUME=0` (process env, or scoped per
//! worker, group or global) turns it off.

use super::session_verbs as sv;
use super::turn_end::{enabled, final_turn, rec_ts, text_blocks};
use super::AppState;
use serde_json::{json, Value};
use std::path::Path;

/// Kill switch, default on.
pub(crate) const RESTART_RESUME_KEY: &str = "AMUX_RESTART_RESUME";
/// Steering guard prefix. Owner configuration to the isolation gate.
pub(crate) const GUARD_PREFIX: &str = "restart-resume:";
/// Prefix on every resume prompt.
pub(crate) const MARK: &str = "[amux restart-resume]";
/// The meta key holding the transcript state last resumed.
const META_KEY: &str = "restart_resume_key";
/// A transcript whose last record is older than this is not resumed: the
/// worker had been sitting for a day, so whatever it was doing is not a turn
/// the restart cut off.
const MAX_AGE_S: f64 = 24.0 * 3600.0;

/// What is known about the start, apart from the transcript.
#[derive(Debug, Clone, Default)]
pub(crate) struct StartFacts {
    pub enabled: bool,
    /// The owner stopped this worker (api-stop) and nobody had started it
    /// since, read before this start recorded `session.started`.
    pub owner_stopped: bool,
    /// The board drive queued its own resume for a claimed card.
    pub board_resume_queued: bool,
    /// The start delivers a message of its own (a launch prompt, or the send
    /// that woke the worker), which starts a turn anyway.
    pub carries_message: bool,
    /// The transcript state already resumed once (`restart_resume_key`).
    pub already_resumed: String,
    /// When this launch began; records written after it are the new CLI's.
    pub launch_at: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Resume {
        reason: &'static str,
        /// Background task ids that had not reported back.
        lost_tasks: Vec<String>,
        /// The uuid of the last record before the launch: the dedupe key.
        key: String,
    },
    Skip(&'static str),
}

/// Claude Code's own restart artifact: on resume it writes one `stopped`
/// notification listing the orphaned task ids. It ends those tasks for the
/// background count, and it is not a turn the worker owes an answer to.
fn is_orphan_summary(r: &Value) -> bool {
    let body = match r["type"].as_str() {
        Some("queue-operation") => r["content"].as_str().unwrap_or("").to_string(),
        Some("user") => text_blocks(&r["message"]["content"]).join("\n"),
        _ => return false,
    };
    body.contains("__orphan_summary__")
}

fn is_main(r: &Value) -> bool {
    r["isSidechain"] != true && r["isMeta"] != true && matches!(r["type"].as_str(), Some("user" | "assistant"))
}

fn is_owner_interrupt(r: &Value) -> bool {
    r["type"] == "user"
        && text_blocks(&r["message"]["content"])
            .iter()
            .any(|t| t.trim_start().starts_with("[Request interrupted by user"))
}

/// The decision, as a pure function of the transcript and the start.
pub(crate) fn decide(records: &[Value], facts: &StartFacts, now: f64) -> Decision {
    if !facts.enabled {
        return Decision::Skip("disabled");
    }
    if facts.owner_stopped {
        return Decision::Skip("owner_stopped");
    }
    if facts.board_resume_queued {
        return Decision::Skip("board_drive_resumes_claim");
    }
    if facts.carries_message {
        return Decision::Skip("start_carries_a_message");
    }
    let prior: Vec<Value> = records
        .iter()
        .filter(|r| rec_ts(r).is_none_or(|t| t < facts.launch_at))
        .cloned()
        .collect();
    let tail: Vec<Value> = prior.iter().filter(|r| !is_orphan_summary(r)).cloned().collect();
    let Some(last_main) = tail.iter().rev().find(|r| is_main(r)) else {
        return Decision::Skip("no_conversation");
    };
    let last_ts = tail.iter().rev().find_map(rec_ts).unwrap_or(0.0);
    if now - last_ts > MAX_AGE_S {
        return Decision::Skip("stale_transcript");
    }
    let key = tail
        .iter()
        .rev()
        .find_map(|r| r["uuid"].as_str().filter(|u| !u.is_empty()))
        .unwrap_or("")
        .to_string();
    if key.is_empty() {
        return Decision::Skip("no_conversation");
    }
    if facts.already_resumed == key {
        return Decision::Skip("already_resumed");
    }
    if is_owner_interrupt(last_main) {
        return Decision::Skip("owner_interrupted");
    }
    let lost_tasks = super::promise_nudge::live_background_tasks(&prior, facts.launch_at);
    if final_turn(&tail).is_none() {
        return Decision::Resume { reason: "unfinished_turn", lost_tasks, key };
    }
    if !lost_tasks.is_empty() {
        return Decision::Resume { reason: "background_tasks_lost", lost_tasks, key };
    }
    Decision::Skip("turn_complete")
}

/// The prompt. Plain, and says what is gone so the worker reruns it.
pub(crate) fn resume_text(reason: &str, lost_tasks: &[String]) -> String {
    let what = match reason {
        "background_tasks_lost" => format!(
            "Your last turn had ended, but {} background task{} you started had not reported back ({}).",
            lost_tasks.len(),
            if lost_tasks.len() == 1 { "" } else { "s" },
            lost_tasks.iter().take(12).cloned().collect::<Vec<_>>().join(", ")
        ),
        _ => "Your last turn was cut off before it finished.".to_string(),
    };
    format!(
        "{MARK} This worker was restarted (the amux server or the machine went down) and its \
         conversation was resumed. {what} Background shell tasks, Monitors and agents from before \
         the restart are gone and will not report back. Continue the work you were doing: rerun \
         anything you still need, then carry on."
    )
}

/// Was this worker given a restart resume at or after `since`? The other
/// voices that speak after a restart (`rmux::tell_cut_off`,
/// `request_keeper::one_voice`) stand down when it was, so a worker is told once.
pub(crate) async fn spoke_since(state: &AppState, name: &str, since: f64) -> bool {
    let lane = name.to_string();
    let glob = format!("{GUARD_PREFIX}*");
    state
        .store
        .read_async(move |c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM steering_queue WHERE session=?1 AND guard GLOB ?2 AND queued_at>=?3 \
                 UNION ALL SELECT 1 FROM steering_history WHERE session=?1 AND guard GLOB ?2 AND queued_at>=?3)",
                rusqlite::params![lane, glob, since],
                |r| r.get::<_, bool>(0),
            )?)
        })
        .await
        .unwrap_or(false)
}

/// After a resumed start: decide, log one verdict, and queue the resume.
pub(crate) async fn after_start(state: &AppState, name: &str, transcript: Option<&Path>, mut facts: StartFacts) {
    facts.enabled = enabled(name, RESTART_RESUME_KEY);
    facts.already_resumed = sv::meta_str(&sv::load_meta(name), META_KEY);
    let isolated = sv::session_is_isolated(name);
    let Some(path) = transcript else {
        tracing::info!(session = name, isolated, measured = false, n_considered = 1,
            verdict = "restart_resume_skipped", reason = "no_transcript",
            "restart resume: the resumed conversation's transcript was not found, so nothing was decided");
        return;
    };
    let records = sv::iter_jsonl_tail(path, 4_000_000);
    let decision = decide(&records, &facts, crate::config::now_f64());
    let (reason, lost_tasks, key) = match decision {
        Decision::Skip(reason) => {
            tracing::info!(session = name, isolated, reason, measured = true, n_considered = records.len(),
                verdict = "restart_resume_skipped", "restart resume: the worker was not mid-work, so no prompt was sent");
            return;
        }
        Decision::Resume { reason, lost_tasks, key } => (reason, lost_tasks, key),
    };
    sv::update_meta(name, &[(META_KEY, json!(key))]);
    let text = resume_text(reason, &lost_tasks);
    let guard = format!("{GUARD_PREFIX}{key}");
    let id = format!("restart-resume-{key}");
    match sv::steer_enqueue_idempotent_report(state, name, &text, &guard, "", &id).await {
        Ok(r) => tracing::warn!(session = name, isolated, reason, lost_tasks = lost_tasks.len(), steer_id = %r.id,
            measured = true, n_considered = records.len(), verdict = "restart_resume_sent",
            "restart resume: the worker was mid-work when its CLI died; queued one resume prompt (MSG-167612)"),
        Err(error) => tracing::warn!(session = name, isolated, reason, error, measured = true, n_considered = 1,
            verdict = "restart_resume_refused", "restart resume: the resume prompt was refused at the queue; not retried for this state"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAUNCH: f64 = 1_798_275_227.0; // 2026-12-26T08:53:47Z
    fn ts(s: &str) -> String {
        format!("2026-12-26T{s}Z")
    }
    fn facts() -> StartFacts {
        StartFacts { enabled: true, launch_at: LAUNCH, ..Default::default() }
    }
    fn prompt(t: &str, uuid: &str, text: &str) -> Value {
        json!({"type":"user","uuid":uuid,"timestamp":ts(t),"message":{"role":"user","content":text}})
    }
    fn tool_call(t: &str, uuid: &str) -> Value {
        json!({"type":"assistant","uuid":uuid,"timestamp":ts(t),"message":{"id":format!("m-{uuid}"),
            "content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"cargo test"}}]}})
    }
    fn tool_result(t: &str, uuid: &str, bg: Option<&str>) -> Value {
        let mut r = json!({"type":"user","uuid":uuid,"timestamp":ts(t),"message":{"role":"user",
            "content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}});
        if let Some(id) = bg {
            r["toolUseResult"] = json!({"backgroundTaskId": id});
        }
        r
    }
    fn said(t: &str, uuid: &str, text: &str) -> Value {
        json!({"type":"assistant","uuid":uuid,"timestamp":ts(t),"message":{"id":format!("m-{uuid}"),
            "content":[{"type":"text","text":text}]}})
    }
    fn orphan(t: &str, ids: &[&str]) -> Vec<Value> {
        let ids: String = ids.iter().map(|i| format!("<task-id>{i}</task-id>\n")).collect();
        let body = format!("<task-notification>\n{ids}<task-id>__orphan_summary__:shell</task-id>\n<status>stopped</status>\n\
            <summary>{} background shell command tasks didn't finish before the previous session ended.</summary>\n</task-notification>", ids.len());
        vec![
            json!({"type":"queue-operation","operation":"enqueue","timestamp":ts(t),"content":body}),
            json!({"type":"user","uuid":"orphan-u","timestamp":ts(t),"message":{"role":"user","content":body}}),
        ]
    }
    fn now() -> f64 {
        LAUNCH + 5.0
    }

    /// want-audit-ydkx, 2026-12-26: the turn ended at 07:50Z on a promise with
    /// background shell tasks still running; the reboot came at 08:45Z.
    fn want_audit() -> Vec<Value> {
        vec![
            prompt("07:40:00", "p1", "land live updates"),
            tool_call("07:41:00", "a1"),
            tool_result("07:41:05", "r1", Some("btbqzqtd0")),
            tool_call("07:42:00", "a2"),
            tool_result("07:42:05", "r2", Some("b4d4840vi")),
            said("07:50:54", "a3", "Once it opens, I'll resubmit the offline and background-job fixes."),
        ]
    }

    #[test]
    fn a_turn_waiting_on_background_tasks_is_resumed_once() {
        let d = decide(&want_audit(), &facts(), now());
        assert_eq!(
            d,
            Decision::Resume {
                reason: "background_tasks_lost",
                lost_tasks: vec!["b4d4840vi".into(), "btbqzqtd0".into()],
                key: "a3".into()
            }
        );
        // Claude Code's orphan notice, written by the NEW launch, does not
        // change the decision: it is after launch_at.
        let mut with_notice = want_audit();
        with_notice.extend(orphan("08:53:47.700", &["btbqzqtd0", "b4d4840vi"]));
        assert_eq!(decide(&with_notice, &facts(), now()), d);
        // The same state is resumed only once.
        let again = StartFacts { already_resumed: "a3".into(), ..facts() };
        assert_eq!(decide(&want_audit(), &again, now()), Decision::Skip("already_resumed"));
    }

    #[test]
    fn a_turn_cut_off_mid_tool_is_resumed() {
        let recs = vec![prompt("08:40:00", "p1", "fix it"), tool_call("08:44:00", "a1")];
        assert!(matches!(decide(&recs, &facts(), now()), Decision::Resume { reason: "unfinished_turn", .. }));
        let recs = vec![prompt("08:40:00", "p1", "fix it"), tool_call("08:44:00", "a1"), tool_result("08:44:30", "r1", None)];
        assert!(matches!(decide(&recs, &facts(), now()), Decision::Resume { reason: "unfinished_turn", .. }));
    }

    #[test]
    fn an_unanswered_prompt_is_resumed() {
        let recs = vec![said("08:00:00", "a0", "Done."), prompt("08:44:50", "p2", "now do the next one")];
        assert!(matches!(decide(&recs, &facts(), now()), Decision::Resume { reason: "unfinished_turn", .. }));
    }

    #[test]
    fn an_idle_worker_gets_nothing() {
        let recs = vec![prompt("08:00:00", "p1", "status?"), said("08:01:00", "a1", "All three cards are closed.")];
        assert_eq!(decide(&recs, &facts(), now()), Decision::Skip("turn_complete"));
        // Its background task had reported back.
        let mut done = want_audit();
        done.push(json!({"type":"queue-operation","operation":"enqueue","timestamp":ts("07:55:00"),"content":
            "<task-notification>\n<task-id>btbqzqtd0</task-id>\n<task-id>b4d4840vi</task-id>\n<status>completed</status>\n</task-notification>"}));
        assert_eq!(decide(&done, &facts(), now()), Decision::Skip("turn_complete"));
    }

    #[test]
    fn the_orphan_notice_from_an_earlier_restart_is_not_unfinished_work() {
        // Restarted once already, never resumed by anyone: Claude Code's notice
        // ended the tasks and is not a prompt the worker owes an answer to.
        let mut recs = want_audit();
        recs.extend(orphan("08:00:00", &["btbqzqtd0", "b4d4840vi"]));
        assert_eq!(decide(&recs, &facts(), now()), Decision::Skip("turn_complete"));
    }

    #[test]
    fn the_owner_and_the_board_win() {
        let recs = vec![prompt("08:40:00", "p1", "fix it"), tool_call("08:44:00", "a1")];
        let f = |g: fn(&mut StartFacts)| {
            let mut f = facts();
            g(&mut f);
            decide(&recs, &f, now())
        };
        assert_eq!(f(|f| f.enabled = false), Decision::Skip("disabled"));
        assert_eq!(f(|f| f.owner_stopped = true), Decision::Skip("owner_stopped"));
        assert_eq!(f(|f| f.board_resume_queued = true), Decision::Skip("board_drive_resumes_claim"));
        assert_eq!(f(|f| f.carries_message = true), Decision::Skip("start_carries_a_message"));
        let interrupted = vec![
            prompt("08:40:00", "p1", "fix it"),
            tool_call("08:41:00", "a1"),
            prompt("08:41:10", "p2", "[Request interrupted by user for tool use]"),
        ];
        assert_eq!(decide(&interrupted, &facts(), now()), Decision::Skip("owner_interrupted"));
    }

    #[test]
    fn a_day_old_or_empty_transcript_is_left_alone() {
        let old = vec![json!({"type":"user","uuid":"p","timestamp":"2026-12-24T08:00:00Z","message":{"content":"go"}})];
        assert_eq!(decide(&old, &facts(), now()), Decision::Skip("stale_transcript"));
        assert_eq!(decide(&[], &facts(), now()), Decision::Skip("no_conversation"));
        let meta_only = vec![json!({"type":"mode","mode":"normal"})];
        assert_eq!(decide(&meta_only, &facts(), now()), Decision::Skip("no_conversation"));
    }

    #[test]
    fn the_prompt_says_what_is_gone_and_reaches_isolated_workers() {
        let t = resume_text("background_tasks_lost", &["b1".into(), "b2".into()]);
        assert!(t.starts_with(MARK) && t.contains("2 background tasks") && t.contains("b1, b2"));
        assert!(t.contains("are gone and will not report back"));
        assert!(!t.contains('\u{2014}'), "no em-dash in a prompt");
        assert!(resume_text("unfinished_turn", &[]).contains("cut off before it finished"));
        assert!(sv::is_owner_configured_guard(&format!("{GUARD_PREFIX}a3")));
    }
}
