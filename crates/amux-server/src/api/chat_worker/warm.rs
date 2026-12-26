//! PREWARM: the provider for a chat's next turn, booted while the owner types.
//!
//! A chat turn is one `claude -p` process. Measured 2026-12-25 on the owner's
//! Mac: 4.0 to 6.3 s from spawn to the first word, of which the model took 1.1
//! to 1.3 s; a process that had already booted answered in 1.8 to 2.2 s. So the
//! composer's first keystroke (`POST /api/sessions/{lane}/chat/warm`) starts
//! the same command the turn would run, with its stdin on a FIFO, and the turn
//! hands it the message.
//!
//! It is the same turn: same argv (plus `--input-format stream-json`), prelude,
//! vault, folder and conversation. [`signature`] covers all of them and is
//! compared again when the message arrives; any difference drops the warm
//! process and the turn starts cold, as before. A process nobody used is ended
//! after [`TTL`], and the newest [`max_warm`] lanes keep one, so an idle page
//! costs nothing. `AMUX_CHAT_WARM_MAX=0` turns this off.
//!
//! The process waits on a pipe this server holds, so a server that restarts or
//! dies ends it: it reads end-of-file and exits having said nothing.
//!
//! Verdicts: `chat_warm_ready`, `chat_warm_used`, `chat_warm_dropped` (with the
//! reason), `chat_warm_failed`. Each finished turn records `timing.warm`.

use super::*;
use std::hash::{Hash, Hasher};
use std::io::Write;

/// How long a booted provider waits for a message after the last keystroke.
const TTL: Duration = Duration::from_secs(120);
/// The provider must take the message this fast, or the turn starts cold.
const FEED_TIMEOUT: Duration = Duration::from_secs(5);

/// How many lanes may hold a booted provider at once (each is a whole CLI).
fn max_warm() -> usize {
    crate::environment::process("AMUX_CHAT_WARM_MAX").and_then(|v| v.trim().parse().ok()).unwrap_or(2)
}

pub(super) struct Warm {
    signature: u64,
    conv: String,
    files: TurnFiles,
    pgid: u32,
    stdin: std::fs::File,
    touched: std::time::Instant,
}

impl Warm {
    fn usable(&self) -> bool {
        !self.files.path("exit").exists() && group_alive(self.pgid)
    }
    /// End a process that was never given a message.
    fn end(self) {
        signal_turn(self.pgid);
        self.files.remove();
    }
}

/// Everything that decides what a turn runs. The conversation id is left out
/// of a FRESH turn's (each mints its own), and the files its flags and prelude
/// name are read here because the process read them when it booted.
fn signature(name: &str, spec: &TurnSpec) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (&spec.provider, &spec.work_dir, spec.fresh, &spec.prelude, &spec.vault_env).hash(&mut h);
    for a in &spec.args {
        let word = if spec.fresh && *a == spec.conv { "fresh" } else { a.as_str() };
        word.hash(&mut h);
    }
    let owner = lane_owner(name);
    for f in super::super::session_verbs::scope_env_layers(&home(), owner) {
        std::fs::read(&f).ok().hash(&mut h);
    }
    std::fs::read(super::super::session_verbs::worker_rules_file(owner)).ok().hash(&mut h);
    // A turn that ran since moved the conversation on under the same id.
    meta_i64(&load_meta(name), "chat_turns").hash(&mut h);
    h.finish()
}

fn slot(lane: &Lane) -> std::sync::MutexGuard<'_, Option<Warm>> {
    lane.warm.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// End this lane's unused process, if it has one.
pub(super) fn drop_warm(name: &str, reason: &str) {
    let Some(w) = slot(&lane(name)).take() else { return };
    tracing::info!(session = %name, pgid = w.pgid, reason, measured = true, n_considered = 1,
        verdict = "chat_warm_dropped", "a provider booted for a chat's next turn was not used");
    w.end();
}

/// The message in the shape `--input-format stream-json` reads.
fn message_line(text: &str) -> String {
    format!("{}\n", json!({"type": "user", "message": {"role": "user", "content": text}}))
}

