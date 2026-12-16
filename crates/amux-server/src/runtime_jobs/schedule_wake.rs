//! What a model-prompt (tmux) schedule fire costs, and when it is skipped.
//!
//! # Why this exists
//!
//! SCHED-656, "mxp-gs12: keep working the GS-12 /goal", every 30 minutes from
//! 2026-10-09: 354 deliveries (about $2,200 at the measured $6.20 a fire), 26
//! of them after the goal was met. Most arrived "queued while generating", so
//! the worker was already busy and the prompt only extended its turn. In 84
//! cases it and another continuation (the goal keeper, Claude Code's own goal
//! check-in) woke the worker within ten minutes of each other. 144 fires led to
//! two or fewer tool calls. Each fire re-sent a 2,404-character brief of
//! standing rules, some of them contradicted by later rulings.
//!
//! # Two rules, both computed (ethos rule 2)
//!
//! 1. A GOAL-CONTINUATION schedule (its title or command names `/goal` and
//!    says keep going / keep working / continue) is one more goal keeper, so
//!    it obeys the keeper's rules: no fire while the goal is met (the checker
//!    decides, see `goal_check`), none while the worker is mid-turn, and none
//!    within `AMUX_GOAL_CONTINUE_INTERVAL_S` (600 s) of another continuation.
//!    A skipped fire is a refusal with [`GATE_PREFIX`], which the failure
//!    router treats as neutral. Verdict `schedule_goal_wake_skipped`. A
//!    manual Run now is never skipped: the human asked.
//! 2. A LONG BRIEF (`AMUX_SCHEDULE_BRIEF_MIN_CHARS`, 800) is a versioned file.
//!    The full text is saved at `~/.amux/schedules/briefs/<id>/<version>.md`
//!    and sent in full on the first fire and whenever it changes; while it is
//!    unchanged a fire sends its first sentence plus the path. Verdicts
//!    `schedule_brief_full` and `schedule_brief_pointer`.
//!
//! # Wake conditions (`when`, migration 0141)
//!
//! A tmux schedule may carry `when_check`, a shell command run before each
//! SCHEDULED fire (Claude Code's "wake me when X finishes"). Exit 0 delivers
//! the prompt. Exit 1 is "not yet": the fire is skipped, the run row reads
//! `skipped` with a [`WHEN_PREFIX`] note, and the fire gives its `max_runs`
//! count back. Any other exit, no exit within [`WHEN_TIMEOUT_S`], or a check
//! that could not run is a BROKEN check ([`WHEN_BROKEN_PREFIX`]): the fire is
//! skipped the same way, and the failure router counts it, so after
//! `schedule_failure::WHEN_BROKEN_AFTER` in a row the owner hears about it
//! like any failing schedule (p90's SCHED-2794 sat blind 18.5 hours on a check
//! that crashed every run and read as "not yet").
//! With `when_once` (the default) the schedule disables itself after the
//! first fire whose check passed and that delivered or queued. A manual Run
//! now does not run the check: the human asked, as with the goal gate.
//! Verdicts `schedule_when_skipped` and `schedule_when_met`.

use std::path::{Path, PathBuf};

use super::goal_keeper;
use super::scheduler::DurableSchedule;

pub const GATE_PREFIX: &str = "goal wake gate:";
/// The refusal prefix of a fire skipped because its wake condition failed.
pub const WHEN_PREFIX: &str = "wake condition:";
/// The refusal prefix of a fire skipped because its check broke: an exit
/// other than 0 or 1, a timeout, or no exit at all. It starts with
/// [`WHEN_PREFIX`], so the fire is skipped like any other.
pub const WHEN_BROKEN_PREFIX: &str = "wake condition: the check broke:";
/// Seconds a wake condition may run before the fire is skipped.
pub const WHEN_TIMEOUT_S: u64 = 60;

/// The wake condition of a schedule, or `None` when it has none or is a
/// shell schedule (whose command can test the condition itself).
pub fn when_check_of(sched: &DurableSchedule) -> Option<String> {
    if sched.str_field("kind") == "shell" {
        return None;
    }
    let c = sched.str_field("when_check").trim();
    (!c.is_empty()).then(|| c.to_string())
}

