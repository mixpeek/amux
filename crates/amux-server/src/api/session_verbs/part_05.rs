use super::*;

/// Size cap for a single session log before it rolls to `<name>.log.1`.
/// `AMUX_LOG_MAX_MB=0` disables rotation. Default 32MB: the incident's own
/// specimen was an 11MB file with no rotation at all, and two generations at
/// 32MB is a bounded 64MB per session.
pub(super) fn log_rotate_bytes() -> u64 {
    crate::environment::process("AMUX_LOG_MAX_MB")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(32)
        * 1024
        * 1024
}

/// `AMUX_LOG_RAW=1` keeps the verbatim byte stream (colour, cursor escapes)
/// instead of readable text. Worker output is never content-redacted.
pub(super) fn log_raw_capture() -> bool {
    matches!(
        crate::environment::process("AMUX_LOG_RAW").unwrap_or_default().trim(),
        "1" | "true" | "yes"
    )
}

/// How long the pane must be QUIET before an unterminated trailing fragment
/// is written out. Deliberately a quiet-detector rather than a periodic
/// timer: a periodic flush cuts live spinner frames in half mid-word.
pub(super) fn log_flush_ms() -> u64 {
    crate::environment::process("AMUX_LOG_FLUSH_MS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v >= 100)
        .unwrap_or(2000)
}

// One total shell-startup budget, not a fresh allowance for every setup line.
// Measured healthy Bash rc + explicit profile took 26.4s on the test host.
// Profiles remain supported; entry is progress, never setup completion.
pub(super) const SHELL_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// Shell line that brings `keys`, and nothing else, from a tmux session's
/// environment into this shell. Names only: no value is ever typed.
///
/// One tmux call however many keys there are. It was one call per key, and on
/// 2026-12-21 each took over 2 s on a stalled Mac (tmux there is a wrapper
/// script): all 12 workers with 12 or more keys ran out of SHELL_STARTUP_TIMEOUT
/// here on every start, while every worker with 8 or fewer started. The inner
/// eval runs in the `$(...)` subshell, so the session's other variables do not
/// reach this shell; `declare -p` prints the wanted ones, quoted by the shell.
pub(super) fn session_env_import(target: &str, keys: &[String]) -> String {
    if keys.is_empty() {
        return String::new();
    }
    format!(
        "eval \"$(eval \"$(tmux show-environment -s -t {})\"; declare -p {} 2>/dev/null)\"",
        sh_quote(target),
        keys.join(" ")
    )
}

/// A prompt in scrollback is not completion evidence. Source a short private
/// file instead of filling the canonical PTY input buffer while profiles run.
/// The receipt belongs to this exact submission, never to an earlier prompt.
pub(super) async fn shell_command_with<F, Fut>(
    session: &str,
    line: &str,
    launch: bool,
    timeout: Duration,
    submit: F,
) -> Result<(), String>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let started = tokio::time::Instant::now();
    let deadline = started + timeout;
    if timeout.is_zero() {
        return Err("shell startup budget exhausted before submission".into());
    }
    let dir = tempfile::Builder::new()
        .prefix("amux-shell-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let script = dir.path().join("command");
    let receipt = dir.path().join("receipt");
    let entry = dir.path().join("entered");
    let directory = sh_quote(&dir.path().to_string_lossy());
    let receipt_path = sh_quote(&receipt.to_string_lossy());
    // Completion receives the preceding status as an argument, before its
    // existence check can overwrite it. If the waiter has expired/cancelled,
    // do not recreate a receipt or complain about its disposed directory.
    let ack = format!("if [ -d {directory} ]; then printf '%s' \"$1\" > {receipt_path}; fi");
    let entered = format!(
        "[ -d {directory} ] || return 125\nprintf 1 > {}\n",
        sh_quote(&entry.to_string_lossy())
    );
    let body = if launch {
        format!("{entered}[ -d {directory} ] || return 125\nprintf 0 > {receipt_path}\n{line}\n")
    } else {
        format!("{entered}_amux_setup_receipt() {{ {ack}; }}\n{line}\n_amux_setup_receipt \"$?\"\nunset -f _amux_setup_receipt\n")
    };
    std::fs::write(&script, body).map_err(|e| e.to_string())?;
    if !submit(format!(". {}", sh_quote(&script.to_string_lossy()))).await {
        return Err("tmux did not accept shell command submission".into());
    }
    let mut entered = false;
    loop {
        if !entered && entry.exists() {
            entered = true;
            tracing::info!(
                session,
                measured = true,
                n_considered = 1,
                launch,
                elapsed_ms = started.elapsed().as_millis() as u64,
                verdict = "shell_command_entered",
                "shell accepted startup script; completion still required"
            );
        }
        if let Ok(status) = std::fs::read_to_string(&receipt) {
            if status == "0" && tokio::time::Instant::now() < deadline {
                return Ok(());
            }
            if !status.is_empty() && status != "0" {
                return Err(format!("shell setup exited {status}"));
            }
        }
        if launch_superseded(session) {
            tracing::info!(session, measured = true, n_considered = 1, launch,
                elapsed_ms = started.elapsed().as_millis() as u64,
                verdict = "shell_wait_cancelled_worker_deleted",
                "the worker was deleted during its launch; its shell wait stops here");
            return Err(LAUNCH_SUPERSEDED.into());
        }
        if tokio::time::Instant::now() >= deadline {
            let stage = if entered {
                "setup_running"
            } else {
                "awaiting_entry"
            };
            return Err(format!("shell command receipt timed out: {stage}, elapsed_ms={}; provider launch not confirmed",started.elapsed().as_millis()));
        }
        sleep_ms(50).await;
    }
}

pub(super) async fn startup_shell_command(
    name: &str,
    line: &str,
    launch: bool,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    let started = tokio::time::Instant::now();
    let result = shell_command_with(
        name,
        line,
        launch,
        deadline.saturating_duration_since(started),
        |line| async move {
            // On a loaded box tmux can miss one send (it timed out or the new
            // pane was not ready), and a single miss left sidecars and workers
            // stopped with "tmux did not accept shell command submission"
            // (2026-12-16, load ~45). Up to three sends, inside the deadline.
            let target = pt(name);
            for attempt in 1..=3u32 {
                if matches!(tmux(&shell_line_args(&target, &line)).await, Some(o) if o.status.success()) {
                    if attempt > 1 {
                        tracing::warn!(session = name, attempt, measured = true, n_considered = 1,
                            verdict = "shell_submission_retried", "tmux took the start command on a retry");
                    }
                    return true;
                }
                if attempt == 3 || tokio::time::Instant::now() + Duration::from_secs(2) >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(800 * attempt as u64)).await;
            }
            false
        },
    )
    .await;
    tracing::info!(
        session = name,
        measured = true,
        n_considered = 1,
        launch,
        elapsed_ms = started.elapsed().as_millis() as u64,
        ok = result.is_ok(),
        verdict = "shell_command_settled",
        "bounded startup submission settled"
    );
    result
}

/// Create the terminal with everything it needs in ONE tmux call, and wait only for
/// the script to say it reached the CLI: a file, so a busy tmux is not asked.
#[allow(clippy::too_many_arguments)]
pub(super) async fn launch_in_one_step(
    name: &str, mut args: Vec<String>, secrets_before: &[(String, String)], setup: &str,
    secrets_after: &[(String, String)], drop_api_key: bool, launch: &str, fresh: Option<&str>,
) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::io::Write as _;
    let dir = tempfile::Builder::new().prefix("amux-start-").tempdir().map_err(|e| e.to_string())?;
    let (script, receipt) = (dir.path().join("start"), dir.path().join("reached"));
    let shell = user_shell();
    let body = one_step_script(&OneStep { script: &script, receipt: &receipt, secrets_before, setup, secrets_after, drop_api_key, launch, fresh, shell: &shell, sealed: super::super::customer_isolation::sealed(&home(), name) });
    std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&script)
        .and_then(|mut f| f.write_all(body.as_bytes())).map_err(|e| format!("could not write the start script: {e}"))?;
    if let Err(error) = std::fs::create_dir_all(logs_dir()) {
        tracing::warn!(session = %name, %error, verdict = "start_log_dir_failed", "this terminal's output will not be logged");
    }
    let (st, pt, log) = (st(name), pt(name), log_pipe_for(&tmux_name(name), &log_path(name)));
    // `-i`: the owner's shell rc runs, as it does in a terminal he opens himself.
    args.extend([shell, "-i".into(), script.to_string_lossy().into_owned()]);
    args.extend([";".to_string(), "pipe-pane".into(), "-t".into(), pt, log]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let waited = std::time::Instant::now();
    let made = run_cmd("tmux", &refs, ONE_STEP_LIMIT).await;
    loop {
        // The script speaks for itself even when the tmux client was slow to return.
        if receipt.exists() {
            return Ok(());
        }
        if let Some(o) = made.as_ref().filter(|o| !o.status.success()) {
            return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
        }
        if waited.elapsed() >= ONE_STEP_LIMIT {
            // Leave nothing half-made for the next try to trip over.
            if tmux(&["kill-session", "-t", &st]).await.is_none() {
                tracing::warn!(session = %name, verdict = "start_cleanup_unanswered", "tmux did not answer the cleanup of an unconfirmed start");
            }
            return Err(if made.is_none() { TMUX_TIMED_OUT.into() } else { format!("{ONE_STEP_UNCONFIRMED} within {} s", ONE_STEP_LIMIT.as_secs()) });
        }
        sleep_ms(15).await;
    }
}

pub(super) const TMUX_UNANSWERED_START: &str = "tmux did not answer; worker left as it is, try again shortly";

pub(super) fn shell_start_failed(name: &str, error: &str) -> (bool, String) {
    if launch_superseded(name) {
        // The name may already belong to a new worker; finish_start logs it.
        return (false, error.into());
    }
    update_meta(
        name,
        &[
            ("start_error", json!(error)),
            ("boot_fresh_launch", json!(false)),
        ],
    );
    tracing::warn!(session=name,measured=true,n_considered=1,verdict="shell_start_failed",%error,
        "worker startup unconfirmed; no started event or subsequent shell submission");
    (false, error.into())
}

/// The first line after the pane's last typed command that names why the
/// provider died (a missing binary, a crash), cut to 200 chars. Only output
/// of the last command counts, so an older attempt's error is never quoted.
/// None when nothing there looks like an error; the caller keeps its generic
/// sentence.
pub(super) fn launch_error_excerpt(clean_tail: &str) -> Option<String> {
    let typed = cached_re!(r"^\S+[$%]\s+\S");
    let error = cached_re!(r"(?i)\b(error|enoent|eacces|command not found|no such file or directory|permission denied|panicked|segmentation fault|killed)\b");
    let lines: Vec<&str> = clean_tail.lines().collect();
    let start = lines.iter().rposition(|l| typed.is_match(l)).map_or(0, |i| i + 1);
    lines[start..]
        .iter()
        .map(|l| l.trim())
        .find(|l| error.is_match(l))
        .map(|l| l.chars().take(200).collect())
}

pub(super) fn provider_start_confirmed(ui_visible: bool, live_child: Option<bool>) -> bool {
    // A healthy slow provider need not have painted a recognizable UI yet.
    // Conversely a stale UI frame cannot make a positively stopped pane live.
    live_child == Some(true) || (ui_visible && live_child.is_none())
}

pub(super) async fn type_line(name: &str, line: &str) {
    // AMUX-4203: separate clients could lose Enter under load and concatenate
    // shell setup with the next command. Keep both operations in one queue.
    let pt = pt(name);
    let args = shell_line_args(&pt, line);
    if !matches!(tmux(&args).await, Some(o) if o.status.success()) {
        tracing::warn!(session = %name, line_bytes = line.len(), verdict = "shell_line_submission_failed",
            "worker shell setup line was not confirmed by tmux; command text omitted to protect credentials");
    }
}

pub(super) fn shell_line_args<'a>(pt: &'a str, line: &'a str) -> [&'a str; 10] {
    [
        "send-keys",
        "-t",
        pt,
        "-l",
        line,
        ";",
        "send-keys",
        "-t",
        pt,
        "Enter",
    ]
}

pub(super) fn build_claude_cmd(
    cfg: &EnvFile,
    flags: &str,
    default_flags: &str,
    session_flag: &str,
    extra_flags: &str,
) -> String {
    let custom = crate::environment::process("AMUX_CLAUDE_CMD")
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut cmd = if custom.is_empty() {
        "claude".to_string()
    } else {
        custom
    };
    // Session flags override defaults — see dedupe_default_flags for the
    // 2026-08-09 duplicate --model incident this prevents.
    let default_flags = dedupe_default_flags(default_flags, &[flags, session_flag, extra_flags]);
    if !default_flags.is_empty() {
        cmd = format!("{cmd} {}", shell_quote_flags(&default_flags));
    }
    if !flags.is_empty() {
        cmd = format!("{cmd} {}", shell_quote_flags(flags));
    }
    if !session_flag.is_empty() {
        cmd = format!("{cmd} {session_flag}");
    }
    if !extra_flags.is_empty() {
        cmd = format!("{cmd} {}", shell_quote_flags(extra_flags));
    }
    // ISOLATED (AMUX-3232): a raw agent gets no MCP servers injected. The
    // whole harness is stripped, and `--mcp-config` is part of it. Guarded on
    // the worker's own env, the same map CC_MCP itself lives in.
    if !env_flag_on(cfg.get("CC_ISOLATED")) {
        let mcp_val = cfg.get_or("CC_MCP", "").trim().to_lowercase();
        if !matches!(mcp_val.as_str(), "off" | "none" | "0") {
            if let Some(reg) = mcp_registry_path() {
                cmd = format!("{cmd} --mcp-config {}", sh_quote(&reg.to_string_lossy()));
            }
        }
        if mcp_val == "chrome" {
            let chrome = home().join("mcp-chrome.json");
            if chrome.exists() {
                cmd = format!("{cmd} --mcp-config {}", sh_quote(&chrome.to_string_lossy()));
            }
        }
    }
    if !cmd.contains("--model") {
        cmd = format!("{cmd} --model sonnet");
    }
    cmd
}

/// Durable "a start is running" marker in the worker's meta.
///
/// WHY (2026-09-24, testing the create modal's "Use worktree" on mixpeek). A
/// deploy replaces the server with exec(): no destructor runs, the in-flight
/// `git worktree add` loses its stderr pipe and dies, git's own cleanup deletes
/// the half-written checkout, and nothing ever retried the start. Twice in one
/// hour a worktree worker was left stopped with no error after the builder
/// adopted a commit mid-checkout. Every normal return drops this guard and
/// clears the marker; exec() skips the drop, so the marker survives exactly
/// the case that needs it.
pub(super) struct StartInProgress(pub(super) String);

impl StartInProgress {
    pub(super) const KEY: &'static str = "start_in_progress_since";
    pub(super) fn begin(name: &str) -> Self {
        update_meta(name, &[(Self::KEY, json!(now_i64()))]);
        Self(name.to_string())
    }
}

impl Drop for StartInProgress {
    fn drop(&mut self) {
        update_meta(
            &self.0,
            &[(Self::KEY, Value::Null), ("start_resume_attempts", json!(0))],
        );
    }
}

/// Whether a start recorded in `meta` was cut off and should be run again:
/// begun within the last hour and resumed fewer than three times (so a start
/// that kills its own server cannot loop).
pub(crate) fn interrupted_start_due(meta: &Map<String, Value>, now: i64) -> bool {
    let since = meta_i64(meta, StartInProgress::KEY);
    since > 0 && now - since < 3600 && meta_i64(meta, "start_resume_attempts") < 3
        && meta_i64(meta, RECYCLE_IN_PROGRESS_KEY) <= 0
}

pub(crate) const RECYCLE_IN_PROGRESS_KEY: &str = "recycle_in_progress_since";

/// Stop, kill and start on a fresh conversation, then clear the marker.
pub(super) async fn run_recycle(state: &AppState, n: &str) {
    let _ = stop_session(state, n).await;
    kill_tmux_session(n).await;
    // skip_conv_id=true AND the meta already cleared: belt and braces,
    // because either one alone still leaves a path that could resume.
    let (ok, msg) = start_session_as("recycle", state, n, "", true).await;
    update_meta(n, &[(RECYCLE_IN_PROGRESS_KEY, Value::Null), ("recycle_resume_attempts", Value::Null)]);
    if !ok {
        tracing::warn!(session = %n, reason = %chars_truncate(&msg, 200),
            "conversation_recycle_failed: worker stopped but did not come back");
    }
}

/// Whether a recycle recorded in `meta` was cut off and should be run again:
/// begun within the last hour and resumed fewer than three times.
pub(crate) fn interrupted_recycle_due(meta: &Map<String, Value>, now: i64) -> bool {
    let since = meta_i64(meta, RECYCLE_IN_PROGRESS_KEY);
    since > 0 && now - since < 3600 && meta_i64(meta, "recycle_resume_attempts") < 3
}

/// Boot-time pass: finish every conversation recycle the previous process
/// started and did not complete. Returns how many were resumed.
pub(crate) async fn resume_interrupted_recycles(state: &AppState) -> usize {
    let now = now_i64();
    let mut resumed = 0;
    for name in all_lane_names() {
        let meta = load_meta(&name);
        if meta_i64(&meta, RECYCLE_IN_PROGRESS_KEY) == 0 {
            continue;
        }
        if !interrupted_recycle_due(&meta, now) {
            // A retry bound holds the operation; it does not cancel the
            // owner's fresh-conversation intent or permit input to the old
            // provider. A new explicit recycle resets its own retry count.
            tracing::warn!(session = %name,
                attempts = meta_i64(&meta, "recycle_resume_attempts"),
                age_s = now.saturating_sub(meta_i64(&meta, RECYCLE_IN_PROGRESS_KEY)),
                measured = true, n_considered = 1, verdict = "interrupted_recycle_held",
                "automatic recycle recovery reached its bound; input remains durable until an owner retry");
            continue;
        }
        let attempts = meta_i64(&meta, "recycle_resume_attempts") + 1;
        update_meta(&name, &[("recycle_resume_attempts", json!(attempts))]);
        tracing::warn!(session = %name, attempts, measured = true, n_considered = 1,
            verdict = "interrupted_recycle_resumed",
            "a conversation recycle was cut off by a server restart; finishing it");
        resumed += 1;
        let st = state.clone();
        crate::db::interactions::spawn(async move {
            let _restart_notice = ConversationRestart::begin(&name);
            let _send_guard = lane_send_lock(&name).lock_owned().await;
            run_recycle(&st, &name).await;
        });
    }
    resumed
}

/// Boot-time pass: re-run every start the previous process did not finish.
/// Returns how many were resumed. Logs one WARN per resume so a sweep sees
/// how often deploys cut starts off.
pub(crate) async fn resume_interrupted_starts(state: &AppState) -> usize {
    let now = now_i64();
    let mut resumed = 0;
    for name in all_lane_names() {
        let meta = load_meta(&name);
        if meta_i64(&meta, StartInProgress::KEY) == 0 {
            continue;
        }
        if !interrupted_start_due(&meta, now) || is_running(&name).await {
            update_meta(&name, &[(StartInProgress::KEY, Value::Null)]);
            continue;
        }
        let attempts = meta_i64(&meta, "start_resume_attempts") + 1;
        update_meta(&name, &[("start_resume_attempts", json!(attempts))]);
        tracing::warn!(session = %name, attempts, measured = true, n_considered = 1,
            verdict = "interrupted_start_resumed",
            "a start was cut off by a server restart; running it again");
        resumed += 1;
        let st = state.clone();
        crate::db::interactions::spawn(async move {
            let (ok, msg) = start_session_as("boot-resume", &st, &name, "", false).await;
            if !ok {
                tracing::warn!(session = %name, reason = %chars_truncate(&msg, 200),
                    verdict = "interrupted_start_resume_failed", "resumed start did not launch");
            }
        });
    }
    resumed
}

/// Per-session choreography lock — Python parity (`_get_session_lock`,
/// py:24231 wraps the whole start choreography).
///
/// Why (2026-08-09 amux incident): the rust origin had NO lock, so a model
/// swap's restart choreography (stop → relaunch) interleaved with a second
/// Start pressed from the dashboard, and two choreographies typed into the
/// SAME pane concurrently — the session log shows repeated respawned shells,
/// relaunches and instant exits over an 80-second window, which the owner
/// experienced as "the fresh claude exited immediately". Each start/stop now
/// owns the pane exclusively; a queued second start finds claude running and
/// returns "already running" instead of typing over a healthy boot.
pub(crate) fn session_op_lock(name: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::Mutex<
        Option<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::Mutex::new(None);
    let mut g = LOCKS.lock().unwrap();
    g.get_or_insert_with(std::collections::HashMap::new)
        .entry(name.to_string())
        .or_default()
        .clone()
}

