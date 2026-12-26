//! What a Home Work terminal's last turn left open.
//!
//! Owner, 2026-12-25: a scratch worker should read idle, and retire, "only when
//! its definitely done (rather than waiting on something from the user, which
//! should be clear)". A Work terminal is isolated, so `turn_end` never read
//! what it said: one that ended on two questions read "Answered" in Home, the
//! same as one that had finished, and an idle limit would have closed it.
//!
//! This only reads. Nothing is typed into the terminal, filed on a board or
//! sent anywhere (A9). A turn's last words are read once when it ends, and
//! again by the retirement sweep for a turn whose end was missed; the session
//! list, `/api/work` and the sweep then share [`open_item`].

use super::turn_end::{ask_tail, clip, final_turn, original_sentence, rx, said_text, sentences, transcript_for};
use super::{promise_nudge, session_verbs as sv, AppState};
use serde_json::{json, Map, Value};

const M_ASK: &str = "work_ask";
const M_NEXT: &str = "work_next";
/// When the turn those came from ended, and when it was read (unix seconds).
const M_AT: &str = "work_turn_at";
const M_READ_AT: &str = "work_turn_read_at";
/// A turn that promised a next step and has nothing running is given this long
/// to pick itself up before it is called stopped.
const PARTWAY_AFTER_S: f64 = 120.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpenItem {
    /// `asked` (it needs an answer) or `partway` (it stopped before a step it said was next).
    pub source: &'static str,
    pub text: String,
    pub since: i64,
}

/// The question a turn's last words leave with the person, in the terminal's
/// own words. An offer ("if you want, I can also...") is not one.
pub(crate) fn asks(text: &str) -> Option<String> {
    let said = said_text(text);
    let tail = sentences(&ask_tail(&said));
    let question = tail.iter().rev().find(|s| {
        s.ends_with('?') && rx!(r"\b(you|your|i|me|we|which|ok|okay|or)\b").is_match(s)
    });
    let needs = || {
        sentences(&said).into_iter().rev().find(|s| {
            let blocked = rx!(r"\b(until|unless|once) you\b").is_match(s)
                && rx!(r"\b(can't|cannot|won't|blocked|stuck|waiting|holding|paused|on hold)\b").is_match(s);
            let asked = [
                rx!(r"\b(waiting|blocked) (on|for) (you|your)\b"),
                rx!(r"\bneeds? (\w+ ){0,4}from you\b|\bneeds? you to\b"),
                rx!(r"\bneeds? your (\w+ )?(answers?|approval|decisions?|call|go-?ahead|ok|okay|input|permission|confirmation|password|sign-?(in|off)|login)\b"),
                rx!(r"\b(i|we) (still |just |also )?need (an?|one|two|three|four|some|a few|\d+) (\w+ )?(answers?|decisions?|approvals?)\b"),
                rx!(r"\bsay (go|the word)\b|\blet me know which\b|\b(is|it's) your call\b|\bgo/no-?go\b"),
                rx!(r"^(please )?(sign|log) in (at|to|with)\b|^blocked-ask\b"),
            ].iter().any(|r| r.is_match(s));
            blocked || (asked && !rx!(r"\b(nothing|no|not|none|never|without|no longer)\b|n't\b").is_match(s))
        })
    };
    let hit = question.cloned().or_else(needs)?;
    let ask = original_sentence(text, &hit);
    Some(clip(&with_first_item(text, &ask), 200))
}

/// A heading ("Still waiting on you:") says that it asks, not what: add the
/// first thing under it. Live 2026-12-26, two rows showed only the heading.
fn with_first_item(text: &str, ask: &str) -> String {
    let heading = ask.ends_with(':') || text.lines().any(|l| {
        let l = l.trim();
        l.starts_with(['#', '*']) && !l.ends_with(['.', '?', '!']) && l.trim_matches(['#', '*', ' ']) == ask.trim_matches(['#', ' '])
    });
    let said = sentences(text);
    match said.iter().rposition(|s| s == ask).and_then(|at| said.get(at + 1)) {
        Some(item) if heading => format!("{}: {item}", ask.trim_matches(['#', ':', ' '])),
        _ => ask.to_string(),
    }
}

/// The answer on another CLI's screen: what is above its input box.
fn above_the_prompt(pane: &str) -> String {
    let lines: Vec<&str> = pane.lines().collect();
    let end = lines.iter().rposition(|l| l.trim_start().starts_with(['\u{203a}', '\u{276f}'])).unwrap_or(lines.len());
    lines[end.saturating_sub(40)..end].join("\n")
}