/// Run the wake condition as the schedule's owner (AMUX_SESSION and a worker
/// run token, the shell-run environment). `Ok(output)` = deliver, with the
/// check's output tail; `Err(reason)` carries [`WHEN_PREFIX`] and how the
/// check ended.
pub async fn when_gate(sched: &DurableSchedule, check: &str) -> Result<String, String> {
    let owner = sched.str_field("session").trim().to_string();
    let r = super::schedule_check::run_bounded(check, &owner, WHEN_TIMEOUT_S, true).await;
    if r.exit_code == Some(0) && !r.timed_out {
        tracing::info!(target: "amux::schedule_wake", schedule = %sched.id(), session = %owner,
            verdict = "schedule_when_met", exit_code = 0, measured = true, n_considered = 1,
            "wake condition passed; delivering the scheduled prompt");
        return Ok(r.tail);
    }
    let reason = when_reason(check, r.exit_code, r.timed_out, &r.tail);
    if check_broke(r.exit_code, r.timed_out) {
        tracing::warn!(target: "amux::schedule_wake", schedule = %sched.id(), session = %owner,
            verdict = "schedule_when_check_broken", exit_code = ?r.exit_code, timed_out = r.timed_out,
            measured = true, n_considered = 1, "{reason}");
    } else {
        tracing::info!(target: "amux::schedule_wake", schedule = %sched.id(), session = %owner,
            verdict = "schedule_when_skipped", exit_code = ?r.exit_code, timed_out = r.timed_out,
            measured = true, n_considered = 1, "{reason}");
    }
    Err(reason)
}

/// Did the check fail to answer? Exit 0 is "go" and exit 1 "not yet";
/// anything else is the check itself going wrong.
pub fn check_broke(exit_code: Option<i32>, timed_out: bool) -> bool {
    timed_out || !matches!(exit_code, Some(0 | 1))
}

/// The key a fire carries the passing check's output under, on its own copy
/// of the schedule row (never stored).
pub const WHEN_OUTPUT_KEY: &str = "_when_output";

/// The prompt as delivered: the brief, then what the wake condition printed,
/// redacted, so the woken worker reads why it was woken without running the
/// check again (p90 saved the output by hand in a when.sh wrapper).
pub fn with_when_output(text: &str, sched: &DurableSchedule) -> String {
    let out = sched.str_field(WHEN_OUTPUT_KEY).trim();
    if out.is_empty() {
        return text.to_string();
    }
    let (clean, masked) = crate::api::session_verbs::redact_secrets_counted(out);
    if masked > 0 {
        tracing::info!(target: "amux::schedule_wake", schedule = %sched.id(), masked, measured = true, n_considered = 1,
            verdict = "schedule_when_output_redacted", "secrets in the wake condition's output were masked before delivery");
    }
    format!("{text}\n\n[wake condition output]\n{clean}")
}

/// The skip reason, pure.
pub fn when_reason(check: &str, exit_code: Option<i32>, timed_out: bool, tail: &str) -> String {
    let prefix = if check_broke(exit_code, timed_out) { WHEN_BROKEN_PREFIX } else { WHEN_PREFIX };
    let how = match (timed_out, exit_code) {
        (true, _) => format!("timed out after {WHEN_TIMEOUT_S}s"),
        (false, Some(c)) => format!("exited {c}"),
        (false, None) => "could not run".to_string(),
    };
    let short: String = check.chars().take(120).collect();
    let last = tail.lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.chars().take(160).collect::<String>());
    match last {
        Some(l) => format!("{prefix} `{short}` {how} ({l}); fire skipped"),
        None => format!("{prefix} `{short}` {how}; fire skipped"),
    }
}

/// Does this schedule exist to keep a worker going on its `/goal`?
pub fn is_goal_continuation(title: &str, command: &str) -> bool {
    // The title and the brief's opening only (2026-12-02: SCHED-2533, a one-off
    // build brief ABOUT a /goal loop, said "/goal" and "continues" deep in its
    // text and was refused as a goal wake, so the build it asked for never ran).
    let opening: String = command.chars().take(200).collect();
    let t = format!("{title}\n{opening}").to_ascii_lowercase();
    t.contains("/goal") && ["keep going", "keep working", "continue", "keep pushing"].iter().any(|w| t.contains(w))
}