/// Seed per-directory folder-trust so a freshly-spawned claude in `work_dir`
/// does not stop at the first-run "Do you trust the files in this folder?"
/// dialog (AC-346). Claude persists trust as
/// `projects[<dir>].hasTrustDialogAccepted=true` in `~/.claude.json`; there is
/// NO global flag (amux-cloud confirmed the config surface — trust is
/// per-project only), so a static Dockerfile cannot cover future verticals'
/// dirs. It must be seeded at launch, when CC_DIR is known.
///
/// STRICTLY FAIL-OPEN. This runs on the path that spawns EVERY worker, so a
/// missing / locked / malformed `~/.claude.json` must NEVER block a launch: every
/// error returns quietly and the worst case is the status quo (the gate is not
/// bypassed), never a wedged launch. Merge-preserving — the whole document is
/// read, folder trust and the diff-sidebar preference are set, so `oauthAccount`,
/// other projects, and the theme are untouched. A present-but-unparseable file
/// is left ALONE rather than risk clobbering real state. No-op locally where the
/// dir is already trusted and the diff sidebar is off, so this is a single-codebase
/// no-op there, not an env branch.
pub(super) fn seed_dir_trust(work_dir: &str) {
    if work_dir.is_empty() {
        return;
    }
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let path = std::path::Path::new(&home).join(".claude.json");
    let doc: Value = match std::fs::read_to_string(&path) {
        Ok(s) => match serde_json::from_str(&s) {
            Ok(v) => v,
            Err(_) => return, // malformed: never clobber a file we cannot safely merge
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(_) => return,
    };
    let Some(updated) = trust_seed_merge(doc, work_dir) else {
        // None => preferences already seeded, or an unmergeable shape (left alone).
        return;
    };
    let Ok(body) = serde_json::to_string(&updated) else {
        return;
    };
    // Atomic write: temp + rename, so a concurrent reader (another worker's
    // claude) never sees a truncated document.
    let tmp = path.with_extension("json.amux-trust-tmp");
    match std::fs::write(&tmp, body.as_bytes()).and_then(|_| std::fs::rename(&tmp, &path)) {
        Ok(()) => tracing::info!(
            verdict = "claude_terminal_preferences_seeded",
            diff_sidebar_open = false,
            "Claude launch preferences keep the diff sidebar closed"
        ),
        Err(error) => tracing::warn!(verdict = "claude_terminal_preferences_failed", %error,
            "could not persist Claude launch preferences"),
    }
}

/// Seed Claude Code's own first-run answers before a Claude worker launches, so a
/// fresh pane starts at the composer. Two screens stop it otherwise: the
/// onboarding theme picker (`hasCompletedOnboarding`) and, for an API-key worker,
/// "use this API key?", whose approval Claude stores as the key's last 20
/// characters in `customApiKeyResponses.approved`.
///
/// cloud/desktop/bootstrap.sh seeds both, but only for a key present at install.
/// A Cloud customer who saves the key in the Vault afterwards (the normal path)
/// got a worker parked on the theme picker forever; first Claude task never ran
/// (amux Cloud e2e, 2026-10-19). Saving the key in amux is the customer's answer
/// to the second prompt. A key they REJECTED in Claude itself stays rejected.
/// Same fail-open, merge-preserving discipline as [`seed_dir_trust`].
pub(super) fn seed_claude_first_run(api_key: Option<&str>) {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let path = std::path::Path::new(&home).join(".claude.json");
    let doc: Value = match std::fs::read_to_string(&path) {
        Ok(s) => match serde_json::from_str(&s) {
            Ok(v) => v,
            Err(_) => return,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(_) => return,
    };
    let Some(updated) = claude_first_run_merge(doc, api_key) else {
        return;
    };
    let Ok(body) = serde_json::to_string(&updated) else {
        return;
    };
    let tmp = path.with_extension("json.amux-firstrun-tmp");
    match std::fs::write(&tmp, body.as_bytes()).and_then(|_| std::fs::rename(&tmp, &path)) {
        Ok(()) => tracing::info!(
            verdict = "claude_first_run_seeded",
            api_key_approved = api_key.is_some(),
            "Claude Code first-run answers seeded so the worker starts at its composer"
        ),
        Err(error) => tracing::warn!(verdict = "claude_first_run_seed_failed", %error,
            "could not persist Claude Code first-run answers; the worker may stop at onboarding"),
    }
}

/// Pure merge for [`seed_claude_first_run`]. `None` when nothing changes or the
/// document is not an object.
pub(super) fn claude_first_run_merge(mut doc: Value, api_key: Option<&str>) -> Option<Value> {
    let root = doc.as_object_mut()?;
    let mut changed = false;
    if root.get("hasCompletedOnboarding") != Some(&Value::Bool(true)) {
        root.insert("hasCompletedOnboarding".into(), Value::Bool(true));
        changed = true;
    }
    if let Some(key) = api_key.map(str::trim).filter(|k| k.len() >= 20) {
        let suffix = &key[key.len() - 20..];
        let responses = root
            .entry("customApiKeyResponses")
            .or_insert_with(|| json!({}))
            .as_object_mut()?;
        let listed = |field: &str, r: &serde_json::Map<String, Value>| {
            r.get(field)
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(suffix)))
        };
        if !listed("approved", responses) && !listed("rejected", responses) {
            let approved = responses
                .entry("approved")
                .or_insert_with(|| json!([]))
                .as_array_mut()?;
            approved.push(Value::String(suffix.to_string()));
            responses.entry("rejected").or_insert_with(|| json!([]));
            changed = true;
        }
    }
    changed.then_some(doc)
}

/// Pure merge for [`seed_dir_trust`], split out so the shape handling is tested
/// without touching `$HOME`. Returns `Some(doc)` with
/// `projects[dir].hasTrustDialogAccepted=true` folded in, or `None` when it is
/// already `true` and the diff sidebar is off (nothing to write), or the
/// document is not mergeable (leave the real file alone). AMUX-4372: Claude
/// auto-opens its sidebar on wide terminals unless this native preference is
/// explicitly false. Seed the preference, never automate repeated /diff keys.
pub(super) fn trust_seed_merge(mut doc: Value, dir: &str) -> Option<Value> {
    let root = doc.as_object_mut()?;
    let diff_changed = root.get("diffSidebarOpen") != Some(&Value::Bool(false));
    root.insert("diffSidebarOpen".into(), Value::Bool(false));
    let projects = root
        .entry("projects")
        .or_insert_with(|| json!({}))
        .as_object_mut()?;
    let entry = projects
        .entry(dir.to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()?;
    if entry.get("hasTrustDialogAccepted") == Some(&Value::Bool(true)) {
        return diff_changed.then_some(doc);
    }
    entry.insert("hasTrustDialogAccepted".into(), Value::Bool(true));
    Some(doc)
}

/// Codex analog of [`seed_dir_trust`] (AC-346 / AMUX-3159 seed direction). A
/// `codex` process — which is how BOTH the `codex` and `ollama` providers launch
/// (ollama runs `codex --oss --local-provider ollama`) — stops at its own
/// "Do you trust the contents of this directory?" dialog the first time it runs
/// in a directory. codex persists that decision in `~/.codex/config.toml` as
///
/// ```toml
/// [projects."/abs/dir"]
/// trust_level = "trusted"
/// ```
///
/// (surface confirmed 2026-08-15: every dir codex has trusted, including amux's
/// own e2e dirs, is recorded in exactly this shape). So SEED it up front and the
/// worker starts straight at the composer — make the state correct rather than
/// detect the picker and press Enter, which is the D1 terminal-scraping pattern
/// the ethos is trying to leave (amux, 2026-08-15).
///
/// APPEND-ONLY and strictly FAIL-OPEN. This runs on the worker-spawn path, so a
/// missing / unreadable / unparseable config must NEVER block a launch. It only
/// APPENDS a `[projects."<dir>"]` table when the dir has NO entry yet, so codex's
/// own `model` / `personality` / `[notice]` settings and every other project are
/// preserved byte-for-byte — nothing existing is rewritten. A dir codex (or the
/// user) has ALREADY decided on, trusted OR untrusted, is left untouched: we do
/// not override an existing choice, and appending a duplicate table header would
/// be a TOML error.
pub(super) fn seed_codex_dir_trust(work_dir: &str) {
    if work_dir.is_empty() {
        return;
    }
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let path = std::path::Path::new(&home).join(".codex/config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return, // unreadable: fail-open, never block a launch
    };
    if codex_dir_already_known(&text, work_dir) {
        return;
    }
    // Append the trust table without touching a single existing byte.
    let mut body = text;
    if !body.is_empty() {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push('\n');
    }
    body.push_str(&format!(
        "[projects.\"{work_dir}\"]\ntrust_level = \"trusted\"\n"
    ));
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Atomic write: temp + rename, so a concurrent codex reader never sees a torn
    // file (same discipline as seed_dir_trust).
    let tmp = path.with_extension("toml.amux-trust-tmp");
    if std::fs::write(&tmp, body.as_bytes()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Gemini CLI's trust store, resolved the way Gemini CLI resolves it
/// (`Storage.getTrustedFoldersPath`): `GEMINI_CLI_TRUSTED_FOLDERS_PATH`, else
/// `<GEMINI_CLI_HOME or HOME>/.gemini/trustedFolders.json`.
pub(super) fn gemini_trusted_folders_path() -> PathBuf {
    if let Some(p) = std::env::var_os("GEMINI_CLI_TRUSTED_FOLDERS_PATH").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("GEMINI_CLI_HOME")
        .filter(|p| !p.is_empty())
        .or_else(|| std::env::var_os("HOME"))
        .unwrap_or_default();
    PathBuf::from(base).join(".gemini/trustedFolders.json")
}

/// Gemini CLI asks "Do you trust the following folders being added to this
/// workspace?" for every `--include-directories` entry its trust store has no
/// rule for, and `--skip-trust` does not cover that dialog. amux adds its own
/// logs and uploads dirs to every gemini launch, so on a host whose store has
/// never seen them a detached start sat at the dialog until someone sent keys
/// (mixpeek-optimize-neon, 2026-11-29). The Mac only worked because somebody
/// had once picked "remember".
///
/// Same discipline as `seed_codex_dir_trust`: only a dir with NO rule is added,
/// so an owner's DO_NOT_TRUST stands; an unreadable or unparseable store is left
/// alone and launch goes on; the write is temp + rename.
pub(super) fn seed_gemini_include_trust(session: &str, path: &Path, dirs: &[String]) {
    let mut rules = match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => serde_json::Map::new(),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(m)) => m,
            _ => {
                tracing::warn!(session, path = %path.display(), measured = false, n_considered = 0,
                    verdict = "gemini_trust_store_unparsed",
                    "gemini trust store is not a JSON object; amux's include dirs were not seeded and the folder-trust dialog may stop this launch");
                return;
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(_) => return,
    };
    let known = |d: &str| {
        let d = d.trim_end_matches('/').to_lowercase();
        rules.keys().any(|k| k.trim_end_matches('/').to_lowercase() == d)
    };
    let missing: Vec<&String> = dirs.iter().filter(|d| !d.is_empty() && !known(d)).collect();
    if missing.is_empty() {
        return;
    }
    for d in &missing {
        rules.insert((*d).clone(), Value::String("TRUST_FOLDER".into()));
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.amux-trust-tmp");
    let body = serde_json::to_string_pretty(&Value::Object(rules)).unwrap_or_default();
    if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, path).is_ok() {
        tracing::info!(session, path = %path.display(), measured = true, n_considered = dirs.len(),
            seeded = missing.len(), verdict = "gemini_include_dirs_trusted",
            "trusted amux's own include dirs for gemini so its folder-trust dialog does not stop the launch");
    }
}

/// A linked worktree's .git is a pointer file. Git writes objects in its
/// common dir and the index/HEAD in its per-worktree git dir; neither can be
/// inferred by appending /.git to the checkout. Resolve only this repository.
/// The folders beside its own a sandboxed Codex may write, as a config value.
/// Never `--add-dir`: Codex 0.178 refuses to RESUME with it ("Cannot confirm
/// --add-dir in the current workspace before resuming") and exits, so every
/// Codex worker with a conversation failed its next start (short-form-videos,
/// 2026-12-17). A worker that bypasses the sandbox needs none.
pub(super) fn codex_write_roots_opt(opts: &str, roots: &[String]) -> String {
    let wanted: Vec<&String> = roots.iter().filter(|r| !opts.contains(r.as_str())).collect();
    if wanted.is_empty() || opts.contains("--dangerously-bypass") {
        return String::new();
    }
    let list = serde_json::to_string(&wanted).unwrap_or_else(|_| "[]".into());
    format!(" -c {}", sh_quote(&format!("sandbox_workspace_write.writable_roots={list}")))
}

pub(super) async fn codex_repository_write_dirs(work_dir: &str) -> Vec<PathBuf> {
    let Some(out) = run_cmd(
        "git",
        &[
            "-C",
            work_dir,
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
            "--git-dir",
        ],
        OP_TIMEOUT,
    )
    .await
    else {
        tracing::warn!(
            work_dir,
            measured = false,
            n_considered = 0,
            verdict = "codex_git_paths_unmeasured",
            "could not resolve repository write paths for Codex"
        );
        return vec![];
    };
    if !out.status.success() {
        return vec![];
    } // Non-Git workspaces are supported.
    let mut dirs = Vec::new();
    let checkout = Path::new(work_dir)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(work_dir));
    for raw in String::from_utf8_lossy(&out.stdout).lines() {
        let path = PathBuf::from(raw);
        if path.is_absolute() && path.is_dir() && path != checkout && !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    tracing::info!(
        work_dir,
        measured = true,
        n_considered = dirs.len(),
        verdict = "codex_git_write_paths",
        "resolved checkout and Git metadata directories for Codex workspace writes"
    );
    dirs
}

/// Whether codex's config already records ANY trust decision for `dir`. PARSED,
/// not a text scan, so header spacing/quoting cannot fool it. Returns `true` when
/// the dir has an entry — seeding is then a no-op that respects codex's or the
/// user's existing choice — and, crucially, `true` for an UNPARSEABLE config too:
/// we refuse to append into a file we cannot understand rather than risk a
/// duplicate table or corruption. Pure, so it is tested without a real `~/.codex`.
pub(super) fn codex_dir_already_known(config_text: &str, dir: &str) -> bool {
    let Ok(doc) = config_text.parse::<toml::Value>() else {
        return true; // fail-safe: never append into a file we can't parse
    };
    doc.get("projects")
        .and_then(|p| p.as_table())
        .map(|projects| projects.contains_key(dir))
        .unwrap_or(false)
}

/// The CHEAP, synchronous reasons a session cannot start — the ones knowable
/// without the op-lock or a tmux query. Returns the human reason, or None if
/// nothing cheap blocks the launch.
///
/// This exists because `POST /api/sessions/<n>/start` answers an optimistic 202
/// `{ok:true,"starting"}` BEFORE `start_session` runs (AMUX-2557), so a start
/// that was always going to be refused — an archived scaffold, a blocked lane —
/// reported success to the caller and its refusal reached only the event stream,
/// never `server-rs.log`: indistinguishable from a real start (AMUX-3364, found
/// on cloud POC containers). The `/start` handler now calls this SYNCHRONOUSLY
/// and answers `{ok:false,error}` for these cases, so the caller learns the truth
/// and the refusal is logged.
///
/// SEAM NOTE (ethos D6): these predicates are ALSO checked inside `start_session`,
/// which stays authoritative — it additionally holds the op-lock and does the
/// async `is_running` check (a running session is "already running", a success,
/// which is why is_running is deliberately NOT here). This is a small, stable
/// mirror of five invariant preconditions, not a second control plane; keep the
/// two in step if a precondition is added.
pub(crate) fn start_block_reason(name: &str, cfg: &EnvFile) -> Option<String> {
    if !valid_session_name(name) {
        return Some("invalid session name".into());
    }
    if !env_path(name).exists() {
        return Some(format!("session '{name}' not found"));
    }
    if is_session_blocked(name) {
        return Some("session is blocked; remove it from blocked-sessions.txt first".into());
    }
    if backend_of_cfg(cfg) == "herdr" {
        return Some("herdr-backed session start is not ported to the rust origin yet".into());
    }
    if cfg.get("CC_ARCHIVED") == Some("1") {
        return Some("session is archived; wake it first".into());
    }
    // AMUX-4574. Resume clears CC_PAUSED before it starts the worker
    // (workers.rs change_pause), so this refuses only a start that bypasses resume.
    if cfg.get("CC_PAUSED") == Some("1") {
        return Some("session is paused; resume it first (amux resume)".into());
    }
    None
}

// Gemini accepts a caller-owned UUID. Its file naming uses a shortened ID,
// so use random leading bytes, not the shared timestamp prefix of a ULID.
pub(super) fn gemini_session_flag(meta: &mut Map<String, Value>, fresh: bool) -> String {
    let existing = meta_str(meta, "gemini_session_id");
    if !fresh && !existing.is_empty() {
        return format!("--resume {}", sh_quote(&existing));
    }
    let mut bytes = [0u8; 16];
    getrandom_fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = hex::encode(bytes);
    let id = format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    );
    meta.insert("gemini_session_id".into(), json!(id));
    format!("--session-id {}", sh_quote(&id))
}

tokio::task_local! {
    /// The verified peer worker a send_post delivery is for, so a busy target's
    /// park records who sent it. The park passed an empty sender, so a queued
    /// peer message read as unattributed steering (452 turns a day credited to
    /// "a steering message with no guard", 2026-12-14) and one peer's burst
    /// could not be folded into one delivery.
    pub(crate) static PEER_SENDER: String;
}

/// The peer a send in progress is for; empty for the owner and automation.
pub(crate) fn current_peer_sender() -> String {
    PEER_SENDER.try_with(|s| s.clone()).unwrap_or_default()
}

tokio::task_local! {
    /// Who asked for the start in progress: recorded on session.started and
    /// logged, so an unexpected restart names its cause. A stopped worker came
    /// back 13s after SCHED-776 stopped it (MF-4369) and nothing said who.
    pub(crate) static START_CALLER: &'static str;
}

// A DELETED WORKER'S LAUNCH ENDS WITH THE WORKER (2026-12-24). amux-research
// was deleted 0.5 s into a launch's shell wait and recreated 23 s later under
// the same name. The old launch kept waiting on a tmux session the delete had
// killed, timed out 52 s in, and wrote "shell command receipt timed out" by
// NAME onto the new worker, which then read stopped with that reason while it
// ran. A name is not an identity, so every launch carries the incarnation it
// started under: delete retires it, the launch's waits give up as soon as it
// is retired, and its outcome is written only if the worker it was for still
// exists. In memory on purpose: a restart ends every launch in flight too.
pub(super) fn incarnations() -> &'static std::sync::Mutex<std::collections::HashMap<String, u64>> {
    static I: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, u64>>> =
        std::sync::OnceLock::new();
    I.get_or_init(Default::default)
}

/// Which life of `name` this is. Changes only when the worker is deleted.
pub(crate) fn worker_incarnation(name: &str) -> u64 {
    incarnations().lock().map(|m| m.get(name).copied().unwrap_or(0)).unwrap_or(0)
}

/// The worker named `name` is gone: launches begun for it are now stale.
pub(crate) fn retire_incarnation(name: &str) {
    if let Ok(mut m) = incarnations().lock() {
        *m.entry(name.to_string()).or_insert(0) += 1;
    }
}

tokio::task_local! {
    /// The incarnation the launch in progress began under (see above).
    pub(super) static LAUNCH_INCARNATION: u64;
}

/// True when this task is a launch whose worker was deleted after it began.
/// Outside a launch there is nothing to compare, so false.
pub(super) fn launch_superseded(name: &str) -> bool {
    LAUNCH_INCARNATION
        .try_with(|at_start| *at_start != worker_incarnation(name))
        .unwrap_or(false)
}

pub(super) const LAUNCH_SUPERSEDED: &str = "the worker was deleted during this launch";

/// Starters that run without a human asking for this start. They hold for an
/// owner's explicit stop (session.stopped from api-stop, no start since), so a
/// worker stopped on purpose stays stopped until somebody starts it.
pub(super) const AUTOMATED_START_CALLERS: &[&str] = &["board-dispatch", "boot-resume"];

/// `start_session` with its caller named. Every internal start goes through
/// here; a bare `start_session` call logs `session_start_unattributed`.
pub(crate) async fn start_session_as(
    caller: &'static str,
    state: &AppState,
    name: &str,
    extra_flags: &str,
    skip_conv_id: bool,
) -> (bool, String) {
    START_CALLER
        .scope(caller, start_session(state, name, extra_flags, skip_conv_id))
        .await
}

/// What kind of failure stopped a start, from the message tmux or the OS gave.
pub(crate) fn start_failure_code(detail: &str) -> &'static str {
    let d = detail.to_lowercase();
    if d.contains("too many open files") {
        "too_many_open_files"
    } else if d.contains("cannot allocate memory") || d.contains("out of memory") {
        "out_of_memory"
    } else if d.contains("resource temporarily unavailable") {
        "too_many_processes"
    } else if d.contains("command not found") {
        "cli_missing"
    } else {
        "other"
    }
}

pub(super) fn names_claude(detail: &str) -> bool {
    detail.contains("claude")
}

/// The same failure as a sentence that says what to do about it.
pub(super) fn start_failure_text(code: &str, detail: &str) -> String {
    let why = match code {
        "too_many_open_files" => "The terminal server (tmux) has reached its open-file limit, so it cannot open another worker. Stopping idle workers frees room.",
        "out_of_memory" => "This machine is out of memory.",
        "too_many_processes" => "This machine has reached its process limit. Stopping idle workers frees room.",
        // A new install's first worker: amux does not bring an agent CLI with it.
        "cli_missing" if names_claude(detail) => "Claude Code is not installed on this machine. Install it with: curl -fsSL https://claude.ai/install.sh | bash. Run claude once to sign in, then start this worker again.",
        "cli_missing" => "This worker's agent CLI is not installed on this machine. Install it, run it once to sign in, then start this worker again.",
        _ => return detail.trim().to_string(),
    };
    format!("{why} ({})", detail.trim())
}

pub(crate) async fn start_session(
    state: &AppState,
    name: &str,
    extra_flags: &str,
    skip_conv_id: bool,
) -> (bool, String) {
    let incarnation = worker_incarnation(name);
    let (ok, detail) = LAUNCH_INCARNATION
        .scope(incarnation, start_session_inner(state, name, extra_flags, skip_conv_id))
        .await;
    finish_start(name, incarnation, ok, detail)
}