/// Hand the turn to the booted provider. None: there is none that matches, and
/// the caller starts one as it always did.
pub(super) async fn take(name: &str, spec: &TurnSpec, text: &str) -> Option<(TurnFiles, u32, String)> {
    let w = slot(&lane(name)).take()?;
    let age_ms = w.touched.elapsed().as_millis() as u64;
    let why = if !w.usable() {
        "exited"
    } else if w.signature != signature(name, spec) {
        "settings_changed"
    } else {
        ""
    };
    if !why.is_empty() {
        tracing::info!(session = %name, pgid = w.pgid, reason = why, measured = true, n_considered = 1,
            verdict = "chat_warm_dropped", "a provider booted for a chat's next turn does not match it");
        w.end();
        return None;
    }
    let Warm { conv, files, pgid, mut stdin, .. } = w;
    // Named BEFORE the message is handed over, as a cold turn's files are. The
    // output keeps its boot name until the message is in, so a restart between
    // the two finds no `out` file and sends the message again (see `recover`).
    update_meta(name, &[("chat_inflight_files", json!(files.stem.to_string_lossy()))]);
    let line = message_line(text);
    let fed = tokio::time::timeout(FEED_TIMEOUT, tokio::task::spawn_blocking(move || stdin.write_all(line.as_bytes()))).await;
    let handed = matches!(fed, Ok(Ok(Ok(())))) && std::fs::rename(files.path("wout"), files.path("out")).is_ok();
    if !handed {
        tracing::warn!(session = %name, pgid, measured = true, n_considered = 1, verdict = "chat_warm_failed",
            "a booted provider did not take the message; the turn starts one of its own");
        signal_turn(pgid);
        files.remove();
        return None;
    }
    tracing::info!(session = %name, pgid, age_ms, measured = true, n_considered = 1, verdict = "chat_warm_used",
        "a chat turn runs on the provider booted while its message was typed");
    Some((files, pgid, conv))
}

/// Boot the provider for this lane's next turn, or keep the one it has.
/// Answers at once with what it found; the boot goes on behind it.
pub(crate) fn ask(state: &AppState, name: &str) -> &'static str {
    if max_warm() == 0 {
        return "off";
    }
    if provider_of(name) != "claude" {
        return "unsupported";
    }
    let l = lane(name);
    if l.busy.load(Ordering::SeqCst) || l.terminal.load(Ordering::SeqCst) {
        return "busy";
    }
    if let Some(w) = slot(&l).as_mut() {
        if w.usable() {
            w.touched = std::time::Instant::now();
            return "ready";
        }
    }
    if l.warming.swap(true, Ordering::SeqCst) {
        return "starting";
    }
    let (st, n) = (state.clone(), name.to_string());
    tokio::spawn(async move {
        boot(&st, &n).await;
        lane(&n).warming.store(false, Ordering::SeqCst);
    });
    "starting"
}

async fn boot(state: &AppState, name: &str) {
    sweep_once();
    drop_warm(name, "exited");
    // The slow half of a worker's Chat context, read now so the turn has it.
    if let Some(worker) = companion_parent(name) {
        super::git_facts::refresh(parse_env(worker).get_or("CC_DIR", ""));
    }
    if super::super::customer_isolation::unsealed_refusal(name, "a chat").is_some() {
        return;
    }
    let t0 = std::time::Instant::now();
    let spec = turn_spec(state, name, "claude", false).await;
    let mut args = spec.args.clone();
    args.extend(["--input-format".to_string(), "stream-json".to_string()]);
    let files = TurnFiles::new(&format!("warm-{}", ulid::Ulid::new()), 0);
    let started = match spawn_detached(&files, &spec.prelude, "claude", &args, &spec.work_dir, Feed::Fifo, &spec.vault_env).await {
        Ok(pgid) => open_fifo(&files.path("in")).await.map(|f| (pgid, f)).ok_or_else(|| {
            signal_turn(pgid);
            "its input was never opened".to_string()
        }),
        Err(why) => Err(why),
    };
    let (pgid, stdin) = match started {
        Ok(v) => v,
        Err(why) => {
            files.remove();
            tracing::warn!(session = %name, error = %why, measured = true, n_considered = 1, verdict = "chat_warm_failed",
                "a provider could not be booted ahead of a chat turn; the turn starts one itself");
            return;
        }
    };
    let warm = Warm { signature: signature(name, &spec), conv: spec.conv.clone(), files, pgid, stdin, touched: std::time::Instant::now() };
    let l = lane(name);
    // The message was sent before the boot got this far: its turn runs its own.
    if l.busy.load(Ordering::SeqCst) || l.terminal.load(Ordering::SeqCst) {
        warm.end();
        return;
    }
    *slot(&l) = Some(warm);
    tracing::info!(session = %name, pgid, fresh = spec.fresh, setup_ms = t0.elapsed().as_millis() as u64,
        measured = true, n_considered = 1, verdict = "chat_warm_ready", "a provider is booting for a chat's next turn");
    trim(name);
    let n = name.to_string();
    tokio::spawn(async move {
        loop {
            let left = match slot(&lane(&n)).as_ref() {
                Some(w) if w.pgid == pgid => TTL.saturating_sub(w.touched.elapsed()),
                _ => return,
            };
            if left.is_zero() {
                break;
            }
            tokio::time::sleep(left).await;
        }
        drop_warm(&n, "idle");
        if let Some(id) = thread_id(&n) {
            super::super::chat_threads::drop_draft(id);
        }
    });
}