/// The decision, pure: given the worker's resolved goal, its boundary status
/// and the last continuation, should a goal-continuation fire be skipped?
pub fn gate_reason(
    goal_state: &str,
    goal_why: &str,
    boundary: Option<&str>,
    last_wake: Option<(f64, String)>,
    now: f64,
    interval_s: f64,
) -> Option<(&'static str, String)> {
    if goal_state == "met" {
        return Some(("goal_met", format!("{GATE_PREFIX} the goal is met ({goal_why}); a keep-going fire would only spend a turn")));
    }
    if goal_state == "cleared" {
        return Some(("goal_cleared", format!("{GATE_PREFIX} the /goal was cleared ({goal_why}); nothing to continue")));
    }
    if let Some(b) = boundary {
        if b != "idle" {
            return Some((
                "worker_busy",
                format!("{GATE_PREFIX} the worker is {b}, mid-turn; a continuation only helps an idle worker, so this fire is skipped rather than queued"),
            ));
        }
    }
    if let Some((at, by)) = last_wake {
        if now - at < interval_s {
            return Some((
                "recent_wake",
                format!("{GATE_PREFIX} {by} already continued this worker {:.0}s ago (AMUX_GOAL_CONTINUE_INTERVAL_S {interval_s:.0})", now - at),
            ));
        }
    }
    None
}

/// Live gate for one fire. `None` = deliver.
pub async fn goal_gate(state: &crate::api::AppState, sched: &DurableSchedule, source: &str) -> Option<String> {
    // A one-off fire is a task, never "keep going": continuations recur.
    if source.starts_with("manual:")
        || sched.str_field("sched_type") == "once"
        || !is_goal_continuation(sched.str_field("title"), sched.str_field("command"))
    {
        return None;
    }
    let name = sched.str_field("session").to_string();
    if name.is_empty() {
        return None;
    }
    let n2 = name.clone();
    let resolved = tokio::task::spawn_blocking(move || goal_keeper::resolved_for(&n2)).await.ok()?;
    let boundary = crate::api::session_verbs::boundary_signals(state, Some(&name))
        .await
        .and_then(|s| s.turn_boundary_status(&name));
    let now = crate::config::now_f64();
    let interval = goal_keeper::interval_s();
    let (reason, text) = gate_reason(
        resolved.state,
        &resolved.why,
        boundary.as_deref(),
        goal_keeper::last_wake(&name),
        now,
        interval,
    )?;
    tracing::info!(target: "amux::schedule_wake", schedule = %sched.id(), session = %name,
        verdict = "schedule_goal_wake_skipped", reason, goal_state = resolved.state,
        measured = true, n_considered = 1, "{text}");
    Some(text)
}

/// A long brief, versioned on disk.
#[derive(Debug, Clone, PartialEq)]
pub struct Brief {
    pub text: String,
    /// Version to record as delivered once the fire lands; `None` when the
    /// brief rule does not apply.
    pub version: Option<String>,
    pub marker: Option<PathBuf>,
}

fn fnv(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")[..12].to_string()
}

fn first_sentence(s: &str) -> String {
    let s = s.trim();
    let end = s
        .char_indices()
        .find(|(i, c)| (*c == '.' || *c == '\n') && s[i + 1..].starts_with([' ', '\n']))
        .map(|(i, _)| i + 1)
        .unwrap_or(s.len());
    let head = &s[..end];
    if head.chars().count() > 300 {
        format!("{}...", head.chars().take(300).collect::<String>())
    } else {
        head.trim().to_string()
    }
}