/// Record a launch's outcome, unless the worker it was for has been deleted
/// since it began (then the name may belong to a new worker).
pub(super) fn finish_start(name: &str, incarnation: u64, ok: bool, detail: String) -> (bool, String) {
    let now = worker_incarnation(name);
    if now != incarnation {
        tracing::warn!(session = name, launched_under = incarnation, current = now, ok, %detail,
            measured = true, n_considered = 1, verdict = "launch_result_stale_incarnation_dropped",
            "a launch outlived the worker it was for; its result was not written to the worker now holding the name");
        return (false, format!("{LAUNCH_SUPERSEDED} ({detail})"));
    }
    // Kept for the dashboard: /start answers 202 before the launch, so without
    // this the owner's Start looked like a button that did nothing.
    if !ok && valid_session_name(name) && env_path(name).exists() {
        let code = start_failure_code(&detail);
        let message = start_failure_text(code, &chars_truncate(&detail, 300));
        update_meta(name, &[("start_failure", json!({"code": code, "message": message, "at": now_f64()}))]);
        crate::api::sessions_legacy::invalidate_sessions_cache();
        tracing::warn!(session = name, code, %detail, measured = true, n_considered = 1,
            verdict = "session_start_failure_recorded", "a worker did not start");
    }
    (ok, detail)
}

