//! WHAT A CHAT SAYS AFTER ITS TURN: replies that come once a background job ends.
//!
//! A model can start a command in the background, say "waiting on that query"
//! and end its turn. The CLI stays up, and when the job ends it runs the model
//! again and writes that answer to the same output, ending in another
//! `result`. amux recorded the first reply, stopped reading and deleted the
//! output file, so the answer was written and nobody saw it (owner,
//! 2026-12-25, a chat whose last words were "Waiting on that query to see
//! whether a claim event was ever recorded"; the answer came five minutes
//! later). Five of that day's logged chat turns ended this way.
//!
//! So a turn whose provider is still up hands its output to a follower here.
//! Each later `result` is recorded as a reply of its own (`follows` names the
//! turn) and published as `followup`; `background` says which turns are still
//! being waited on. The chat stays usable meanwhile. What is followed is kept
//! in the lane's meta (`chat_background`), so a restart picks it up, and each
//! reply has its own dedupe key, so reading the file again records nothing
//! twice.
//!
//! Verdicts: `chat_followup_recorded`, `chat_background_ended`.

use super::*;

const META: &str = "chat_background";
/// A job is looked at this often. Its answer is not being typed at anyone.
const LOOK: Duration = Duration::from_millis(250);

static LOCK: Mutex<()> = Mutex::new(());

fn list(name: &str) -> Vec<Value> {
    load_meta(name).get(META).and_then(Value::as_array).cloned().unwrap_or_default()
}

/// The turns whose provider is still working on something for this chat.
pub(super) fn waiting(name: &str) -> Vec<String> {
    list(name).iter().filter_map(|j| j["turn"].as_str().map(str::to_string)).collect()
}

fn publish_waiting(name: &str) {
    lane(name).publish(json!({"type": "background", "turns": waiting(name)}));
}

/// Keep reading a finished turn's output. `results` is how many of its
/// `result` lines the recorded reply already covers.
pub(super) fn follow(state: &AppState, name: &str, provider: &str, turn: &str, files: &TurnFiles, pgid: u32, results: u32) {
    let job = json!({"turn": turn, "provider": provider, "files": files.stem.to_string_lossy(), "pgid": pgid, "results": results});
    {
        let _g = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut jobs = list(name);
        jobs.retain(|j| j["turn"] != job["turn"]);
        jobs.push(job.clone());
        update_meta(name, &[(META, json!(jobs))]);
    }
    publish_waiting(name);
    spawn(state, name, job);
}

/// After a restart: follow again what the last process was following.
pub(super) fn resume(state: &AppState, name: &str) {
    for job in list(name) {
        spawn(state, name, job);
    }
}

fn spawn(state: &AppState, name: &str, job: Value) {
    let (st, n) = (state.clone(), name.to_string());
    tokio::spawn(async move {
        let turn = job["turn"].as_str().unwrap_or("").to_string();
        let files = TurnFiles::from_stem(job["files"].as_str().unwrap_or(""));
        let said = read_on(&st, &n, &job, &turn, &files).await;
        {
            let _g = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut jobs = list(&n);
            jobs.retain(|j| j["turn"] != job["turn"]);
            update_meta(&n, &[(META, json!(jobs))]);
        }
        files.remove();
        publish_waiting(&n);
        tracing::info!(session = %n, turn = %turn, followups = said, measured = true, n_considered = 1,
            verdict = "chat_background_ended", "a chat's background work ended; everything it said is in the chat");
    });
}

/// Read to the end of the provider's life, recording each later reply.
async fn read_on(state: &AppState, name: &str, job: &Value, turn: &str, files: &TurnFiles) -> u32 {
    let provider = job["provider"].as_str().unwrap_or("claude");
    let pgid = job["pgid"].as_u64().and_then(|p| u32::try_from(p).ok()).unwrap_or(0);
    let covered = job["results"].as_u64().unwrap_or(1);
    let Ok(file) = tokio::fs::File::open(files.path("out")).await else { return 0 };
    let mut reader = BufReader::new(file);
    let mut parser = Parser::new(provider);
    let mut asm = Assembly::new(turn);
    let (mut line, mut results, mut said, mut last_pass) = (String::new(), 0u64, 0u32, false);
    loop {
        match reader.read_line(&mut line).await {
            Ok(0) => {
                if last_pass {
                    return said;
                }
                // One more read after the end: it may have written as it left.
                last_pass = files.path("exit").exists() || !group_alive(pgid);
                if !last_pass {
                    tokio::time::sleep(LOOK).await;
                }
                continue;
            }
            Ok(_) if !line.ends_with('\n') => continue,
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(session = %name, turn = %turn, error = %e, measured = false, n_considered = 0,
                    verdict = "chat_background_unread", "a chat's background output could not be read");
                return said;
            }
        }
        parser.turn_ended = false;
        for ev in parser.line(line.trim_end_matches(['\n', '\r'])) {
            asm.apply(&ev);
        }
        line.clear();
        if !parser.turn_ended {
            continue;
        }
        results += 1;
        let done = std::mem::replace(&mut asm, Assembly::new(turn));
        if results > covered && (!done.text.trim().is_empty() || done.error.is_some()) {
            said += 1;
            record(state, name, provider, turn, results, &parser, done).await;
        }
    }
}

async fn record(state: &AppState, name: &str, provider: &str, turn: &str, n: u64, parser: &Parser, a: Assembly) {
    let tools: Vec<&str> = a.tools.iter().map(|t| t.name.as_str()).collect();
    let mut usage = json!(a.usage);
    if let Some(u) = usage.as_object_mut() {
        // The CLI's total for the whole process, which the first reply shows.
        u.remove("cost_usd");
    }
    let msg = json!({
        "role": "assistant", "text": a.text.trim(), "turn_id": format!("{turn}+{n}"), "follows": turn,
        "provider": provider, "model": parser.model, "tools": tools, "tool_calls": a.tools,
        "thinking": a.thinking, "thinking_truncated": a.thinking_truncated, "usage": usage,
        "error": a.error, "conversation_id": parser.conversation_id,
    });
    emit_event(state, name, CHAT_EVENT, Some(msg.clone()), Some(format!("chat:{turn}:assistant:{n}")), SOURCE).await;
    // The conversation moved on: a provider booted before this has not read it.
    let turns = meta_i64(&load_meta(name), "chat_turns");
    update_meta(name, &[("chat_turns", json!(turns + 1))]);
    lane(name).publish(json!({"type": "followup", "message": msg}));
    if let Some(id) = thread_id(name) {
        super::super::chat_threads::turn_finished(id, &msg, a.error.as_deref());
    }
    tracing::info!(session = %name, turn = %turn, n, chars = a.text.len(), measured = true, n_considered = 1,
        verdict = "chat_followup_recorded", "a chat said more after its turn, once a background job ended");
}