/// Keep the newest `max_warm` lanes' processes.
fn trim(keep: &str) {
    let lanes: Vec<(String, Arc<Lane>)> = LANES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let mut held: Vec<(std::time::Instant, String)> =
        lanes.iter().filter_map(|(n, l)| slot(l).as_ref().map(|w| (w.touched, n.clone()))).collect();
    held.sort_by_key(|x| std::cmp::Reverse(x.0));
    for (_, n) in held.into_iter().filter(|(_, n)| n != keep).skip(max_warm().saturating_sub(1)) {
        drop_warm(&n, "another_chat");
    }
}

/// The write end of the turn's stdin. Opening it waits for the reader, so it
/// is asked for without blocking until the shell has opened its end.
async fn open_fifo(path: &std::path::Path) -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    for _ in 0..500 {
        if let Ok(f) = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(path) {
            // Blocking again: a long message is written whole.
            // SAFETY: fcntl on a descriptor this function owns.
            unsafe {
                let flags = libc::fcntl(f.as_raw_fd(), libc::F_GETFL);
                libc::fcntl(f.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
            }
            return Some(f);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    None
}

/// Files of processes an earlier server process booted and never used: they
/// exited with it. One that became a turn is named by a lane's meta and is
/// under an hour old while it runs, so only old ones go.
fn sweep_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let old = |e: &std::fs::DirEntry| {
            e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|a| a > Duration::from_secs(6 * 3600))
        };
        for e in std::fs::read_dir(turns_dir()).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().starts_with("warm-") && old(&e) {
                if let Err(error) = std::fs::remove_file(e.path()) {
                    tracing::warn!(path = %e.path().display(), %error, measured = true, n_considered = 1,
                        verdict = "chat_warm_sweep_failed", "a file left by an unused booted provider could not be removed");
                }
            }
        }
    });
}

/// `POST /api/sessions/{name}/chat/warm`: the owner is typing to this chat.
/// Only a person's page asks; a lane cannot spend the owner's machine on it.
pub(crate) async fn warm_route(State(state): State<AppState>, AxumPath(name): AxumPath<String>, headers: axum::http::HeaderMap) -> Response {
    if !lane_exists(&name) {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "unknown worker"}))).into_response();
    }
    if let Some(refusal) = super::super::chat_threads::refuse_lane(&name, &headers, true) {
        return refusal;
    }
    let caller = headers.get("x-amux-session").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !caller.is_empty() && !caller_is_person(&headers, caller) {
        return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": "only a person typing to this chat may warm it", "code": "chat_warm_owner_only"}))).into_response();
    }
    if super::super::worker_exec::worker_type_of(&name).as_str() != WorkerTypeId::CHAT && !is_side_lane(&name) {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": format!("{name} is not a chat")}))).into_response();
    }
    Json(json!({"ok": true, "warm": ask(&state, &name)})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_is_one_json_line_whatever_it_holds() {
        let line = message_line("a \"quote\"\nand a second line");
        assert_eq!(line.matches('\n').count(), 1, "a newline in the message is escaped: {line}");
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["message"]["content"], "a \"quote\"\nand a second line");
    }
}