pub(super) async fn start_session_inner(
    state: &AppState,
    name: &str,
    extra_flags: &str,
    skip_conv_id: bool,
) -> (bool, String) {
    if !valid_session_name(name) {
        return (false, "invalid session name".into());
    }
    let caller = START_CALLER.try_with(|c| *c).unwrap_or("unattributed");
    if AUTOMATED_START_CALLERS.contains(&caller)
        && state
            .store
            .read()
            .ok()
            .is_some_and(|conn| crate::runtime_jobs::board_drive::owner_stopped(&conn, name))
    {
        tracing::info!(session = name, caller, measured = true, n_considered = 1,
            verdict = "owner_stop_held",
            "automated start refused: the owner stopped this worker and nobody has started it since");
        return (false, "stopped by its owner; start it explicitly".into());
    }
    // Serialize with any concurrent start/stop on this session — see
    // session_op_lock for the incident this prevents. Held for the whole
    // choreography; restart_for_swap composes stop+start sequentially so each
    // leg takes the lock in turn (no re-entrancy).
    let op_lock = session_op_lock(name);
    let _op = op_lock.lock().await;
    update_meta(name, &[("boot_start_scheduled", json!(false))]);
    let launch_prompt = take_launch_prompt(name);
    // A start interrupted by a server restart must come back by itself; the
    // marker is what the next boot reads (see `resume_interrupted_starts`).
    let _in_progress = StartInProgress::begin(name);
    if is_session_blocked(name) {
        return (
            false,
            "session is blocked; remove it from blocked-sessions.txt first".into(),
        );
    }
    let f = env_path(name);
    if !f.exists() {
        return (false, format!("session '{name}' not found"));
    }
    if parse_env(name).get("CC_ARCHIVED").is_some_and(|v| v == "1") {
        tracing::info!(session = name, caller, measured = true, n_considered = 1,
            verdict = "archived_start_refused",
            "start refused: session is archived; wake it first");
        return (false, "session is archived; wake it first".into());
    }
    // ACW-6: the worker type's adapter starts it, or hands back to the
    // terminal pipeline below (coding).
    let adapter = crate::api::worker_exec::adapter_for_session(name);
    if let crate::api::worker_exec::Dispatch::Handled(r) = adapter.start(state, name).await {
        crate::api::worker_exec::note_dispatch(name, "start", adapter.worker_type());
        return r;
    }
    let cfg = parse_env(name);
    if cfg.get("CC_PAUSED") == Some("1") {
        return (false, "worker is paused; resume it first".into());
    }
    // ISOLATED (AMUX-3232): computed once here from the worker's own env so the
    // spawn path can strip the harness (env injection below, --mcp-config in
    // build_claude_cmd). Read from cfg, the same map every other CC_* flag on
    // this launch uses.
    let isolated = env_flag_on(cfg.get("CC_ISOLATED"));
    if !iterm2_id(&cfg).is_empty() {
        // Attached, never launched: a start only says whether the pane is there.
        return match running_measured(name).await {
            Some(true) => (true, "already running".into()),
            Some(false) => (false, super::super::iterm2::PANE_GONE.into()),
            None => (false, super::super::iterm2::UNANSWERED.into()),
        };
    }
    if backend_of_cfg(&cfg) == "herdr" {
        return (
            false,
            "herdr-backed session start is not ported to the rust origin yet (gap named in api/session_verbs.rs)".into(),
        );
    }
    note_project_env_ignored(name, &cfg);
    // A Work terminal with no tmux session is started in one step. This is the one
    // question that start asks tmux before it.
    let mut fleet: Option<std::collections::BTreeSet<String>> = None;
    if super::super::work::is_work(name) && provider_of(&cfg) == "claude" {
        fleet = tmux_sessions_measured().await;
        if fleet.is_none() {
            tracing::warn!(session = name, caller, measured = false, n_considered = 1,
                verdict = "start_held_tmux_unanswered", "tmux did not answer, so the start left the terminal as it is");
            return (false, TMUX_UNANSWERED_START.into());
        }
    }
    let one_step = fleet.as_ref().is_some_and(|f| !f.contains(&tmux_name(name)));
    let started_at = std::time::Instant::now();
    match if one_step { Some(false) } else { running_measured(name).await } {
        Some(true) => return (true, "already running".into()),
        Some(false) => {}
        None => {
            tracing::warn!(session = name, caller, measured = false, n_considered = 1,
                verdict = "start_held_tmux_unanswered",
                "tmux did not answer, so the start left the worker as it is");
            return (false, TMUX_UNANSWERED_START.into());
        }
    }
    if cfg.get("CC_ARCHIVED") == Some("1") {
        return (false, "session is archived; wake it first".into());
    }
    // Nothing runs in it: a terminal still in tmux comes over now, text and all.
    crate::rmux::adopt(&tmux_name(name)).await;
    let previous = if one_step { String::new() } else { boot_frame_fingerprint(&tmux_capture(name, 15).await) };
    update_meta(
        name,
        &[
            ("boot_readiness_pending", json!(true)),
            ("boot_previous_frame", json!(previous)),
            ("boot_fresh_launch", json!(false)),
        ],
    );
    let pending_meta = load_meta(name);
    let pending_context = match state
        .store
        .read()
        .map_err(|e| e.to_string())
        .and_then(|conn| {
            resume_launch_context(&conn, name, &pending_meta, cfg.get_or("CC_DIR", ""))
        }) {
        Ok(context) => context,
        Err(error) => {
            tracing::warn!(session = name, %error, verdict = "swap_context_invalid",
                "worker start refused: durable task/directory is unresolved; configured checkout was not substituted");
            return (false, error);
        }
    };
    let mut work_dir = {
        let wd = pending_context
            .as_ref()
            .map(|c| c.cwd.as_str())
            .unwrap_or_else(|| cfg.get_or("CC_DIR", ""))
            .trim();
        let wd = if wd.is_empty() {
            std::env::var("HOME").unwrap_or_default()
        } else {
            wd.to_string()
        };
        expanduser(&wd)
            .canonicalize()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| expanduser(&wd).to_string_lossy().into_owned())
    };

    // --- Worktree isolation (opt-in via CC_WORKTREE=1) ---
    let fanout = cfg.get("CC_EPHEMERAL") == Some("1");
    // Workspace isolation implies an own worktree.
    // CC_WORKTREE=0 is an explicit opt-out that overrides group-level workspace
    // isolation, so the create modal's unchecked checkbox is respected.
    let explicit_worktree_off = cfg.get("CC_WORKTREE") == Some("0");
    let isolation_worktree = !explicit_worktree_off && workspace_isolation_on(name);
    let worktree_enabled = fanout || cfg.get_or("CC_WORKTREE", "") == "1" || isolation_worktree;
    if isolation_worktree {
        tracing::info!(session = name, measured = true, n_considered = 1,
            verdict = "workspace_isolation_on",
            "workspace isolation: own worktree, TMPDIR and rebase push strategy");
    }
    if fanout {
        let workspace = crate::fanout_workspace::ensure(&home(), name, &work_dir).await;
        match workspace {
            Ok(workspace) => work_dir = workspace.path,
            Err(error) => {
                tracing::warn!(session=name,%error,verdict="fanout_workspace_required", "fan-out start refused; workspace preserved");
                return (false, error);
            }
        }
    } else if worktree_enabled {
        // THE LANE'S REGISTERED ROOT, NEVER ITS RUNTIME CWD. A pending resume
        // hands work_dir the cwd the lane last ran in, which for an isolated
        // lane IS its worktree, so the new worktree nested inside it on every
        // restart (mixpeek-override, 2026-10-06 16:33Z fleet restart: 11 gs12
        // lanes resumed in nested origin/main checkouts without their unlanded
        // commits; gs12-mvs three deep). The base is CC_DIR, cut back to the
        // repo root if it sits inside any `.worktrees` tree.
        let base = worktree_base(cfg.get_or("CC_DIR", ""), &work_dir);
        if base != work_dir {
            tracing::warn!(session = name, from = %work_dir, base = %base, measured = true, n_considered = 1,
                verdict = "worktree_base_from_registered_root",
                "isolated worktree is placed under the lane's registered root, not its runtime cwd");
            work_dir = base;
        }
        let wt_dir = std::path::Path::new(&work_dir).join(".worktrees").join(name);
        let wt_path = wt_dir.to_string_lossy().into_owned();
        // Clean up stale worktree from a previous run.
        //
        // UNLOCK FIRST. `worktree remove --force` REFUSES a locked worktree, and
        // the ephemeral path leaves them locked (AMUX-4767: 3 of 3 read
        // `locked` = "initializing", including the two that materialized fine).
        // Without this the leftover registration survives every cleanup, and
        // since the creation below is now fatal rather than silently falling
        // back, one leaked lock would wedge every later start for that name.
        //
        // BUT KEEP A VALID ONE (2026-09-29, workspace isolation). This used to
        // reclaim unconditionally, so every restart of a CC_WORKTREE worker
        // force-removed its worktree and deleted whatever it had not committed.
        // A worktree that is still registered and answers rev-parse is the
        // worker's workspace, not debris: reuse it as-is. Only a broken or
        // half-materialised one is reclaimed.
        let keep_existing = wt_dir.join(".git").exists()
            && worktree_is_registered(&work_dir, &wt_path).await
            && run_cmd("git", &["-C", &wt_path, "rev-parse", "--git-dir"], OP_TIMEOUT)
                .await
                .is_some_and(|o| o.status.success());
        if keep_existing {
            tracing::info!(session = name, worktree = %wt_path, measured = true, n_considered = 1,
                verdict = "worktree_kept", "kept the worker's existing worktree across restart");
        } else {
            let _ = reclaim_worktree(&work_dir, &wt_path).await;
        }
        if let Some(parent) = wt_dir.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        // PIN AT origin/main, NOT THE MAIN CHECKOUT'S HEAD (AMUX-4770).
        //
        // graft-push never advances local HEAD on this fleet, so HEAD is stale
        // by construction — CLAUDE.md says so outright, and the worktree that
        // triggered this card was cut from a sha 5,213 commits behind
        // origin/main. A worker isolated onto a tree that old cannot see files
        // that exist upstream, which is how it passed a guard locally by never
        // generating the case for a file it could not see, then failed in the
        // pushed tree.
        //
        // The fallback is DECLARED rather than silent: a repo with no
        // origin/main (a fresh local repo, a fork mid-setup) still starts, and
        // the log says which ref it used and why.
        let pinned_at = match run_cmd(
            "git",
            &[
                "-C",
                &work_dir,
                "rev-parse",
                "--verify",
                "--quiet",
                "origin/main",
            ],
            OP_TIMEOUT,
        )
        .await
        {
            Some(o) if o.status.success() => "origin/main",
            _ => {
                tracing::warn!(
                    session = name,
                    verdict = "worktree_pin_fallback",
                    "origin/main does not resolve in this repo; pinning the worktree at HEAD, \
                     which on a graft-push fleet is stale by construction"
                );
                "HEAD"
            }
        };
        // ON THE REQUESTED BRANCH (owner, 2026-09-24: tested the create modal's
        // "Use worktree" box). The branch used to be created by a pre-start
        // `git checkout -b` in the MAIN checkout, which switched a shared
        // checkout's branch and left this worktree detached. Create it here
        // instead: a new branch cut from the same pin, or the existing branch.
        // If git refuses (e.g. that branch is checked out elsewhere), fall back
        // to the detached worktree so isolation is never lost, and say so.
        let requested_branch = {
            let b = cfg.get_or("CC_BRANCH", "").trim().to_string();
            (!b.is_empty() && b != "none" && b != "HEAD").then_some(b)
        };
        let mut added = None;
        // SPARSE, WHEN THE REPO SHIPS scripts/worktree.sh (AMUX-5341). Only a
        // NEW worktree: a kept one is the worker's workspace and keeps its
        // sparse set. The script creates detached or on a NEW branch; an
        // EXISTING branch goes through git below and is narrowed after.
        let profile = {
            let p = cfg.get_or("CC_WORKTREE_PROFILE", "").trim().to_string();
            (!p.is_empty()).then_some(p)
        };
        let mut narrow_with = None;
        if !keep_existing && !wt_dir.exists() {
            match worktree_script_at(&work_dir, pinned_at).await {
                Some(_) if profile.as_deref().is_some_and(|p| !valid_worktree_profile(p)) => {
                    tracing::warn!(session = name, profile = ?profile, measured = true,
                        n_considered = 1, verdict = "worktree_profile_invalid",
                        "CC_WORKTREE_PROFILE is not a profile name; creating a full worktree");
                }
                Some(script) => {
                    let branch_exists = match requested_branch.as_deref() {
                        Some(b) => run_cmd(
                            "git",
                            &["-C", &work_dir, "rev-parse", "--verify", "--quiet",
                              &format!("refs/heads/{b}")],
                            OP_TIMEOUT,
                        )
                        .await
                        .is_some_and(|o| o.status.success()),
                        None => false,
                    };
                    let repo = repo_toplevel(&work_dir).await.unwrap_or_else(|| work_dir.clone());
                    if branch_exists {
                        narrow_with = Some((script, repo));
                    } else {
                        let mut args = vec!["add", wt_path.as_str(), "--ref", pinned_at];
                        if let Some(p) = profile.as_deref() {
                            args.extend(["--profile", p]);
                        }
                        if let Some(b) = requested_branch.as_deref() {
                            args.extend(["--branch", b]);
                        }
                        let out = run_worktree_script(&script, &repo, &args, WORKTREE_ADD_TIMEOUT).await;
                        if out.as_ref().is_some_and(|o| o.status.success()) && wt_dir.join(".git").exists() {
                            // The script's `-b` tracks the ref it was cut from
                            // (origin/main); the git path below uses --no-track,
                            // so a worker's branch never pulls or pushes main.
                            if requested_branch.is_some() {
                                let _ = run_cmd("git", &["-C", &wt_path, "branch", "--unset-upstream"],
                                    OP_TIMEOUT).await;
                            }
                            tracing::info!(session = name, profile = profile.as_deref().unwrap_or("(repo default)"),
                                branch = requested_branch.as_deref().unwrap_or(""), measured = true,
                                n_considered = 1, verdict = "worktree_sparse",
                                "worktree created through the repo's scripts/worktree.sh");
                            added = out;
                        } else {
                            let detail = out
                                .as_ref()
                                .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                                .unwrap_or_else(|| "timed out".to_string());
                            tracing::warn!(session = name, profile = ?profile, detail = %detail,
                                measured = true, n_considered = 1, verdict = "worktree_sparse_failed",
                                "scripts/worktree.sh could not create the worktree; falling back to a full git worktree");
                            let _ = reclaim_worktree(&work_dir, &wt_path).await;
                        }
                    }
                }
                None if profile.is_some() => {
                    tracing::warn!(session = name, profile = ?profile, measured = true,
                        n_considered = 1, verdict = "worktree_profile_ignored",
                        "CC_WORKTREE_PROFILE is set but this repo has no scripts/worktree.sh; creating a full worktree");
                }
                None => {}
            }
        }
        if let Some(branch) = requested_branch
            .as_deref()
            .filter(|_| !keep_existing && added.is_none())
        {
            let ref_name = format!("refs/heads/{branch}");
            let exists = run_cmd(
                "git",
                &["-C", &work_dir, "rev-parse", "--verify", "--quiet", &ref_name],
                OP_TIMEOUT,
            )
            .await
            .is_some_and(|o| o.status.success());
            let args: Vec<&str> = if exists {
                vec!["-C", &work_dir, "worktree", "add", &wt_path, branch]
            } else {
                vec![
                    "-C", &work_dir, "worktree", "add", "--no-track", "-b", branch, &wt_path,
                    pinned_at,
                ]
            };
            let out = run_cmd("git", &args, WORKTREE_ADD_TIMEOUT).await;
            if out.as_ref().is_some_and(|o| o.status.success()) && wt_dir.join(".git").exists() {
                tracing::info!(session = name, branch, existed = exists, measured = true,
                    n_considered = 1, verdict = "worktree_on_branch",
                    "worktree created on the requested branch");
                added = out;
            } else {
                let detail = out
                    .as_ref()
                    .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                    .unwrap_or_default();
                tracing::warn!(session = name, branch, existed = exists, detail = %detail,
                    measured = true, n_considered = 1, verdict = "worktree_branch_unavailable",
                    "requested branch could not be checked out in the worktree; falling back to a detached worktree");
                let _ = reclaim_worktree(&work_dir, &wt_path).await;
            }
        }
        // An existing branch was checked out in full; narrow it to the profile.
        // A failed narrow leaves a full, working worktree, so it only warns.
        if let Some((script, repo)) = narrow_with.filter(|_| added.is_some()) {
            let mut args = vec!["narrow", wt_path.as_str()];
            if let Some(p) = profile.as_deref() {
                args.extend(["--profile", p]);
            }
            let out = run_worktree_script(&script, &repo, &args, WORKTREE_ADD_TIMEOUT).await;
            let ok = out.as_ref().is_some_and(|o| o.status.success());
            let detail = out
                .as_ref()
                .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                .unwrap_or_else(|| "timed out".to_string());
            if ok {
                tracing::info!(session = name, profile = profile.as_deref().unwrap_or("(repo default)"),
                    measured = true, n_considered = 1, verdict = "worktree_sparse",
                    "existing branch checked out, then narrowed by scripts/worktree.sh");
            } else {
                tracing::warn!(session = name, detail = %detail, measured = true, n_considered = 1,
                    verdict = "worktree_narrow_failed",
                    "scripts/worktree.sh narrow failed; the worktree stays a full checkout");
            }
        }
        // REUSE a surviving worktree from a previous run.
        //
        // reclaim_worktree can fail on large worktrees (49k files in mixpeek,
        // timeout on remove --force) while the worktree itself is perfectly
        // valid. Before trying `git worktree add` (which fails with "already
        // exists"), check if we already have a usable worktree. Verify with
        // rev-parse so a half-materialised directory from a killed checkout
        // does not count.
        if added.is_none() && wt_dir.join(".git").exists() {
            let verify = run_cmd(
                "git",
                &["-C", &wt_path, "rev-parse", "--git-dir"],
                OP_TIMEOUT,
            )
            .await;
            if verify.as_ref().is_some_and(|o| o.status.success()) {
                // Two ways here: the worktree was kept on purpose (valid, see
                // keep_existing), or reclaim failed on a large tree. Say which.
                let why = if keep_existing {
                    "kept on purpose: it is the worker's valid workspace"
                } else {
                    "reclaim could not remove it"
                };
                tracing::info!(session = name, worktree = %wt_path, why,
                    measured = true, n_considered = 1, verdict = "worktree_reused",
                    "reused existing worktree from a previous run");
                added = verify;
            }
        }
        if added.is_none() {
            added = run_cmd(
                "git",
                &[
                    "-C", &work_dir, "worktree", "add", "--detach", &wt_path, pinned_at,
                ],
                WORKTREE_ADD_TIMEOUT,
            )
            .await;
        }
        // A `git worktree add` that exits 0 is not proof the directory is
        // there. The incident behind this card had the worktree REGISTERED and
        // the directory MISSING, so the exit status alone would have passed it.
        let materialized = wt_dir.join(".git").exists();
        match added {
            Some(o) if o.status.success() && materialized => {
                tracing::info!(session = name, worktree = %wt_path, pinned_at,
                    "worktree created for isolated workspace");
                if rule4_on(name) {
                    tracing::info!(session = name, worktree = %wt_path, measured = true, n_considered = 1,
                        verdict = "worktree_launch_isolated", "contract rule 4: the lane launches in its own worktree");
                }
                work_dir = wt_path;
            }
            other => {
                // REFUSE, DO NOT FALL BACK (AMUX-4770).
                //
                // This used to warn and leave work_dir as the shared checkout,
                // which starts the session in a tree ~18 other lanes are
                // writing to. A worker that asked to be isolated and silently
                // is not gets the whole shared-checkout hazard class: a peer's
                // uncommitted edits in its build, index.lock collisions,
                // hooks reporting a peer's work as its own. Measured on the
                // lane that reported this, it cost a wrong conclusion sent to
                // a peer. Setup failing loudly is cheaper than that every time.
                let detail = other
                    .as_ref()
                    .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        if materialized {
                            "git worktree add produced no output".to_string()
                        } else {
                            "git reported success but the worktree directory is absent".to_string()
                        }
                    });
                tracing::error!(session = name, worktree = %wt_path, verdict = "worktree_required",
                    materialized, "refusing to start: isolation was requested and could not be provided");
                if rule4_on(name) {
                    tracing::error!(session = name, worktree = %wt_path, measured = true, n_considered = 1,
                        verdict = "worktree_launch_refused",
                        "contract rule 4: no worktree, so no launch; the shared checkout is never a fallback");
                }
                return (
                    false,
                    format!(
                        "refusing to start {name}: CC_WORKTREE=1 asked for an isolated worktree at \
                         {wt_path} and it could not be created ({detail}). Starting in the shared \
                         checkout instead would put this session in a tree other lanes are writing \
                         to, which is the hazard the isolation exists to avoid. Fix the worktree \
                         (git -C {work_dir} worktree prune) or unset CC_WORKTREE."
                    ),
                );
            }
        }
    }

    // AC-346: seed per-directory folder-trust so the claude about to launch in
    // work_dir does not stop at the first-run "trust this folder?" dialog. Runs
    // BEFORE the pane starts claude; strictly fail-open (see seed_dir_trust).
    seed_dir_trust(&work_dir);
    // AMUX-3159 seed direction (codex analog of AC-346): a codex/ollama worker
    // launches `codex`, which has its OWN "trust this directory?" dialog. Seed its
    // trust config up front so the worker starts at the composer instead of parking
    // on the picker — make the state correct, don't detect-and-dismiss (D1). Same
    // fail-open discipline; only touches ~/.codex for codex-launching providers.
    if matches!(provider_of(&cfg).as_str(), "codex" | "ollama") {
        seed_codex_dir_trust(&work_dir);
    }
    let mut flags = cfg.get_or("CC_FLAGS", "").to_string();
    #[cfg(unix)]
    {
        // Claude Code rejects --dangerously-skip-permissions as root (py:24242).
        if libc_geteuid() == 0 && flags.contains("--dangerously-skip-permissions") {
            flags = flags
                .replace("--dangerously-skip-permissions", "")
                .trim()
                .to_string();
        }
    }
    let mut meta = load_meta(name);
    let provider = provider_of(&cfg);
    let uuid_re = cached_re!(r"^[0-9a-fA-F-]{36}$");
    // Resume strategy (py:24250-24295). The Rust origin resolves via the
    // conversation UUID (deterministic, hook-reported); the name-indexed
    // lookup Python layers on top needs its session-name index, which is a
    // coexistence gap — a stale UUID still falls back to a fresh --name start.
    let mut session_flag = String::new();
    if !skip_conv_id && provider == "claude" {
        let mut conv_id = meta_str(&meta, "cc_conversation_id");
        let mut resumable = false;
        let projects = super::super::claude_config::for_session(name).join("projects");
        let theirs = find_conversation_jsonl(&projects, &conv_id).and_then(|t| {
            conversation_of_another_worker(name, &t, &|title| {
                state.store.read().is_ok_and(|conn| origin_renamed_to(&conn, title, name))
            })
        });
        if let Some(owner) = &theirs {
            let own = own_latest_conversation(name, &projects, &work_dir).unwrap_or_default();
            tracing::warn!(session = name, refused = %conv_id, %owner, resumed = %own, measured = true, n_considered = 1,
                verdict = "resume_refused_other_worker",
                "the saved conversation belongs to another worker; it is left alone, and this worker resumes its own or starts a new one");
            conv_id = own;
            meta.insert("cc_conversation_id".into(), json!(conv_id));
        }
        if !conv_id.is_empty() && uuid_re.is_match(&conv_id) {
            // Under the folder the worker's Claude last ran in: a resume that
            // looked only in ~/.claude found no file for a worker on another
            // CLAUDE_CONFIG_DIR and started it fresh, dropping its conversation.
            resumable = resumable_conversation(name, &projects, &work_dir, &conv_id);
        }
        session_flag = claude_session_flag(name, &conv_id, resumable);
        let lost = if theirs.is_some() && !resumable { Some("conversation_of_another_worker") }
            else { conversation_lost_reason(&conv_id, resumable, meta_i64(&meta, "start_count")) };
        note_conversation_lost(name, &mut meta, lost);
    }
    // A new Work terminal's conversation is named here, not found later, so a wake
    // resumes it even when the terminal ended before anything recorded it.
    if one_step && !session_flag.contains("--resume") {
        let id = new_conversation_id();
        session_flag.push_str(&format!(" --session-id {id}"));
        meta.insert("cc_conversation_id".into(), json!(id));
        update_meta(name, &[("cc_conversation_id", json!(id))]);
    }
    let defaults = EnvFile::load(&home().join("defaults.env"));
    let default_flags = defaults.get_or("CC_DEFAULT_FLAGS", "").to_string();

    // The launch binary per provider, from the single source the health
    // invariant also reads (RR-0043 / AMUX-3153). The arms below build from it
    // so the check and the launcher cannot disagree about what gets run.
    let base_bin = launch_base_binary(&provider);
    let rules_opts = worker_rules_shell(name, &provider, isolated);
    // The CLI's own sandbox, written from the worker's capabilities (governance
    // PR 16, cli_sandbox.rs). Configuration, not a prompt, so isolated workers
    // get it too (A9); empty unless AMUX_CLI_SANDBOX=enforce on a Claude lane.
    let sandbox_opts = super::super::cli_sandbox::launch_opts(
        &home(), name, &provider, std::path::Path::new(&work_dir));
    // The model an opencode worker was created with, lifted OUT of the flags
    // before they become argv: the TUI rejects `--model` (usage + exit 1,
    // measured 2026-10-27) and would never start. It is re-attached to the
    // launch env below, which is the channel opencode actually reads.
    let opencode_model = (provider == "opencode")
        .then(|| opencode_model_from_flags(&flags, extra_flags))
        .flatten();
    let cmd = match provider.as_str() {
        "codex" => {
            codex_login_with_saved_key(name).await;
            // py:24380 — codex command construction (trust-db side effect not
            // ported).
            let codex_session_id = if skip_conv_id {
                String::new()
            } else {
                meta_str(&meta, "codex_session_id")
            };
            let mut codex_flags = flags.clone();
            let codex_yolo = PROVIDER_YOLO_FLAGS.iter().any(|f| codex_flags.contains(f));
            if codex_yolo {
                codex_flags = strip_provider_yolo_flags(&codex_flags);
            }
            // Inside a container where Codex's own OS sandbox cannot start,
            // `--sandbox workspace-write` fails every command, even `pwd`, so
            // the container is the boundary instead.
            let codex_yolo = codex_yolo || codex_container_sandbox_fallback(base_bin).await;
            // An unattended worker must reach its composer without stopping at
            // Codex's optional npm upgrade picker. This is a per-process
            // override, so we do not change the owner's global Codex settings.
            let mut opts = String::from(" -c check_for_update_on_startup=false");
            if !codex_flags.is_empty() {
                opts += &format!(" {}", shell_quote_flags(&codex_flags));
            }
            if !extra_flags.is_empty() {
                opts += &format!(" {}", shell_quote_flags(extra_flags));
            }
            if !opts.contains("--model") && !opts.contains("-m ") {
                opts += &format!(" --model {}", sh_quote(&default_model_for_provider("codex")));
            }
            if !opts.contains("--dangerously-bypass") && !opts.contains("-a ") {
                opts += if codex_yolo {
                    " --dangerously-bypass-approvals-and-sandbox"
                } else {
                    " -a never"
                };
            }
            if !codex_yolo
                && !opts.contains("--dangerously-bypass")
                && !opts.contains("--sandbox")
                && !opts.contains("-s ")
            {
                opts += " --sandbox workspace-write";
            }
            codex_allow_sandbox_network(&mut opts);
            let mut roots: Vec<String> = Vec::new();
            if !isolated {
                roots.push(logs_dir().to_string_lossy().into_owned());
            }
            roots.extend(codex_repository_write_dirs(&work_dir).await.iter().map(|p| p.to_string_lossy().into_owned()));
            opts += &codex_write_roots_opt(&opts, &roots);
            if !isolated {
                let registry = mcp_registry_path().and_then(|p| std::fs::read_to_string(p).ok());
                opts += &codex_craft_opt(registry.as_deref().unwrap_or("{}"), cfg.get_or("CC_MCP", ""));
            }
            opts += &rules_opts;
            let ctx_prompt = if isolated {
                None
            } else {
                codex_resume_context_prompt(
                    name,
                    &compose_worker_context(name, false),
                    !codex_session_id.is_empty(),
                    &mut meta,
                )
            };
            if !codex_session_id.is_empty() {
                // Named, so Codex never asks: after a folder change its resume
                // opened on "Use session directory / current directory" and the
                // worker waited there for good (2026-12-17).
                if !opts.contains(" -C ") && !opts.contains("--cd") {
                    opts += &format!(" -C {}", sh_quote(&work_dir));
                }
                match ctx_prompt {
                    Some(p) => format!("{base_bin} resume{opts} {codex_session_id} {}", sh_quote(&p)),
                    None => format!("{base_bin} resume{opts} {codex_session_id}"),
                }
            } else {
                format!("{base_bin}{opts}")
            }
        }
        "gemini" => {
            // py:24443 — gemini command (GEMINI.md memory bridge not ported).
            let mut gflags = flags.clone();
            let gyolo = PROVIDER_YOLO_FLAGS.iter().any(|f| gflags.contains(f))
                || gflags.contains("--approval-mode=yolo")
                || gflags.contains("--approval-mode yolo");
            if gyolo {
                gflags = strip_provider_yolo_flags(&gflags);
            }
            let mut opts = String::new();
            if !gflags.is_empty() {
                opts += &format!(" {}", shell_quote_flags(&gflags));
            }
            if !extra_flags.is_empty() {
                opts += &format!(" {}", shell_quote_flags(extra_flags));
            }
            if !opts.contains("--model") && !opts.contains("-m ") {
                opts += " --model auto";
            }
            if gyolo && !opts.contains("--yolo") && !opts.contains("--approval-mode") {
                opts += " --yolo";
            }
            if !opts.contains("--skip-trust") {
                opts += " --skip-trust";
            }
            let logs = logs_dir().to_string_lossy().into_owned();
            opts += &format!(" --include-directories {}", sh_quote(&logs));
            // Dashboard attachments live outside the checkout. Gemini resolves
            // @file before submission and otherwise stops at a native read
            // approval even in YOLO mode, which looks like a stuck composer.
            let uploads = home().join("uploads");
            let _ = std::fs::create_dir_all(&uploads);
            seed_gemini_include_trust(
                name,
                &gemini_trusted_folders_path(),
                &[logs.clone(), uploads.to_string_lossy().into_owned()],
            );
            opts += &format!(
                " --include-directories {}",
                sh_quote(&uploads.to_string_lossy())
            );
            let session = gemini_session_flag(&mut meta, skip_conv_id);
            format!("{base_bin}{opts} {session}")
        }
        "muse" => {
            // Muse Code. A NEW run launches bare — there is no `--session-id` to
            // mint (see muse_launch_command) — and the id is learned from disk
            // once the process is up, below. A stored id resumes exactly that
            // conversation. Do NOT fall through to build_claude_cmd; that would
            // launch `claude`.
            muse_launch_command(
                &meta_str(&meta, "muse_session_id"),
                &flags,
                extra_flags,
                &default_model_for_provider("muse"),
            )
        }
        "grok" => {
            // Grok Build: new conversations take `--session-id <uuid>`;
            // resume is `--resume <id>`. Do not fall through to
            // `build_claude_cmd` — that would launch `claude`.
            let existing = meta_str(&meta, "grok_session_id");
            let new_id = if existing.is_empty() {
                let id = grok_new_session_id();
                meta.insert("grok_session_id".into(), json!(id.clone()));
                id
            } else {
                String::new()
            };
            grok_launch_command(
                &existing,
                &flags,
                extra_flags,
                &default_model_for_provider("grok"),
                &new_id,
            )
        }
        "ollama" => {
            // Ollama workers run through `codex --oss --local-provider ollama`
            // so they get a full coding agent (file editing, hooks, structured
            // events) instead of a bare `ollama run` REPL. (RR-0043 / AMUX-3153)
            // Model comes from CC_MODEL (env_config.rs routes the worker's model
            // field there); falls back to the provider default (qwen3.8:27b).
            // Read through the SHARED resolver so the worker's own row cannot
            // report a different model than this launch uses (AMUX-4607).
            let model = configured_model_for(
                "ollama",
                cfg.get_or("CC_MODEL", ""),
                cfg.get_or("CC_FLAGS", ""),
            );
            // An ollama worker's model belongs in CC_MODEL (read just above); a
            // `--model` in CC_FLAGS is inert here — this arm launches with
            // CC_MODEL and never appends CC_FLAGS, so that flag is silently
            // ignored and the worker runs a DIFFERENT model than a CC_FLAGS-based
            // view (its own row) reports.
            //
            // This WARN is LOAD-BEARING, not merely defensive (amux-frustrations,
            // AMUX-3182 review). The create path can STILL produce this input: a
            // caller who passes explicit `flags` containing `--model X` gets
            // CC_FLAGS="--model X" AND CC_MODEL=<model> written together
            // (worker_model_env honours explicit flags verbatim per AMUX-3114),
            // and env_config::render_worker_env has no explicit-flags concept at
            // all, so the two env routes DIVERGE for exactly this shape. This is
            // the only thing standing between that input and a silently-wrong
            // model, so do NOT read "AMUX-3182 fixed the create path" as licence
            // to delete it. It also self-announces any residual pre-fix worker,
            // so a sweep of /api/logs finds it rather than a human noticing the
            // wrong model first (the two-fixes rule).
            if flags.contains("--model") {
                tracing::warn!(
                    session = %name,
                    cc_flags = %flags,
                    cc_model = %model,
                    "ollama worker carries a --model in CC_FLAGS (inert; model comes from CC_MODEL) — explicit-flags or pre-fix mis-wire, see AMUX-3182"
                );
            }
            let ollama_yolo = PROVIDER_YOLO_FLAGS.iter().any(|f| flags.contains(f));
            // The same divergence one field over (AMUX-4785). `ollama_yolo`
            // above matches ALL THREE spellings, so a worker carrying claude's
            // or gemini's yolo flag still launches with codex's — right
            // behaviour, wrong stored value, and every CC_FLAGS-reading view
            // then shows a flag this binary would reject. pre-AMUX-4785
            // provider swaps and toggle_yolo wrote exactly that shape, so this
            // WARN is how a residual worker announces itself to a /api/logs
            // sweep instead of waiting to be noticed (the two-fixes rule).
            if let Some(f) = PROVIDER_YOLO_FLAGS
                .iter()
                .find(|f| **f != "--dangerously-bypass-approvals-and-sandbox" && flags.contains(*f))
            {
                tracing::warn!(
                    session = %name,
                    cc_flags = %flags,
                    stored_yolo_flag = %f,
                    launched_yolo_flag = "--dangerously-bypass-approvals-and-sandbox",
                    "ollama worker's CC_FLAGS carries a yolo flag codex does not accept (launch substitutes codex's) — pre-AMUX-4785 provider swap or toggle_yolo"
                );
            }
            let mut opts = format!(
                " --oss --local-provider ollama --model {}",
                sh_quote(&model)
            );
            opts += " -c check_for_update_on_startup=false";
            if !opts.contains("--dangerously-bypass") && !opts.contains("-a ") {
                opts += if ollama_yolo {
                    " --dangerously-bypass-approvals-and-sandbox"
                } else {
                    " -a never"
                };
            }
            // Default codex sandbox is read-only; explicitly opt into workspace-write
            // so file editing actually works (matches the codex arm's same logic at
            // line ~4867; without this flag writes are OS-sandboxed away).
            if !ollama_yolo
                && !opts.contains("--dangerously-bypass")
                && !opts.contains("--sandbox")
                && !opts.contains("-s ")
            {
                opts += " --sandbox workspace-write";
            }
            // The global ~/.codex/config.toml commonly sets
            // model_reasoning_effort=xhigh, which HANGS local ollama models (they
            // have no extended-thinking path — a worker sits "Working" forever,
            // AH-81). Force low here so the SERVER launch path applies it. The
            // OllamaAdapter (static_providers.rs, 3fc489c) already does this, but
            // the launch goes through THIS arm, not the adapter's build_command —
            // the adapter-vs-launch-arm drift the launch-matches-adapter invariant
            // guards (AMUX-3155). Adding it here is what makes a dashboard- or
            // (post-AMUX-3164 convergence) CLI-launched ollama worker responsive.
            //
            // AND `low` IS A GUARANTEED FAILURE FOR A MODEL THAT CANNOT THINK
            // (AMUX-4611). qwen3-coder reports capabilities completion+tools and
            // no thinking; every turn died with `"qwen3-coder:30b-65k" does not
            // support thinking`, 32 occurrences in one 4-second exec, exit 1.
            //
            // Measured 2026-09-16 against codex-cli 0.153.4, one exec each:
            //   qwen3-coder (no thinking)  low -> FAIL 32x   none -> ok, replied
            //   qwen3-coder (no thinking)  minimal -> FAIL 32x
            //   qwen3-coder (no thinking)  OMITTED -> FAIL 32x
            //   qwen3:4b    (thinking)     low -> ok         none -> ok
            //
            // OMITTING IS NOT THE FIX, which is what the card proposed. The
            // global ~/.codex/config.toml sets model_reasoning_effort="medium",
            // so dropping the flag inherits medium and fails identically. The
            // value has to be explicit.
            //
            // `none` works for BOTH classes, so a probe-free constant is
            // tempting and is deliberately not taken: the only evidence that
            // `none` is SAFE for a thinking model is a one-token prompt that
            // exercises no reasoning. Switching thinking-capable models off
            // `low` would be changing behaviour on evidence that cannot see the
            // difference. So the capability decides, and each model keeps the
            // setting measured good for it.
            if !opts.contains("model_reasoning_effort") {
                let effort = ollama_reasoning_effort(&model).await;
                opts += &format!(" -c model_reasoning_effort={effort}");
            }
            if let Some(gr) = run_cmd(
                "git",
                &["-C", &work_dir, "rev-parse", "--show-toplevel"],
                OP_TIMEOUT,
            )
            .await
            {
                if gr.status.success() {
                    let root = String::from_utf8_lossy(&gr.stdout).trim().to_string();
                    if root != work_dir && !opts.contains(&root) {
                        opts += &format!(" --add-dir {}", sh_quote(&root));
                    }
                    let git_dir = format!("{root}/.git");
                    if Path::new(&git_dir).is_dir() && !opts.contains(&git_dir) {
                        opts += &format!(" --add-dir {}", sh_quote(&git_dir));
                    }
                }
            }
            format!("{base_bin}{opts}")
        }
        "opencode" => {
            // OpenCode (`opencode`). The interactive TUI launches in tmux; the
            // structured headless path is CliProvider::OpenCode. Do NOT fall
            // through to build_claude_cmd — that would launch `claude`.
            //
            // The opts are pure (opencode_launch_opts): yolo normalizes to
            // `--auto`, any `--model`/`-m` is dropped (the TUI rejects it —
            // measured 2026-10-25), and `--standalone` always rides so the
            // worker runs its own server with its own env (the scoped-context
            // channel + lane isolation; see the helper's doc).
            format!("{base_bin}{}", opencode_launch_opts(&flags, extra_flags))
        }
        // `--` ends the options, so a list-valued one cannot swallow the prompt.
        _ => build_claude_cmd(&cfg, &flags, &default_flags, &session_flag, extra_flags) + &rules_opts + &sandbox_opts
            + &(if launch_prompt.is_empty() { String::new() } else { format!(" -- {}", sh_quote(&launch_prompt)) }),
    };

    // Shell setup line (py:24532): unset Claude env markers, source profile,
    // cd, source the global agent credentials.
    let mut has_oauth = false;
    let mut shell_rc = String::new();
    if provider != "codex"
        && provider != "gemini"
        && provider != "ollama"
        && provider != "grok"
        && provider != "muse"
        && provider != "opencode"
    {
        shell_rc.push_str("unset CLAUDECODE CLAUDE_CODE_ENTRYPOINT; ");
        if let Ok(t) = std::fs::read_to_string(
            PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".claude.json"),
        ) {
            if let Ok(v) = serde_json::from_str::<Value>(&t) {
                has_oauth = py_truthy(&v["oauthAccount"]);
            }
        }
        // A subscription token saved by the dashboard's "Sign in with Claude"
        // is a subscription sign-in too: the worker uses it, not an API key.
        has_oauth = has_oauth || claude_subscription_token_saved();
        if has_oauth {
            shell_rc.push_str("unset ANTHROPIC_API_KEY; ");
        }
    }
    let home_dir = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let profile_rc = startup_profile_command(&home_dir, &work_dir);
    shell_rc.push_str(&profile_rc);
    let amux_env = home().join("amux.env");
    if amux_env.exists() {
        shell_rc.push_str(&format!(
            "set -a; source {} 2>/dev/null; set +a; ",
            sh_quote(&amux_env.to_string_lossy())
        ));
    } else {
        shell_rc.push_str(&format!("cd {}; ", sh_quote(&work_dir)));
    }
    // SCOPE LAYERS: global -> group(s) -> worker (AMUX-3106).
    //
    // `/api/scope` has advertised `env` at ["global","group","worker"] since the
    // cutover and the scope UI writes all three files (scope.rs `env_file`), but
    // launch sourced ONLY the global `amux.env` above — so setting anything at
    // group or worker level wrote a file that never reached the running session.
    // It saved, and it changed nothing. Same shape as the standing-order bug that
    // produced `scoped_setting_in`: that fixed the READ path for one key at a
    // time; this fixes DELIVERY of the whole layer into the process.
    //
    // Ordering is the mechanism, not a detail: `source` lets the LAST assignment
    // win, so global-then-group-then-worker yields worker > group > global —
    // exactly `scoped_setting_in`'s precedence. If the two ever disagreed, a key
    // would resolve one way when a gate read it and another way inside the lane's
    // shell, which is the kind of split nobody would think to look for.
    //
    // Groups come from CC_TAGS in the worker's own env file — the same source
    // `lane_groups` reads. Deliberately not a second spelling of "which groups
    // is this in".
    //
    // This is the prerequisite the connectors design names (docs/design/connectors.md,
    // "The one real gap"): scoping a connector to a worker has nowhere to land
    // until below-global scope actually reaches the worker.
    //
    // The global layer is sourced just above (unchanged, so its `cd` fallback
    // behaviour is untouched); scope_env_layers returns it too, so skip it here
    // rather than sourcing it twice.
    for f in scope_env_layers(&home(), name) {
        if f == amux_env {
            continue;
        }
        shell_rc.push_str(&format!(
            "set -a; source {} 2>/dev/null; set +a; ",
            sh_quote(&f.to_string_lossy())
        ));
    }
    shell_rc.push_str(&workspace_isolation_exports(name));
    shell_rc.push_str(&docker_vm_exports(name));
    shell_rc.push_str(&grpc_fork_safe_exports(name));
    shell_rc.push_str(&worker_cpu_budget_exports(name));
    shell_rc.push_str(&crate::tool_host::start_exports(&home(), name));
    // Profiles often prepend ~/.local/bin again. An isolated server with its
    // own installed CLI must put that CLI first AFTER profile/scope sourcing;
    // otherwise its workers silently call the unrelated main-server binary.
    let local_cli_dir = home().join("bin");
    if local_cli_dir.join("amux").is_file() {
        shell_rc.push_str(&format!(
            "export PATH={}:\"$PATH\"; ",
            sh_quote(&local_cli_dir.to_string_lossy())
        ));
    }
    shell_rc.push_str(&tmux_fleet_exports(name));
    if provider != "codex"
        && provider != "gemini"
        && provider != "ollama"
        && provider != "grok"
        && provider != "muse"
        && provider != "opencode"
        && has_oauth
    {
        shell_rc.push_str("unset ANTHROPIC_API_KEY; ");
    }
    // Settings writes provider keys to server.env at runtime. Reading that file
    // here is what makes the next worker actually inherit a key saved through
    // the UI; std::env still contains only the values captured at server boot.
    // Keep the values out of shell_rc/logs and pass them straight to tmux's
    // child environment.
    let runtime_provider_env = super::super::settings::runtime_provider_env(&home());
    let provider_value = |key: &str| {
        runtime_provider_env
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
    };
    let scheme = if std::env::args().any(|a| a == "--no-tls") {
        "http"
    } else {
        "https"
    };
    let endpoint = format!("{scheme}://localhost:{}", crate::config::canonical_port());
    let harness_env = if isolated {
        vec![]
    } else {
        worker_harness_env(name, &home(), &endpoint)
    };
    // Scoped env files may carry stale endpoint values. Export authoritative
    // routing after sourcing them, including when reusing an existing shell.
    for (key, value) in &harness_env {
        shell_rc.push_str(&format!("export {key}={}; ", sh_quote(value)));
    }
    if let Some(rc) = private_server_git_rc(&home(), &claude_home()) {
        shell_rc.push_str(&rc);
        tracing::info!(session = name, home = %home().display(), measured = true, n_considered = 1,
            verdict = "worker_git_credentials_scrubbed",
            "a worker of a non-primary server launched without the owner's git or GitHub credentials");
    }
    if !isolated {
        shell_rc.push_str(WORKER_SYSTEM_PATH_RC);
        if !std::env::var("PATH").unwrap_or_default().split(':').any(|d| d == "/usr/sbin") {
            tracing::info!(session = name, measured = true, n_considered = 1,
                verdict = "worker_path_system_dirs_added",
                "the server's PATH lacks /usr/sbin (launchd plist); the worker shell appends /usr/sbin and /sbin");
        }
    }
    if !isolated {
        tracing::info!(session=name, endpoint, home=%home().display(), measured=true,
            n_considered=harness_env.len(), verdict="worker_harness_routing",
            "worker CLI and hooks use the launching server home and endpoint");
    }
    let mut env_args: Vec<String> = Vec::new();
    // SCOPED CONTEXT, ENV CHANNEL (opencode). `worker_rules_args` above already
    // composed and wrote ~/.amux/rules/<name>.md for this launch; opencode
    // loads that file as ambient instructions through its merged inline
    // config. Every other provider carries its context in argv instead.
    let mut rules_env = worker_rules_env(name, &provider, isolated);
    // THE MODEL JOINS THAT SAME CONFIG — one env var, one writer. `--model`
    // cannot travel in argv (the TUI exits 1 on it), and two `-e` pairs for
    // OPENCODE_CONFIG_CONTENT would silently drop one of the two payloads, so
    // the model is merged into whatever the scoped-context channel produced.
    // opencode honours it: measured live 2026-10-27, `{"model": ...}` in this
    // env changed the TUI footer's model without any CLI flag.
    if let Some(model) = &opencode_model {
        let existing = rules_env
            .iter()
            .find(|(key, _)| key == "OPENCODE_CONFIG_CONTENT")
            .map(|(_, value)| value.as_str());
        let merged = opencode_config_content_with_model(existing, model);
        rules_env.retain(|(key, _)| key != "OPENCODE_CONFIG_CONTENT");
        rules_env.push(("OPENCODE_CONFIG_CONTENT".to_string(), merged));
        tracing::info!(session = name, provider = %provider, model = %model, measured = true,
            n_considered = 1, verdict = "opencode_model_routed",
            "the opencode TUI has no --model flag; the worker's model rides OPENCODE_CONFIG_CONTENT");
    }
    for (key, value) in rules_env {
        env_args.push("-e".into());
        env_args.push(format!("{key}={value}"));
    }
    // SECRET VALUES NEVER GO IN ARGV (AMUX-4803). Process arguments are
    // world-readable on macOS, and a tmux SERVER keeps the argv of the
    // new-session that created it for its whole lifetime — measured at 3d22h,
    // with `ps -axo command` showing `-e OPENAI_API_KEY=<full key>` to every
    // lane, script and diagnostic on the box. From there it reaches transcripts
    // and logs, which has already happened at least once.
    //
    // These are deferred to `tmux set-environment` after the session exists,
    // then imported into the pane's shell. That is not a new mechanism: the
    // auto-wake path ~70 lines below already does exactly this, and its comment
    // says why it works ("the typed command contains no values, so provider
    // keys cannot land in terminal history or pane logs").
    //
    // set-environment still passes the value as an argv element, but to a
    // SHORT-LIVED tmux client that exits immediately, not to the server process
    // that outlives it by days. That is the difference this fixes.
    let mut deferred_secrets: Vec<(String, String)> = Vec::new();
    if has_oauth {
        // Empty, so not a secret: it must stay in argv because it is what
        // SUPPRESSES an inherited key for an OAuth worker.
        env_args.push("-e".into());
        env_args.push("ANTHROPIC_API_KEY=".into());
    } else if let Some(v) = provider_value("ANTHROPIC_API_KEY") {
        deferred_secrets.push(("ANTHROPIC_API_KEY".into(), v));
    }
    if !matches!(
        provider.as_str(),
        "codex" | "gemini" | "ollama" | "grok" | "muse" | "opencode"
    ) {
        let key = (!has_oauth)
            .then(|| provider_value("ANTHROPIC_API_KEY"))
            .flatten();
        seed_claude_first_run(key.as_deref());
    }
    for k in ["OPENAI_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"] {
        if let Some(v) = provider_value(k) {
            deferred_secrets.push((k.to_string(), v));
        }
    }
    // Gemini CLI signed in with "gemini-api-key" reads GEMINI_API_KEY, else a key
    // it saved itself, and never GOOGLE_API_KEY alone: a server that keeps only
    // that one had every Gemini worker answer 401 from a stale saved key.
    if provider == "gemini" && provider_value("GEMINI_API_KEY").is_none_or(|v| v.is_empty()) {
        if let Some(v) = provider_value("GOOGLE_API_KEY").filter(|v| !v.is_empty()) {
            deferred_secrets.push(("GEMINI_API_KEY".into(), v));
        }
    }
    for k in [
        "ANTHROPIC_API_BASE",
        "GOOGLE_GENAI_USE_VERTEXAI",
        "GOOGLE_CLOUD_PROJECT",
        "GOOGLE_CLOUD_LOCATION",
    ] {
        if let Ok(v) = std::env::var(k) {
            if !v.is_empty() {
                env_args.push("-e".into());
                env_args.push(format!("{k}={v}"));
            }
        }
    }
    // The address the owner reaches this amux at, for links a worker hands out
    // (static_files/public_links.rs). Not a secret.
    if let Some(u) = crate::api::static_files::public_links::public_url(&home()) {
        env_args.push("-e".into());
        env_args.push(format!("AMUX_PUBLIC_URL={u}"));
    }

    // VAULT SECRETS (AMUX-5375): the worker's keys, worker > group > global,
    // decrypted here and handed over the same way as the provider keys above:
    // set-environment on the control socket, then imported BY NAME. They are
    // imported after the scope env files are sourced, so for its keys the
    // vault wins over a plaintext line that is still there mid-migration.
    // Keys delivered last launch and deleted since are unset.
    let (mut vault_values, vault_manifest) =
        match super::super::vault_secrets::deliver(&home(), name, super::super::vault_secrets::DeliveryPath::Launch) {
            Ok(d) => (d.values, d.manifest),
            Err(error) => {
                tracing::warn!(session = name, %error, measured = false, n_considered = 0,
                    verdict = "vault_delivery_failed",
                    "vault: secrets could not be resolved; the worker launches without them (AMUX-5375)");
                (Vec::new(), Default::default())
            }
        };
    // Contract rule 10 (AH-387): the lane's minted identity rides the vault
    // channel (set-environment, imported by name), so it never reaches argv or
    // a typed line, and a lane the rule left gets it unset as a stale key.
    // Every lane by default, isolated ones too: the token is environment, not
    // a prompt or a route, so isolation (A9) is unchanged, and an isolated
    // worker's own `amux` calls prove who they are like anyone else's.
    // The CLI's own OpenTelemetry (governance PR 9, cli_telemetry.rs): the
    // exporter's headers carry this token, so they ride the vault channel too;
    // the rest is plain configuration on the command line below. Isolated
    // workers get it the same way (A9: environment, not a prompt).
    let otel_plan = super::super::cli_telemetry::plan_for_launch(
        &home(), name, &provider, cfg.get("CC_TAGS").unwrap_or(""));
    let mut otel_prefix = String::new();
    // The hash before this mint: a start that finds the agent alive below
    // launches nothing and puts it back, so the running worker's token stays valid.
    let prior_token_hash = super::super::worker_identity::current_hash(&home(), name);
    let mut minted_token: Option<String> = None;
    if let Some(token) = super::super::worker_identity::mint(&home(), name) {
        minted_token = Some(token.clone());
        if let super::super::cli_telemetry::Plan::Wire { vars } = &otel_plan {
            vault_values.push((super::super::cli_telemetry::HEADERS_ENV.to_string(),
                super::super::cli_telemetry::headers_value(name, &token)));
            otel_prefix = super::super::cli_telemetry::command_prefix(vars);
        }
        vault_values.push((super::super::worker_identity::TOKEN_ENV.to_string(), token));
    }
    // Who this worker's commits say made them (governance PR 15,
    // agent_commit.rs): a per-worker bot author plus this host's id, so a
    // commit names its worker AND its host. Environment, not a prompt (A9).
    {
        let explicit = scoped_setting_in(&home(), name, "GIT_AUTHOR_NAME");
        vault_values.extend(super::super::agent_commit::launch_env(
            &home(), name, super::super::agent_commit::mode(), explicit.as_deref()));
    }
    let vault_keys: Vec<String> = vault_values.iter().map(|(k, _)| k.clone()).collect();
    // WHAT THE LAST LAUNCH DELIVERED lives in the tmux session itself
    // (AMUX_VAULT_KEYS, names only), not in worker meta: a create-time
    // autostart racing an explicit start overwrote a meta list with an empty
    // one, and a deleted key then survived the relaunch (caught by
    // e2e/chaos/vault-secrets.mjs). The session holds the values, so it is the
    // one record that cannot disagree with them.
    let mut stale_vault_keys: Vec<String> = Vec::new();
    // Names only, sh-safe by construction (valid_key admits [A-Z0-9_]).
    let vault_import = |target: &str, stale_vault_keys: &[String]| -> String {
        let mut line = session_env_import(target, &vault_keys);
        if !stale_vault_keys.is_empty() {
            if !line.is_empty() {
                line.push_str("; ");
            }
            line.push_str(&format!("unset {}", stale_vault_keys.join(" ")));
        }
        line
    };

    let tmux_sess = tmux_name(name);
    let Some(tmux_sessions) = (match fleet.take().filter(|_| one_step) { Some(f) => Some(f), None => tmux_sessions_measured().await }) else {
        tracing::warn!(session = name, caller, measured = false, n_considered = 1,
            verdict = "start_held_tmux_unanswered",
            "tmux stopped answering during the start, so the worker was left as it is");
        return shell_start_failed(name, TMUX_UNANSWERED_START);
    };
    let tmux_exists = tmux_sessions.contains(&tmux_sess);
    if tmux_exists {
        // A stopped worker keeps its tmux session and shell. Updating
        // server.env and pressing Start must not reuse the credentials that
        // shell inherited before the PATCH. Refresh tmux's session environment
        // now; the shell imports it below without ever printing a value.
        // Bound as `st`, not `target`: tests/tmux_target_audit.rs whitelists the
        // literal expressions ["st","pt","stq","ptq"] as a `-t` argument, so a
        // correctly-derived target under any other name fails the audit. The
        // VALUE was already exact here (st() is session_target(tmux_name(..)),
        // i.e. "=amux-<n>"); only the binding's name was outside the list, and
        // `let pt = pane_target(sess)` a few thousand lines down is the same
        // convention.
        let st = st(name);
        for (key, value) in &harness_env {
            if !tmux(&["set-environment", "-t", &st, key, value])
                .await
                .is_some_and(|o| o.status.success())
            {
                tracing::warn!(
                    session = name,
                    key,
                    measured = true,
                    n_considered = 1,
                    verdict = "worker_harness_refresh_failed",
                    "worker routing environment was not refreshed"
                );
                return (
                    false,
                    format!("could not refresh worker routing variable {key}"),
                );
            }
        }
        for key in super::super::settings::PROVIDER_ENV_KEYS {
            let value = if has_oauth && key == "ANTHROPIC_API_KEY" {
                None
            } else {
                provider_value(key)
            };
            let refreshed = match value.as_deref() {
                Some(value) => tmux(&["set-environment", "-t", &st, key, value]).await,
                None => tmux(&["set-environment", "-u", "-t", &st, key]).await,
            };
            // WHICH failure, not just that one happened (AF-592). `tmux()` is
            // `Option<Output>` and carries three distinct outcomes that the old
            // `.map(|o| o.status.success()).unwrap_or(false)` collapsed into
            // one sentence: the command never ran (spawn failure or the 5s
            // OP_TIMEOUT), or it ran and refused with a reason on stderr.
            //
            // Measured 2026-09-08 11:49:19: one POST /api/sessions/
            // amux-frustrations/send answered 500 "auto-wake failed: could not
            // refresh ANTHROPIC_API_KEY for the existing tmux session" after
            // 27.2s, and nothing distinguished a hung tmux from a refusal. The
            // server log carried no line for it at all, so the only trace was
            // the HTTP body, and the body named the operation and no cause.
            let why = match &refreshed {
                None => format!(
                    "tmux did not answer within {}s (spawn failure or timeout)",
                    OP_TIMEOUT.as_secs()
                ),
                Some(out) if !out.status.success() => {
                    // The VALUE never appears here. `set-environment` takes it
                    // as an argv element, so a tmux error that echoes its own
                    // command line could carry a live API key onto stderr and
                    // into an HTTP body. Scrub it rather than trusting tmux's
                    // phrasing.
                    let mut err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    if let Some(v) = value.as_deref() {
                        if !v.is_empty() {
                            err = err.replace(v, "<redacted>");
                        }
                    }
                    let code = out.status.code().unwrap_or(-1);
                    if err.is_empty() {
                        format!("tmux exited {code}")
                    } else {
                        format!("tmux exited {code}: {err}")
                    }
                }
                Some(_) => String::new(),
            };
            if !why.is_empty() {
                tracing::warn!(
                    target: "session",
                    verdict = "tmux_env_refresh_failed",
                    session = name, key, why = %why,
                    "could not refresh a provider key for an existing tmux session"
                );
                return (
                    false,
                    format!("could not refresh {key} for the existing tmux session: {why}"),
                );
            }
        }
        for (key, value) in &vault_values {
            if !tmux(&["set-environment", "-t", &st, key, value]).await.is_some_and(|o| o.status.success()) {
                tracing::warn!(session = name, key, measured = true, n_considered = 1,
                    verdict = "vault_env_refresh_failed",
                    "vault: a secret could not be handed to the existing tmux session (AMUX-5375)");
            }
        }
        let prev = tmux(&["show-environment", "-t", &st, "AMUX_VAULT_KEYS"]).await
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        stale_vault_keys = prev
            .strip_prefix("AMUX_VAULT_KEYS=")
            .unwrap_or("")
            .split(',')
            .filter(|k| !k.is_empty() && super::super::vault_secrets::valid_key(k).is_ok() && !vault_keys.iter().any(|v| v == k))
            .map(str::to_string)
            .collect();
        for key in &stale_vault_keys {
            let _ = tmux(&["set-environment", "-u", "-t", &st, key]).await;
        }
        let _ = tmux(&["set-environment", "-t", &st, "AMUX_VAULT_KEYS", &vault_keys.join(",")]).await;
    }
    // Setup completion and launch admission share one receipt-based transport.
    // Never submit the next line after a timeout or a failed tmux operation.
    let shell_deadline = tokio::time::Instant::now() + SHELL_STARTUP_TIMEOUT;
    macro_rules! shell_step {
        ($line:expr, $launch:expr) => {
            if let Err(error) = startup_shell_command(name, $line, $launch, shell_deadline).await {
                return shell_start_failed(name, &error);
            }
        };
    }
    // `new-session` up to its command, kept for the one-step launch below.
    let mut one_step_args: Vec<String> = Vec::new();
    if tmux_exists {
        // Reuse the surviving tmux session (py:24589).
        let output = tmux_capture(name, 10).await;
        // Everything below interrupts or kills the pane. The is_running check at
        // the top said this worker was gone, so a visible agent with a live
        // process is a disagreement, and the process table wins.
        if agent_ui_visible(&strip_ansi(&output)) && pane_has_live_child(name).await == Some(true)
        {
            tracing::warn!(session = name, caller, measured = true, n_considered = 1,
                verdict = "start_found_live_worker",
                "start found the agent alive in its pane; left it running");
            if let Some(minted) = minted_token.as_deref() {
                super::super::worker_identity::restore_hash(&home(), name, minted, prior_token_hash.as_deref());
            }
            update_meta(name, &[("boot_readiness_pending", json!(false))]);
            return (true, "already running".into());
        }
        if at_shell_prompt(&strip_ansi(&output)) {
            send_key(name, "C-c").await;
            sleep_ms(100).await;
            send_key(name, "C-u").await;
            sleep_ms(100).await;
            shell_step!("HISTFILE=/dev/null", false);
            shell_step!(&format!("cd {}", sh_quote(&work_dir)), false);
        } else {
            send_key(name, "C-c").await;
            sleep_ms(3000).await;
            let out2 = tmux_capture(name, 10).await;
            if !at_shell_prompt(&strip_ansi(&out2)) {
                let ptq = pt(name);
                let sh = user_shell();
                let _ = tmux(&["respawn-pane", "-k", "-t", &ptq, &sh]).await;
                sleep_ms(1000).await;
                shell_step!(&shell_rc, false);
            } else {
                send_key(name, "C-u").await;
                sleep_ms(100).await;
                shell_step!("HISTFILE=/dev/null", false);
                shell_step!(&format!("cd {}", sh_quote(&work_dir)), false);
            }
        }
        // `tmux set-environment` changes what future pane processes inherit;
        // this shell already exists. Import the session environment through
        // tmux's shell-escaped output. The typed command contains no values,
        // so provider keys cannot land in terminal history or pane logs.
        let target = st(name);
        shell_step!(
            &format!(
                "eval \"$(tmux show-environment -s -t {})\"",
                sh_quote(&target)
            ),
            false
        );
        // A surviving tmux shell can retain an obsolete provider PATH. Refresh
        // the same user profile used by fresh startup, then discard shell caches.
        // No provider flags, sandbox permissions, or trust settings change.
        shell_step!(&profile_rc, false);
        // Scope settings and workspace isolation, as a fresh start applies them.
        shell_step!(&surviving_shell_scope_rc(name), false);
        let vault_line = vault_import(&target, &stale_vault_keys);
        if !vault_line.is_empty() {
            shell_step!(&vault_line, false);
        }
        // The surviving shell skips shell_rc, so give it the same isolated
        // server CLI priority as a fresh shell after the environment import.
        if local_cli_dir.join("amux").is_file() {
            shell_step!(
                &format!(
                    "export PATH={}:\"$PATH\"",
                    sh_quote(&local_cli_dir.to_string_lossy())
                ),
                false
            );
        }
    } else {
        // Fresh tmux session hosting the user's login shell (py:24647).
        //
        // Guarded HERE, at the creation site, rather than at the top of
        // start_session. The two tests that reach this function are both
        // asserting that a PAUSED lane is refused, and a guard placed earlier
        // would answer them with its own message and break an assertion that
        // has nothing to do with tmux. Creating the session is also the step
        // that did the damage; everything above this point either reads tmux or
        // touches a session that already exists.
        if let Err(error) = crate::backend::tmux_health::spawn_allowed_here() {
            return (false, error);
        }
        // A server that just listed sessions exists: nothing to decide.
        let create_server = if one_step && !tmux_sessions.is_empty() { false } else {
            match crate::backend::tmux_health::may_create_server().await {
                Ok(allowed) => allowed,
                Err(error) => return (false, error),
            }
        };
        let cols = tmux_cols();
        let rows = tmux_rows();
        let mut args: Vec<String> = vec![
            "new-session".into(),
            "-d".into(),
            "-s".into(),
            tmux_sess.clone(),
            "-n".into(),
            name.into(),
            "-c".into(),
            work_dir.clone(),
            "-x".into(),
            cols,
            "-y".into(),
            rows,
        ];
        if !create_server {
            args.insert(0, "-N".into());
        }
        // ISOLATED (AMUX-3232): a raw agent is "just tmux plus Claude Code". The
        // amux harness reaches a lane through these four env vars. AMUX_SESSION
        // and AMUX_URL are what the global Claude Code hooks
        // (Stop/UserPromptSubmit/PostToolUse self-report) and every `amux`
        // command key on, so NOT injecting them is the root-cause suppression:
        // the hooks no-op, board attribution has no session to name, and the
        // session cannot discover the fleet. The OWNER still peeks/sends because
        // amux drives the pane with send-keys + capture from OUTSIDE, which needs
        // nothing set inside the session. Suppressing at the injection point (not
        // downstream) is why a better model does not route around it.
        if isolated {
            tracing::info!(
                session = %name,
                identity_env = ISOLATED_IDENTITY_ENV,
                verdict = "isolated_spawn_identity_only",
                "spawn: ISOLATED worker, amux harness suppressed (no AMUX_SESSION/AMUX_URL/AMUX_WORKER env, no --mcp-config; its name is in AMUX_ISOLATED_WORKER as identity only); owner peek/send still work, peers cannot discover or target it"
            );
        } else {
            for (key, value) in &harness_env {
                args.extend(["-e".into(), format!("{key}={value}")]);
            }
        }
        args.extend(env_args.iter().cloned());
        if one_step {
            one_step_args = args;
        } else {
        args.push(user_shell());
        let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
        match run_cmd("tmux", &args_ref, Duration::from_secs(10)).await {
            Some(o) if o.status.success() => {}
            Some(o) => return (false, String::from_utf8_lossy(&o.stderr).into_owned()),
            None => return (false, TMUX_TIMED_OUT.into()),
        }
        let stq = st(name);
        let _ = tmux(&["set-option", "-t", &stq, "remain-on-exit", "on"]).await;
        let _ = tmux(&["set-option", "-t", &stq, "allow-rename", "off"]).await;
        let _ = tmux(&["set-window-option", "-t", &stq, "automatic-rename", "off"]).await;
        let _ = tmux(&["rename-window", "-t", &stq, name]).await;
        // The secrets kept out of argv above, handed over the tmux control
        // socket and then imported by the shell (AMUX-4803). Order matters:
        // set-environment changes what the SESSION carries, and this shell is
        // already running, so the import below is what actually gives the
        // provider its key. Same two steps, same order, as the auto-wake path.
        for (key, value) in &deferred_secrets {
            let _ = tmux(&["set-environment", "-t", &stq, key, value]).await;
        }
        if !deferred_secrets.is_empty() {
            shell_step!(
                &format!("eval \"$(tmux show-environment -s -t {})\"", sh_quote(&stq)),
                false
            );
        }
        for (key, value) in &vault_values {
            // Tried again: the worker would otherwise run without it and nobody would know why.
            let (mut handed, mut why) = (false, String::new());
            for wait in [0, 200, 1000] {
                sleep_ms(wait).await;
                let out = tmux(&["set-environment", "-t", &stq, key, value]).await;
                handed = out.as_ref().is_some_and(|o| o.status.success());
                if handed {
                    break;
                }
                why = out.map_or_else(|| "no answer in time".into(), |o| String::from_utf8_lossy(&o.stderr).trim().replace(value.as_str(), "<redacted>"));
            }
            if !handed {
                tracing::warn!(session = name, key, %why, measured = true, n_considered = 1,
                    verdict = "vault_env_refresh_failed",
                    "vault: a secret could not be handed to the new tmux session (AMUX-5375)");
            }
        }
        let _ = tmux(&["set-environment", "-t", &stq, "AMUX_VAULT_KEYS", &vault_keys.join(",")]).await;
        shell_step!(&shell_rc, false);
        let vault_line = vault_import(&stq, &stale_vault_keys);
        if !vault_line.is_empty() {
            shell_step!(&vault_line, false);
        }
        }
    }
    // What this process now holds, by item id and version (never a value), so
    // the Vault can say which running workers need a restart after a rotation.
    super::super::vault_secrets::record_running(&home(), name, &vault_manifest);
    if !one_step && has_oauth && provider != "codex" && provider != "gemini" && provider != "grok" && provider != "muse" {
        shell_step!("unset ANTHROPIC_API_KEY", false);
    }
    // Startup profiles and scoped environment files may change directory.
    // Pin the actual provider invocation to the resolved workspace, even when
    // an earlier shell setup line was delayed by interactive initialization.
    // Passive status identity survives raw-mode routing scrubbing. It grants no
    // board, prompt, or automation capability. Bind it before the first hook.
    let status_launch = if matches!(provider.as_str(), "codex" | "claude" | "gemini") {
        match super::super::native_status::begin_launch(name, &provider) {
            Ok(launch) => Some(launch),
            Err(error) => {
                tracing::warn!(session=name, %error, verdict="status_observer_launch_failed", "using process/transcript status fallback");
                None
            }
        }
    } else {
        None
    };
    let observer_prefix = if let Some((run, _)) = &status_launch {
        format!(
            "AMUX_STATUS_WORKER={} AMUX_STATUS_RUN_ID={} AMUX_STATUS_HOME={} AMUX_STATUS_URL={} ",
            sh_quote(name),
            sh_quote(run),
            sh_quote(&home().to_string_lossy()),
            sh_quote(&format!(
                "https://localhost:{}",
                crate::config::canonical_port()
            ))
        )
    } else {
        String::new()
    };
    let inner = format!("{observer_prefix}{otel_prefix}{cmd}");
    // The customer boundary (governance PR 17, customer_isolation.rs): a
    // worker in a boundary group runs its CLI inside a mount namespace that
    // holds its group's folders and nothing else of the home. Only boundary
    // workers are touched; report mode (the default) only records the plan.
    // Configuration, not a prompt, so isolated workers get it too (A9).
    let inner = match super::super::customer_isolation::wrap(&home(), name, std::path::Path::new(&work_dir), &inner) {
        Ok(Some(wrapped)) => wrapped,
        Ok(None) => inner,
        Err(why) => {
            tracing::warn!(session = name, measured = true, n_considered = 1,
                verdict = "customer_isolation_start_refused", %why,
                "a boundary worker was not started: no isolation runner (governance PR 17)");
            return (false, why);
        }
    };
    let cmd = provider_command_in_workspace(&work_dir, &inner, isolated.then_some(name));
    // Typed into a shell, a sealed worker's CLI closes that shell when it ends (see OneStep::sealed).
    let closes = if one_step || !super::super::customer_isolation::sealed(&home(), name) { "" } else { "; exit" };
    let cmd = cmd + closes;
    tracing::info!(session = name, cwd = %work_dir, verdict = "provider_launch_workspace_pinned",
        "launching provider in resolved worker workspace");
    // Snapshot muse's session directory BEFORE the process exists, so the set
    // that appears during launch is exactly the set this start created. Scanning
    // only afterwards could not tell a session this lane just opened from one a
    // different lane opened a second earlier.
    let muse_before = if provider == "muse" && meta_str(&meta, "muse_session_id").is_empty() {
        muse_scan_sessions(&muse_sessions_root())
    } else {
        std::collections::BTreeMap::new()
    };
    // An observed childless shell -> live child transition proves this launch
    // is fresh even when a resumed provider redraws an identical transcript.
    let launch_was_childless = one_step || pane_has_live_child(name).await == Some(false);
    // Launch the provider command.
    let mut launched = false;
    if one_step {
        let fresh = session_flag.contains("--resume").then(|| {
            let inner = format!("{observer_prefix}{otel_prefix}{}", build_claude_cmd(&cfg, &flags, &default_flags, &format!("--name {}", sh_quote(name)), extra_flags)
                + &rules_opts + &sandbox_opts + &(if launch_prompt.is_empty() { String::new() } else { format!(" -- {}", sh_quote(&launch_prompt)) }));
            super::super::customer_isolation::wrap(&home(), name, std::path::Path::new(&work_dir), &inner)
                .map(|w| provider_command_in_workspace(&work_dir, &w.unwrap_or(inner), isolated.then_some(name)))
        });
        let fresh = match fresh.transpose() {
            Ok(f) => f,
            Err(why) => return (false, why),
        };
        if let Err(error) = launch_in_one_step(name, one_step_args, &deferred_secrets, &shell_rc, &vault_values, has_oauth, &cmd, fresh.as_deref()).await {
            return shell_start_failed(name, &error);
        }
        launched = true;
        tracing::info!(session = name, caller, ms = started_at.elapsed().as_millis() as u64, with_prompt = !launch_prompt.is_empty(),
            resumed = fresh.is_some(), measured = true, n_considered = 1, verdict = "terminal_started_in_one_step",
            "a terminal reached its CLI in one tmux call");
    } else {
        shell_step!(&cmd, true);
    }
    // Wait for the agent UI (py:24717).
    for i in 0..(if one_step { 0 } else { 20 }) {
        sleep_ms(500).await;
        let out = tmux_capture(name, 10).await;
        if !out.is_empty() {
            let clean = strip_ansi(&out);
            if agent_ui_visible(&clean) {
                launched = true;
                break;
            }
            if i >= 10 && at_shell_prompt(&clean) {
                break;
            }
            if i >= 6 && at_resume_picker(&clean) {
                break;
            }
        }
    }
    // Learn the muse session id (see muse_pick_session). Only on a FIRST start:
    // once stored, the id is the resume key and must never be overwritten by a
    // later scan.
    if provider == "muse" && meta_str(&meta, "muse_session_id").is_empty() {
        let after = muse_scan_sessions(&muse_sessions_root());
        let new: Vec<(String, Option<String>)> = after
            .iter()
            .filter(|(id, _)| !muse_before.contains_key(id.as_str()))
            .map(|(id, dir)| (id.clone(), muse_session_workspace(dir)))
            .collect();
        match muse_pick_session(&new, &work_dir) {
            Ok(id) => {
                tracing::info!(session = %name, muse_session_id = %id, "muse session id learned");
                meta.insert("muse_session_id".into(), json!(id));
                save_meta(name, &meta);
            }
            Err(why) => {
                // Not fatal, and deliberately loud: the lane works, it just will
                // not RESUME. Silence here would look identical to a stored id
                // until the next start quietly opened a second conversation.
                tracing::warn!(
                    session = %name, why = %why,
                    "muse session id not stored; the next start will open a FRESH conversation"
                );
            }
        }
    }
    // A CLI that printed an error and exited did not start, whatever its
    // provider: the change that restarted it was recorded as applied while the
    // worker sat at a shell prompt (short-form-videos, 2026-12-17). Both signs
    // are required, so a slow boot is never called a failure.
    if !launched && provider != "claude" && pane_has_live_child(name).await == Some(false) {
        let screen = strip_ansi(&tmux_capture(name, 12).await);
        if at_shell_prompt(&screen) {
            let said = exit_error_line(&screen);
            tracing::warn!(session = name, provider = %provider, said = %said, measured = true, n_considered = 1,
                verdict = "provider_exited_at_launch", "the provider CLI exited instead of starting");
            return (false, if said.is_empty() { format!("{} exited instead of starting", provider_label(&provider)) }
                else { format!("{} exited instead of starting: {said}", provider_label(&provider)) });
        }
    }
    if !launched && !skip_conv_id && provider == "claude" {
        let mut out_check = strip_ansi(&tmux_capture(name, 10).await);
        if at_resume_picker(&out_check) {
            // Escape ONLY on a positive picker match (the ⌕ glyph + picker
            // text, at_resume_picker) — never on a mere launch timeout. A slow
            // boot (MCP startup) exhausts the watch loop looking exactly like
            // this branch's entry condition, and an Escape/C-c fired into a
            // healthy booting TUI kills it (2026-08-09 hardening).
            send_key(name, "Escape").await;
            sleep_ms(500).await;
            send_key(name, "C-c").await;
            sleep_ms(2000).await;
            for _ in 0..10 {
                let o = strip_ansi(&tmux_capture(name, 10).await);
                if at_shell_prompt(&o) {
                    break;
                }
                sleep_ms(500).await;
            }
            meta.remove("cc_session_name");
            meta.remove("cc_conversation_id");
            save_meta(name, &meta);
            out_check = strip_ansi(&tmux_capture(name, 10).await);
        } else if !at_shell_prompt(&out_check) && pane_has_live_child(name).await == Some(true) {
            // Not a picker, not a shell, and the pane's shell HAS a child:
            // claude is alive but its UI was not recognized within the watch
            // window (slow MCP boot, an unrecognized frame). Give it one more
            // window instead of falling through to a retry that would C-c a
            // healthy process. Scrape says nothing; the process table says
            // running — trust the process table (ethos rule 7: positive
            // evidence over a timed-out detector).
            for _ in 0..10 {
                sleep_ms(500).await;
                let o = strip_ansi(&tmux_capture(name, 10).await);
                if agent_ui_visible(&o) {
                    launched = true;
                    break;
                }
                if at_shell_prompt(&o) {
                    break;
                }
            }
            out_check = strip_ansi(&tmux_capture(name, 10).await);
        }
        // Retype only on POSITIVE evidence claude is gone: the frame reads as
        // a shell prompt AND the pane shell is childless. at_shell_prompt
        // alone can false-positive on TUI frames whose bottom lines end in
        // '%'/'$' (context-percent status lines), and a C-c + full command
        // retyped into a live claude becomes a garbage prompt to the model.
        if !launched && at_shell_prompt(&out_check) && pane_has_live_child(name).await != Some(true)
        {
            // --resume failed: fresh start with --name (py:24762).
            meta.remove("cc_session_name");
            meta.remove("cc_conversation_id");
            note_conversation_lost(name, &mut meta, Some("resume_failed"));
            save_meta(name, &meta);
            send_key(name, "C-c").await;
            sleep_ms(100).await;
            send_key(name, "C-u").await;
            sleep_ms(100).await;
            let fresh_flag = format!("--name {}", sh_quote(name));
            let inner_fresh = format!(
                "{observer_prefix}{}",
                build_claude_cmd(&cfg, &flags, &default_flags, &fresh_flag, extra_flags)
                    + &rules_opts
                    + &sandbox_opts
            );
            // The fresh start stays inside the same customer boundary (PR 17):
            // a failed resume must not be the way out of it.
            let inner_fresh = match super::super::customer_isolation::wrap(
                &home(), name, std::path::Path::new(&work_dir), &inner_fresh)
            {
                Ok(Some(wrapped)) => wrapped,
                Ok(None) => inner_fresh,
                Err(why) => return (false, why),
            };
            let cmd_fresh = provider_command_in_workspace(&work_dir, &inner_fresh, isolated.then_some(name)) + closes;
            shell_step!(&cmd_fresh, true);
            for _ in 0..10 {
                sleep_ms(500).await;
                let out2 = tmux_capture(name, 10).await;
                if !out2.is_empty() && agent_ui_visible(&strip_ansi(&out2)) {
                    launched = true;
                    break;
                }
            }
            if !launched {
                let out3 = strip_ansi(&tmux_capture(name, 10).await);
                if at_shell_prompt(&out3) {
                    meta.insert(
                        "start_error".into(),
                        json!("both resume and fresh start failed"),
                    );
                    save_meta(name, &meta);
                    let why = launch_error_excerpt(&out3).map(|e| format!(": {e}")).unwrap_or_default();
                    return (false, format!("Claude failed to start{why}"));
                }
            }
        }
    }
    // CODEX SELF-UPDATE EXIT (AMUX-2921, observed live 2026-08-11): on a
    // version bump codex updates itself via npm, prints "🎉 Update ran
    // successfully! Please restart Codex." and EXITS — the launch watch
    // times out on a bare shell and the lane is dead while start_session
    // reports started. Relaunch ONCE, gated on the positive marker AND a
    // childless shell — never on the timeout alone, which is the same
    // no-blind-retype rule the claude fallback above follows (a retype into
    // a live TUI is a garbage prompt to the model).
    if !launched && provider == "codex" {
        let o = strip_ansi(&tmux_capture(name, 30).await);
        if o.contains("Update ran successfully")
            && at_shell_prompt(&o)
            && pane_has_live_child(name).await != Some(true)
        {
            tracing::warn!(session = %name,
                "codex self-updated and exited on launch — relaunching once");
            emit_event(
                state,
                name,
                "session.codex_update_relaunch",
                Some(json!({"detected_by": "start_session"})),
                None,
                "start_session",
            )
            .await;
            shell_step!(&cmd, true);
            let mut relaunched = false;
            for _ in 0..20 {
                sleep_ms(500).await;
                let o2 = strip_ansi(&tmux_capture(name, 10).await);
                if agent_ui_visible(&o2) {
                    relaunched = true;
                    break;
                }
            }
            if !relaunched {
                // The one relaunch did not take either — say so durably
                // instead of reporting a started lane that is a dead shell.
                tracing::warn!(session = %name,
                    "codex relaunch after self-update did not reach the UI");
                meta.insert(
                    "start_error".into(),
                    json!("codex exited after self-update; relaunch did not reach the UI"),
                );
                save_meta(name, &meta);
            }
        }
    }
    if !one_step && !provider_start_confirmed(launched, pane_has_live_child(name).await) {
        // Quote what the provider printed as it died. Without it the owner saw
        // only this sentence and retried a resume 8 times while every launch
        // hit `spawn .../codex ENOENT` (short-form-videos, 2026-12-15).
        let tail = strip_ansi(&tmux_capture(name, 40).await);
        let error = match launch_error_excerpt(&tail) {
            Some(why) => format!("provider launch ended without a live process or confirmed UI: {why}"),
            None => "provider launch ended without a live process or confirmed UI".to_string(),
        };
        return shell_start_failed(name, &error);
    }
    // Stream output to the session log (py:24800).
    let _ = std::fs::create_dir_all(logs_dir());
    let lp = log_path(name);
    {
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&lp)
        {
            let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S");
            let _ = f.write_all(format!("\n\n=== Session started: {ts} ===\n\n").as_bytes());
        }
    }
    let ptq = pt(name);
    let pipe_cmd = log_pipe_for(&tmux_name(name), &lp);
    // NO `-o` here. tmux's `-o` means "only open a pipe if none exists", and
    // its implementation closes the existing pipe and then declines to open a
    // replacement — i.e. on an ALREADY-PIPED pane it is a toggle OFF. Starting
    // a session whose pane was still piped therefore DISABLED its logging,
    // silently and with a success exit code. Measured on tmux 3.6a: arm ->
    // pane_pipe=1, arm again with -o -> pane_pipe=0, again -> 1. Half the live
    // fleet (29 of 60 panes) was sitting unpiped from exactly this. Plain
    // `pipe-pane` is what we want and is idempotent: tmux closes any existing
    // pipe before running the new command, so re-arming is always safe.
    if !one_step {
        let _ = tmux(&["pipe-pane", "-t", &ptq, &pipe_cmd]).await;
    }
    meta.remove("start_error");
    meta.remove("start_failure");
    // Read by `resume_mode_answer` while this launch settles.
    let from_idle = meta.remove("idle_stopped_at").is_some_and(|v| v.as_i64().unwrap_or(0) > 0);
    meta.insert("resumed_from_idle_stop".into(), json!(from_idle));
    meta.remove("idle_stop_reason");
    meta.insert(
        "boot_fresh_launch".into(),
        json!(launch_was_childless && launched && (one_step || pane_has_live_child(name).await == Some(true))),
    );
    meta.insert(
        "last_started".into(),
        json!(status_launch
            .as_ref()
            .map(|(_, ts)| *ts as i64)
            .unwrap_or_else(now_i64)),
    );
    // The launch directory is runtime identity, including when a saved active
    // task overrides the worker's general configured checkout.
    meta.insert("cc_cwd".into(), json!(work_dir));
    let count = meta
        .get("start_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    meta.insert("start_count".into(), json!(count + 1));
    // gs12 review finding 12: record the model and compaction window this
    // launch resolved, and WARN when the window shrank against the last one.
    // Passive observation of the provider's own settings, so it runs for
    // isolated workers too; it sends nothing and changes nothing.
    if provider == "claude" {
        let model = {
            let m = extract_model_from_flags(&flags);
            if m.is_empty() { extract_model_from_flags(&default_flags) } else { m }
        };
        let prev_model = meta_str(&meta, "launch_model");
        let prev_window = meta.get("launch_compact_window").and_then(Value::as_u64);
        for (k, v) in super::super::launch_context::record_launch(name, &model, &work_dir, &claude_home(), &prev_model, prev_window) {
            meta.insert(k.into(), v);
        }
    }
    // Keep pending identity until the durable steering queue accepts it. The
    // session.started row is the generation shared with board-drive; both
    // producers use exactly the same generation/card delivery id.
    let pending_resume = !isolated
        && (meta.contains_key("pending_structured_resume")
            || meta.contains_key("pending_log_reload")
            || pending_context.is_some());
    let context = pending_context.or_else(|| {
        pending_resume
            .then(|| {
                state.store.read().ok().and_then(|conn| {
                    resume_context_from_state(&conn, name, &meta_str(&meta, "cc_cwd"), &work_dir)
                        .ok()
                })
            })
            .flatten()
    });
    if pending_resume && context.is_none() {
        tracing::warn!(
            session = name,
            verdict = "swap_resume_context_missing",
            "worker started but structured resume context is unresolved; pending identity retained"
        );
        return (
            false,
            "started, but durable resume context is unresolved".into(),
        );
    }
    let reason = meta_str(&meta, "pending_structured_resume_reason");
    let token = meta
        .get("pending_structured_resume_token")
        .cloned()
        .unwrap_or_else(|| json!(ulid::Ulid::new().to_string()));
    if let Some(context) = &context {
        meta.insert("pending_structured_resume".into(), json!(now_i64()));
        meta.insert("pending_structured_resume_context".into(), json!(context));
        meta.insert("pending_structured_resume_token".into(), token.clone());
    }
    // `meta` was loaded before the launch watch. The worker-resources job may
    // have recorded the new Claude's config folder since; saving this copy
    // without it sent every transcript reader to ~/.claude (2026-11-24,
    // feature-orchestrator: "Load earlier output" answered 404).
    if let Some(folder) = load_meta(name).get(super::super::claude_config::META_KEY) {
        meta.insert(super::super::claude_config::META_KEY.into(), folder.clone());
    }
    if let Err(error) = save_resume_meta(name, &meta) {
        tracing::warn!(session = name, %error, verdict = "swap_context_persist_failed",
            "started worker retains recovery requirement; metadata commit failed");
        return (
            false,
            "started, but durable resume context is unresolved".into(),
        );
    }
    let started_key = format!("session-started:{name}:{}", ulid::Ulid::new());
    emit_event(
        state,
        name,
        "session.started",
        Some(json!({
            "resumed": !meta_str(&meta, "cc_conversation_id").is_empty(),
            "resume_context": context, "resume_token": token, "resume_reason": reason,
            "caller": caller,
        })),
        Some(started_key.clone()),
        "start_session",
    )
    .await;
    if caller == "unattributed" {
        tracing::warn!(session = name, caller, measured = true, n_considered = 1,
            verdict = "session_start_unattributed",
            "a worker started through a bare start_session call; use start_session_as to name the caller");
    } else {
        tracing::info!(session = name, caller, measured = true, n_considered = 1,
            verdict = "session_started_by", "worker started");
        // What a later stop reads: by then a provider change has already
        // rewritten the config to the next provider.
        update_meta(name, &[("launched_provider", json!(provider))]);
    }
    let generation = state.store.read().ok().and_then(|conn| {
        conn.query_row(
            "SELECT id FROM session_events WHERE idem=?1",
            [&started_key],
            |row| row.get::<_, i64>(0),
        )
        .ok()
    });
    let Some(generation) = generation else {
        tracing::warn!(
            session = name,
            verdict = "swap_generation_uncommitted",
            "session.started was not committed; resume remains pending and was not consumed"
        );
        return (
            false,
            "started, but durable resume context is unresolved".into(),
        );
    };
    if let Some(context) =
        context.filter(|_| !isolated)
    {
        if let Err(error) = enqueue_generation_resume(state, &context, generation, &reason).await {
            tracing::warn!(session = name, %error, generation, verdict = "swap_resume_enqueue_failed",
                "worker started; recovery remains pending for the next board-drive retry");
        }
    }
    // Standing instruction re-send (py:24833). Board digest briefing: gap.
    let instr = meta_str(&load_meta(name), "instructions")
        .trim()
        .to_string();
    if !isolated && !instr.is_empty() {
        let st2 = state.clone();
        let n = name.to_string();
        queue_start_prompt(st2, n, instr, SendOrigin::Owner).await;
    }
    (true, "started".into())
}