pub fn brief_min_chars() -> usize {
    std::env::var("AMUX_SCHEDULE_BRIEF_MIN_CHARS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(800)
}

/// The text to send for `command`. `dir` is the briefs root
/// (`~/.amux/schedules/briefs`).
pub fn brief(dir: &Path, sched_id: &str, session: &str, command: &str, source: &str, min_chars: usize) -> Brief {
    let full = || Brief { text: command.to_string(), version: None, marker: None };
    if min_chars == 0 || command.chars().count() < min_chars || source.starts_with("manual:") || sched_id.is_empty() {
        return full();
    }
    let v = fnv(command);
    let d = dir.join(sched_id);
    let file = d.join(format!("{v}.md"));
    if std::fs::create_dir_all(&d).is_err() {
        return full();
    }
    if !file.exists() && std::fs::write(&file, command).is_err() {
        return full();
    }
    let _ = std::fs::write(d.join("current.md"), command);
    let marker = d.join(format!("delivered-{session}"));
    let prev = std::fs::read_to_string(&marker).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let text = if prev.as_deref() == Some(v.as_str()) {
        tracing::info!(target: "amux::schedule_wake", schedule = %sched_id, session = %session,
            verdict = "schedule_brief_pointer", version = %v, saved_chars = command.chars().count(),
            measured = true, n_considered = 1, "sent a pointer to an unchanged brief instead of the full text");
        format!(
            "{}\n\n[amux] The rest of this schedule's standing brief is unchanged since you last got it \
             (version {v}, {} chars). Full text: {}. Read it again only if you need it, for example after a compaction.",
            first_sentence(command),
            command.chars().count(),
            file.display()
        )
    } else {
        tracing::info!(target: "amux::schedule_wake", schedule = %sched_id, session = %session,
            verdict = "schedule_brief_full", version = %v, previous = prev.as_deref().unwrap_or(""),
            measured = true, n_considered = 1, "sent a new or changed brief in full");
        let what = match &prev {
            Some(p) => format!("changed from version {p} to {v}"),
            None => format!("version {v}"),
        };
        format!(
            "{command}\n\n[amux] This brief ({what}) is saved at {}. While it stays unchanged, later fires send only \
             its first sentence and this path.",
            file.display()
        )
    };
    Brief { text, version: Some(v), marker: Some(marker) }
}

/// Record that the brief reached the worker.
pub fn brief_delivered(b: &Brief) {
    if let (Some(v), Some(m)) = (&b.version, &b.marker) {
        let _ = std::fs::write(m, v);
    }
}

pub fn briefs_dir() -> PathBuf {
    crate::api::session_verbs::home().join("schedules").join("briefs")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// p90, 2026-11-25: the woken worker had to rerun the check (or a when.sh
    /// wrapper saved it) to learn why it was woken. The output rides after the
    /// brief, with secrets masked; a check that printed nothing adds nothing.
    #[test]
    fn a_passing_checks_output_follows_the_prompt_redacted() {
        let mut m = serde_json::Map::new();
        m.insert("id".into(), serde_json::Value::from("SCHED-9"));
        let mut s = DurableSchedule::from_map(m);
        assert_eq!(with_when_output("look", &s), "look");
        // Assembled at run time so the fixture is not a key-shaped literal.
        let fake = format!("{}-{}-{}", "sk", "ant", "api03-abcdefghijklmnopqrstuvwxyz0123456789");
        s.set(WHEN_OUTPUT_KEY, serde_json::Value::from(format!("pod p-1 OOMKilled\nANTHROPIC_API_KEY={fake}")));
        let t = with_when_output("look", &s);
        assert!(t.starts_with("look\n\n[wake condition output]\npod p-1 OOMKilled"), "{t}");
        assert!(!t.contains("abcdefghijklmnopqrstuvwxyz0123456789"), "{t}");
    }

    #[test]
    fn the_sched_656_shape_is_a_goal_continuation_and_a_sweep_is_not() {
        assert!(is_goal_continuation(
            "mxp-gs12: keep working the GS-12 /goal (The owner 2026-10-09)",
            "[schedule] Keep going on your /goal: every section 6 proof row passing"
        ));
        assert!(!is_goal_continuation("GS-12 BOTTLENECK SWEEP", "find the slowest row and fix it"));
        assert!(!is_goal_continuation("daily digest", "summarise /goal progress for the owner"));
        // SCHED-2533's shape: a build brief about a /goal loop, "continues" far in.
        let brief = format!("For mixpeek-meta-worker (12-02 ask): Claude Code's own evaluator looped mongo-migrate. {} The /goal keeper sent only 4 continues.", "x ".repeat(120));
        assert!(!is_goal_continuation("goal loop backoff", &brief), "words deep in a brief do not make a goal wake");
    }

    #[test]
    fn a_when_reason_names_the_check_and_how_it_ended() {
        let r = when_reason("test -f /tmp/done", Some(1), false, "");
        assert!(r.starts_with(WHEN_PREFIX) && r.contains("exited 1") && r.contains("test -f /tmp/done"), "{r}");
        let t = when_reason("sleep 99", None, true, "");
        assert!(t.contains("timed out after 60s"), "{t}");
        let o = when_reason("gh run view", Some(2), false, "a\nnot finished\n");
        assert!(o.contains("(not finished)"), "{o}");
    }

    #[test]
    fn a_continuation_is_skipped_when_met_busy_or_just_woken() {
        let g = |state, b: Option<&str>, w: Option<(f64, String)>| gate_reason(state, "why", b, w, 1000.0, 600.0).map(|r| r.0);
        assert_eq!(g("met", Some("idle"), None), Some("goal_met"));
        assert_eq!(g("cleared", Some("idle"), None), Some("goal_cleared"));
        assert_eq!(g("unmet", Some("active"), None), Some("worker_busy"));
        assert_eq!(g("unmet", Some("idle"), Some((700.0, "goal keeper".into()))), Some("recent_wake"));
        assert_eq!(g("unmet", Some("idle"), Some((300.0, "goal keeper".into()))), None);
        // UNKNOWN is never "met": an unreadable goal keeps the worker going.
        assert_eq!(g("unknown", Some("idle"), None), None);
        // Not running: the deliver path decides (it can resume the worker).
        assert_eq!(g("unmet", None, None), None);
        let r = gate_reason("met", "checker says met", Some("idle"), None, 0.0, 600.0).unwrap().1;
        assert!(r.starts_with(GATE_PREFIX), "{r}");
    }

    #[test]
    fn an_unchanged_long_brief_becomes_a_pointer_and_a_change_is_sent_in_full() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = format!("[schedule] Keep going on your /goal: every proof row passes. {}", "Rule. ".repeat(200));
        let b1 = brief(dir.path(), "SCHED-1", "w", &cmd, "cron-rs", 800);
        assert!(b1.text.starts_with(&cmd), "first fire is full");
        // Not delivered yet: the next fire is full again.
        let b2 = brief(dir.path(), "SCHED-1", "w", &cmd, "cron-rs", 800);
        assert!(b2.text.starts_with(&cmd));
        brief_delivered(&b2);
        let b3 = brief(dir.path(), "SCHED-1", "w", &cmd, "cron-rs", 800);
        assert!(b3.text.len() < 600, "{}", b3.text);
        assert!(b3.text.starts_with("[schedule] Keep going on your /goal: every proof row passes."), "{}", b3.text);
        let saved = b3.text.split("Full text: ").nth(1).unwrap().split(". Read").next().unwrap();
        assert_eq!(std::fs::read_to_string(saved).unwrap(), cmd, "the pointer names the full text");
        // Another session has not seen it.
        assert!(brief(dir.path(), "SCHED-1", "other", &cmd, "cron-rs", 800).text.starts_with(&cmd));
        // A changed brief goes in full and names the change.
        let cmd2 = format!("{cmd} New rule.");
        let b4 = brief(dir.path(), "SCHED-1", "w", &cmd2, "cron-rs", 800);
        assert!(b4.text.starts_with(&cmd2) && b4.text.contains("changed from version"), "{}", b4.text);
        // Run now and short commands are untouched.
        assert_eq!(brief(dir.path(), "SCHED-1", "w", &cmd, "manual:owner", 800).text, cmd);
        assert_eq!(brief(dir.path(), "SCHED-1", "w", "short", "cron-rs", 800).text, "short");
    }
}