/// Read the last turn's words, unless this turn was read already. False when
/// they could not be read, so a caller never takes "nothing asked" from that.
pub(crate) async fn read_turn(name: &str, session_id: &str, ended_at: f64) -> bool {
    let meta = sv::load_meta(name);
    if meta.get(M_READ_AT).and_then(Value::as_f64).is_some_and(|at| at >= ended_at) {
        return true;
    }
    let read_at = crate::config::now_f64();
    let (text, at) = if sv::provider_of(&sv::parse_env(name)) == "claude" {
        match transcript_for(name, session_id) {
            // No conversation at all: nothing was said.
            None => (String::new(), 0.0),
            Some(path) => {
                let records = tokio::task::spawn_blocking(move || sv::iter_jsonl_tail(&path, 2_000_000)).await;
                let Ok(records) = records else { return false };
                final_turn(&records).map(|t| (t.text, t.ts)).unwrap_or_default()
            }
        }
    } else {
        let text = above_the_prompt(&sv::plain_transcript(name).await);
        if text.trim().is_empty() {
            return false;
        }
        (text, ended_at)
    };
    let ask = asks(&text);
    let next = if ask.is_none() { promise_nudge::detect_promise(&text).map(|s| clip(&s, 200)) } else { None };
    tracing::info!(session = %name, asked = ask.is_some(), partway = next.is_some(), measured = true, n_considered = 1,
        verdict = "work_turn_read", "a Work terminal's last turn was read for what it leaves open");
    sv::update_meta(name, &[(M_ASK, json!(ask.unwrap_or_default())), (M_NEXT, json!(next.unwrap_or_default())),
        (M_AT, json!(at)), (M_READ_AT, json!(read_at))]);
    true
}

/// What the terminal leaves open now: `None` is done. `events` are its
/// lifecycle events; anything sent or run since that turn settles it.
/// `quiet`: its turn is over and nothing of its own runs, a land included.
pub(crate) fn open_item(meta: &Map<String, Value>, events: &[Value], quiet: bool, now: f64) -> Option<OpenItem> {
    let at = meta.get(M_AT).and_then(Value::as_f64).filter(|t| *t > 0.0)?;
    let moved_on = events.iter().any(|e| matches!(e["event"].as_str(), Some("UserPromptSubmit" | "PreToolUse"))
        && e["event_ts"].as_f64().is_some_and(|t| t > at));
    if moved_on {
        return None;
    }
    let item = |source, text: String| Some(OpenItem { source, text, since: at as i64 });
    let ask = sv::meta_str(meta, M_ASK);
    if !ask.is_empty() {
        return item("asked", ask);
    }
    let next = sv::meta_str(meta, M_NEXT);
    if !next.is_empty() && quiet && now - at >= PARTWAY_AFTER_S {
        return item("partway", next);
    }
    None
}

/// The session-list fields for one, the shape a worker blocked on a card has.
pub(crate) fn fields(item: &OpenItem) -> Map<String, Value> {
    let label = if item.source == "asked" { "Needs input" } else { "Stopped partway" };
    let mut f = Map::new();
    f.insert("status".into(), json!("waiting"));
    f.insert("waiting_reason".into(), json!("owner"));
    f.insert("waiting_label".into(), json!(label));
    f.insert("owner_block".into(), json!({"card": "", "ask": item.text, "since": item.since, "source": item.source}));
    f
}

/// Lay it over a session-list row whose turn is over.
pub(crate) fn lay(row: &mut Value, events: &[Value], meta: &Map<String, Value>, now: f64) {
    if row["running"] != true {
        return;
    }
    let background = row["status"] == "active" && row["activity"] == "background_shell";
    if row["status"] != "idle" && !background {
        return;
    }
    let quiet = !background && row["landing"].as_u64().unwrap_or(0) == 0
        && row["background_jobs"].as_array().is_none_or(Vec::is_empty)
        && row["steering"].as_array().is_none_or(Vec::is_empty);
    if let (Some(item), Some(o)) = (open_item(meta, events, quiet, now), row.as_object_mut()) {
        o.extend(fields(&item));
    }
}