/// Codex shows its own sign-in picker until its home holds a login, even with OPENAI_API_KEY in
/// the worker's environment. A customer who saved an OpenAI key in Settings therefore met
/// "Sign in with ChatGPT / Provide your own API key" on their first Codex worker (amux Cloud e2e,
/// 2026-10-18). With a saved key and no Codex login, log Codex in with that key before launch.
/// The key reaches `codex login --with-api-key` on stdin, never argv or the pane.
pub(super) async fn codex_login_with_saved_key(name: &str) {
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".codex"));
    let key = super::super::settings::runtime_provider_env(&home())
        .into_iter()
        .find(|(k, _)| k == "OPENAI_API_KEY")
        .map(|(_, v)| v);
    let verdict = codex_api_key_login(launch_base_binary("codex"), &codex_home, key.as_deref()).await;
    if verdict != "codex_already_signed_in" && verdict != "codex_no_saved_key" {
        tracing::info!(session = name, measured = true, n_considered = 1, verdict,
            "codex sign-in with the saved OpenAI key before launch");
    }
}

pub(super) async fn codex_api_key_login(bin: &str, codex_home: &std::path::Path, key: Option<&str>) -> &'static str {
    if std::fs::metadata(codex_home.join("auth.json")).map(|m| m.len() > 2).unwrap_or(false) {
        return "codex_already_signed_in";
    }
    let Some(key) = key.filter(|k| !k.trim().is_empty()) else {
        return "codex_no_saved_key";
    };
    use tokio::io::AsyncWriteExt;
    let child = tokio::process::Command::new(bin)
        .args(["login", "--with-api-key"])
        .env("CODEX_HOME", codex_home)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let Ok(mut child) = child else {
        return "codex_api_key_login_spawn_failed";
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(key.trim().as_bytes()).await;
        let _ = stdin.write_all(b"\n").await;
    }
    match tokio::time::timeout(std::time::Duration::from_secs(30), child.wait()).await {
        Ok(Ok(st)) if st.success() => "codex_api_key_login_ok",
        Ok(_) => "codex_api_key_login_failed",
        Err(_) => "codex_api_key_login_timed_out",
    }
}

/// Should this Codex launch skip Codex's OS sandbox because it cannot run here?
///
/// On Linux, `--sandbox workspace-write` runs every command through
/// bubblewrap, which needs an unprivileged user namespace. Ubuntu 24.04's
/// AppArmor refuses those by default ("bwrap: loopback: Failed RTM_NEWADDR"),
/// and so does an unprivileged container, so a Codex worker on an amux Cloud
/// server could not even run `pwd` (codex e2e round 3, C6-3). Cloud hosts now
/// allow them (cloud/desktop/update.sh); this probe is the check and the
/// fallback. Only a container falls back, because there the container already
/// isolates the worker; a bare host with a broken sandbox keeps it and says so.
/// A working sandbox is remembered; a broken one is probed again at the next
/// launch, so a host fixed underneath a running server needs no restart.
pub(super) async fn codex_container_sandbox_fallback(bin: &str) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WORKS: AtomicBool = AtomicBool::new(false);
    if !cfg!(target_os = "linux") || WORKS.load(Ordering::Relaxed) {
        return false;
    }
    let verdict = codex_os_sandbox_probe(bin).await;
    if verdict == "codex_os_sandbox_ok" {
        WORKS.store(true, Ordering::Relaxed);
        tracing::info!(verdict, "codex OS sandbox works; workers keep --sandbox workspace-write");
        return false;
    }
    let in_container = std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists();
    if in_container {
        tracing::warn!(verdict, fallback = "container_is_the_sandbox",
            "codex OS sandbox cannot start in this container; this codex worker launches with --dangerously-bypass-approvals-and-sandbox");
    } else {
        tracing::warn!(verdict, fallback = "none",
            "codex OS sandbox cannot start on this host; codex workers fail every command until unprivileged user namespaces are allowed (sysctl kernel.apparmor_restrict_unprivileged_userns=0 on Ubuntu 24.04) or the worker's flags pass --dangerously-bypass-approvals-and-sandbox");
    }
    in_container
}