/// A Work terminal's turn ended: read it, and show a question at once rather
/// than after the next fleet build.
pub(crate) async fn on_turn_end(state: &AppState, name: &str, session_id: &str) {
    let ended_at = crate::config::now_f64();
    // The hook fires as the final record is written.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    if !read_turn(name, session_id, ended_at).await {
        return;
    }
    let events = state.store.read().ok().map(|c| super::native_status::history(&c, name)).unwrap_or_default();
    let Some(item) = open_item(&sv::load_meta(name), &events, false, crate::config::now_f64()) else { return };
    super::sessions_legacy::overlay_session_fields(name, fields(&item));
    super::sessions_legacy::invalidate_sessions_runtime_cache();
    let id = name.to_string();
    let told = state.store.write_async(move |_| Ok(crate::db::WriteOutcome { applied: true, events: vec![crate::db::PendingEvent {
        entity_type: amux_core::revision::EntityType::Session, entity_id: id,
        mutation: amux_core::revision::MutationKind::Updated, payload: None,
    }] })).await;
    if let Err(error) = told {
        tracing::warn!(session = %name, %error, measured = false, n_considered = 1, verdict = "work_question_not_pushed",
            "a terminal's question was recorded but open pages were not told; they show it on their next refresh");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_or_a_need_is_an_ask_in_its_own_words() {
        assert_eq!(asks("The export is fixed.\n\nShould I land it, or wait for your test?").as_deref(), Some("Should I land it, or wait for your test?"));
        // file-type, 2026-12-25: asked mid-message, then a list and a closing line. Home read "Answered".
        let t = "I found two causes.\n\nTo go further I need two answers:\n1. Which workspace was it from? If so, it may be older.\n2. Did you use Migrate all?\n\n- Server: it is healthy.\n- Cleanup: I removed my copies.\n\nNothing of mine is still running, so there's nothing for you to monitor.";
        assert_eq!(asks(t).as_deref(), Some("To go further I need two answers: Which workspace was it from?"));
        assert_eq!(asks("Fixed.\n\n**Still waiting on you:**\n1. **Resume the cut-off workers.** There were 7.").as_deref(),
            Some("Still waiting on you: Resume the cut-off workers."));
        assert_eq!(asks("Fixed.\n\n## What I need from you\n1. Delete my two test workers.\n2. Send a message.").as_deref(),
            Some("What I need from you: Delete my two test workers."));
        assert!(asks("The build is ready. I can't deploy until you sign in to the console.").is_some());
        assert!(asks("Everything is staged.\n\nIt needs your approval before it goes out.").is_some());
    }

    #[test]
    fn a_finished_answer_is_not_an_ask() {
        for t in ["Both are closed. The fix is commit 612bf79c29.",
            "It is live.\n\nThere's nothing left for you to do.",
            "Done. I don't need anything from you.",
            "It also shows what a menu is waiting for before you answer it. Once it lands, I'll check it.",
            "I need to read your settings first, so that is in the notes.",
            "Landed. If you want, I can also add a test for the empty case.",
            "The dialog now says \"Which folder do you want?\" and saves the pick.",
            ""] {
            assert_eq!(asks(t), None, "{t}");
        }
    }

    fn meta(ask: &str, next: &str) -> Map<String, Value> {
        json!({"work_ask": ask, "work_next": next, "work_turn_at": 1000.0}).as_object().unwrap().clone()
    }

    #[test]
    fn a_question_stays_until_something_is_sent_and_a_restart_does_not_settle_it() {
        let m = meta("Land it?", "");
        let ev = |e: &str, t: f64| json!({"event": e, "event_ts": t});
        assert_eq!(open_item(&m, &[ev("Stop", 1001.0)], false, 1002.0).unwrap().source, "asked");
        assert!(open_item(&m, &[ev("SessionStart", 5000.0), ev("Stop", 1001.0)], true, 6000.0).is_some(), "reopened after a reboot");
        assert_eq!(open_item(&m, &[ev("UserPromptSubmit", 1500.0)], true, 1600.0), None, "answered");
    }

    #[test]
    fn a_promised_step_with_nothing_running_is_stopped_partway() {
        let m = meta("", "Next I'll rerun the server tests.");
        assert_eq!(open_item(&m, &[], false, 9000.0), None, "a job of its own is still running");
        assert_eq!(open_item(&m, &[], true, 1060.0), None, "it may still pick itself up");
        assert_eq!(open_item(&m, &[], true, 9000.0).unwrap().source, "partway");
        assert_eq!(open_item(&meta("", ""), &[], true, 9000.0), None, "nothing open: done");
    }

    #[test]
    fn a_row_waits_on_the_person_only_once_its_turn_is_over() {
        let m = meta("Land it?", "");
        let lay_on = |mut r: Value| { lay(&mut r, &[], &m, 2000.0); r };
        let r = lay_on(json!({"running": true, "status": "idle"}));
        assert_eq!((r["status"].as_str(), r["waiting_reason"].as_str(), r["owner_block"]["ask"].as_str()), (Some("waiting"), Some("owner"), Some("Land it?")));
        assert_eq!(lay_on(json!({"running": true, "status": "active", "activity": "background_shell"}))["status"], "waiting", "a job behind a question");
        for keep in [json!({"running": true, "status": "active", "activity": "tool"}), json!({"running": true, "status": "rate_limited"}), json!({"running": false, "status": "idle"})] {
            assert_eq!(lay_on(keep.clone()), keep);
        }
    }

    #[test]
    fn another_clis_input_box_is_not_part_of_its_answer() {
        assert_eq!(above_the_prompt("Shall I land it?\n\n\u{203a} Ask Codex to do anything\n  gpt-6 high"), "Shall I land it?\n");
    }
}