/// Run `true` inside Codex's own sandbox and name the outcome.
pub(super) async fn codex_os_sandbox_probe(bin: &str) -> &'static str {
    let child = tokio::process::Command::new(bin)
        .args(["sandbox", "true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let Ok(mut child) = child else {
        return "codex_os_sandbox_probe_spawn_failed";
    };
    match tokio::time::timeout(std::time::Duration::from_secs(20), child.wait()).await {
        Ok(Ok(st)) if st.success() => "codex_os_sandbox_ok",
        Ok(_) => "codex_os_sandbox_unavailable",
        Err(_) => "codex_os_sandbox_probe_timed_out",
    }
}

/// The isolated worker's own name, as identity only (gs12 review, finding 6).
///
/// `AMUX_SESSION` stays unset: in this harness it is the ROUTING key. The hooks
/// switch on it (the shared-checkout guard's land-queue push refusal, the
/// observed-edits recorder, `hook-report.sh` status posts) and so does every
/// `amux` command's attribution, which is exactly what CLAUDE.md "Isolated
/// workers" strips. mxp-gs12 typed `AMUX_SESSION=mxp-gs12` by hand on 246
/// commands because nothing in its env said who it was. This variable says
/// so. One reader keys behaviour on it: the boundary guard
/// (`scripts/hooks/boundary-guard.py`), which uses it to apply
/// `boundaries.toml` to isolated workers under `apply_to_isolated` (refusals
/// only, no routing).
pub(crate) const ISOLATED_IDENTITY_ENV: &str = "AMUX_ISOLATED_WORKER";

pub(super) fn provider_command_in_workspace(work_dir: &str, command: &str, isolated_as: Option<&str>) -> String {
    // Not adding routing variables is insufficient: tmux and login profiles
    // can inherit them from the server or a previous managed launch. Scrub at
    // the final invocation, after profile/scoped-env loading, on fresh and
    // resumed launches alike. Provider authentication remains untouched.
    let scrub = match isolated_as {
        Some(name) => format!(
            "unset AMUX_SESSION AMUX_WORKER AMUX_URL AMUX_API AMUX_API_URL AMUX_HOME CC_HOME TMUX_SESSION_NAME AMUX_AUTH_TOKEN AMUX_TOKEN; \
             export {ISOLATED_IDENTITY_ENV}={}; ",
            sh_quote(name)
        ),
        None => String::new(),
    };
    crate::backend::tmux::native_shell_launch(&format!("{scrub}cd {} && {command}", sh_quote(work_dir)))
}

/// Start the exact provider configured for a board-driven worker, and do not
/// report a successful wake until the common liveness predicate can see it.
///
/// This remains a narrow wrapper around [`start_session`], so provider/model
/// restart behavior—including Codex's self-update relaunch—stays in the one
/// provider-aware launcher rather than a board-specific copy.
pub(crate) async fn start_for_board_dispatch(state: &AppState, name: &str) -> Result<(), String> {
    // HOST GUARD. Every automated start (board dispatch) comes through here,
    // and none should add a process to a host that is already critical. A
    // deferred start is retried when the host eases, never parked.
    if !crate::runtime_jobs::host_guard::admit_automation("automated-start") {
        return Err(format!(
            "refusing to spawn a worker: host is critical ({}); retried when it eases",
            crate::runtime_jobs::host_guard::critical_now().unwrap_or_default()
        ));
    }
    if session_is_isolated(name) {
        return Err("isolated workers never receive board automation".into());
    }
    if parse_env(name).get("CC_PAUSED") == Some("1") {
        return Err("paused workers are excluded from board automation".into());
    }
    let (started, detail) = start_session_as("board-dispatch", state, name, "", false).await;
    if !started {
        return Err(detail);
    }
    // Process creation and the provider reaching the PTY are separate
    // events. Check that it stays live long enough to avoid delivering a
    // task packet to a shell after an immediate provider failure.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !is_running(name).await {
        if lane_is_paused(name) || session_is_isolated(name) {
            return Err("worker protected during provider startup".into());
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!(session=name,measured=true,n_considered=1,
                verdict="board_provider_start_timeout",
                "provider did not become live after process startup");
            return Err(format!(
                "start reported '{detail}', but no live provider process remains after 30s"
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    if is_running(name).await {
        return Ok(());
    }
    Err(format!(
        "start reported '{detail}', but provider exited before task delivery"
    ))
}

#[cfg(unix)]
pub(super) fn libc_geteuid() -> u32 {
    // std has no geteuid without the libc crate; the UID check only matters
    // for root containers. Read /proc-less macOS via `id -u` once.
    use std::sync::OnceLock;
    static UID: OnceLock<u32> = OnceLock::new();
    *UID.get_or_init(|| {
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
            .unwrap_or(1000)
    })
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct StructuredResumeContext {
    pub(crate) session: String,
    pub(crate) card: Option<String>,
    pub(crate) cwd: String,
}

pub(super) fn resume_context_from_state(
    conn: &rusqlite::Connection,
    name: &str,
    runtime_cwd: &str,
    configured_cwd: &str,
) -> Result<StructuredResumeContext, String> {
    let card = crate::runtime_jobs::board_drive::exact_resume_card(conn, name)?;
    // A lane launched in ITS OWN worktree (`.../.worktrees/<lane>`, rule 4 or
    // workspace isolation) is pinned there; a runtime cwd from before the pin
    // is another checkout with another HEAD. gs12-extra-2, 2026-10-06: the
    // resume prompt said "work only in .worktrees/gs12-extra-2/server" while
    // the session ran in .../server/.worktrees/gs12-extra-2.
    let own_worktree = Path::new(configured_cwd).ends_with(Path::new(".worktrees").join(name))
        && Path::new(configured_cwd).is_dir();
    // A REMOVED worktree nested in the lane's own checkout
    // (`<configured>/.worktrees/<x>`) resolves to that checkout, the same
    // choice `resume_cwd` makes for a nested checkout that still exists. Its
    // work is published or gone either way, and refusing left the lane unable
    // to start at all, fresh conversation included: mixpeek-frustrations,
    // 2026-10-17, cc_cwd `.worktrees/mf2650/server` removed after landing,
    // then 30+ refused starts after the 14:51 tmux kill. A missing directory
    // anywhere else still refuses (never substitute an unrelated checkout).
    let removed_nested = !runtime_cwd.trim().is_empty()
        && !Path::new(runtime_cwd).exists()
        && Path::new(runtime_cwd).starts_with(Path::new(configured_cwd).join(".worktrees"))
        && Path::new(configured_cwd).is_dir();
    if removed_nested {
        tracing::warn!(session = name, removed = %runtime_cwd, chosen = %configured_cwd,
            measured = true, n_considered = 1, verdict = "resume_cwd_removed_worktree",
            "the lane's last directory was a removed worktree inside its own checkout; resuming in the checkout");
    }
    let cwd = if own_worktree || runtime_cwd.trim().is_empty() || removed_nested {
        configured_cwd
    } else {
        runtime_cwd
    };
    if !Path::new(cwd).is_absolute() || !Path::new(cwd).is_dir() {
        return Err("durable worker directory is missing or not absolute".into());
    }
    Ok(StructuredResumeContext {
        session: name.into(),
        card,
        cwd: cwd.into(),
    })
}

/// The directory a resume names: `cwd` unless its checkout is nested in the
/// lane's configured checkout and has the older HEAD (contract::pick_tree),
/// in which case the configured directory.
pub(crate) fn resume_cwd(
    cwd: &str,
    configured: &str,
    toplevel: impl Fn(&Path) -> Option<PathBuf>,
    head_time: impl Fn(&Path) -> Option<i64>,
) -> String {
    let (Some(top), Some(conf)) = (toplevel(Path::new(cwd)), toplevel(Path::new(configured))) else {
        return cwd.to_string();
    };
    match crate::api::contract::pick_tree(Some(conf.clone()), Some(top.clone()), head_time).0 {
        Some(p) if p == conf && top != conf && top.starts_with(&conf) => configured.to_string(),
        _ => cwd.to_string(),
    }
}

pub(super) fn git_toplevel(dir: &Path) -> Option<PathBuf> {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(["rev-parse", "--show-toplevel"]).output().ok()?;
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !t.is_empty()).then(|| PathBuf::from(t))
}

pub(super) fn resume_launch_context(
    conn: &rusqlite::Connection,
    name: &str,
    meta: &Map<String, Value>,
    configured_cwd: &str,
) -> Result<Option<StructuredResumeContext>, String> {
    if session_is_isolated(name) {
        tracing::info!(
            session = name,
            verdict = "isolated_resume_context_suppressed",
            "raw CLI resumes provider history without board context or standing-prompt replay"
        );
        return Ok(None);
    }
    let exact = crate::runtime_jobs::board_drive::exact_resume_card(conn, name)?;
    let context = if let Some(value) = meta.get("pending_structured_resume_context") {
        let mut context: StructuredResumeContext =
            serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
        if context.session != name {
            return Err(
                "saved resume context does not match the worker's exact active claim".into(),
            );
        }
        if context.card != exact {
            let previous = context.card.clone();
            let runtime_cwd = meta_str(meta, "cc_cwd");
            // A completed task's worktree may already be gone. Once its claim
            // is superseded, derive this worker's current context; never let
            // the old snapshot resurrect the task or block a normal launch.
            let cwd = if Path::new(&runtime_cwd).is_absolute() && Path::new(&runtime_cwd).is_dir() {
                runtime_cwd.as_str()
            } else {
                configured_cwd
            };
            context = resume_context_from_state(conn, name, cwd, configured_cwd)?;
            tracing::warn!(session = name, previous_card = ?previous, current_card = ?context.card,
                cwd = %context.cwd, measured = true, n_considered = 1, verdict = "swap_context_superseded",
                "saved recovery task no longer matches durable board truth; launch uses current claim or scoped queue");
        }
        Some(context)
    } else if exact.is_some() {
        Some(resume_context_from_state(
            conn,
            name,
            &meta_str(meta, "cc_cwd"),
            configured_cwd,
        )?)
    } else {
        None
    };
    // Whatever produced it (a saved swap snapshot, the runtime cwd), the
    // directory a resume names goes through the same choice the verifier
    // uses (gs12-data, GD-84, 2026-10-08: a saved context named a nested,
    // sparse side worktree with 53,683 staged deletions, where a commit
    // would have deleted the repo).
    let context = context.map(|mut c| {
        let chosen = resume_cwd(&c.cwd, configured_cwd, git_toplevel, crate::api::contract::head_time);
        if chosen != c.cwd {
            tracing::warn!(session = name, saved = %c.cwd, chosen = %chosen, measured = true, n_considered = 2,
                verdict = "resume_cwd_corrected", "a resume would have named a nested checkout with an older HEAD; it names the lane's checkout");
            c.cwd = chosen;
        }
        c
    });
    if context.as_ref().is_some_and(|context| {
        !Path::new(&context.cwd).is_absolute() || !Path::new(&context.cwd).is_dir()
    }) {
        return Err("active task directory is missing or not absolute".into());
    }
    Ok(context)
}

pub(crate) fn generation_resume_prompt(
    conn: &rusqlite::Connection,
    session: &str,
    card: &str,
) -> Option<String> {
    let raw: String = conn.query_row(
        "SELECT data FROM session_events WHERE session=?1 AND type='session.started' ORDER BY ts DESC,id DESC LIMIT 1",
        [session], |row| row.get(0),
    ).ok()?;
    let data: Value = serde_json::from_str(&raw).ok()?;
    let context: StructuredResumeContext =
        serde_json::from_value(data["resume_context"].clone()).ok()?;
    (context.session == session && context.card.as_deref() == Some(card)).then(|| {
        structured_resume_prompt(
            &context,
            data["resume_reason"].as_str().unwrap_or("restart"),
        )
    })
}

pub(super) fn resume_id_is_current(conn: &rusqlite::Connection, session: &str, id: &str) -> bool {
    if let Some(current) =
        crate::runtime_jobs::board_drive::current_resume_delivery_id(conn, session)
    {
        return current == id;
    }
    if !matches!(
        crate::runtime_jobs::board_drive::exact_resume_card(conn, session),
        Ok(None)
    ) {
        return false;
    }
    let generation = conn.query_row(
        "SELECT id FROM session_events WHERE session=?1 AND type='session.started' ORDER BY ts DESC,id DESC LIMIT 1",
        [session], |row| row.get::<_, i64>(0),
    ).ok();
    generation.is_some_and(|generation| {
        crate::runtime_jobs::board_drive::resume_delivery_id(session, None, generation) == id
    })
}

pub(crate) async fn enqueue_generation_resume(
    state: &AppState,
    context: &StructuredResumeContext,
    generation: i64,
    reason: &str,
) -> Result<StableEnqueueResult, &'static str> {
    let id = crate::runtime_jobs::board_drive::resume_delivery_id(
        &context.session,
        context.card.as_deref(),
        generation,
    );
    let result = steer_enqueue_idempotent_report(
        state,
        &context.session,
        &structured_resume_prompt(context, reason),
        BOARD_DRIVE_GUARD,
        "",
        &id,
    )
    .await?;
    record_resume_accepted(
        state,
        &context.session,
        context.card.as_deref(),
        &id,
        "startup",
    )
    .await;
    Ok(result)
}

pub(crate) async fn record_resume_accepted(
    state: &AppState,
    session: &str,
    card: Option<&str>,
    id: &str,
    cause: &str,
) {
    emit_event(
        state,
        session,
        "task.resumed",
        Some(json!({
            "issue": card, "delivery_id": id, "cause": cause,
            "measured": true, "n_considered": 1, "verdict": "exact_live_claim_resumed",
        })),
        Some(format!("task-resumed:{id}")),
        "board-drive",
    )
    .await;
    // Matching the startup token prevents an older acceptance from consuming a
    // newer swap's pending context. A crash here is safe: stable enqueue finds
    // its committed queue/history row and retries this receipt without a send.
    let token = state.store.read().ok().and_then(|conn| {
        let generation = id.rsplit(':').next()?.parse::<i64>().ok()?;
        let raw: String = conn.query_row("SELECT data FROM session_events WHERE id=?1 AND session=?2 AND type='session.started'",
            rusqlite::params![generation, session], |row| row.get(0)).ok()?;
        serde_json::from_str::<Value>(&raw).ok()?.get("resume_token").cloned()
    });
    let mut meta = load_meta(session);
    if token.is_some() && meta.get("pending_structured_resume_token") == token.as_ref() {
        for key in [
            "pending_structured_resume",
            "pending_structured_resume_context",
            "pending_structured_resume_reason",
            "pending_structured_resume_token",
            "pending_log_reload",
            "pending_log_reload_reason",
        ] {
            meta.remove(key);
        }
        if let Err(error) = save_resume_meta(session, &meta) {
            tracing::warn!(session, %error, delivery_id = id, verdict = "swap_resume_receipt_pending",
                "resume accepted durably; pending metadata cleanup will retry without redelivery");
        }
    }
    tracing::info!(
        session,
        delivery_id = id,
        cause,
        verdict = "swap_resume_accepted",
        "one generation/card recovery accepted by the durable delivery queue"
    );
}

pub(super) fn structured_resume_prompt(context: &StructuredResumeContext, reason: &str) -> String {
    let name = &context.session;
    let reason_text = if reason.is_empty() {
        "session swap"
    } else {
        reason
    };
    let task = match &context.card {
        Some(card) => format!("{}{} — resume this still-owned task now. Resume exact active card {card}: run `amux board show {card}` first. \
            This claim survives the provider/version restart. Preserve its task scope, next action, \
            gates, worker actions and produced assets. Do not replace it with a higher-priority \
            fleet card. If it has since become terminal, inspect this worker's scoped queue.", crate::runtime_jobs::board_drive::PICKUP_ANCHOR, card),
        None => "No exact active claim was recorded. Inspect this worker's scoped queue before selecting actionable work.".into(),
    };
    format!(
        "Continue worker {name} after a {reason_text} using durable amux state. First run \
         `cd -- {} && pwd && git status --short`; work only in that exact directory. {task} \
         The supported scoped list is `AMUX_SESSION={} amux board ls --mine`. Never choose \
         from unfiltered fleet output. Inspect assigned non-terminal cards with \
         `amux board show <ID>`; each card's source message, epic, dependencies, priority and \
         recorded evidence are authoritative. A **Prompt:** description is only a preview: \
         read its complete linked assignment with `amux board show <ID> --messages` before \
         acting, including attachment paths and criteria beyond the preview. For other cards, \
         consult linked messages only when context is missing. Do not automatically load the worker terminal log.",
        sh_quote(&context.cwd), sh_quote(name),
    )
}

// ---------------------------------------------------------------------------
// stop_session (py:24943): record the resumable name, /exit gracefully, wait
// for the shell, hard-kill on timeout. tmux stays alive.
// ---------------------------------------------------------------------------

// SPARSE WORKTREES (AMUX-5341, asked by mixpeek-cicd for the owner). A repo that
// ships `scripts/worktree.sh` names folder profiles in `.worktree-profiles`,
// and a full Mixpeek worktree is ~3.6G where most lanes need a fraction. When
// the repo has the script, a worker's worktree is created through it, with
// the worker's CC_WORKTREE_PROFILE or the repo's default profile, and can be
// widened later. A repo without it gets the plain `git worktree add` as before.
//
// The script is run from its COMMITTED bytes at the ref being checked out,
// copied to a private temp file, never from the main checkout's working tree:
// that tree is shared, and a peer mid-edit on the script would otherwise run
// half an edit (CLAUDE.md, "run committed bytes").
pub(crate) const WORKTREE_SCRIPT: &str = "scripts/worktree.sh";

/// A profile argument the script accepts: names joined by commas.
pub(crate) fn valid_worktree_profile(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 128
        && p.split(',').all(|w| {
            // First char alphanumeric: a leading '-' would be read as a flag.
            w.starts_with(|c: char| c.is_ascii_alphanumeric())
                && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
}

/// The repo's worktree.sh as committed at `rev`, in a private temp file.
/// None when the repo does not ship one at that ref.
pub(crate) async fn worktree_script_at(repo: &str, rev: &str) -> Option<tempfile::TempPath> {
    let spec = format!("{rev}:{WORKTREE_SCRIPT}");
    let out = run_cmd("git", &["-C", repo, "show", &spec], OP_TIMEOUT).await?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    let mut f = tempfile::Builder::new()
        .prefix("amux-worktree-sh-")
        .suffix(".sh")
        .tempfile()
        .ok()?;
    std::io::Write::write_all(&mut f, &out.stdout).ok()?;
    Some(f.into_temp_path())
}

/// The top level of the repo `dir` belongs to, for the linked worktree case
/// the MAIN checkout (the script's WT_REPO must be the repo, not the linked tree).
pub(crate) async fn repo_toplevel(dir: &str) -> Option<String> {
    let out = run_cmd(
        "git",
        &["-C", dir, "rev-parse", "--path-format=absolute", "--git-common-dir"],
        OP_TIMEOUT,
    )
    .await?;
    if !out.status.success() {
        return None;
    }
    let common = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let p = std::path::Path::new(&common);
    // <repo>/.git -> <repo>; a bare common dir has no work tree to name.
    (p.file_name().is_some_and(|n| n == ".git"))
        .then(|| p.parent().map(|x| x.to_string_lossy().into_owned()))
        .flatten()
}

/// Run a snapshot of worktree.sh against `repo`.
pub(crate) async fn run_worktree_script(
    script: &std::path::Path,
    repo: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<std::process::Output> {
    let script = script.to_string_lossy();
    let repo_env = format!("WT_REPO={repo}");
    let mut argv: Vec<&str> = vec![repo_env.as_str(), "bash", script.as_ref()];
    argv.extend_from_slice(args);
    run_cmd("env", &argv, timeout).await
}

#[cfg(test)]
pub(super) mod worktree_profile_tests {
    use super::*;

    #[test]
    fn profile_names_are_words_joined_by_commas() {
        assert!(valid_worktree_profile("server"));
        assert!(valid_worktree_profile("server,studio"));
        assert!(valid_worktree_profile("full"));
        for bad in ["", "a,,b", "../x", "--ref", "a b", "a;rm", "x/y"] {
            assert!(!valid_worktree_profile(bad), "{bad:?} must be refused");
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let st = std::process::Command::new("git").current_dir(dir).args(args).output().unwrap();
        assert!(st.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&st.stderr));
    }

    /// The committed script runs against the repo named by WT_REPO, from a
    /// snapshot, and its sparse set lands on the linked worktree only.
    #[tokio::test]
    async fn committed_script_creates_a_sparse_worktree_and_leaves_main_full() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("r");
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        std::fs::create_dir_all(repo.join("server")).unwrap();
        std::fs::create_dir_all(repo.join("gtm")).unwrap();
        std::fs::write(repo.join("server/a.txt"), "a").unwrap();
        std::fs::write(repo.join("gtm/big.txt"), "b").unwrap();
        // The smallest stand-in for Mixpeek's script: same argv and WT_REPO contract.
        std::fs::write(
            repo.join(WORKTREE_SCRIPT),
            "set -eu\nREPO=\"$WT_REPO\"\ncmd=$1; shift\npath=$1; shift\nprofile=platform\nref=HEAD\n\
             while [ $# -gt 0 ]; do case $1 in --profile) profile=$2; shift 2;; --ref) ref=$2; shift 2;; *) shift;; esac; done\n\
             [ \"$cmd\" = add ] || exit 9\n\
             git -C \"$REPO\" worktree add --no-checkout --detach \"$path\" \"$ref\" >/dev/null\n\
             git -C \"$REPO\" config extensions.worktreeConfig true\n\
             git -C \"$path\" sparse-checkout set --cone \"$profile\"\n\
             git -C \"$path\" read-tree -mu HEAD\n",
        )
        .unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["-c", "user.email=t@t", "-c", "user.name=t", "add", "."]);
        git(&repo, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "init"]);
        let r = repo.to_string_lossy().into_owned();
        assert_eq!(repo_toplevel(&r).await.map(PathBuf::from), Some(repo.canonicalize().unwrap()));

        let script = worktree_script_at(&r, "HEAD").await.expect("script is committed");
        let wt = repo.join(".worktrees").join("w");
        let w = wt.to_string_lossy().into_owned();
        let out = run_worktree_script(&script, &r, &["add", &w, "--ref", "HEAD", "--profile", "server"],
            WORKTREE_ADD_TIMEOUT).await.unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(wt.join("server/a.txt").exists());
        assert!(!wt.join("gtm/big.txt").exists(), "gtm is outside the profile");
        assert!(repo.join("gtm/big.txt").exists(), "the main checkout stays full");
        // Linked worktree resolves to the MAIN repo, which WT_REPO must name.
        assert_eq!(repo_toplevel(&w).await.map(PathBuf::from), Some(repo.canonicalize().unwrap()));
        // A repo without the script: None, so creation falls back to git.
        assert!(worktree_script_at(&r, "HEAD~0:nope").await.is_none());
    }
}

/// Remove a git worktree registration AND its directory, locked or not.
///
/// ONE DEFINITION FOR TWO CALLERS (AMUX-4767). `start_session` clears a stale
/// worktree before creating one; `delete_post` clears it when a worker is
/// reaped. Those were separate, and only the start side knew the order that
/// actually works — which is why reaping leaked and starting did not.
///
/// THE ORDER IS THE WHOLE THING, and each step covers a state the others cannot:
///
/// 1. `unlock`, because `worktree remove --force` REFUSES a locked worktree.
///    The ephemeral creation path leaves them locked: measured 2026-09-17, 3 of
///    3 read `locked` = "initializing", including the two whose directories
///    materialized fine, and 7 of 18 registrations in the mixpeek repo the same
///    way. Without this the remove below fails and the registration survives
///    every cleanup anyone would think to run.
/// 2. `remove --force`, the normal path: registration and directory together.
/// 3. `remove_dir_all`, because if the registration was already gone the remove
///    is a no-op and the directory stays. 111 MB for one worker that ran a
///    single card; 1.2 G across ten of them.
///
/// There is deliberately NO `prune` step, and it was in the first draft.
/// Mutation caught that removing it reddened nothing, and the reason turned out
/// to be that its justification was wrong: measured directly, `remove --force`
/// on an UNLOCKED path already clears a registration whose directory is gone,
/// so prune covered no state the steps above miss. It is also GLOBAL where this
/// function is per-path — it would clear other lanes' stale entries in a shared
/// checkout as a side effect of reaping one worker, which is exactly the
/// shared-state write AMUX-4767 declined to make by hand. What prune is NOT is
/// a remedy for this leak: it skips locked worktrees, which is why `git
/// worktree prune --dry-run -v` printed nothing the whole time it accumulated.
///
/// Returns whether the path is clear afterwards: no directory, and no entry in
/// `git worktree list`. Verified rather than assumed, because every step here
/// is best-effort and a silently failed cleanup is what this card is about.
pub(crate) async fn reclaim_worktree(repo: &str, wt_path: &str) -> bool {
    let dir = std::path::Path::new(wt_path);
    let _ = run_cmd(
        "git",
        &["-C", repo, "worktree", "unlock", wt_path],
        OP_TIMEOUT,
    )
    .await;
    // THE ADD'S BUDGET, NOT OP_TIMEOUT (2026-09-24, deleting a mixpeek worktree
    // worker). Removing ~49k files takes far longer than 5s, so the remove was
    // killed half way, the prune below ran while the directory still existed
    // (and so pruned nothing), and remove_dir_all then deleted it: the worktree
    // stayed registered as `prunable` and every delete logged
    // worktree_reclaim_failed.
    let _ = run_cmd(
        "git",
        &["-C", repo, "worktree", "remove", "--force", wt_path],
        WORKTREE_ADD_TIMEOUT,
    )
    .await;
    // PRUNE TOO, not just remove (owner, 2026-09-18: "the ephemeral worker was
    // expired again"). Confirmed live on the exact worktree that report was
    // about: `git worktree add` killed mid-checkout by the too-short
    // WORKTREE_ADD_TIMEOUT this same fix widens can leave a registration whose
    // gitdir file points to a directory that never finished materializing --
    // `git worktree list` calls that state `prunable`, and `worktree remove
    // --force` alone does NOT clear it (verified: ran unlock + remove --force
    // by hand against that exact prunable entry, it was still registered
    // afterward; `git worktree prune` cleared it on the next line). Without
    // this, every start attempt after one killed checkout reclaims nothing,
    // `git worktree add` refuses the still-registered path, and the worker can
    // never come back up on its own.
    let _ = run_cmd("git", &["-C", repo, "worktree", "prune"], OP_TIMEOUT).await;
    if dir.exists() {
        let _ = tokio::fs::remove_dir_all(dir).await;
        // Prune AGAIN once the directory is gone: only then does git see the
        // registration as prunable.
        let _ = run_cmd("git", &["-C", repo, "worktree", "prune"], OP_TIMEOUT).await;
    }
    !dir.exists() && !worktree_is_registered(repo, wt_path).await
}

/// Is `wt_path` still listed by `git worktree list` for `repo`?
///
/// Reads the porcelain form and compares the `worktree ` line, rather than
/// grepping the human output: a path that is a SUBSTRING of another registered
/// path would otherwise read as present forever.
pub(crate) async fn worktree_is_registered(repo: &str, wt_path: &str) -> bool {
    let out = run_cmd(
        "git",
        &["-C", repo, "worktree", "list", "--porcelain"],
        OP_TIMEOUT,
    )
    .await;
    // Could not ask, or git refused. Say "still registered" rather than
    // claiming clear: a cleanup that cannot verify itself must not report
    // success. Checking only for `None` was not enough — a bad repo path exits
    // non-zero with empty stdout, which read as "no worktrees, so clear".
    let Some(out) = out.filter(|o| o.status.success()) else {
        return true;
    };
    // CANONICALISED BOTH SIDES. git reports the realpath, and on macOS
    // `/var/...` is a symlink to `/private/var/...`, so a raw string compare
    // says NOT registered for a path that plainly is. That direction is the
    // dangerous one here: `reclaim_worktree` would report failure after a
    // successful removal and warn on every clean teardown, training readers to
    // ignore the one warn that means something.
    let real = |p: &str| {
        std::fs::canonicalize(p)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string())
    };
    let want = real(wt_path);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .any(|p| {
            let p = p.trim();
            p == wt_path || real(p) == want
        })
}

pub(super) async fn stop_session(state: &AppState, name: &str) -> (bool, String) {
    if !valid_session_name(name) {
        return (false, "invalid session name".into());
    }
    // Keep the terminal stop and its durable status edge under the same lock
    // as start. A fresh launch must not have its report erased by an older stop.
    let op_lock = session_op_lock(name);
    let _op = op_lock.lock().await;
    let result = stop_session_process(name).await;
    if result.0 {
        if let Err(error) = clear_stopped_report(state, name).await {
            tracing::warn!(session = name, %error, "worker stopped but status reset failed");
            return (
                false,
                format!("worker stopped but status reset failed: {error}"),
            );
        }
    }
    // A stop/pause is a process lifecycle event, never workspace disposal.
    tracing::info!(
        session = name,
        verdict = "workspace_preserved_on_stop",
        "stopped worker retains its workspace and uncommitted files"
    );
    result
}

pub(super) async fn clear_stopped_report(state: &AppState, name: &str) -> anyhow::Result<()> {
    use rusqlite::OptionalExtension;
    // A stop the provider could not report (SIGKILL) withdraws its SessionStart.
    crate::api::sessions_legacy::note_provider_lifecycle(name, "SessionEnd", now_f64());
    let name = name.to_string();
    state
        .store
        .write_async(move |conn| {
            ensure_fleet_tables(conn)?;
            let raw: Option<String> = conn
                .query_row(
                    "SELECT value FROM prefs WHERE key='session_reports'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let mut reports: Value = match raw {
                Some(raw) => serde_json::from_str(&raw)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
                None => json!({}),
            };
            if let Some(report) = reports.get_mut(&name).and_then(Value::as_object_mut) {
                // Keep model, token and conversation diagnostics. Only the live
                // assertion belongs to the process that has just ended.
                report.insert("state".into(), json!("idle"));
                report.insert("source".into(), json!("server-stop"));
                report.insert("ts".into(), json!(now_f64()));
                report.remove("subagents");
                conn.execute(
                    "UPDATE prefs SET value=?1 WHERE key='session_reports'",
                    [reports.to_string()],
                )?;
            }
            Ok(crate::db::WriteOutcome {
                applied: true,
                events: vec![],
            })
        })
        .await?;
    crate::api::sessions_legacy::invalidate_sessions_runtime_cache();
    Ok(())
}

pub(crate) async fn stop_session_process(name: &str) -> (bool, String) {
    if !valid_session_name(name) {
        return (false, "invalid session name".into());
    }
    let adapter = crate::api::worker_exec::adapter_for_session(name);
    if let crate::api::worker_exec::Dispatch::Handled(r) = adapter.stop(name).await {
        crate::api::worker_exec::note_dispatch(name, "stop", adapter.worker_type());
        return r;
    }
    let cfg = parse_env(name);
    if !iterm2_id(&cfg).is_empty() {
        if running_measured(name).await == Some(false) {
            return (true, "not running".into());
        }
        return (false, super::super::iterm2::NOT_OURS_TO_STOP.into());
    }
    if backend_of_cfg(&cfg) == "herdr" {
        if !herdr_agent_running(name).await {
            return (true, "not running".into());
        }
        let mut meta = load_meta(name);
        if meta_str(&meta, "cc_session_name").is_empty() {
            meta.insert("cc_session_name".into(), json!(name));
            save_meta(name, &meta);
        }
        // Same addressing as `send` — a stop that typed /exit at the retired
        // agent name reached nothing, then reported "stopped" after waiting
        // 15s for the exit it never asked for.
        if let Err(e) = herdr_prompt(name, "/exit").await {
            return (false, format!("herdr /exit failed: {e}"));
        }
        for _ in 0..30 {
            sleep_ms(500).await;
            if !herdr_agent_running(name).await {
                return (true, "stopped".into());
            }
        }
        return (
            false,
            "worker is still running; herdr hard-kill is unavailable".into(),
        );
    }
    // A terminated provider can leave its footer below the shell prompt.
    // Use the process-aware running probe before typing /rename or /exit;
    // otherwise a repeated Stop sends those commands into a childless shell.
    if !is_running(name).await {
        return (true, "not running".into());
    }
    let output = tmux_capture(name, 10).await;
    let mut meta = load_meta(name);
    if at_shell_prompt(&strip_ansi(&output)) {
        if meta_str(&meta, "cc_session_name").is_empty() {
            meta.insert("cc_session_name".into(), json!(name));
            save_meta(name, &meta);
        }
        return (true, "not running".into());
    }
    // Claude-pid/session-name introspection (py:24974 reads the running
    // process's name file) is not ported; the /rename fallback below pins the
    // resumable name to the amux name, which is what the fresh-start path
    // records anyway.
    //
    // ONE ESCAPE FIRST: an open dialog swallows typed commands (2026-11-16).
    // Two workers sat in Claude's /status panel ("Esc to cancel") for six
    // days; every stop typed /rename and /exit into it, waited the full 15 s
    // below for an exit that never came, and only then hard-killed. A delete
    // runs this stop first, so it outlasted the dashboard's 15 s write bound,
    // was cancelled before it finished, and the workers survived 8 deletes.
    // A single Escape closes a dialog and is a no-op at an empty prompt; it
    // interrupts a running turn, which a stop ends anyway. Exactly one: a
    // second Escape opens Claude's rewind menu, another dialog.
    send_key(name, "Escape").await;
    sleep_ms(200).await;
    // A Work terminal resumes by its conversation id, so it needs no rename line.
    if !super::super::work::is_work(name) {
        let _ = send_literal(name, &format!("/rename {name}")).await;
        sleep_ms(150).await;
        send_key(name, "Enter").await;
        sleep_ms(800).await;
    }
    meta.insert("cc_session_name".into(), json!(name));
    save_meta(name, &meta);
    // Detach pipe-pane before shell-visible commands (py:24995).
    let stq = st(name);
    let _ = tmux(&["pipe-pane", "-t", &stq]).await;
    send_key(name, "C-u").await;
    sleep_ms(100).await;
    let _ = send_literal(name, "/exit").await;
    sleep_ms(150).await;
    send_key(name, "Enter").await;
    // Claude saves as it exits, so it gets the full 15 s. The others write their
    // conversation as they go and can sit on /exit for good: a busy Gemini made
    // every model or provider change wait out all of it (2026-12-17).
    // The provider that is RUNNING, recorded at its launch: a provider change
    // writes the new one to the config before it stops the old, so reading the
    // config gave a Gemini worker Claude's 15 s (2026-12-17).
    let running = meta_str(&load_meta(name), "launched_provider");
    let running = if running.is_empty() { provider_of(&cfg) } else { running };
    let tries = if running == "claude" { 30 } else { 8 };
    for _ in 0..tries {
        sleep_ms(500).await;
        let out = tmux_capture(name, 10).await;
        // The process table too: Claude 2.1.351 leaves its last frame above the
        // prompt, the prompt was not recognised, and a provider switch waited
        // out all 15 s for a CLI that had exited after 3 (2026-12-17).
        if at_shell_prompt(&strip_ansi(&out)) || pane_has_live_child(name).await == Some(false) {
            sleep_terminal(name).await;
            return (true, "stopped".into());
        }
    }
    // The agent did not act on /exit. Say so before the hard kill: a stop that
    // only succeeds this way takes 15 s+, and a caller with a shorter bound
    // (the dashboard's 15 s write) abandons it with no other trace.
    let tail = strip_ansi(&tmux_capture(name, 3).await);
    tracing::warn!(
        session = name,
        waited_ms = tries * 500u64,
        verdict = "stop_exit_unanswered",
        measured = true,
        n_considered = 1,
        tail = %tail.trim_end(),
        "worker did not exit on /exit in time; hard-killing its pane children"
    );
    // Hard kill: the pane shell's children (py:25028).
    if let Some(out) = tmux(&["list-panes", "-t", &stq, "-F", "#{pane_pid}"]).await {
        if out.status.success() {
            let pid = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !pid.is_empty() {
                let _ = run_cmd("pkill", &["-9", "-P", &pid], OP_TIMEOUT).await;
            }
        }
    }
    type_line(name, "stty sane").await;
    sleep_ms(1000).await;
    if pane_has_live_child(name).await != Some(false) {
        return (false, "could not confirm the worker process stopped".into());
    }
    sleep_terminal(name).await;
    (true, "stopped (hard-kill)".into())
}
