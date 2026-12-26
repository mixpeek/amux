use super::*;

/// A stopped worker's terminal needs no process: it writes the screen and
/// history to a file and ends (crates/rmux, nap.rs). It reads as before, and
/// the next start goes on under the same text. A pane where anything still runs
/// says no and stays as it is.
pub(super) async fn sleep_terminal(name: &str) {
    if !crate::rmux::hosts(&tmux_name(name)) {
        return;
    }
    let stq = st(name);
    let out = tmux(&["sleep-session", "-t", &stq]).await;
    let ok = out.as_ref().is_some_and(|o| o.status.success());
    tracing::info!(session = name, ok, detail = %out.map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string()).unwrap_or_default(),
        measured = true, n_considered = 1, verdict = "terminal_sleep", "a stopped worker's terminal was put to sleep");
}

pub(super) async fn kill_tmux_session(name: &str) {
    let stq = st(name);
    let _ = tmux(&["kill-session", "-t", &stq]).await;
}

// ---------------------------------------------------------------------------
// A CHAT WORKER'S TERMINAL TAB (owner, 2026-12-07: "I noticed intent based
// workers have no terminal tab, fix that."). The policy (when it may open,
// who writes to the conversation while it is open) is in chat_worker.rs;
// these are the tmux mechanics, on the SAME session name (`amux-<name>`) and
// socket a coding worker uses, so peek capture, keys, resize and the send
// pipeline reach the pane unchanged.
// ---------------------------------------------------------------------------

/// Is `name`'s tmux session there? `None` = tmux did not answer.
pub(crate) async fn chat_terminal_alive(name: &str) -> Option<bool> {
    tmux_sessions_measured().await.map(|s| s.contains(&tmux_name(name)))
}

/// Open the pane: a login shell in `work_dir`, the worker's environment
/// (`rc`, as for its headless turns), its secrets handed over the way a coding
/// launch does (set-environment, then imported by name: never argv, never a
/// typed value), then the provider CLI. The line ends in `exit`, so the tmux
/// session closes when the CLI does, and "session exists" means "the CLI is
/// open".
pub(crate) async fn chat_terminal_spawn(
    name: &str,
    work_dir: &str,
    rc: &str,
    secrets: &[(String, String)],
    launch: &str,
) -> Result<(), String> {
    crate::backend::tmux_health::spawn_allowed_here()?;
    let create_server = crate::backend::tmux_health::may_create_server().await?;
    let (sess, cols, rows, shell) = (tmux_name(name), tmux_cols(), tmux_rows(), user_shell());
    let mut args: Vec<&str> = vec![
        "new-session", "-d", "-s", &sess, "-n", name, "-c", work_dir, "-x", &cols, "-y", &rows,
    ];
    if !create_server {
        args.insert(0, "-N");
    }
    args.push(&shell);
    match run_cmd("tmux", &args, Duration::from_secs(10)).await {
        Some(o) if o.status.success() => {}
        Some(o) => return Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        None => return Err("tmux not found or timed out".into()),
    }
    let stq = st(name);
    let _ = tmux(&["set-option", "-t", &stq, "allow-rename", "off"]).await;
    let _ = tmux(&["set-window-option", "-t", &stq, "automatic-rename", "off"]).await;
    let mut handed: Vec<String> = Vec::new();
    for (key, value) in secrets {
        if tmux(&["set-environment", "-t", &stq, key, value]).await.is_some_and(|o| o.status.success()) {
            handed.push(key.to_string());
        }
    }
    let mut import = session_env_import(&stq, &handed);
    if !import.is_empty() {
        import.push_str("; ");
    }
    let line = format!("HISTFILE=/dev/null; {rc}{import}{launch}; exit");
    let deadline = tokio::time::Instant::now() + SHELL_STARTUP_TIMEOUT;
    if let Err(e) = startup_shell_command(name, &line, true, deadline).await {
        kill_tmux_session(name).await;
        return Err(e);
    }
    Ok(())
}

/// Close the pane (the worker was stopped).
pub(crate) async fn chat_terminal_kill(name: &str) {
    kill_tmux_session(name).await;
}

/// The conversation the CLI in the pane is on right now (Claude only), from
/// Claude Code's `sessions/<pid>.json`. Two levels down, not one: tmux runs
/// the pane's command through `$SHELL -c`, and a shell that does not exec its
/// last command (dash) puts the login shell, and so the CLI, one level lower.
pub(crate) async fn chat_terminal_conversation(name: &str) -> Option<String> {
    if let Some(id) = live_claude_conversation(name).await {
        return Some(id);
    }
    let stq = st(name);
    let out = tmux(&["list-panes", "-t", &stq, "-F", "#{pane_pid}"]).await?;
    let pane = String::from_utf8_lossy(&out.stdout).lines().next()?.trim().to_string();
    let kids = run_cmd("pgrep", &["-P", &pane], OP_TIMEOUT).await?;
    let homes = super::super::claude_config::search_order(name);
    for kid in String::from_utf8_lossy(&kids.stdout).split_whitespace() {
        let Some(grand) = run_cmd("pgrep", &["-P", kid], OP_TIMEOUT).await else { continue };
        let found = String::from_utf8_lossy(&grand.stdout).split_whitespace().find_map(|pid| {
            homes.iter().find_map(|h| claude_session_file_id(&h.join("sessions").join(format!("{pid}.json"))))
        });
        if found.is_some() {
            return found;
        }
    }
    None
}

/// Completion-only stop. Caller holds session_op_lock across validation and
/// disposal, so sends/starts cannot reuse the provider being retired.
pub(crate) async fn stop_verified_worker(state: &AppState, name: &str) -> Result<(), String> {
    let signals = boundary_signals(state, Some(name))
        .await
        .ok_or("could not measure worker activity before retirement")?;
    let (_, explain) =
        signals.derive_status_explain(name, signals.worker_running(name));
    if explain["subagents_working"] == true || explain["provider_background_working"] == true {
        return Err("worker still has live child work".into());
    }
    if is_running(name).await && signals.turn_boundary_status(name).as_deref() != Some("idle") {
        return Err("worker left its idle boundary before retirement".into());
    }
    let (ok, detail) = stop_session_process(name).await;
    if !ok || is_running(name).await {
        return Err(detail);
    }
    clear_stopped_report(state, name)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Final disposal of a retired worker's terminal, run only after its durable
/// record and worktree were retired successfully.
pub(crate) async fn dispose_verified_worker_terminal(name: &str) {
    kill_tmux_session(name).await;
}

/// py:25055 archive_session — scrollback→log, stop, kill tmux, CC_ARCHIVED=1,
/// card cascade.
/// A lane with a `_amux_workers` row keeps its `lifecycle` in step with the
/// env file's CC_ARCHIVED, so the two records of "archived" cannot disagree
/// (implicit state machines inventory 2026-10-31, #4). Guarded on the prior
/// lifecycle: a paused or deleted row is left as it is.
pub(super) async fn sync_worker_row_archived(state: &AppState, name: &str, archived: bool) {
    let n = name.to_string();
    let (from, to) = if archived { ("active", "archived") } else { ("archived", "active") };
    let r = state.store.write_async(move |conn| {
        let k = conn.execute("UPDATE _amux_workers SET lifecycle = ?2 WHERE display_name = ?1 AND lifecycle = ?3",
            rusqlite::params![n, to, from])?;
        Ok(crate::db::WriteOutcome { applied: k > 0, events: vec![] })
    }).await;
    if let Ok(o) = r {
        if o.applied {
            tracing::info!(session = name, to, verdict = "worker_row_lifecycle_synced", measured = true, n_considered = 1,
                "the worker row's lifecycle followed the lane's archive flag");
        }
    }
}

/// Archiving the worker Intent sends unmatched requests to needs a second yes
/// (`{"confirm_helper": true}`). On 2026-11-17 `personal` was archived; Intent
/// then had nowhere to send what no worker fits, dropped 9 goal check-ins
/// ("nothing was sent"), and 45 of its schedules were paused, all unseen for a
/// day. The refusal names what breaks, so the dashboard can ask.
pub(super) fn intent_helper_archive_refusal(name: &str, body: &Value) -> Option<Value> {
    let helper = crate::api::intent_store::intent_helper();
    if name != helper || body.get("confirm_helper").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    tracing::warn!(session = name, measured = true, n_considered = 1, verdict = "intent_helper_archive_refused",
        "refused archiving the Intent standing helper without confirm_helper");
    Some(json!({
        "error": format!("{name} is where Intent sends requests no other worker fits. Archived, those requests are not delivered and its schedules pause. Archive it anyway, or point AMUX_INTENT_HELPER at another worker first."),
        "code": "intent_helper",
    }))
}

#[cfg(test)]
pub(super) mod env_memo_tests {
    use super::{parse_env, with_env_memo};

    #[test]
    fn a_listing_reads_each_env_file_once_and_only_inside_the_scope() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let name = "memo-probe".to_string();
        let path = super::env_path(&name);
        std::fs::write(&path, "CC_TAGS=ops\n").unwrap();
        with_env_memo(|| {
            assert_eq!(parse_env(&name).get("CC_TAGS"), Some("ops"));
            std::fs::write(&path, "CC_TAGS=admin\n").unwrap();
            assert_eq!(parse_env(&name).get("CC_TAGS"), Some("ops"), "the second read is the memo, not the disk");
            with_env_memo(|| assert_eq!(parse_env(&name).get("CC_TAGS"), Some("ops"), "a nested scope shares it"));
        });
        assert_eq!(parse_env(&name).get("CC_TAGS"), Some("admin"), "outside the scope every read is fresh");
        // A panic inside the scope still clears the memo for this thread.
        let caught = std::panic::catch_unwind(|| with_env_memo(|| { let _ = parse_env(&name); panic!("inside the scope") }));
        assert!(caught.is_err());
        std::fs::write(&path, "CC_TAGS=gtm\n").unwrap();
        assert_eq!(parse_env(&name).get("CC_TAGS"), Some("gtm"), "no memo survives the panic");
    }
}

#[cfg(test)]
pub(super) mod env_merge_keeps_text_tests {
    use super::EnvFile;

    #[test]
    fn a_merge_changes_its_keys_and_keeps_every_other_line() {
        let old = "A=1\n# Why the caps: an RCA.\nOMP_NUM_THREADS=4\nexport B=2\nB=3\n\nZ=9\n";
        let set = |k: &str, v: Option<&str>| (k.to_string(), v.map(str::to_string));
        assert_eq!(
            EnvFile::merge_plain_text(old, &[set("OMP_NUM_THREADS", Some("8")), set("NEW", Some("x"))]),
            "A=1\n# Why the caps: an RCA.\nOMP_NUM_THREADS=8\nexport B=2\nB=3\n\nZ=9\nNEW=x\n",
            "the value changes where it stands, the comment and order stay, a new key goes last"
        );
        assert_eq!(EnvFile::merge_plain_text(old, &[set("B", None)]),
            "A=1\n# Why the caps: an RCA.\nOMP_NUM_THREADS=4\n\nZ=9\n", "a delete removes every line that sets it");
        assert_eq!(EnvFile::merge_plain_text(old, &[set("B", Some("5"))]),
            "A=1\n# Why the caps: an RCA.\nOMP_NUM_THREADS=4\nexport B=5\n\nZ=9\n", "a duplicate key ends as one line, where the first one stood");
        assert_eq!(EnvFile::merge_plain_text("", &[set("K", Some("v"))]), "K=v\n");
        assert_eq!(EnvFile::merge_plain_text("# n\nexport K=1\n", &[set("K", Some("2"))]), "# n\nexport K=2\n",
            "an export line stays an export");
    }
}

#[cfg(test)]
pub(super) mod intent_helper_archive_tests {
    use super::intent_helper_archive_refusal;
    use serde_json::json;

    #[test]
    fn the_standing_helper_needs_a_second_yes_to_archive() {
        let helper = crate::api::intent_store::intent_helper();
        let r = intent_helper_archive_refusal(&helper, &json!({})).expect("a bare archive of the helper is refused");
        assert_eq!(r["code"], json!("intent_helper"));
        assert!(r["error"].as_str().unwrap().contains("not delivered"), "{r}");
        assert!(intent_helper_archive_refusal(&helper, &json!({"confirm_helper": true})).is_none(), "confirmed goes ahead");
        assert!(intent_helper_archive_refusal("some-other-worker", &json!({})).is_none(), "other workers archive as before");
    }
}

/// CC_ARCHIVED is set BEFORE the stop so the tmux watchdog (which checks the
/// flag before restarting a dead worker) cannot race and re-create the session
/// during the window between stop and kill.
pub(crate) async fn archive_session(state: &AppState, name: &str) -> (bool, String) {
    let f = env_path(name);
    if !f.exists() {
        let retired = f.with_extension("env.reaped");
        if retired.exists() {
            if let Err(error) = std::fs::rename(&retired, &f) {
                return (
                    false,
                    format!("could not restore expired worker before archive: {error}"),
                );
            }
            let mut cfg = EnvFile::load(&f);
            cfg.set("CC_ARCHIVED", "1");
            if let Err(error) = cfg.write(&f) {
                return (false, env_write_error(&f, &error));
            }
            crate::api::sessions_legacy::invalidate_sessions_cache();
            tracing::info!(
                session = name,
                verdict = "expired_worker_restored_for_archive",
                measured = true,
                n_considered = 1,
                "restored retired env so archive can use the normal reversible archived state"
            );
        } else {
            return (false, format!("session '{name}' not found"));
        }
    }
    // Set CC_ARCHIVED=1 FIRST, before stopping or killing anything. The tmux
    // watchdog (scripts/tmux-watchdog.sh) runs on a 30s interval and restarts
    // any non-archived worker whose Claude process has exited. Without this
    // early write, stop_session kills the Claude process, the watchdog fires
    // before kill_tmux_session runs, sees no CC_ARCHIVED flag, and restarts
    // the worker into a fresh tmux session that the subsequent kill misses.
    // Confirmed live on page-lakeshore: watchdog restart at 19:11:49, archive env
    // write at 19:12:00, 11s gap.
    let cfg = parse_env(name);
    {
        let mut early = parse_env(name);
        early.set("CC_ARCHIVED", "1");
        if early.write(&f).is_err() {
            return (false, "could not write session env".into());
        }
        crate::api::sessions_legacy::invalidate_sessions_cache();
    }
    if super::super::work::is_work(name) {
        let conversation = keep_live_conversation(name).await;
        tracing::info!(session = name, conversation = ?conversation, measured = true, n_considered = 1,
            verdict = if conversation.is_some() { "work_conversation_kept" } else { "work_conversation_unknown" },
            "a Work terminal is shutting down; the next send resumes this conversation, or starts a new one when none is known");
    }
    if is_running(name).await {
        let raw = if backend_of_cfg(&cfg) == "herdr" {
            herdr_capture(name, 50000).await
        } else {
            let ptq = pt(name);
            match run_cmd(
                "tmux",
                &["capture-pane", "-t", &ptq, "-p", "-S", "-"],
                Duration::from_secs(30),
            )
            .await
            {
                Some(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
                _ => String::new(),
            }
        };
        if !raw.trim().is_empty() {
            let _ = std::fs::create_dir_all(logs_dir());
            let data = raw.into_bytes();
            let start = data.len().saturating_sub(MAX_LOG_BYTES);
            let _ = std::fs::write(log_path(name), &data[start..]);
        }
        let _ = stop_session(state, name).await;
    }
    kill_tmux_session(name).await;
    sync_worker_row_archived(state, name, true).await;
    archive_session_issues(state, name, 1).await;
    let paused = pause_retired_worker_schedules(state, name, "archived").await;
    (true, format!("archived; {}", crate::runtime_jobs::schedule_lifecycle::retired_sentence(&paused)))
}

/// Archiving or deleting a worker forces a decision on its schedules (GS-12
/// finding 5: 33 enabled schedules kept firing into archived lanes, about
/// 2,200 fires a day). The default is to pause each one, logged by name and
/// returned to the caller; re-enabling is the owner's call after moving it to
/// a live worker. Both verbs are human-initiated (`session_destructive_allowed`).
pub(crate) async fn pause_retired_worker_schedules(
    state: &AppState,
    name: &str,
    why: &'static str,
) -> Vec<(String, String)> {
    let n = name.to_string();
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let slot_w = slot.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let paused = crate::runtime_jobs::schedule_lifecycle::pause_for_retired_worker(
                conn,
                &n,
                why,
                "owner",
            )?;
            let events = paused
                .iter()
                .map(|(id, _)| crate::db::PendingEvent {
                    entity_type: amux_core::revision::EntityType::Schedule,
                    entity_id: id.clone(),
                    mutation: amux_core::revision::MutationKind::Updated,
                    payload: None,
                })
                .collect::<Vec<_>>();
            let applied = !events.is_empty();
            *slot_w.lock().expect("paused slot") = paused;
            Ok(crate::db::WriteOutcome { applied, events })
        })
        .await;
    if let Err(e) = res {
        tracing::warn!(session = name, why, error = %e, verdict = "schedule_retired_worker_sweep_failed",
            measured = false, n_considered = 0,
            "could not pause a retired worker's schedules; they may keep firing");
    }
    let out = slot.lock().expect("paused slot").clone();
    out
}

/// The status half of archiving a lane, on a plain connection (AMUX-4715).
///
/// Separated from `archive_session_issues` so it can be driven by a test with a
/// memdb instead of a live `AppState`, which is the seam `index_once_at` and
/// `credential_preflight_from` use for the same reason. A round trip is the
/// property that matters here and it cannot be asserted through an async
/// handler that needs a whole server.
pub(crate) fn apply_archive_status_move(
    conn: &rusqlite::Connection,
    name: &str,
    flag: i64,
    now: i64,
) -> rusqlite::Result<usize> {
    if flag == 1 {
        // Remember, then terminal. `pre_archive_status` is written ONLY where it
        // is NULL: archiving an already-archived lane a second time must not
        // overwrite the original status with `discarded`, which would make the
        // second archive the lossy one.
        conn.execute(
            // The lease goes with the status, as `apply_lease_transition` does
            // on every other door: no non-doing card carries one (2026-11-06,
            // a lane archive left discarded cards still leased).
            "UPDATE issues SET pre_archive_status = status, status = 'discarded', updated = ?1, \
               lease_generation = lease_generation + (lease_owner IS NOT NULL), \
               lease_owner = NULL, lease_acquired_at = NULL, lease_heartbeat_at = NULL, lease_expires_at = NULL \
             WHERE session = ?2 AND deleted IS NULL \
               AND status NOT IN ('done','verified','discarded','quarantined','cancelled') \
               AND pre_archive_status IS NULL",
            rusqlite::params![now, name],
        )
    } else {
        // Restore exactly what was taken, and only that. A card whose status was
        // never moved by an archive has NULL here and is left alone, which is
        // every card predating this change including the 969 AMUX-4537 reports.
        conn.execute(
            "UPDATE issues SET status = pre_archive_status, pre_archive_status = NULL, updated = ?1 \
             WHERE session = ?2 AND deleted IS NULL AND pre_archive_status IS NOT NULL",
            rusqlite::params![now, name],
        )
    }
}

/// py:25107 _archive_session_issues — flip the archived bit on the lane's
/// cards, both directions.
///
/// AND MAKE THEM TERMINAL ON THE WAY IN, REVERSIBLY (AMUX-4715). This used to
/// flip `archived` with no status filter, so archiving a lane with live work
/// produced cards that are archived AND still claim to be in flight: 969 of
/// them across 59 lanes on 2026-09-16, which is what
/// `board.archived_cards_are_terminal` fails on. No view, no drain, no nudge
/// and no human surfaces an archived card again, so a `doing` one is a lie that
/// nobody is positioned to notice.
///
/// The prior status goes to `pre_archive_status` and comes BACK on unarchive.
/// The cheap version of this fix is a status filter that discards instead, and
/// it quietly makes a reversible operation lossy: archiving is undone today by
/// unarchiving, and a lane archived by mistake would come back with its live
/// work already terminal. The other candidate, leaving them unarchived, just
/// moves the red to `board.todo_is_reachable_by_dispatch`, because their lane
/// is gone and nothing can dispatch them.
///
/// ONE WRITE, both directions, so a lane cannot end up half-archived: the
/// status move and the `archived` flip are the same transaction.
pub(super) async fn archive_session_issues(state: &AppState, name: &str, flag: i64) {
    let name = name.to_string();
    let _ = state
        .store
        .write_async(move |conn| {
            let now = now_i64();
            let _ = apply_archive_status_move(conn, &name, flag, now);
            let n = conn
                .execute(
                    "UPDATE issues SET archived=?1, updated=?2 WHERE session=?3 AND deleted IS NULL AND archived!=?1",
                    rusqlite::params![flag, now, name],
                )
                .unwrap_or(0);
            Ok(crate::db::WriteOutcome {
                applied: n > 0,
                events: if n > 0 {
                    vec![crate::db::PendingEvent {
                        entity_type: amux_core::revision::EntityType::Other("issue".into()),
                        entity_id: name.clone(),
                        mutation: amux_core::revision::MutationKind::Updated,
                        payload: None,
                    }]
                } else {
                    vec![]
                },
            })
        })
        .await;
}

/// Persist the cold-start gate and report file failures to the lifecycle API.
pub(crate) fn set_legacy_paused(name: &str, paused: bool) -> anyhow::Result<()> {
    if !lane_env_exists(name) {
        return Ok(());
    }
    let mut cfg = parse_env(name);
    if paused {
        cfg.set("CC_PAUSED", "1");
    } else {
        cfg.remove("CC_PAUSED");
    }
    cfg.write(&env_path(name))?;
    // WHEN it was paused (AMUX-5237), so a send held for resume can tell the
    // sender "paused since <time>" instead of a bare "paused". Only a real
    // transition stamps it: re-pausing a paused lane keeps the original time.
    let meta = load_meta(name);
    if paused && meta_i64(&meta, "paused_at") <= 0 {
        update_meta(name, &[("paused_at", json!(now_i64()))]);
    } else if !paused {
        update_meta(name, &[("paused_at", Value::Null)]);
    }
    crate::api::sessions_legacy::invalidate_sessions_cache();
    Ok(())
}

/// Pause stops the process tree, including shell tools and local subagents.
/// No slash command is typed into a busy provider's composer. Conversation
/// metadata and terminal history remain available to the ordinary resume path.
pub(crate) async fn stop_for_pause(state: &AppState, name: &str) -> anyhow::Result<()> {
    let lock = session_op_lock(name);
    let _guard = lock.lock().await;
    stop_tree_locked(state, name).await
}

/// [`stop_for_pause`] for a caller already holding the lifecycle lock.
pub(super) async fn stop_tree_locked(state: &AppState, name: &str) -> anyhow::Result<()> {
    let adapter = crate::api::worker_exec::adapter_for_session(name);
    if let crate::api::worker_exec::Dispatch::Handled((ok, detail)) = adapter.stop(name).await {
        crate::api::worker_exec::note_dispatch(name, "stop", adapter.worker_type());
        anyhow::ensure!(ok, "{detail}");
        crate::api::sessions_legacy::invalidate_sessions_runtime_cache();
        let _ = state;
        return Ok(());
    }
    let cfg = parse_env(name);
    if !iterm2_id(&cfg).is_empty() {
        // Pausing holds amux's own sends; the owner's pane keeps running.
        return Ok(());
    }
    if backend_of_cfg(&cfg) == "herdr" {
        let (ok, detail) = stop_session_process(name).await;
        anyhow::ensure!(ok, "{detail}");
    } else {
        let pt = pt(name);
        let pane = tmux(&["list-panes", "-t", &pt, "-F", "#{pane_pid}"]).await;
        if let Some(out) = pane.filter(|o| o.status.success()) {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let root: i32 = line.trim().parse()?;
                terminate_pane_children(root).await?;
            }
        } else {
            anyhow::ensure!(
                !is_running(name).await,
                "could not locate worker process for pause"
            );
        }
        anyhow::ensure!(
            !is_running(name).await,
            "worker is still running after pause"
        );
        sleep_terminal(name).await;
    }
    clear_stopped_report(state, name).await?;
    tracing::info!(
        session = name,
        verdict = "pause_process_stopped",
        "worker pause verified process shutdown"
    );
    Ok(())
}

/// When amux stopped this worker for being idle, or 0. Cleared by a start.
pub(crate) fn idle_stopped_at(name: &str) -> i64 {
    meta_i64(&load_meta(name), "idle_stopped_at")
}

/// Does this worker run through its type's own adapter (a chat worker) rather
/// than a process in a tmux pane?
pub(crate) fn worker_has_own_runtime(name: &str) -> bool {
    matches!(
        crate::api::worker_exec::adapter_for_session(name).running(name),
        crate::api::worker_exec::Dispatch::Handled(_)
    )
}

/// Is a person attached to this worker's terminal (`amux attach`, mosh)?
pub(crate) async fn terminal_in_use(name: &str) -> bool {
    let pt = pt(name);
    tmux(&["display-message", "-p", "-t", &pt, "#{session_attached}"])
        .await
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<i64>().unwrap_or(0) > 0)
}

/// Will the next start resume what this worker is on now? `Ok` with the
/// transcript when there is one to read. Four of 29 workers measured
/// 2026-12-20 had reported a conversation that their saved record lacked, so
/// stopping them would have lost it: the reported id is saved here first.
pub(crate) fn conversation_saved(name: &str, reported: &str) -> Result<Option<PathBuf>, &'static str> {
    const NO: &str = "conversation_not_saved";
    let provider = provider_of(&parse_env(name));
    if provider == "claude" {
        if !reported.is_empty() {
            adopt_reported_conv_id(name, reported);
            if meta_str(&load_meta(name), "cc_conversation_id") != reported {
                return Err(NO);
            }
        }
        return transcript_path_for(name).map(Some).ok_or(NO);
    }
    let key = match provider.as_str() {
        "gemini" => "gemini_session_id",
        "grok" => "grok_session_id",
        "muse" => "muse_session_id",
        "codex" => "codex_session_id",
        _ => return Err(NO),
    };
    if meta_str(&load_meta(name), key).is_empty() { Err(NO) } else { Ok(None) }
}

/// Stop an idle worker (`runtime_jobs::idle_reaper`, which holds its locks and
/// has just measured it). The terminal's last screen goes to the log, so the
/// worker's page still shows it; the tmux session closes too, which returns
/// the two descriptors each one costs the tmux server.
pub(crate) async fn stop_idle_locked(state: &AppState, name: &str, reason: &str, idle_s: i64) -> anyhow::Result<()> {
    let screen = tmux_capture(name, 2000).await;
    stop_tree_locked(state, name).await?;
    save_session_log(name, &screen);
    // One moving to rmux is left open: its start brings the text over from it.
    if reason != crate::runtime_jobs::idle_reaper::MOVING {
        kill_tmux_session(name).await;
    }
    // Nothing is booting any more. A leftover marker sends the next message to
    // the boot queue, and it then waits a minute for the wake pass.
    update_meta(name, &[("idle_stopped_at", json!(now_i64())), ("idle_stop_reason", json!(reason)), ("boot_readiness_pending", json!(false))]);
    emit_event(state, name, "session.stopped", Some(json!({"reason": reason, "idle_s": idle_s})), None,
        crate::runtime_jobs::idle_reaper::SOURCE).await;
    crate::api::sessions_legacy::invalidate_sessions_cache();
    tracing::info!(session = name, reason, idle_s, measured = true, n_considered = 1, verdict = "idle_worker_stopped",
        "stopped an idle worker; its conversation is kept and a message or Start resumes it");
    Ok(())
}

pub(super) fn descendant_pids(root: i32, rows: &[(i32, i32)]) -> Vec<i32> {
    let mut parents = vec![root];
    let mut result = Vec::new();
    while let Some(parent) = parents.pop() {
        for &(pid, ppid) in rows {
            if ppid == parent && pid > 1 && pid != root && !result.contains(&pid) {
                result.push(pid);
                parents.push(pid);
            }
        }
    }
    result
}

pub(crate) async fn terminate_pane_children(root: i32) -> anyhow::Result<()> {
    terminate_owned_tree(root, false).await
}

pub(crate) async fn terminate_owned_tree(root: i32, include_root: bool) -> anyhow::Result<()> {
    anyhow::ensure!(root > 1, "invalid pane process id");
    // Freeze parents before walking deeper so tools cannot fork past the
    // snapshot while shutdown is underway. The pane shell itself stays alive.
    struct Frozen(Vec<i32>);
    impl Drop for Frozen {
        fn drop(&mut self) {
            for &pid in &self.0 {
                unsafe {
                    libc::kill(pid, libc::SIGCONT);
                }
            }
        }
    }
    let mut owned = Frozen(Vec::new());
    let result = async {
        if include_root {
            if unsafe { libc::kill(root, libc::SIGSTOP) } == 0 {
                owned.0.push(root);
            } else {
                let e = std::io::Error::last_os_error();
                anyhow::ensure!(
                    e.raw_os_error() == Some(libc::ESRCH),
                    "cannot stop process {root}: {e}"
                );
                return Ok(());
            }
        }
        loop {
            let out = run_cmd("ps", &["-axo", "pid=,ppid="], OP_TIMEOUT)
                .await
                .ok_or_else(|| anyhow::anyhow!("process tree probe timed out"))?;
            anyhow::ensure!(out.status.success(), "process tree probe failed");
            let rows: Vec<(i32, i32)> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|line| {
                    let mut words = line.split_whitespace();
                    Some((words.next()?.parse().ok()?, words.next()?.parse().ok()?))
                })
                .collect();
            let fresh: Vec<i32> = descendant_pids(root, &rows)
                .into_iter()
                .filter(|pid| !owned.0.contains(pid))
                .collect();
            if fresh.is_empty() {
                break;
            }
            for pid in fresh {
                // SIGSTOP cannot be caught; ESRCH means it already exited.
                if unsafe { libc::kill(pid, libc::SIGSTOP) } != 0 {
                    let e = std::io::Error::last_os_error();
                    anyhow::ensure!(
                        e.raw_os_error() == Some(libc::ESRCH),
                        "cannot stop process {pid}: {e}"
                    );
                } else {
                    owned.0.push(pid);
                }
            }
        }
        // Kill leaves first; no parent can create replacements while frozen.
        for &pid in owned.0.iter().rev() {
            if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
                let e = std::io::Error::last_os_error();
                anyhow::ensure!(
                    e.raw_os_error() == Some(libc::ESRCH),
                    "cannot terminate process {pid}: {e}"
                );
            }
        }
        owned.0.clear(); // Killed processes no longer need the cancellation guard.
        sleep_ms(100).await;
        Ok(())
    }
    .await;
    result
}

/// Sync a lifecycle change from the legacy (env-file) side to the Rust worker
/// table. Called when the legacy archive/wake verb changes CC_ARCHIVED so the
/// two substrates stay in agreement.
pub(crate) async fn sync_lifecycle_to_rust_worker(
    state: &AppState,
    name: &str,
    to: amux_core::worker::WorkerLifecycle,
) {
    use amux_core::worker::WorkerLifecycle;
    let name = name.to_string();
    let _ = state
        .store
        .write_async(move |conn| {
            let Some(row) = crate::db::queries::get_worker(conn, &name)? else {
                return Ok(crate::db::WriteOutcome {
                    applied: false,
                    events: vec![],
                });
            };
            let from: &[WorkerLifecycle] = match to {
                WorkerLifecycle::Archived => &[WorkerLifecycle::Active, WorkerLifecycle::Paused],
                WorkerLifecycle::Active => &[WorkerLifecycle::Paused, WorkerLifecycle::Archived],
                WorkerLifecycle::Paused => &[WorkerLifecycle::Active],
                WorkerLifecycle::Deleted => &[
                    WorkerLifecycle::Active,
                    WorkerLifecycle::Paused,
                    WorkerLifecycle::Archived,
                ],
            };
            let now = chrono::Utc::now().to_rfc3339();
            let n = crate::db::queries::update_worker_lifecycle(conn, &row.id, from, to, &now)?;
            Ok(crate::db::WriteOutcome {
                applied: n > 0,
                events: vec![],
            })
        })
        .await;
}

/// py:25137 reset_session — drop the conversation, keep the lane.
pub(super) async fn reset_session(state: &AppState, name: &str) -> (bool, String) {
    let f = env_path(name);
    if !f.exists() {
        return (false, format!("session '{name}' not found"));
    }
    if is_session_blocked(name) {
        return (
            false,
            "session is blocked; remove it from blocked-sessions.txt first".into(),
        );
    }
    if is_running(name).await {
        let ptq = pt(name);
        if let Some(o) = run_cmd(
            "tmux",
            &["capture-pane", "-t", &ptq, "-p", "-S", "-"],
            Duration::from_secs(30),
        )
        .await
        {
            let raw = String::from_utf8_lossy(&o.stdout).into_owned();
            if !raw.trim().is_empty() {
                let data = raw.into_bytes();
                let start = data.len().saturating_sub(MAX_LOG_BYTES);
                let _ = std::fs::write(log_path(name), &data[start..]);
            }
        }
        let _ = stop_session(state, name).await;
        kill_tmux_session(name).await;
    }
    let mut meta = load_meta(name);
    meta.remove("cc_conversation_id");
    meta.remove("cc_session_name");
    save_meta(name, &meta);
    let (ok, msg) = start_session_as("api-reset", state, name, "", false).await;
    if ok {
        (true, "reset — fresh conversation, lane intact".into())
    } else {
        (false, msg)
    }
}

/// py:25184 wake_session — clear CC_ARCHIVED, un-archive cards, start.
pub(super) async fn wake_session(state: &AppState, name: &str) -> (bool, String) {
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
    let mut cfg = parse_env(name);
    let was_paused = cfg.get("CC_PAUSED") == Some("1");
    cfg.remove("CC_ARCHIVED");
    if cfg.write(&f).is_err() {
        return (false, "could not write session env".into());
    }
    sync_worker_row_archived(state, name, false).await;
    archive_session_issues(state, name, 0).await;
    // WAKE BRINGS A WORKER BACK, INCLUDING FROM A PAUSE. Archiving usually
    // happens to a paused worker, so CC_PAUSED rides along into the archive,
    // and start_session then refused the woken worker with "worker is paused;
    // resume it first" (owner, 2026-10-01). Resume through the same lifecycle
    // path the Resume button uses, which clears the pause and starts it.
    if was_paused {
        let resp = crate::api::workers::resume_worker(
            axum::extract::State(state.clone()),
            None,
            axum::extract::Path(name.to_string()),
        )
        .await;
        let ok = resp.status().is_success();
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        tracing::info!(session = %name, verdict = if ok { "wake_resumed_paused" } else { "wake_resume_refused" },
            measured = true, n_considered = 1, "woke an archived worker that was also paused");
        return if ok {
            (true, "woken: un-archived and resumed".into())
        } else {
            (false, format!("un-archived, but resuming it was refused: {body}"))
        };
    }
    start_session_as("api-wake", state, name, "", false).await
}

/// A shutdown a server restart cut short leaves the terminal running, marked
/// shut down, and often at Claude Code's "Background work is running" exit
/// question. Answer it with Esc (stay) and mark the terminal open again.
pub(crate) async fn undo_interrupted_close(state: &AppState, name: &str) -> bool {
    if exit_question_open(&strip_ansi(&tmux_capture(name, 40).await)) {
        send_key(name, "Escape").await;
    }
    wake_session(state, name).await.0
}

pub(crate) fn exit_question_open(frame: &str) -> bool {
    frame.contains("Background work is running") && frame.contains("Exit and stop tasks") && frame.contains("esc to cancel")
}

/// py:25832 _resize_pane — refuse when a real client is attached.
pub(super) async fn resize_pane(name: &str, cols: i64, rows: i64) -> (bool, String) {
    // AMUX-2634: refresh the VIEWER LEASE first, before any early return.
    // `resize-window` makes tmux pin `window-size manual`, so this call used to
    // narrow the worker's output permanently; `runtime_jobs::pane_size` now
    // restores the pane once the lease goes stale. It must be refreshed on the
    // "already sized" path too — a reader sitting still at one width is still a
    // reader, and refreshing only on CHANGE would yank the pane back under them.
    crate::runtime_jobs::pane_size::note_resize(&tmux_name(name));
    // Never shrink below spawn width: a narrow peek must not degrade the worker.
    // The SPA has overflow-x:auto so the viewer scrolls instead.
    let spawn_cols = crate::runtime_jobs::pane_size::configured_cols() as i64;
    let cols = cols.clamp(spawn_cols, 300);
    let rows = rows.clamp(20, 100);
    let stq = st(name);
    if let Some(o) = tmux(&["list-clients", "-t", &stq, "-F", "#{client_name}"]).await {
        if o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty() {
            return (false, "terminal client attached — its size wins".into());
        }
    }
    if let Some(o) = tmux(&[
        "display-message",
        "-p",
        "-t",
        &stq,
        "#{window_width}x#{window_height}",
    ])
    .await
    {
        if o.status.success()
            && String::from_utf8_lossy(&o.stdout).trim() == format!("{cols}x{rows}")
        {
            return (true, "already sized".into());
        }
    }
    let cs = cols.to_string();
    let rs = rows.to_string();
    let _ = tmux(&["resize-window", "-t", &stq, "-x", &cs, "-y", &rs]).await;
    (true, format!("resized to {cols}x{rows}"))
}

// ---------------------------------------------------------------------------
// Agent panel navigation (py:25861-25959) — every key gated on a fresh
// capture; the Background dialog is cancelled, never confirmed.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Saved-log helpers (py:5175-5478).
// ---------------------------------------------------------------------------

pub(super) fn load_session_log(name: &str, tail_bytes: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let lp = log_path(name);
    let Ok(mut f) = std::fs::File::open(&lp) else {
        return String::new();
    };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    if tail_bytes > 0 && size > tail_bytes && f.seek(SeekFrom::Start(size - tail_bytes)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// py:5175 save_session_log (throttle omitted — the rust origin saves on the
/// peek path only when it actually captured something new; the Python
/// throttle exists to protect a 10MB rewrite loop under polling, which the
/// append path below avoids equally well by being append-only until cap).
pub(super) fn save_session_log(name: &str, content: &str) {
    if content.trim().is_empty() {
        return;
    }
    let _ = std::fs::create_dir_all(logs_dir());
    let lp = log_path(name);
    let data = content.as_bytes();
    // APPEND-ONLY. This used to read the whole file, concatenate, and rewrite
    // the last MAX_LOG_BYTES whenever the cap was crossed — two defects at
    // once. First, the pipe-pane writer holds an O_APPEND fd on this same
    // file, so a read-modify-write races it and silently drops whatever the
    // writer appended between the read and the write. Second, it made size
    // discipline a policy owned by TWO components that disagreed: this one
    // trimmed to 10MB, the writer rolls at AMUX_LOG_MAX_MB. Five logs on the
    // live fleet sat at exactly 10,485,760 bytes from this path.
    //
    // Rotation now has exactly one owner — the writer, which holds the fd. A
    // session with no writer can drift over the cap until its next start arms
    // one; that is bounded and comprehensible, which two racing trimmers were
    // not.
    use std::io::Write as _;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lp)
    {
        let _ = f.write_all(data);
    }
}

/// py:5464 _write_plain_log — ANSI-stripped mirror for the session to Read.
pub(super) fn write_plain_log(name: &str) -> Option<(PathBuf, usize)> {
    let lp = log_path(name);
    if !lp.exists() {
        return None;
    }
    let text = std::fs::read_to_string(&lp).unwrap_or_else(|_| {
        String::from_utf8_lossy(&std::fs::read(&lp).unwrap_or_default()).into_owned()
    });
    let clean = collapse_blank_runs(&strip_ansi(&text));
    let cp = plain_log_path(name);
    std::fs::create_dir_all(cp.parent()?).ok()?;
    std::fs::write(&cp, clean.as_bytes()).ok()?;
    Some((cp, clean.len()))
}

/// Previous generation produced by the writer's rotation.
pub(super) fn rotated_log_path(name: &str) -> PathBuf {
    logs_dir().join(format!("{name}.log.1"))
}

/// The signals `/api/debug/logs` correlates for ONE session.
pub(crate) struct LogSignals {
    pub running: bool,
    pub piped: bool,
    /// Seconds since the log file was last written. `None` = no log file.
    pub log_age_s: Option<i64>,
    /// Seconds since the pane last painted. `None` = never.
    pub pane_activity_age_s: Option<i64>,
    /// Seconds since the pipe-pane writer was armed. 0 = no writer known.
    pub writer_age_s: i64,
    pub stale_s: i64,
}

/// The verdict, as a pure function of the signals (AF-96).
///
/// This logic used to live inline in the handler, which meant the alarm it
/// exists to raise could not be shown to FIRE. AMUX-2628's own entry claimed it
/// had been "extracted as a pure function and unit-tested against this
/// incident's own numbers so the alarm is demonstrably able to fire" — it had
/// not, and that gap is the precise half ethos rule 7 protects: an instrument
/// nobody can test is one nobody can trust to be more than decoration.
///
/// `stale` is the discriminating verdict: piping is on, and the pane painted
/// MORE RECENTLY than the log was written. Everything else here exists to keep
/// that cell honest — `recovering` and `idle` are the two states that otherwise
/// masquerade as it.
pub(crate) fn log_verdict(s: &LogSignals) -> (&'static str, String) {
    if !s.running {
        return ("not-running", "no tmux pane for this session".to_string());
    }
    if !s.piped {
        return (
            "unpiped",
            "pane is running but pipe-pane is OFF — nothing is being logged".to_string(),
        );
    }
    match (s.log_age_s, s.pane_activity_age_s) {
        (Some(la), Some(aa)) if la > s.stale_s && aa < la => {
            // Was a writer even present when that output happened? If the writer
            // is YOUNGER than the gap, the missing output predates it and the
            // pipe is merely waiting for the pane to speak again — a different,
            // non-actionable state.
            if s.writer_age_s > 0 && s.writer_age_s < aa {
                (
                    "recovering",
                    format!(
                        "pipe re-armed {}s ago; the {la}s-old log predates it and the pane has not written since",
                        s.writer_age_s
                    ),
                )
            } else {
                (
                    "stale",
                    format!("piping on but no write in {la}s while the pane was active {aa}s ago"),
                )
            }
        }
        (None, _) => ("stale", "piping on but no log file exists".to_string()),
        (Some(la), _) => {
            if la > s.stale_s {
                (
                    "idle",
                    format!("no write in {la}s, but the pane is idle too"),
                )
            } else {
                ("ok", format!("last write {la}s ago"))
            }
        }
    }
}

/// GET /api/debug/logs — per-session logging health.
///
/// This endpoint exists because of the AMUX-2628 failure MODE, not merely the
/// bug: every log on the fleet stopped growing and NOTHING said so for over an
/// hour. Each individual signal looked healthy — `pane_pipe` was 1, the writer
/// process was alive holding the right inode, the file existed — and the only
/// way to see the fault was to correlate three facts that no single view put
/// side by side. So this reports the correlation, and computes the VERDICT
/// rather than leaving it to whoever is reading (ethos rule 4: the instrument
/// has to be able to express the discriminator).
///
/// The discriminating verdict is `stale`: piping is on and the pane has been
/// active more recently than the log was written. That is the exact shape of
/// this incident and it is what a sweep can key on tomorrow.
pub async fn debug_logs(RawQuery(q): RawQuery) -> Response {
    let qs = parse_qs(q.as_deref().unwrap_or(""));
    let stale_s: u64 = qs_first(&qs, "stale_s", "120").parse().unwrap_or(120);
    let now = now_i64();

    // One tmux call for the whole fleet: name, pipe state, and when the
    // session last produced activity. Correlating per session would be 3N
    // spawns and would also sample the three fields at different instants.
    let mut panes: BTreeMap<String, (bool, i64)> = BTreeMap::new();
    let mut unmanaged = 0usize;
    if let Some(o) = tmux(&[
        "list-panes",
        "-a",
        "-F",
        // window_activity, NOT session_activity. Measured on tmux 3.6a: a
        // pane writing output moves #{window_activity} and leaves
        // #{session_activity} untouched (it tracks session-level use). Keying
        // the stale verdict on session_activity made every busy pane look
        // dormant — the verdict would have answered, plausibly, and wrongly.
        // `|`, not a tab: in the server's C locale tmux prints a tab as `_`
        // (see runtime_jobs::pane_size), which left this list empty.
        "#{session_name}|#{pane_pipe}|#{window_activity}",
    ])
    .await
    {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let mut it = line.split('|');
            let (Some(sess), Some(pipe), Some(act)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            let Some(name) = sess.strip_prefix("amux-") else {
                continue;
            };
            // Only sessions amux MANAGES. A tmux session with no `<name>.env`
            // was not created by the session verbs, so amux never armed a pipe
            // for it and "unpiped" is not a fault. Counting them made
            // `healthy` permanently false on this machine (12 leftover
            // zz-*/smprobe-* panes), and a verdict that can never be green is
            // one nobody reads — the same defect as a threshold below the
            // baseline. The skipped count is reported rather than dropped, so
            // the exemption cannot hide a real session that lost its env file.
            if !env_path(name).exists() {
                unmanaged += 1;
                continue;
            }
            let e = panes.entry(name.to_string()).or_insert((false, 0));
            e.0 |= pipe.trim() == "1";
            e.1 = e.1.max(act.trim().parse::<i64>().unwrap_or(0));
        }
    }

    // Writer liveness, one `ps` for the fleet. "pipe on but the writer died"
    // and "pipe on, writer alive, nothing arriving" are different bugs and
    // were indistinguishable during the incident.
    let mut writers: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    // -ww: without it macOS ps truncates the command line, and the writer's
    // argv is ~3.3KB of embedded program with the log path at the very END —
    // i.e. exactly the part that gets cut, so every writer would read as absent.
    if let Some(o) = run_cmd("ps", &["-axww", "-o", "pid=,lstart=,command="], OP_TIMEOUT).await {
        let dir = logs_dir().to_string_lossy().into_owned();
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let Some(idx) = line.find(&dir) else { continue };
            // The writer's own signature, not "python3": the CHILD process is
            // spelled `.../MacOS/Python -c ...` on macOS, so a python3 test
            // silently matched nothing and reported every writer dead.
            if !line.contains("sys.argv") {
                continue;
            }
            let tail = &line[idx + dir.len()..];
            let file = tail
                .trim_start_matches('/')
                .split_whitespace()
                .next()
                .unwrap_or("");
            let Some(base) = file.strip_suffix(".log") else {
                continue;
            };
            let mut head = line.split_whitespace();
            let Some(Ok(pid)) = head.next().map(str::parse::<i64>) else {
                continue;
            };
            // lstart is a fixed 5-field ctime string ("Sun Aug  9 21:34:13
            // 2026"). How long the WRITER has existed is what separates "this
            // pipe is broken now" from "this pipe was just re-armed and the
            // pane has not spoken since" — without it the surface stays red
            // after a correct fix, which is how a verdict stops being read.
            let stamp: Vec<&str> = head.clone().take(5).collect();
            let started = if stamp.len() == 5 {
                {
                    use chrono::TimeZone as _;
                    chrono::NaiveDateTime::parse_from_str(&stamp.join(" "), "%a %b %e %H:%M:%S %Y")
                        .ok()
                        .and_then(|d| chrono::Local.from_local_datetime(&d).single())
                        .map(|d: chrono::DateTime<chrono::Local>| d.timestamp())
                        .unwrap_or(0)
                }
            } else {
                0
            };
            writers.entry(base.to_string()).or_insert((pid, started));
        }
    }

    let mut names: Vec<String> = panes.keys().cloned().collect();
    if let Ok(rd) = std::fs::read_dir(logs_dir()) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("log") {
                if let Some(s) = p.file_stem().and_then(|s| s.to_str()) {
                    if panes.contains_key(s) {
                        continue;
                    }
                    if env_path(s).exists() {
                        names.push(s.to_string());
                    }
                }
            }
        }
    }
    names.sort();
    names.dedup();

    let mut rows = Vec::new();
    let (mut ok, mut stale, mut unpiped, mut idle, mut recovering) = (0, 0, 0, 0, 0);
    for name in &names {
        let (piped, activity) = panes.get(name).copied().unwrap_or((false, 0));
        let running = panes.contains_key(name);
        let lp = log_path(name);
        let md = lp.metadata().ok();
        let size = md.as_ref().map(|m| m.len());
        let log_age = md
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| now - d.as_secs() as i64);
        let act_age = if activity > 0 {
            Some(now - activity)
        } else {
            None
        };

        // The verdict is `log_verdict`'s to make, not this handler's (AF-96) —
        // the counters below are the only thing that stays here, because they
        // are a property of the sweep rather than of one session.
        let (verdict, detail) = log_verdict(&LogSignals {
            running,
            piped,
            log_age_s: log_age,
            pane_activity_age_s: act_age,
            writer_age_s: writers.get(name).map(|(_, st)| now - st).unwrap_or(0),
            stale_s: stale_s as i64,
        });
        match verdict {
            "unpiped" => unpiped += 1,
            "recovering" => recovering += 1,
            "stale" => stale += 1,
            "idle" => idle += 1,
            "ok" => ok += 1,
            _ => {}
        }
        rows.push(json!({
            "name": name,
            "running": running,
            "pipe": piped,
            "writer_pid": writers.get(name).map(|(p, _)| *p),
            "writer_age_s": writers.get(name).map(|(_, st)| now - st),
            "log_bytes": size,
            "log_age_s": log_age,
            "pane_activity_age_s": act_age,
            "rotated_bytes": rotated_log_path(name).metadata().map(|m| m.len()).ok(),
            "verdict": verdict,
            "detail": detail,
        }));
    }

    // AF-320. `healthy: true` over zero rows is the dangerous reading here: a
    // sweep reads that one boolean, and an empty fleet and an unlistable one
    // both produce it. n_considered is the lanes actually examined.
    j200(crate::api::measured::measured(
        json!({
        "checked_at": now,
        "stale_s": stale_s,
        // Panes named amux-* that amux does not manage (no session env file).
        // Named, not silently dropped.
        "unmanaged_panes_skipped": unmanaged,
        "config": {
            "raw_capture": log_raw_capture(),
            "rotate_max_bytes": log_rotate_bytes(),
            "flush_ms": log_flush_ms(),
        },
        "counts": {
            "total": rows.len(), "ok": ok, "stale": stale,
            "unpiped": unpiped, "idle": idle, "recovering": recovering,
            "not_running": rows.len() - ok - stale - unpiped - idle - recovering,
        },
        // The whole point of the endpoint: a sweep reads this one boolean.
        "healthy": stale == 0 && unpiped == 0,
        "sessions": rows,
        }),
        rows.len(),
    ))
}

pub(super) fn mark_pending_structured_resume(state: &AppState, name: &str, reason: &str) -> bool {
    if session_is_isolated(name) {
        tracing::info!(
            session = name,
            reason,
            measured = true,
            n_considered = 1,
            verdict = "isolated_restart_context_suppressed",
            "isolated configuration restart preserves CLI transport without board context"
        );
        return true;
    }
    let meta = load_meta(name);
    let cfg = parse_env(name);
    let context = state
        .store
        .read()
        .map_err(|e| e.to_string())
        .and_then(|conn| {
            resume_context_from_state(
                &conn,
                name,
                &meta_str(&meta, "cc_cwd"),
                cfg.get_or("CC_DIR", ""),
            )
        });
    let context = match context {
        Ok(context) => context,
        Err(error) => {
            tracing::warn!(session = name, %error, reason, measured = false, n_considered = 1,
                verdict = "swap_context_unresolved", "worker restart refused: durable identity could not be preserved");
            return false;
        }
    };
    let mut pending = meta;
    if context.card.is_none()
        && state
            .store
            .read()
            .ok()
            .is_some_and(|conn| empty_resume_queue(&conn, name).unwrap_or(false))
    {
        for key in [
            "pending_structured_resume",
            "pending_structured_resume_reason",
            "pending_structured_resume_context",
            "pending_structured_resume_token",
        ] {
            pending.remove(key);
        }
        if save_resume_meta(name, &pending).is_err() {
            return false;
        }
        tracing::info!(session=name,measured=true,n_considered=1,model_calls=0,verdict="empty_restart_no_model_turn",
            "worker has no pending request or open work; config restart does not manufacture a paid turn");
        return true;
    }
    pending.insert("pending_structured_resume".into(), json!(now_i64()));
    pending.insert("pending_structured_resume_reason".into(), json!(reason));
    pending.insert("pending_structured_resume_context".into(), json!(&context));
    pending.insert(
        "pending_structured_resume_token".into(),
        json!(ulid::Ulid::new().to_string()),
    );
    if let Err(error) = save_resume_meta(name, &pending) {
        tracing::warn!(session = name, %error, verdict = "swap_context_persist_failed",
            "worker restart refused before config mutation: resume context was not saved");
        return false;
    }
    tracing::info!(session = name, card = ?context.card, cwd = %context.cwd,
        reason, measured = true, n_considered = 1, verdict = "swap_context_persisted",
        "worker restart preserved exact durable task and directory");
    true
}

pub(super) fn empty_resume_queue(conn: &rusqlite::Connection, name: &str) -> rusqlite::Result<bool> {
    // A delivered human message is history, not pending work. Treating every
    // historical `type=user` row as a new request manufactured a paid board
    // inspection on each model change, even after the worker answered it.
    conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM cmd_history WHERE session=?1 AND capture_pending!=0) AND NOT EXISTS(SELECT 1 FROM steering_queue WHERE session=?1) AND NOT EXISTS(SELECT 1 FROM issues WHERE session=?1 AND archived=0 AND deleted IS NULL AND status NOT IN ('done','verified','discarded','quarantined','cancelled'))",[name],|r|r.get(0))
}

// The resume protocol must observe a failed write; save_meta's historical
// best-effort contract is unsuitable for authorizing a destructive restart.
pub(super) fn save_resume_meta(name: &str, meta: &Map<String, Value>) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(sessions_dir())?;
    let path = meta_path(name);
    let temp = path.with_extension(format!("resume-{}", ulid::Ulid::new()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(Value::Object(meta.clone()).to_string().as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp, &path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

pub(super) fn write_swap_config(
    state: &AppState,
    name: &str,
    cfg: &EnvFile,
    running: bool,
    reason: &str,
) -> Result<(), (StatusCode, &'static str)> {
    if running && !mark_pending_structured_resume(state, name, reason) {
        return Err((
            StatusCode::CONFLICT,
            "restart refused: durable task/directory context is unresolved",
        ));
    }
    cfg.write(&env_path(name)).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not write session env",
        )
    })
}

/// A model/provider switch is the one moment the harness has direct evidence
/// that a configured model became the running model. Keep that fact separate
/// from provider self-reports, which may belong to the previous process life.
/// The model or provider change the owner asked for, and where it stands
/// (owner, 12-11: a change "is either delayed or doesn't happen at all";
/// the UI shows it only once it took effect, or says why not). Kept in the
/// worker's meta as `model_change` and published on /api/sessions:
///
/// - `applied`    the running agent is on it (or it restarted onto it)
/// - `turn_end`   the worker is mid-turn; delivered when the turn ends
/// - `next_start` the worker is not running; it starts on the new value
/// - `refused`    the agent refused the id; nothing changed
/// - `failed`     it did not take (`why` says how); logged as
///   verdict=model_change_not_applied
pub(crate) const MODEL_CHANGE_KEY: &str = "model_change";

/// Meta key: when the owner last did something that may lift a usage limit
/// amux cannot see end on its own (#565). Read by `auto_resume_decision`.
pub(crate) const LIMIT_LIFT_KEY: &str = "limit_lift_at";

/// Is this owner input one that may lift a limit: buying usage credits or
/// switching model? Leading whitespace aside, the slash command must be the
/// whole first word.
pub(crate) fn is_limit_lift_command(text: &str) -> bool {
    let first = text.split_whitespace().next().unwrap_or("");
    first == "/usage-credits" || first == "/model"
}

/// Stamp `limit_lift_at` on a worker that is limited right now; a worker with
/// no limit has nothing to lift, so nothing is written.
pub(crate) fn note_limit_lift(name: &str, why: &str) {
    let meta = load_meta(name);
    if meta_i64(&meta, "rate_limited_since") <= 0 {
        return;
    }
    let now = now_i64();
    update_meta(name, &[(LIMIT_LIFT_KEY, json!(now))]);
    tracing::info!(target: "amux::usage_reset", session = name, why, at = now, measured = true, n_considered = 1,
        verdict = "limit_lift_noted", "the owner acted on a limited worker; amux may resume it once it is idle");
}

pub(crate) fn record_model_change(name: &str, provider: &str, model: &str, state: &str, why: &str) {
    if state == "applied" {
        note_limit_lift(name, "model_changed");
    }
    let mut meta = load_meta(name);
    meta.insert(MODEL_CHANGE_KEY.into(), json!({
        "model": model, "provider": provider, "state": state, "why": why, "at": now_i64(),
    }));
    save_meta(name, &meta);
    if state == "failed" {
        tracing::warn!(session = name, provider, model, why, measured = true, n_considered = 1,
            verdict = "model_change_not_applied",
            "a requested model/provider change did not take effect");
    } else {
        tracing::info!(session = name, provider, model, state, measured = true, n_considered = 1,
            verdict = "model_change_recorded", "a model/provider change was recorded");
    }
}

pub(super) fn set_confirmed_active_model(name: &str, provider: &str, model: Option<&str>) {
    let mut meta = load_meta(name);
    if let Some(model) = model.filter(|m| !m.trim().is_empty()) {
        meta.insert("active_model_confirmed".into(), json!(model));
        meta.insert("active_model_provider".into(), json!(provider));
        meta.insert("active_model_confirmed_at".into(), json!(now_i64()));
    } else {
        meta.remove("active_model_confirmed");
        meta.remove("active_model_provider");
        meta.remove("active_model_confirmed_at");
    }
    save_meta(name, &meta);
}

// ---------------------------------------------------------------------------
// get_claude_stats (py:9619), cc tasks (py:5505), git info (py:21236).
// ---------------------------------------------------------------------------

pub(super) fn get_claude_stats(work_dir: &str) -> Value {
    if work_dir.is_empty() {
        return json!({"tokens": 0, "last_active": ""});
    }
    let project_dir = claude_home().join("projects").join(project_name(work_dir));
    let Ok(rd) = std::fs::read_dir(&project_dir) else {
        return json!({"tokens": 0, "last_active": ""});
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("jsonl"))
        .filter_map(|p| {
            p.metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .map(|t| (t, p))
        })
        .collect();
    files.sort_by_key(|e| std::cmp::Reverse(e.0));
    let Some((_, newest)) = files.first() else {
        return json!({"tokens": 0, "last_active": ""});
    };
    let mut total_in: i64 = 0;
    let mut total_out: i64 = 0;
    let mut last_ts = String::new();
    for entry in iter_jsonl_tail(newest, 5_000_000) {
        if let Some(ts) = entry["timestamp"].as_str() {
            if !ts.is_empty() {
                last_ts = ts.to_string();
            }
        }
        let usage = &entry["message"]["usage"];
        if usage.is_object() {
            total_in += usage["input_tokens"].as_i64().unwrap_or(0);
            total_in += usage["cache_read_input_tokens"].as_i64().unwrap_or(0);
            total_out += usage["output_tokens"].as_i64().unwrap_or(0);
        }
    }
    json!({"tokens": total_in + total_out, "last_active": last_ts})
}

pub(super) fn plan_stale_hide_secs() -> f64 {
    crate::environment::process("AMUX_PLAN_STALE_HIDE_HOURS")
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(24.0)
        * 3600.0
}

/// py:5505 _session_cc_tasks — Claude Code's native task list, read-only.
pub(super) async fn session_cc_tasks(name: &str) -> Value {
    let empty = json!({"tasks": [], "counts": {}, "active": Value::Null, "total": 0});
    let owner = meta_str(&load_meta(name), "cc_session_name");
    if !owner.is_empty() && owner != name {
        return json!({"tasks": [], "counts": {}, "active": Value::Null, "total": 0,
                      "_suppressed": format!("cross-linked to {owner}")});
    }
    let Some(p) = session_jsonl_path(name) else {
        return empty;
    };
    let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
        return empty;
    };
    let tdir = super::super::claude_config::for_session(name).join("tasks").join(stem);
    if !tdir.is_dir() {
        return empty;
    }
    // Fresh-splash guard (py:5540): a brand-new conversation with no turns
    // must not surface the dead conversation's plan.
    let raw = tmux_capture(name, 40).await;
    if !raw.is_empty() {
        let clean = strip_ansi(&raw);
        if let Some(i) = clean.rfind("Claude Code v") {
            let after = &clean[i..];
            if !after.contains('\u{23fa}') && !after.contains('\u{25cf}') {
                return empty;
            }
        }
    }
    let mut tasks: Vec<(f64, Value)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&tdir) {
        for e in rd.flatten() {
            let path = e.path();
            let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !fname.ends_with(".json")
                || !fname
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
            {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(d) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if !d.is_object() {
                continue;
            }
            let mtime = path
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let stem = fname.trim_end_matches(".json");
            let id = d["id"].as_str().map(String::from).unwrap_or_else(|| {
                if d["id"].is_number() {
                    d["id"].to_string()
                } else {
                    stem.to_string()
                }
            });
            tasks.push((
                mtime,
                json!({
                    "id": id,
                    "subject": d["subject"].as_str().or(d["activeForm"].as_str()).unwrap_or("").trim(),
                    "activeForm": d["activeForm"].as_str().unwrap_or("").trim(),
                    "status": if d["status"].is_string() { d["status"].clone() } else { json!("pending") },
                    "blockedBy": d["blockedBy"].as_array().map(|a| a.iter().map(|x| json!(x.as_str().map(String::from).unwrap_or_else(|| x.to_string()))).collect::<Vec<_>>()).unwrap_or_default(),
                }),
            ));
        }
    }
    tasks.sort_by_key(|(_, t)| {
        t["id"]
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(1_000_000)
    });
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    for (_, t) in &tasks {
        *counts
            .entry(t["status"].as_str().unwrap_or("pending").to_string())
            .or_insert(0) += 1;
    }
    let active = tasks
        .iter()
        .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(_, t)| t.clone())
        .unwrap_or(Value::Null);
    let updated_at = tasks.iter().map(|(m, _)| *m).fold(0.0_f64, f64::max) as i64;
    if updated_at > 0 && now_f64() - updated_at as f64 > plan_stale_hide_secs() {
        return empty;
    }
    json!({
        "tasks": tasks.iter().map(|(_, t)| t.clone()).collect::<Vec<_>>(),
        "counts": counts,
        "active": active,
        "total": tasks.len(),
        "updated_at": updated_at,
    })
}

pub(super) async fn git_out(wd: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut full = vec!["-C", wd];
    full.extend_from_slice(args);
    let out = run_cmd("git", &full, timeout).await?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

/// py:21236 _git_info (cache omitted — one caller per request here; the
/// Python cache defends a 60-session polling loop this origin doesn't run).
pub(super) async fn git_info(work_dir: &str, detail: bool) -> Value {
    if work_dir.is_empty() {
        return json!({"branch": "", "repo": ""});
    }
    let branch = git_out(
        work_dir,
        &["branch", "--show-current"],
        Duration::from_secs(2),
    )
    .await
    .map(|s| s.trim().to_string())
    .unwrap_or_default();
    let repo = if branch.is_empty() {
        String::new()
    } else {
        git_out(
            work_dir,
            &["rev-parse", "--show-toplevel"],
            Duration::from_secs(2),
        )
        .await
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
    };
    let mut result = json!({"branch": branch, "repo": repo});
    if !detail || branch.is_empty() {
        return result;
    }
    let mut ahead_base = String::new();
    let mut ahead: Vec<String> = Vec::new();
    for base in ["main", "master", "dev", "develop"] {
        if let Some(out) = git_out(
            work_dir,
            &[
                "log",
                &format!("{base}..HEAD"),
                "--oneline",
                "--no-decorate",
            ],
            OP_TIMEOUT,
        )
        .await
        {
            ahead_base = base.to_string();
            ahead = out
                .trim()
                .lines()
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect();
            break;
        }
    }
    result["ahead_base"] = json!(ahead_base);
    result["ahead"] = json!(ahead);
    let status: Vec<String> = git_out(work_dir, &["status", "--short"], OP_TIMEOUT)
        .await
        .map(|o| {
            o.trim()
                .lines()
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    result["dirty"] = json!(!status.is_empty());
    result["status"] = json!(status);
    fn parse_numstat(out: &str) -> Vec<Value> {
        out.trim()
            .lines()
            .filter_map(|line| {
                let parts: Vec<&str> = line.splitn(3, '\t').collect();
                if parts.len() == 3 {
                    Some(json!({
                        "file": parts[2],
                        "added": parts[0].parse::<i64>().unwrap_or(0),
                        "deleted": parts[1].parse::<i64>().unwrap_or(0),
                    }))
                } else {
                    None
                }
            })
            .collect()
    }
    result["files_unstaged"] = json!(git_out(work_dir, &["diff", "--numstat"], OP_TIMEOUT)
        .await
        .map(|o| parse_numstat(&o))
        .unwrap_or_default());
    result["files_staged"] =
        json!(
            git_out(work_dir, &["diff", "--cached", "--numstat"], OP_TIMEOUT)
                .await
                .map(|o| parse_numstat(&o))
                .unwrap_or_default()
        );
    if !ahead_base.is_empty() && !ahead.is_empty() {
        result["files_committed"] = json!(git_out(
            work_dir,
            &["diff", &format!("{ahead_base}..HEAD"), "--numstat"],
            OP_TIMEOUT
        )
        .await
        .map(|o| parse_numstat(&o))
        .unwrap_or_default());
    } else {
        result["files_committed"] = json!([]);
    }
    result["remote_url"] = json!(git_out(
        work_dir,
        &["remote", "get-url", "origin"],
        Duration::from_secs(3)
    )
    .await
    .map(|s| s.trim().to_string())
    .unwrap_or_default());
    result["unpushed"] = json!(git_out(
        work_dir,
        &["log", "@{u}..HEAD", "--oneline", "--no-decorate"],
        OP_TIMEOUT
    )
    .await
    .map(|o| o.trim().lines().filter(|l| !l.is_empty()).count())
    .unwrap_or(0));
    result
}

/// py:18858/18877 — dirty files scoped to this session's territory.
pub(crate) fn all_session_workdirs() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Ok(rd) = std::fs::read_dir(sessions_dir()) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("env") {
                continue;
            }
            let Some(n) = p.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let wd = session_work_dir(n);
            if !wd.is_empty() {
                out.insert(n.to_string(), wd);
            }
        }
    }
    out
}

pub(super) async fn session_dirty_files(name: &str, work_dir: &str) -> Vec<String> {
    let wd = expanduser(work_dir)
        .canonicalize()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| work_dir.to_string());
    let mut args: Vec<String> = vec![
        "status".into(),
        "--porcelain".into(),
        "--".into(),
        ".".into(),
    ];
    for (other, od) in all_session_workdirs() {
        if other == name {
            continue;
        }
        if od != wd && format!("{od}/").starts_with(&format!("{wd}/")) {
            if let Ok(rel) = Path::new(&od).strip_prefix(&wd) {
                args.push(format!(":(exclude){}", rel.display()));
            }
        }
    }
    let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
    match git_out(&wd, &args_ref, Duration::from_secs(10)).await {
        Some(out) => out
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.chars().skip(3).collect::<String>().trim().to_string())
            .collect(),
        None => vec![],
    }
}

// ---------------------------------------------------------------------------
// peek (py:74985) — the full response assembly. Server-side caches are
// omitted (Python's defend a polling dashboard against re-rendering a 120KB
// transcript; the render below is bounded and this origin serves one client
// per request — reintroduce a cache if the SPA's poll cadence lands here).
// ---------------------------------------------------------------------------

/// AF-128 (split from AR-110): the pane's OWN geometry, reported where the reader is.
///
/// AR-110's recorded cost was not the narrow pane — it was a wrong root cause and a
/// shipped CSS change that had to be reverted, because a narrow PANE and a narrow
/// RENDER present identically in peek and nothing in the response could tell them
/// apart. The narrowing itself is fixed (`runtime_jobs::pane_size` undoes tmux's
/// `window-size manual` pin), but a pane can still be narrow for reasons nobody
/// caused: a terminal resize, an 80-column launch — two lanes sit at 80 today
/// against a 220 spawn width. So the ambiguity outlived the fix, which is the half
/// worth closing: fixing a cause removes one instance, fixing the instrument
/// removes the misdiagnosis.
///
/// Deliberately NO threshold and no "this pane looks narrow" verdict. Picking a
/// column count at which to warn is the guess this repo's ethos names as the tell
/// (`ethos.md`: "prefer the structurally-absent signal over the tuned parameter"),
/// and the reader comparing 50 against the 220 they see elsewhere needs no help
/// from a constant. Report the fact; let the consumer judge.
pub(super) async fn tmux_pane_geometry(name: &str) -> Option<(i64, i64)> {
    if session_backend(name) == "herdr" {
        return None;
    }
    let pt = pt(name);
    let out = tmux(&[
        "display-message",
        "-t",
        &pt,
        "-p",
        "#{window_width}x#{window_height}",
    ])
    .await?;
    parse_pane_geometry(&String::from_utf8_lossy(&out.stdout))
}

/// [`tmux_pane_geometry`] for the peek, kept five seconds per worker
/// (2026-12-09). Every live poll, two to four a second per open view, spawned
/// a second tmux process just to read a size that changes when a pane is
/// resized; with tmux control mode off each spawn is ~18 ms, far more on a
/// loaded Mac. A resize shows within five seconds.
pub(super) async fn peek_pane_geometry(name: &str) -> Option<(i64, i64)> {
    type Cache = std::collections::HashMap<String, (std::time::Instant, Option<(i64, i64)>)>;
    static CACHE: std::sync::LazyLock<std::sync::Mutex<Cache>> = std::sync::LazyLock::new(Default::default);
    if let Some((at, g)) = CACHE.lock().ok().and_then(|c| c.get(name).copied()) {
        if at.elapsed() < Duration::from_secs(5) {
            return g;
        }
    }
    let g = tmux_pane_geometry(name).await;
    if let Ok(mut c) = CACHE.lock() {
        if c.len() > 1000 {
            c.clear();
        }
        c.insert(name.to_string(), (std::time::Instant::now(), g));
    }
    g
}

/// The parse half of [`tmux_pane_geometry`], split out so it is testable without
/// tmux. Every rejection below is a shape tmux really produces: an unknown format
/// specifier comes back as the literal string, a dead session gives empty stdout,
/// and `display-message` on a missing target prints an error to stderr leaving
/// stdout blank. Returning None for all of them is why a caller can treat
/// `pane_cols` as absent-or-true rather than absent-or-wrong.
pub(super) fn parse_pane_geometry(raw: &str) -> Option<(i64, i64)> {
    let (w, h) = raw.trim().split_once('x')?;
    let cols: i64 = w.trim().parse().ok()?;
    let rows: i64 = h.trim().parse().ok()?;
    // A zero or negative dimension is not a pane, it is tmux failing to answer.
    if cols <= 0 || rows <= 0 {
        return None;
    }
    Some((cols, rows))
}

/// THE PEEK'S SERVER-SIDE STEPS, in one list (owner, 2026-10-11: "make the
/// list of peek transformations consolidated/easy to understand/audit").
/// Every peek response carries `render: {path, steps}` naming the source it
/// read and the steps below that it applied, in order. The dashboard shows it
/// under the peek's Rendering steps, beside its own client steps, and
/// `docs/peek-rendering.md` is checked against this list by
/// `tests/peek-render-registry.test.mjs`, so a step cannot be added here
/// without being written down there.
pub(crate) const PEEK_SERVER_STEPS: &[(&str, &str)] = &[
    ("tmux-capture", "Read the pane with `tmux capture-pane -p -e` (colours kept), the last `lines` rows"),
    ("tmux-scrollback", "Read tmux's own scrollback above the screen as history and the screen as live (normal-screen Claude, the thin pass-through)"),
    ("iterm2-capture", "Read the visible screen of the attached iTerm2 pane"),
    ("strip-scroll-pill", "Remove Claude Code's \"Jump to bottom\" overlay, which is not output"),
    ("clean-gemini-frame", "Gemini only: drop its repainted chrome from the captured frame"),
    ("claude-transcript", "Rebuild history from the Claude conversation record, with tables laid out for the reader's width (`cols`)"),
    ("codex-rollout", "Rebuild history from the Codex/Ollama rollout; tmux supplies only the current screen"),
    ("strip-launch-noise", "Drop the CLI's launch banner lines from the live screen"),
    ("trim-live-overlap", "Remove the start of the live screen that repeats the end of history, so nothing shows twice"),
    ("collapse-blank-runs", "Squeeze runs of blank lines to one"),
    ("save-session-log", "Save a long normal-screen capture as the session log for later reads"),
    ("session-log", "Use the saved session log as history and append the live screen if it is not already its tail"),
    ("transcript-for-torn-log", "The saved log was garbled by cursor repaints, so the transcript is rendered instead"),
];

/// `GET /api/peek/steps`: the server half of the peek's Rendering steps view.
pub(crate) async fn peek_steps() -> Response {
    let steps: Vec<Value> = PEEK_SERVER_STEPS
        .iter()
        .map(|(id, what)| json!({ "id": id, "what": what }))
        .collect();
    j200(json!({ "measured": true, "n_considered": steps.len(), "steps": steps }))
}

/// Stamp a peek response with the path it took and the steps that ran.
pub(super) fn peek_render(mut resp: Value, path: &str, steps: &[&str]) -> Value {
    debug_assert!(
        steps.iter().all(|s| PEEK_SERVER_STEPS.iter().any(|(id, _)| id == s)),
        "unregistered peek step in {steps:?}"
    );
    if let Some(obj) = resp.as_object_mut() {
        obj.insert("render".into(), json!({ "path": path, "steps": steps }));
    }
    resp
}

/// The live=1 frame: the pane's screen only, no history. `None` when tmux did
/// not answer within [`LIVE_CAPTURE_TIMEOUT`]; the caller says so rather than
/// sending "(no output)", which reads as a pane that is really empty.
pub(super) async fn peek_live_response(name: &str, lines: i64, no_trim: bool) -> Option<Value> {
    let provider = provider_of(&parse_env(name));
    let output = strip_scroll_pill(&tmux_capture_within(name, lines, LIVE_CAPTURE_TIMEOUT).await?);
    let live = if output.is_empty() {
        String::new()
    } else {
        strip_launch_noise(output.trim())
    };
    // The live=1 trim needs the transcript the CLIENT is displaying; the
    // rust origin re-renders it (bounded) instead of a process cache.
    let mut trimmed = false;
    let live = if !live.is_empty() && !no_trim && provider == "claude" {
        let tr = render_session_transcript(name, 120_000);
        if tr.is_empty() {
            live
        } else {
            trimmed = true;
            trim_live_overlap(&tr, &live)
        }
    } else {
        live
    };
    let lv = if live.is_empty() {
        "(no output)".to_string()
    } else {
        collapse_blank_runs(&live)
    };
    let mut steps = vec!["tmux-capture", "strip-scroll-pill", "strip-launch-noise"];
    if trimmed {
        steps.push("trim-live-overlap");
    }
    steps.push("collapse-blank-runs");
    Some(peek_render(
        json!({"name": name, "live_only": true, "live": lv, "output": lv}),
        "tmux-live",
        &steps,
    ))
}

/// The body `GET /peek?live=1&notrim=1` sends a dashboard, and its ETag, for the
/// screens pushed to a worker's room (rt_screen.rs). Same bytes, same tag: a page
/// can go from one to the other without drawing twice.
pub(crate) async fn live_frame(name: &str) -> Option<(String, String)> {
    let provider = provider_of(&parse_env(name));
    let lines = if matches!(provider.as_str(), "codex" | "ollama") { 0 } else { 300 };
    let mut v = peek_live_response(name, lines, true).await?;
    peek_add_geometry(name, &mut v).await;
    let body = v.to_string();
    let tag = peek_etag(body.as_bytes());
    Some((body, tag))
}

pub(super) async fn peek_add_geometry(name: &str, resp: &mut Value) {
    if let (Some((cols, rows)), Some(obj)) = (peek_pane_geometry(name).await, resp.as_object_mut()) {
        obj.insert("pane_cols".into(), json!(cols));
        obj.insert("pane_rows".into(), json!(rows));
    }
}

pub(super) async fn peek_response_at(name: &str, lines: i64, table_cols: usize) -> Value {
    let cfg = parse_env(name);
    let pane = iterm2_id(&cfg);
    if !pane.is_empty() {
        // Only the screen: iTerm2 offers no scrollback to scripts, and a saved
        // log would show an older screen as if it were this one.
        let live = match super::super::iterm2::capture(&pane).await {
            Ok(s) if s.is_empty() => "(no output)".to_string(),
            Ok(s) => collapse_blank_runs(&s),
            Err(why) => why.to_string(),
        };
        return peek_render(
            json!({"name": name, "history": "", "live": live, "output": live, "output_is_viewport_only": true}),
            "iterm2",
            &["iterm2-capture", "collapse-blank-runs"],
        );
    }
    let provider = provider_of(&cfg);
    let mut output = strip_scroll_pill(&tmux_capture(name, lines).await);
    if provider == "gemini" {
        output = clean_gemini_frame(&tmux_capture(name, 0).await);
    }
    let tmux_lines = if output.is_empty() {
        0
    } else {
        output.lines().count()
    };
    let is_alt = tmux_alt_screen(name).await;
    let has_codex_history = matches!(provider.as_str(), "codex" | "ollama");
    // THIN PASS-THROUGH (owner, 2026-10-08: "how we display shit should be
    // extremely thin pass through"). A Claude pane on the NORMAL screen
    // (CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN=1) keeps its real scrollback in
    // tmux, so the peek shows exactly what the terminal drew: history is the
    // scrollback above the screen, live is the screen. No transcript
    // re-render, no overlap trim. The alternate-screen path below stays for
    // panes still on it (tmux keeps no scrollback there).
    if provider == "claude" && !is_alt && session_backend(name) != "herdr" {
        if let Some(resp) = tmux_scrollback_peek(name).await {
            return resp;
        }
    }
    // Saved Claude history must survive normal-screen mode after resume.
    if is_alt || has_codex_history || provider == "claude" {
        let mut history_measurement = None;
        let (transcript, output) = if has_codex_history {
            let transcript = match transcript_history::snapshot(name, &provider, 120_000) {
                Ok(page) => {
                    history_measurement =
                        Some(json!({"measured":true, "n_considered":page.records}));
                    page.text
                }
                Err(why) => {
                    history_measurement =
                        Some(json!({"measured":false, "n_considered":0, "why_unmeasured":why}));
                    String::new()
                }
            };
            // Codex repaints both normal and alternate screens. Its rollout
            // owns history; tmux contributes only the current viewport.
            (transcript, strip_scroll_pill(&tmux_capture(name, 0).await))
        } else if provider != "claude" {
            (
                String::new(),
                clean_gemini_frame(&tmux_capture(name, 0).await),
            )
        } else {
            (render_session_transcript_at(name, 120_000, table_cols), output)
        };
        let mut live = if output.is_empty() {
            String::new()
        } else {
            strip_launch_noise(output.trim())
        };
        let trimmed = !transcript.is_empty() && !live.is_empty();
        if trimmed {
            live = trim_live_overlap(&transcript, &live);
        }
        let live_out = if !live.is_empty() {
            collapse_blank_runs(&live)
        } else if transcript.is_empty() {
            "(no output)".to_string()
        } else {
            String::new()
        };
        // AMUX-1807: `output` mirrors the CURRENT terminal frame for API
        // consumers; never empty for a running session.
        let mut out_compat = live_out.clone();
        if out_compat.is_empty() && !output.is_empty() {
            out_compat = collapse_blank_runs(&strip_launch_noise(output.trim()));
        }
        if provider == "claude" && !is_alt && !transcript.is_empty() {
            static RECOVERED: std::sync::OnceLock<
                std::sync::Mutex<std::collections::HashSet<String>>,
            > = std::sync::OnceLock::new();
            if RECOVERED
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .insert(name.to_owned())
            {
                tracing::info!(
                    session = name,
                    verdict = "normal_screen_history_restored",
                    "saved Claude history retained independently of terminal mode"
                );
            }
        }
        let history = if transcript.is_empty() {
            String::new()
        } else {
            collapse_blank_runs(&transcript)
        };
        let ol = out_compat.lines().filter(|l| !l.trim().is_empty()).count();
        let hl = history.lines().filter(|l| !l.trim().is_empty()).count();
        let mut resp = json!({
            "name": name,
            "history": history,
            "live": live_out,
            "output": out_compat,
            "output_lines": ol,
            "history_lines": hl,
            // `output` is the CURRENT TERMINAL FRAME — never scrollback. A
            // full-screen prompt clears the screen and `output` collapses to
            // the modal (the 2026-07-27 "swallowed message" diagnosis). State
            // the structural fact instead of guessing at the cause.
            "output_is_viewport_only": true,
        });
        if let Some(measurement) = history_measurement {
            resp["history_source"] = json!("codex-rollout");
            resp["history_measurement"] = measurement;
        }
        if hl > ol + 20 {
            resp["hint"] = json!(format!(
                "`output` is only the current terminal frame ({ol} line(s)) — a full-screen \
                 prompt can push all of a session's work off-viewport. Read `history` \
                 ({hl} lines) for what it was actually doing."
            ));
        }
        let (path, mut steps) = if has_codex_history {
            ("codex-rollout", vec!["tmux-capture", "strip-scroll-pill", "codex-rollout"])
        } else if provider != "claude" {
            ("gemini-frame", vec!["tmux-capture", "clean-gemini-frame"])
        } else {
            ("claude-transcript", vec!["tmux-capture", "strip-scroll-pill", "claude-transcript"])
        };
        steps.push("strip-launch-noise");
        if trimmed {
            steps.push("trim-live-overlap");
        }
        steps.push("collapse-blank-runs");
        return peek_render(resp, path, &steps);
    }
    // Normal screen (py:75117).
    if !output.is_empty() && tmux_lines >= 30 {
        save_session_log(name, &output);
        return peek_render(
            json!({"name": name, "output": collapse_blank_runs(&strip_launch_noise(&output))}),
            "tmux-capture",
            &["tmux-capture", "strip-scroll-pill", "save-session-log", "strip-launch-noise", "collapse-blank-runs"],
        );
    }
    let mut saved = load_session_log(name, 65_536);
    let mut torn = false;
    if !saved.is_empty() && log_looks_torn(&saved) {
        let clean = render_session_transcript(name, 120_000);
        if !clean.is_empty() {
            saved = clean;
            torn = true;
        }
    }
    if !saved.is_empty() {
        let live = if output.is_empty() {
            String::new()
        } else {
            strip_launch_noise(output.trim())
        };
        let combined = if !live.is_empty() && !saved.trim_end().ends_with(&live) {
            format!("{}\n\n{}\n", saved.trim_end(), live)
        } else {
            saved
        };
        let mut steps = vec!["tmux-capture", "strip-scroll-pill", "session-log"];
        if torn {
            steps.push("transcript-for-torn-log");
        }
        steps.extend(["strip-launch-noise", "collapse-blank-runs"]);
        return peek_render(
            json!({"name": name, "output": collapse_blank_runs(&combined), "saved": true}),
            "session-log",
            &steps,
        );
    }
    let fallback = if output.is_empty() {
        "(no output)".to_string()
    } else {
        output
    };
    peek_render(
        json!({"name": name, "output": collapse_blank_runs(&fallback)}),
        "tmux-capture",
        &["tmux-capture", "strip-scroll-pill", "collapse-blank-runs"],
    )
}

/// The peek for a normal-screen pane, straight from tmux: `history` is the
/// scrollback above the visible screen (`-E -1` ends at the last scrollback
/// line, so nothing is shown twice) and `live` is the screen. `None` when
/// tmux cannot be read, so the caller falls back rather than showing nothing.
pub(super) async fn tmux_scrollback_peek(name: &str) -> Option<Value> {
    let ptq = pt(name);
    let hist = run_cmd("tmux", &["capture-pane", "-t", &ptq, "-p", "-e", "-S", "-20000", "-E", "-1"], CAPTURE_TIMEOUT).await?;
    let screen = run_cmd("tmux", &["capture-pane", "-t", &ptq, "-p", "-e"], CAPTURE_TIMEOUT).await?;
    if !hist.status.success() || !screen.status.success() {
        return None;
    }
    let history = String::from_utf8_lossy(&hist.stdout).trim_end().to_string();
    let live = String::from_utf8_lossy(&screen.stdout).trim_end().to_string();
    let hl = history.lines().count();
    let ol = live.lines().count();
    tracing::debug!(session = name, history_lines = hl, measured = true, n_considered = hl + ol,
        verdict = "peek_tmux_scrollback", "peek served from tmux scrollback (normal screen)");
    Some(peek_render(
        json!({
        "name": name,
        "history": history,
        "live": if live.is_empty() { "(no output)".to_string() } else { live.clone() },
        "output": live,
        "output_lines": ol,
        "history_lines": hl,
        "history_source": "tmux-scrollback",
        "output_is_viewport_only": true,
    }),
        "tmux-scrollback",
        &["tmux-scrollback"],
    ))
}

// ---------------------------------------------------------------------------
// Misc verb support: transcripts backup (py:6112), memory sharing (py:21012),
// inherited instruction files (py:21782).
// ---------------------------------------------------------------------------

pub(super) fn backup_session_jsonl(name: &str, reason: &str) -> Option<String> {
    let wd = session_work_dir(name);
    if wd.is_empty() {
        return None;
    }
    let project_dir = super::super::claude_config::for_session(name).join("projects").join(project_name(&wd));
    let Ok(rd) = std::fs::read_dir(&project_dir) else {
        return None;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("jsonl"))
        .filter_map(|p| {
            p.metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .map(|t| (t, p))
        })
        .collect();
    files.sort_by_key(|e| std::cmp::Reverse(e.0));
    let (_, src) = files.first()?;
    let dest_dir = transcripts_dir().join(name);
    std::fs::create_dir_all(&dest_dir).ok()?;
    let ts = chrono::Local::now().format("%Y%m%dT%H%M%S");
    let dest = dest_dir.join(format!(
        "{ts}_{reason}_{}",
        src.file_name()?.to_string_lossy()
    ));
    std::fs::copy(src, &dest).ok()?;
    // Prune to the newest 20 (py:6142).
    if let Ok(rd) = std::fs::read_dir(&dest_dir) {
        let mut backups: Vec<(std::time::SystemTime, PathBuf)> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("jsonl"))
            .filter_map(|p| {
                p.metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(|t| (t, p))
            })
            .collect();
        backups.sort_by_key(|e| e.0);
        let excess = backups.len().saturating_sub(20);
        for (_, old) in backups.into_iter().take(excess) {
            let _ = std::fs::remove_file(old);
        }
    }
    Some(dest.to_string_lossy().into_owned())
}

pub(super) fn list_session_transcripts(name: &str) -> Vec<Value> {
    let dest_dir = transcripts_dir().join(name);
    let Ok(rd) = std::fs::read_dir(&dest_dir) else {
        return vec![];
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("jsonl"))
        .filter_map(|p| {
            p.metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .map(|t| (t, p))
        })
        .collect();
    files.sort_by_key(|e| std::cmp::Reverse(e.0));
    files
        .into_iter()
        .filter_map(|(_, f)| {
            let md = f.metadata().ok()?;
            let mtime = md
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            Some(json!({
                "name": f.file_name()?.to_string_lossy(),
                "size": md.len(),
                "mtime": mtime,
            }))
        })
        .collect()
}

pub(super) const MEM_MARKER: &str = "<!-- amux:session-memory -->";
pub(super) const MEM_TOPIC_FILE: &str = "amux-api.md";

/// The roster's preamble and table header, split out of `fleet_roster` so a test
/// can read it without a live fleet on disk (ethos rule 7 — `fleet_roster()`
/// returns an empty string when no peers exist, so a test that only called it
/// would pass on an empty machine while asserting nothing).
///
/// EVERY LINE HERE STARTS AT COLUMN 0 IN THE OUTPUT. Rust keeps a plain
/// multi-line literal's indentation, so each source line ends with a `\`
/// continuation. Without it the leading spaces are baked into the value, and
/// this string is written into every worker's MEMORY.md: the two prose lines
/// shipped indented by nine spaces, and so did the table HEADER, which in
/// markdown is an indented code block and breaks the table it heads (AMUX-3810).
pub(super) const FLEET_ROSTER_HEADER: &str = "\n## Workers you can reach (auto-generated, do not edit)\n\n\
     You, and every worker you may message: those sharing a group with you, members of groups open \
     to every worker, and peers the owner paired with you. Workers outside these are not listed, \
     because you cannot message them; work for them goes through the owner. Message one with \
     `amux send <name> --stdin`; wait on a peer's event with `amux signal wait <CARD> <name>` (the \
     peer clears it with `amux signal raise <name>`). Send what changed, evidence (commit or MSG id), \
     and any remaining ask. Name corrections explicitly. Use a separate Evidence: paragraph for long logs.\n\n\
     | worker | groups | description |\n|---|---|---|\n";

/// The fleet roster every worker gets, regenerated on each write.
///
/// The owner: "make sure all workers are always aware of each others: name, groups,
/// and descriptions so they can auto discover". Narrowed 2026-10-31 ("workers
/// shouldnt even be aware of workers outside their group/peer right?"): each
/// worker now sees the workers it can reach (reachable_roster).
///
/// It goes into MEMORY.md — the file the session already reads by default —
/// rather than behind an endpoint, because a roster you have to know to fetch
/// is not discovery (ethos rule 1: who receives this WITHOUT opting in).
///
/// DERIVED, never hand-maintained: names, groups and descriptions come from the
/// session env files that are already the source of truth for the worker list,
/// so a roster cannot drift from the fleet the way a checked-in list would.
///
/// Excludes archived/isolated lanes. It deliberately includes the reader: the
/// roster is one shared generated file, so a per-reader omission would either
/// require N copies or make the contents depend on whoever regenerated it.
/// What this box cannot reach, in the file every lane already reads (AF-372).
///
/// THE SHAPE OF THE PROBLEM WAS DELIVERY, NOT DETECTION. The signal fired 5
/// times in one day against a 0.77/day baseline, and every specimen arrived
/// MID-TASK: the owner's own words were "we always forget to add permissions to the
/// right place". Credential-shaped cards were 13% of `needsyou`, all of them
/// work that had already started. Meanwhile GET /api/connectors already computed
/// exactly the right answer, key by key, with `set` per key. Nobody queried it
/// before working, because a check you have to know to run is not a preflight.
///
/// So this publishes the same resolution into MEMORY.md, which the session reads
/// by default, for the reason the roster below it does (ethos rule 1: who
/// receives this WITHOUT opting in).
///
/// SAYS SO WHEN EVERYTHING IS FINE, rather than going quiet. Silence is what
/// "the probe did not run" also looks like, and a lane that sees nothing cannot
/// tell a clean box from a broken check (AF-320). An empty registry is reported
/// as unmeasured for the same reason.
///
/// NOT LANE-SCOPED, and that is measured rather than assumed: connector
/// credentials resolve out of ~/.amux/server.env, and GET /api/connectors
/// returns the same 3 unusable connectors for `amux` and for `gtm-engine`. The
/// card asked for resolution against the lane's scope env; for these keys there
/// is nothing per-lane to resolve, and claiming otherwise would be a per-lane
/// answer with no per-lane input behind it.
pub(super) fn credential_preflight() -> String {
    credential_preflight_from(
        crate::api::connectors::connector_count(),
        &crate::api::connectors::credential_gaps_in(&home()),
    )
}

/// The renderer, with its inputs injected.
///
/// SPLIT OUT BECAUSE THE HAPPY PATH WAS UNTESTABLE WITHOUT IT. A mutation that
/// made the all-configured branch return an empty string left every cell green,
/// because this box HAS gaps (3 of 8 connectors) so that branch never executed.
/// A test cannot reach it by arranging the world; it has to be handed the state.
/// Same seam as `index_once_at` and `lifecycle_interaction_refusal`.
pub(super) fn credential_preflight_from(n: usize, gaps: &[(&'static str, Vec<&'static str>)]) -> String {
    // EVERY PROSE LINE IS ITS OWN COMPLETE LITERAL, joined with concat!. A
    // multi-line literal keeps its source indentation unless every line ends in
    // a `\` continuation, and this string is written into every worker's
    // MEMORY.md, where baked-in leading spaces turn a paragraph into an indented
    // code block (AMUX-3810, which cost the roster header above its table).
    // Caught here by a test reading the rendered bytes rather than the source.
    if n == 0 {
        return concat!(
            "\n## Credentials: UNMEASURED (auto-generated, do not edit)\n\n",
            "The connector registry is empty, so nothing was checked. ",
            "This is not a clean bill.\n",
        )
        .to_string();
    }
    if gaps.is_empty() {
        return format!(
            "{}{n}{}",
            "\n## Credentials: all ",
            concat!(
                " connectors have their keys (auto-generated, do not edit)\n\n",
                "Measured against ~/.amux/server.env. Stated rather than left silent: ",
                "no section here would look the same as a check that never ran.\n",
            ),
        );
    }
    let mut out = format!(
        "{}{}{} of {n}{}",
        "\n## Credentials: ",
        gaps.len(),
        "",
        concat!(
            " connectors cannot be used right now (auto-generated, do not edit)\n\n",
            "Measured against ~/.amux/server.env. If your task needs one of these it will ",
            "fail AT THE CALL, not here, so check this before you start rather than after ",
            "a 401. Values are set with POST /api/connectors/<id>/credentials and are ",
            "written to server.env, never returned.\n\n",
            "| connector | env keys that are unset |\n|---|---|\n",
        ),
    );
    for (id, missing) in gaps {
        out.push_str(&format!("| {} | {} |\n", id, missing.join(", ")));
    }
    out
}

/// Every worker's name and env map, the input to the roster.
pub(super) fn roster_lanes() -> Vec<(String, std::collections::HashMap<String, String>)> {
    let mut lanes: Vec<(String, std::collections::HashMap<String, String>)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(sessions_dir()) {
        let mut names: Vec<String> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("env"))
            .filter_map(|p| p.file_stem().and_then(|s| s.to_str()).map(String::from))
            .collect();
        names.sort();
        for other in names {
            let env = crate::config::parse_env_file(&sessions_dir().join(format!("{other}.env")));
            lanes.push((other, env.into_iter().collect()));
        }
    }
    lanes
}

/// The roster `me` sees: itself and the workers it may message.
///
/// PER READER, IN THE WORKER'S OWN CONTEXT (owner, 2026-10-31). The roster
/// used to list every live worker in MEMORY.md, which Claude Code keys on the
/// project directory: 17 lanes in ~/Dev/mixpeek read one file, so a per-reader
/// list was impossible there (AMUX-2831). mxp-gs12 read mixpeek-vision in that
/// table, messaged it, and was refused at the group boundary. The scoped
/// context file (compose_worker_context) is per worker, so the list can be
/// exactly the reach the send check allows.
pub(super) fn reachable_roster(me: &str) -> String {
    let lanes = roster_lanes();
    let open = super::super::worker_messaging::all_open_inbound_groups(&crate::config::amux_home());
    let mine = reachable_lanes(me, &lanes);
    tracing::debug!(session = %me, listed = mine.len(), n_considered = lanes.len(), measured = true,
        verdict = "roster_composed", "a worker's roster lists the workers it can reach");
    render_fleet_roster(&mine, &open)
}

/// The workers `me` may message and what each does, for the Converse voice.
pub(crate) fn reachable_names(me: &str) -> Vec<(String, String)> {
    reachable_lanes(me, &roster_lanes()).into_iter().filter(|(n, _)| n != me)
        .map(|(n, env)| (n, env.get("CC_DESC").cloned().unwrap_or_default())).collect()
}

/// The lanes `me` may message, plus `me`, by the send check itself
/// (peer_input_refusal: receive policy, owner grants, CC_PEERS pairs, shared and
/// open groups, and the admin group's owner reach), so the roster cannot list a
/// worker the send would refuse. A parser of its own here split CC_TAGS on
/// spaces where the send check splits on commas, and listed every worker for
/// `CC_TAGS="admin ops"`, which the send check does not read as admin (land review F1).
pub(super) fn reachable_lanes(
    me: &str,
    lanes: &[(String, std::collections::HashMap<String, String>)],
) -> Vec<(String, std::collections::HashMap<String, String>)> {
    super::super::worker_messaging::without_refusal_logs(|| with_env_memo(|| {
        lanes.iter().filter(|(n, _)| n == me || peer_input_refusal(me, n).is_none()).cloned().collect()
    }))
}

/// The longest description the roster prints. Descriptions are meant to be one
/// sentence; the old 90-character cell cut most of them mid-word, so a reader
/// routing work saw "…and the daily aud" and had to guess the rest.
pub(super) const ROSTER_DESC_MAX: usize = 300;

/// The roster, from the lanes' env maps and the open groups. Pure, so a test can
/// hand it a fleet instead of depending on whatever this machine runs.
///
/// Three things a lane needs to place every other lane, all on the page it
/// already reads: what each one owns (the full description), which groups it is
/// in with the open-inbound ones marked (those take messages from anyone), and
/// which lanes the owner paired with CC_PEERS. A pairing crosses group and
/// isolation boundaries, so it is listed even when one side is isolated: the
/// owner configured that reach, and the non-isolated half cannot use a channel
/// it does not know exists. Isolated lanes are otherwise still left out
/// (AMUX-3232).
pub(super) fn render_fleet_roster(
    lanes: &[(String, std::collections::HashMap<String, String>)],
    open_groups: &[String],
) -> String {
    let flag = |env: &std::collections::HashMap<String, String>, k: &str| {
        env_flag_on(env.get(k).map(String::as_str))
    };
    let list = |env: &std::collections::HashMap<String, String>, k: &str| -> Vec<String> {
        env.get(k)
            .map(|t| {
                t.split([',', ' '])
                    .map(|x| x.trim().trim_matches('"').to_string())
                    .filter(|x| !x.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    };
    let live: Vec<&(String, std::collections::HashMap<String, String>)> =
        lanes.iter().filter(|(_, env)| !flag(env, "CC_ARCHIVED")).collect();
    let mut rows: Vec<(String, String, String)> = Vec::new();
    for (name, env) in &live {
        // ISOLATED (AMUX-3232): a raw agent is undiscoverable to peers, so it
        // never gets a row in the table written into every OTHER worker's
        // shared memory. Same skip as archived. Its owner pairings still show
        // below the table.
        if flag(env, "CC_ISOLATED") {
            continue;
        }
        let groups = list(env, "CC_TAGS")
            .into_iter()
            .map(|g| if open_groups.contains(&g) { format!("{g} (open)") } else { g })
            .collect::<Vec<_>>()
            .join(", ");
        let desc = env.get("CC_DESC").cloned().unwrap_or_default();
        rows.push((name.clone(), groups, desc));
    }
    if rows.is_empty() {
        return String::new();
    }
    // Bilateral only: one side naming the other opens nothing (bilateral_peers).
    let mut pairs: Vec<String> = Vec::new();
    for (i, (a, ea)) in live.iter().enumerate() {
        let ap: Vec<String> = list(ea, "CC_PEERS").iter().map(|x| x.to_lowercase()).collect();
        for (b, eb) in live.iter().skip(i + 1) {
            let bp: Vec<String> = list(eb, "CC_PEERS").iter().map(|x| x.to_lowercase()).collect();
            if ap.contains(&b.to_lowercase()) && bp.contains(&a.to_lowercase()) {
                let iso = |e: &std::collections::HashMap<String, String>| {
                    if flag(e, "CC_ISOLATED") { " (isolated)" } else { "" }
                };
                pairs.push(format!("`{a}`{} ↔ `{b}`{}", iso(ea), iso(eb)));
            }
        }
    }
    let mut out = String::from(FLEET_ROSTER_HEADER);
    let cell = |s: &str, max: usize| {
        let escaped = s.replace('|', "\\|").replace('\n', " ");
        let escaped = escaped.trim();
        if escaped.is_empty() {
            return "—".to_string();
        }
        if escaped.chars().count() <= max {
            return escaped.to_string();
        }
        // Cut at a word boundary and SAY it was cut, so a reader never takes a
        // fragment for the whole sentence.
        let head: String = escaped.chars().take(max).collect();
        let head = head.rsplit_once(' ').map(|(h, _)| h).unwrap_or(&head);
        format!("{head}…")
    };
    for (n, g, d) in rows.iter().take(120) {
        // Three columns (orchestration contract rule 13, AH-385): the
        // provider/model and workspace columns doubled the roster for facts a
        // lane rarely needs and can read from `amux ls`.
        out.push_str(&format!(
            "| `{}` | {} | {} |\n",
            cell(n, 64),
            cell(g, 80),
            cell(d, ROSTER_DESC_MAX)
        ));
    }
    if !pairs.is_empty() {
        out.push_str(&format!(
            "\nPaired peers (CC_PEERS on both sides, set by the owner): {}. A pair may message \
             each other across groups and isolation.\n",
            pairs.join(", ")
        ));
    }
    out.push_str(&roster_footer(rows.len()));
    out
}

/// The worker messaging policy in one sentence. `/api/config/cross-group` and
/// the roster footer injected into every worker read it from here: the footer
/// used to say "open by default" while the live policy was shared-group-only
/// (gtm-engine, 2026-10-11), and lanes acted on the footer.
pub(crate) const WORKER_MESSAGING_POLICY: &str =
    "Workers may message only workers in a shared group. Owner input remains permitted.";

pub(super) fn roster_footer(n: usize) -> String {
    let open = super::super::worker_messaging::all_open_inbound_groups(&crate::config::amux_home());
    let open_line = if open.is_empty() { String::new() } else {
        format!(" Open groups take messages from any worker: {}. Their members still message only \
            workers they share a group with.", open.join(", "))
    };
    format!(
        "\n{n} worker(s) listed, you included. {WORKER_MESSAGING_POLICY}{open_line} Members of the \
         `{ADMIN_GROUP}` group act with the owner's reach and may message any worker, isolated ones \
         included. To reach a worker outside \
         your groups, ask the owner (the owner can put you in a shared group); a \
         refused send is not retried or rerouted.\n"
    )
}

/// Rewrite EVERY live worker's composed memory, so the fleet roster in each one
/// reflects the fleet as it is now.
///
/// THE ROSTER IS FLEET-WIDE DATA WRITTEN PER-WORKER, and that asymmetry is the
/// bug this closes. `write_claude_memory` was reachable from exactly one place —
/// a PATCH to a worker's OWN memory — so worker A getting a description left
/// workers B..Z holding a roster that predates it. Measured 2026-08-10: all 48
/// live workers had a description and 0 of 224 MEMORY.md files carried a roster
/// at all. Capability that reaches nobody is the ethos-1 failure, and a roster
/// nobody has is indistinguishable from no roster.
///
/// Called when a worker's IDENTITY changes (description, groups, name) — rare,
/// and O(fleet) small file writes when it happens. Deliberately not on a timer:
/// nothing about the roster decays on its own, so a periodic rewrite would be
/// churn with no signal behind it.
pub(crate) fn refresh_fleet_rosters() -> usize {
    let Ok(entries) = std::fs::read_dir(sessions_dir()) else {
        return 0;
    };
    let mut n = 0usize;
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("env") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|x| x.to_str()) else {
            continue;
        };
        if parse_env(name).get("CC_ARCHIVED") == Some("1") {
            continue;
        }
        // The roster lives in each worker's scoped context: rewrite it, so the
        // worker's next start sees its reach as it is now. An isolated worker
        // gets no roster.
        if !session_is_isolated(name) && !write_worker_context_file(name, &compose_worker_context(name, false)) {
            tracing::warn!(session = %name, measured = true, n_considered = 1, verdict = "roster_context_not_written",
                "a worker's scoped context (with its roster) could not be rewritten");
        }
        let wd = session_work_dir(name);
        if wd.is_empty() {
            continue; // no project dir means no MEMORY.md to compose into
        }
        // Still rewritten: that also drops the old fleet-wide roster from it.
        write_claude_memory(name, &wd);
        n += 1;
    }
    n
}

/// The worker-memory block as it appears in Claude's MEMORY.md, NAMED with the
/// lane that wrote it. Empty when the lane has recorded nothing — a header over
/// nothing is itself a claim.
///
/// AMUX-2831. The content is PER-WORKER (mem_file(name)); the destination is
/// PER-CWD. Measured 2026-08-11: 40 of 113 lanes share a cwd, 18 share
/// ~/Dev/mixpeek and 6 share ~/Dev/amux, all reading ONE MEMORY.md. The harm
/// the card names is not that the file is shared — that is Claude Code's keying
/// and amux cannot change it — but that a lane "READS A PEER'S MEMORY AND
/// CANNOT TELL". An unlabelled block implicitly claims to be the reader's own
/// notes, which is false for every lane except the last writer.
///
/// Same rule fleet_roster follows: content in a shared file must be true for
/// EVERY reader, because the file cannot know who is reading it.
pub(super) fn compose_worker_block(name: &str, session_content: &str) -> String {
    if session_content.trim().is_empty() {
        return String::new();
    }
    format!(
        "## Worker memory — `{name}`\n\n\
         <!-- Written by the {name} lane. If you are not {name}, this is a peer's \
         memory: useful context, not your own notes. Save to your own with \
         `amux memory add --stdin`. -->\n\n{}",
        session_content.trim()
    )
}

/// The composed MEMORY.md text, separated from writing it (AF-296).
///
/// Extracted so the composition is testable WITHOUT touching real data.
/// `claude_home()` reads `$HOME`, which the test harness does not redirect (only
/// `AMUX_HOME`), so a test that called `write_claude_memory` would overwrite the
/// developer's own `~/.claude/.../MEMORY.md`. Everything this function reads is
/// rooted at `AMUX_HOME`, so it is safe to exercise directly.
/// Index lines an AGENT appended straight to MEMORY.md, which the compose would
/// otherwise destroy (AF-578).
///
/// MEMORY.md is written by `fs::write` from the server's own sources, so it is a
/// FULL REBUILD. Anything not in those sources dies on the next compose. That
/// collides head-on with the memory instruction every session carries, which
/// says to write a memory file and then "add a one-line pointer in MEMORY.md":
/// an agent following its own instructions writes into the volatile half.
///
/// Measured 2026-09-07 on this box: 44 memory files on disk,
/// ~/.claude/projects/-Users-ethan-Dev-amux/memory/MEMORY.md indexing 5 of them,
/// and the server source `~/.amux/memory/amux-frustrations.md` carrying ~25
/// pointers with NO overlap with those 5. Two indexes, not two views of one.
/// Reported up from ts-gke (TG-3374) as a truncation problem; truncation is the
/// SECOND loss.
///
/// THE FILES SURVIVE AND THE POINTERS DO NOT, which is why this reads as
/// working: the write succeeds, the .md persists, and only discoverability is
/// lost. 39 of 44 were already content with no index entry.
///
/// A DELETED MEMORY MUST STAY DELETED. The memory rules tell sessions to remove
/// memories that turn out to be wrong, so a pointer whose target file is gone is
/// NOT preserved: resurrecting it would make deletion impossible and quietly
/// restore a fact somebody retracted.
/// (deleted-target pointers, unrecognised lines) that a compose will DROP.
///
/// Pulled out of the warn so the claim is falsifiable. A `tracing::warn!` that
/// nothing asserts is a disclosure nobody can test, which is the failure this
/// whole card is about one layer along (ts-gke asked exactly this: does a MIXED
/// file behave the way the warn says).
///
/// The two counts mean opposite things and must not be summed:
///   deleted-target  a pointer whose file is gone. Dropped ON PURPOSE.
///   unrecognised    a line this merge cannot carry. A real loss, and for a
///                   PROSE-shaped source (headings and paragraphs, no pointer
///                   lines) it is every line.
pub(super) fn compose_drop_counts(
    existing: &str,
    composed: &str,
    mem_dir: &std::path::Path,
) -> (usize, usize) {
    let re = cached_re!(r"(?m)^- \[[^\]]+\]\(([A-Za-z0-9._-]+\.md)\)");
    let (mut deleted, mut unrecognised, mut in_roster) = (0usize, 0usize, false);
    for line in existing.lines() {
        let t = line.trim();
        // A POINTER IS COUNTED WHEREVER IT SITS. The roster guard suppresses
        // only NON-pointer lines (ts-gke, after measuring the residual left by
        // my previous two attempts at this).
        //
        // Attempt 1 latched at the roster heading and skipped to EOF: 119 lines
        // blind. Attempt 2 reset on the next `## ` heading, which shrank it to
        // 7 and did not close it, because an agent append lands at the end of
        // whatever section it falls into. On the real file six live pointers sit
        // at lines 147-153: after the roster TABLE ended, still under the roster
        // HEADING, so a heading-scoped guard swallowed them.
        //
        // Measured on ~/.claude/projects/-Users-ethan-Dev-mixpeek/memory/MEMORY.md:
        //   roster heading 88 | first pointer after it 147 | next heading 154
        //   pointer lines inside the roster's scope: 6
        //   roster TABLE rows that are pointer-shaped:  0
        //
        // That last zero is what makes this safe rather than clever: the roster
        // is a `| ... |` table plus two prose lines and contains no `- [..](..)`
        // line at all, so a pointer inside its scope is by definition NOT roster
        // content. It also makes the guard indifferent to WHERE the roster sits
        // and whether a heading follows it, which is the property both previous
        // versions lacked.
        if t.starts_with("## ") {
            in_roster = t.starts_with("## Fleet — who else is running");
        }
        match re.captures(line) {
            // Always, roster scope or not: see the note above.
            Some(c) => {
                if !mem_dir.join(&c[1]).is_file() {
                    deleted += 1;
                }
            }
            None => {
                if in_roster || t.is_empty() {
                    continue;
                }
                if !composed.contains(t) {
                    unrecognised += 1;
                }
            }
        }
    }
    (deleted, unrecognised)
}

pub(super) fn preserved_agent_pointers(mem_dir: &std::path::Path, composed: &str) -> String {
    let existing = match std::fs::read_to_string(mem_dir.join("MEMORY.md")) {
        Ok(t) => t,
        Err(_) => return String::new(), // no prior file: nothing to preserve
    };
    let re = cached_re!(r"(?m)^- \[[^\]]+\]\(([A-Za-z0-9._-]+\.md)\)");
    let mut kept: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for line in existing.lines() {
        let Some(c) = re.captures(line) else { continue };
        let target = c[1].to_string();
        if target.eq_ignore_ascii_case("MEMORY.md") {
            continue;
        }
        // Already carried by the sources: re-emitting would duplicate it, and a
        // duplicate index line is the same defect one layer along.
        if composed.contains(&format!("({target})")) {
            continue;
        }
        if !seen.insert(target.clone()) {
            continue; // idempotent: composing twice must not grow the file
        }
        if !mem_dir.join(&target).is_file() {
            continue; // deleted memory: see the doc comment
        }
        kept.push(line.trim_end().to_string());
    }
    // SAY WHAT IS BEING DROPPED (ts-gke, and the two-fix rule). A destructive
    // rebuild that cannot name what it removed is unobservable from outside,
    // which is the same class as a guard that reads green while skipped. Two
    // populations, counted separately because they mean opposite things:
    //   - a pointer whose FILE is gone: dropped ON PURPOSE, so deletion works
    //   - anything else a session wrote: dropped because this merge only
    //     understands pointer lines
    //
    // THAT SECOND COUNT IS A REAL LIMIT OF THIS FIX, not a formality. Lane
    // memory sources are not all pointer-shaped: ts-gke.md is `## Heading` plus
    // prose with zero `- [Title](file.md)` lines, so for a lane in that style
    // this preserves nothing and the warn is the only signal anyone gets.
    // grep "memory: compose dropped".
    let (dropped_deleted, unrecognised) = compose_drop_counts(&existing, composed, mem_dir);
    if dropped_deleted > 0 || unrecognised > 0 {
        tracing::warn!(
            dir = %mem_dir.display(),
            preserved = kept.len(),
            dropped_deleted_target = dropped_deleted,
            unrecognised_lines = unrecognised,
            "memory: compose dropped session-written content it could not carry (AF-578); \
             only `- [Title](file.md)` lines are preserved"
        );
    }
    if kept.is_empty() {
        return String::new();
    }
    format!(
        "\n## Session-written pointers (preserved across compose — AF-578)\n\n\
         These were appended to MEMORY.md by a session rather than written to \
         ~/.amux/memory/<worker>.md. They are carried forward on every rebuild so \
         following the memory instruction does not silently lose the entry. To make \
         one durable in the server's own index instead, add it to that file.\n\n{}\n",
        kept.join("\n")
    )
}

pub(super) fn compose_memory_doc(name: &str, global_content: &str, session_content: &str) -> String {
    let mut parts = Vec::new();
    // NO RULES HERE (AH-233, 2026-09-30). This document is Claude's auto-memory
    // for a DIRECTORY, and 45 workers share 6 directories, so whichever lane
    // composed last decided the binding rules every lane in that directory ran
    // under. Measured with three probe workers: one outside the group, sharing a
    // directory with a member, reported the group's rule and its PEER's worker
    // rule and not its own. Rules now reach each worker through its own launch
    // (worker_rules_args), which is per worker by construction.
    if !global_content.trim().is_empty() {
        parts.push(format!(
            "- [amux inter-session API]({MEM_TOPIC_FILE}) — \
             sessions/peek/send, board, notes, CRM, browser, Drive. Read it when you \
             need the call shapes; it is also in ~/.claude/CLAUDE.md."
        ));
    }
    parts.push(MEM_MARKER.to_string());
    // Lane-specific memory (group, worker, standing approvals) is NOT composed
    // here: this file is shared by every lane in the directory, so it carried
    // whichever lane wrote last (2026-10-05: ~/Dev/mixpeek's file held
    // mixpeek-cicd's 17.9 KB worker memory for 17 lanes). It reaches each lane
    // through its own launch instead: `compose_lane_context`.
    let _ = (name, session_content);
    parts.join("\n\n") + "\n"
}

/// A lane's own memory: its groups' memory, its worker memory and its standing
/// approvals, delivered with its launch (`worker_rules_args`) rather than in
/// the directory-shared MEMORY.md (orchestration contract rule 13, AH-385).
/// Global memory, then group memory, then worker memory, matching /api/scope's
/// precedence (`memory`: global > group > worker, merge concat).
///
/// GLOBAL MEMORY USED TO REACH NO MODEL. The Memory tab's Global editor says
/// "applied to ALL workers" and its toast "all workers will see it", but the
/// text only ever went to a topic file beside the directory-shared MEMORY.md,
/// indexed by a hardcoded pointer titled "amux inter-session API". Claude never
/// opened it for an owner's fact and Codex has no MEMORY.md at all. Measured
/// with real workers: a global canary was absent from every Claude and Codex
/// reply while group and worker canaries were present. It now rides the launch
/// like the other two layers.
pub(crate) fn compose_lane_context(name: &str, session_content: &str) -> String {
    let mut parts = Vec::new();
    let global = std::fs::read_to_string(memory_dir().join("_global.md")).unwrap_or_default();
    if !global.trim().is_empty() {
        parts.push(format!("## Global memory (every worker)\n\n{}", global.trim()));
    }
    for g in lane_groups(name) {
        let gf = memory_dir().join("tags").join(format!("{g}.md"));
        let gc = std::fs::read_to_string(&gf).unwrap_or_default();
        if !gc.trim().is_empty() {
            parts.push(format!("## Group memory — `{g}`\n\n{}", gc.trim()));
        }
    }
    let worker_block = compose_worker_block(name, session_content);
    if !worker_block.is_empty() {
        parts.push(worker_block);
    }
    // Only when the lane HAS approvals: with none (or an unreadable table) the
    // safe default, escalate, needs no text in every launch.
    let approvals = super::super::standing_approvals::memory_section(name);
    if approvals.contains("| SA-") {
        parts.push(approvals.trim().to_string());
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("# Your lane's memory (notes, not rules)\n\n{}\n", parts.join("\n\n"))
}

/// Byte budget for the directory-shared MEMORY.md (contract rule 13). Claude
/// reads about the first 200 lines; past that a section is never seen.
pub(super) const MEMORY_BUDGET_BYTES: usize = 12_000;
/// Session-written pointer lines kept inline; older ones move to an archive
/// topic file that stays readable on demand.
pub(super) const POINTERS_INLINE_MAX: usize = 25;

/// Keep the newest `POINTERS_INLINE_MAX` pointer lines inline and append the
/// rest to `pointers-archive.md` (deduplicated), returning the inline section.
pub(super) fn budget_pointers(mem_dir: &std::path::Path, section: &str) -> String {
    let lines: Vec<&str> = section.lines().filter(|l| l.starts_with("- [")).collect();
    if lines.len() <= POINTERS_INLINE_MAX {
        return section.to_string();
    }
    let (old, keep) = lines.split_at(lines.len() - POINTERS_INLINE_MAX);
    let archive = mem_dir.join("pointers-archive.md");
    let existing = std::fs::read_to_string(&archive).unwrap_or_default();
    let mut add = String::new();
    for l in old {
        if !existing.contains(*l) {
            add.push_str(l);
            add.push('\n');
        }
    }
    if !add.is_empty() {
        let body = if existing.is_empty() {
            format!("# Older session-written pointers\n\nMoved out of MEMORY.md to keep it inside its budget.\n\n{add}")
        } else {
            existing + &add
        };
        let _ = std::fs::write(&archive, body);
    }
    tracing::info!(dir = %mem_dir.display(), archived = old.len(), kept = keep.len(), measured = true,
        n_considered = lines.len(), verdict = "memory_pointers_archived", "moved older pointers to pointers-archive.md");
    format!(
        "\n## Session-written pointers (newest {})\n\n- [Older pointers](pointers-archive.md) — {} more\n{}\n",
        keep.len(),
        old.len(),
        keep.join("\n")
    )
}

pub(super) fn write_claude_memory(name: &str, work_dir: &str) {
    let pname = project_name(work_dir);
    let session_file = mem_file(name);
    let global_file = memory_dir().join("_global.md");

    let global_content = std::fs::read_to_string(&global_file).unwrap_or_default();
    let session_content = std::fs::read_to_string(&session_file).unwrap_or_default();

    let composed = compose_memory_doc(name, &global_content, &session_content);

    let claude_mem_dir = super::super::claude_config::for_session(name).join("projects").join(&pname).join("memory");
    let claude_mem_file = claude_mem_dir.join("MEMORY.md");

    if std::fs::create_dir_all(&claude_mem_dir).is_err() {
        return;
    }
    if !global_content.trim().is_empty() {
        let _ = std::fs::write(
            claude_mem_dir.join(MEM_TOPIC_FILE),
            global_content.trim().to_owned() + "\n",
        );
    }
    // The roster rides on the SAME write, so it is refreshed whenever the
    // session's memory is — no separate job to fall behind the fleet.
    // ORDER IS LOAD-BEARING: preserved pointers BEFORE the roster, so the roster
    // stays last. Under a read ceiling the tail is what gets dropped, and the
    // roster is auto-generated and re-derivable while a memory pointer is not
    // (ts-gke's option 3, which their mixpeek file violates with 122 lines after
    // the roster).
    let preserved = budget_pointers(&claude_mem_dir, &preserved_agent_pointers(&claude_mem_dir, &composed));
    // Credentials above the roster: a credential gap is the more actionable of
    // the two (AF-372). Standing approvals now travel with each lane's launch
    // (`compose_lane_context`), so each lane sees its own rather than the last
    // writer's (AMUX-5270's purpose, without the shared-file defect).
    // No roster here any more: this file is shared by every lane in the
    // directory, and each lane may see only the workers it can reach. The
    // roster rides in the worker's own scoped context (reachable_roster).
    let creds = credential_preflight();
    let composed = composed + &preserved + &creds;
    let bytes = composed.len();
    if bytes > MEMORY_BUDGET_BYTES {
        tracing::warn!(dir = %claude_mem_dir.display(), bytes, budget = MEMORY_BUDGET_BYTES,
            pointers = preserved.len(), credentials = creds.len(), measured = true,
            n_considered = 1, verdict = "memory_over_budget", "shared MEMORY.md is over its byte budget (contract rule 13)");
    } else {
        tracing::debug!(dir = %claude_mem_dir.display(), bytes, budget = MEMORY_BUDGET_BYTES, measured = true,
            n_considered = 1, verdict = "memory_within_budget", "shared MEMORY.md composed");
    }
    let _ = std::fs::write(&claude_mem_file, &composed);
}

pub(super) fn memory_shared_with(name: &str) -> Vec<String> {
    let wd = session_work_dir(name);
    if wd.is_empty() {
        return vec![];
    }
    let pname = project_name(&wd);
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(sessions_dir()) {
        let mut names: Vec<String> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("env"))
            .filter_map(|p| p.file_stem().and_then(|s| s.to_str()).map(String::from))
            .collect();
        names.sort();
        for other in names {
            if other == name {
                continue;
            }
            let owd = session_work_dir(&other);
            if !owd.is_empty() && project_name(&owd) == pname {
                out.push(other);
            }
        }
    }
    out
}

pub(super) fn mem_inherit_files() -> Vec<String> {
    crate::environment::process("AMUX_MEMORY_INHERIT_FILES")
        .unwrap_or_else(|| "CLAUDE.md".into())
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

pub(super) fn add_inherited(out: &mut Vec<Value>, level: &str, path: &Path) {
    let exists = path.is_file();
    let (bytes, text) = if exists {
        let t = std::fs::read_to_string(path).unwrap_or_default();
        (t.len(), t)
    } else {
        (0, String::new())
    };
    out.push(json!({
        "level": level,
        "kind": "inherited",
        "path": path.to_string_lossy(),
        "exists": exists,
        "bytes": bytes,
        "text": text,
    }));
}

pub(super) fn inherited_instruction_files(work_dir: &str, names: &[String]) -> Vec<Value> {
    let mut out = Vec::new();
    let home_dir = PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap_or_default()));
    for n in names {
        add_inherited(&mut out, "user", &claude_home().join(n));
    }
    if work_dir.is_empty() {
        return out;
    }
    let wd = expanduser(work_dir)
        .canonicalize()
        .unwrap_or_else(|_| expanduser(work_dir));
    let mut chain = vec![wd.clone()];
    let mut cur = wd;
    loop {
        if cur == home_dir || cur.parent().is_none() || !cur.starts_with(&home_dir) {
            break;
        }
        let Some(parent) = cur.parent() else { break };
        cur = parent.to_path_buf();
        chain.push(cur.clone());
    }
    for d in chain.iter().rev() {
        for n in names {
            add_inherited(&mut out, "project", &d.join(n));
        }
    }
    out
}

/// What to tell a sender who asked for `no_board` on text that will get a card
/// anyway (AMUX-4555).
///
/// `--no-board` is REFUSED for substantive work, deliberately: transport intent
/// is not a semantic exemption, and the no-silent-work rule (AMUX-3071) owns
/// that call. The refusal was correct and completely silent. The send answered
/// `ok:true` with no mention of it, so a caller had no way to learn their flag
/// did nothing, and the board audit AMUX-4551 read 37 correctly-minted cards as
/// a bug because nothing in the response or the events said otherwise.
///
/// Returns None when there is nothing to disclose, so the field is absent
/// rather than `false` on the ordinary path: a sender who did not ask for
/// `no_board` should not have to read a line about it.
pub(super) fn no_board_refusal_notice(
    skip_board: bool,
    text: &str,
    peer_coordination: bool,
) -> Option<&'static str> {
    if !skip_board || peer_coordination {
        return None;
    }
    let substantive = amux_core::board::title_from_prompt(text).is_some()
        && !amux_core::board::is_informational_query(text);
    substantive.then_some(
        "no_board was REFUSED for this message: it reads as substantive work, and substantive \
         work gets a ledger card whoever asks otherwise (AMUX-3071). The flag still applies to \
         control text and informational queries, which are cardless anyway. A \
         task.cardless_rejected receipt records this refusal on the recipient.",
    )
}

/// Which `model_reasoning_effort` codex should get for an ollama model.
///
/// `low` for a model whose capabilities include `thinking`, `none` otherwise.
/// See the launch arm for the measurements; the short version is that `low`
/// kills a non-thinking model on every turn and `none` is fine for both, but
/// only `low` is evidenced as good for a thinking one.
///
/// SHELLS OUT, matching `OllamaAdapter::models` which already runs `ollama
/// list`, rather than adding an HTTP client to this module for one probe.
///
/// FAILS TOWARD `none`. A missing binary, a stopped daemon or a timeout means
/// the capability is UNKNOWN, and the two candidates are not symmetric under
/// ignorance: `none` costs a thinking model some reasoning depth, `low` costs a
/// non-thinking model every single turn. An unknown answer takes the one that
/// cannot hard-fail, and says so in the log.
/// The DECISION half of [`ollama_reasoning_effort`], split from the subprocess
/// so it can be tested without an ollama daemon — the same seam shape as
/// `credential_preflight_from` and `apply_archive_status_move`.
///
/// Returns `(effort, verdict)`. `ollama show` prints a `Capabilities` block
/// listing one capability per line; `thinking` appears there and nowhere else
/// in the output for the models measured on 2026-09-16.
pub(crate) fn reasoning_effort_from_show(show_output: &str) -> (&'static str, &'static str) {
    if show_output.to_lowercase().contains("thinking") {
        ("low", "thinking_capable")
    } else {
        ("none", "no_thinking_capability")
    }
}

/// The capability list from `POST /api/show`, joined one per line so
/// [`reasoning_effort_from_show`] reads it exactly as it read the CLI's
/// Capabilities block. Only the `capabilities` array is used: the response
/// also carries the model's template and license text, where the word
/// "thinking" can appear for a model that has no such capability.
pub(crate) fn capabilities_from_show_json(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let caps = v.get("capabilities")?.as_array()?;
    Some(caps.iter().filter_map(|c| c.as_str()).collect::<Vec<_>>().join("\n"))
}

pub(super) async fn ollama_reasoning_effort(model: &str) -> &'static str {
    // HTTP, never the `ollama` CLI, which launches Ollama.app when its daemon is
    // down (DESKT-68; see provider::static_providers::ollama_http).
    let probe = crate::provider::static_providers::ollama_http(
        &crate::provider::static_providers::ollama_base_url(),
        "/api/show",
        Some(serde_json::json!({ "model": model })),
    )
    .await;
    let (effort, verdict) = match probe.as_deref().and_then(capabilities_from_show_json) {
        Some(caps) => reasoning_effort_from_show(&caps),
        None => ("none", "capability_unknown"),
    };
    tracing::info!(
        target: "amux::sessions",
        model,
        effort,
        verdict,
        measured = true,
        n_considered = 1,
        "ollama reasoning effort chosen from model capabilities (AMUX-4611)"
    );
    effort
}

pub(super) fn no_board_re() -> &'static regex::Regex {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?i)^\s*\[no[_-]?board\]\s*").unwrap())
}

// ---------------------------------------------------------------------------
// HTTP layer. Two routes matching the retired proxy shape; dispatch mirrors
// Python's (method, action, subid) tree so unknown verbs 404/405 the same.
// ---------------------------------------------------------------------------

pub(super) fn jresp(status: StatusCode, v: Value) -> Response {
    (status, Json(v)).into_response()
}
pub(super) fn j200(v: Value) -> Response {
    jresp(StatusCode::OK, v)
}

/// A 200 that tells the latency detectors this request was SUPPOSED to be slow
/// (AMUX-3801).
///
/// A config change that swaps provider/model/effort/yolo does not write a file
/// and return — it runs `restart_for_swap`: stop the session, kill the tmux
/// pane, start it again. Seconds is the correct duration for that. Measured
/// 2026-08-27: PATCH on a session path averaged 5161ms over 7 calls with a
/// 22154ms worst, and autofix filed the 22s one as a latency defect against a
/// flat 10s threshold that knows nothing about what the route DOES.
///
/// PER-REQUEST, NOT PER-ROUTE, which is the whole reason to use the existing
/// `x-amux-slow-ok` mechanism (AMUX-3513) rather than exempting the path. The
/// same endpoint answers config changes that restart nothing, and those must
/// STILL be measured — a tag rename taking 22s is a real defect. Only the call
/// that actually restarted a worker declares itself.
pub(super) fn j200_slow_ok(v: Value, why: &str) -> Response {
    let mut r = jresp(StatusCode::OK, v);
    if let Ok(hv) = axum::http::HeaderValue::from_str(why) {
        r.headers_mut().insert("x-amux-slow-ok", hv);
    }
    r
}
pub(super) fn not_found() -> Response {
    jresp(StatusCode::NOT_FOUND, json!({"error": "not found"}))
}

/// py:801 _UI_TOKEN — sha256("amux-ui-guard:" + AUTH_TOKEN)[:40].
pub(super) fn ui_token(state: &AppState) -> String {
    ui_token_of(state.auth_token.as_deref())
}

/// The dashboard's UI token for a server whose API token is `auth`.
pub(crate) fn ui_token_of(auth: Option<&str>) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(format!("amux-ui-guard:{}", auth.unwrap_or_default()).as_bytes());
    hex::encode(h.finalize()).chars().take(40).collect()
}

/// py:804 _session_destructive_allowed.
pub(super) fn session_destructive_allowed(state: &AppState, headers: &HeaderMap) -> bool {
    if matches!(
        crate::environment::process("AMUX_ALLOW_AGENT_SESSION_DELETE").as_deref(),
        Some("1") | Some("true") | Some("yes")
    ) {
        return true;
    }
    // A verified invited member IS a human (an agent cannot hold the member
    // cookie), and the route guard already confines a scoped member to its own
    // workers. Without this, the human-only archive/delete refused every member
    // on a host whose dashboard carries no UI token (sandbox.amux.io,
    // 2026-10-07), the same misreading as the scope-write 403.
    if super::super::org::is_verified_local_member(headers) {
        return true;
    }
    headers
        .get("x-amux-ui-token")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == ui_token(state))
        .unwrap_or(false)
}

/// WHO MAY STOP A WORKER (Ethan, 2026-12-10: "it should not be stopping
/// workers, thats wrong that is a constraint ensure this doesnt happen again").
///
/// At 07:09 that morning the `amux` lane, answering an automated "find the root
/// cause of this CPU constraint" ask, ran `amux stop` on seven peers it judged
/// idle (amux-admin, amux-helper, amux-cloud, mixpeek-legal with four asks
/// open, launch-videos, mxp-solutions-pages, mxp-marketplace-retrievers) to
/// free swap. Swap fell 48 MB. The stop verb had no caller check at all, while
/// archive and delete were already human-only.
///
/// So a stop is allowed for exactly two callers: the worker stopping ITSELF,
/// and the owner (the dashboard's UI token, a verified member, or a proven
/// owner request with no worker header). A worker stopping a peer is refused
/// whatever its group, admin included, and so is an unattributed caller the
/// server cannot prove is the owner. Resource pressure is never a reason to stop
/// a worker; free memory some other way or ask the owner. Server-internal
/// stops (restart, recycle, archive, delete, move) do not pass through here.
///
/// The owner also asks a worker to do it ("pause every worker except this one",
/// MSG-154004, 2026-12-14). Then the worker names that message in
/// `X-Amux-Owner-Request`, and the server finds it: the owner's, to this worker,
/// from the last day, and about stopping.
/// Every refusal logs `verdict="worker_stop_refused"`.
pub(crate) fn worker_stop_refusal(
    state: &AppState,
    headers: &HeaderMap,
    target: &str,
    target_alias: Option<&str>,
) -> Option<Response> {
    // A signed-in member is a person the owner invited, never a worker: one may
    // stop the workers their invitation covers (all of them for a member with the
    // whole server). Checked first, since a member's requests carry
    // `member:<email>` where a worker's name would be.
    // A member the invitation does not cover is refused here: a member is never
    // the owner, so the owner checks below are not theirs to pass.
    let member = super::super::org::is_verified_local_member(headers);
    if member {
        let covers = |w: &str| super::super::org::local_member_scope(headers).is_some_and(|s| s.allows_worker(w));
        if covers(target) || target_alias.is_some_and(covers) {
            return None;
        }
    }
    let caller = hdr_worker(headers);
    if member {
    } else if !caller.is_empty() {
        if caller == target || target_alias.is_some_and(|a| a == caller) {
            return None;
        }
        if let Some(msg) = owner_asked_to_stop(state, headers, &caller) {
            tracing::info!(target_worker = %target, origin = %caller, owner_message = msg, verdict = "worker_stop_owner_asked",
                measured = true, n_considered = 1, "a worker stopped another on the owner's message");
            return None;
        }
    } else if owner_ui_proof(state, headers) || super::super::standing_approvals::is_owner_request(headers) {
        return None;
    }
    let who = if caller.is_empty() { "an unattributed caller".to_string() } else { caller.clone() };
    tracing::warn!(target_worker = %target, origin = %who, verdict = "worker_stop_refused",
        measured = true, n_considered = 1,
        "a worker tried to stop a different worker; only the owner or the worker itself may stop it");
    Some(jresp(
        StatusCode::FORBIDDEN,
        json!({
            "ok": false,
            "code": "worker_stop_owner_only",
            "error": format!(
                "{who} may not stop {target}: only the owner or {target} itself can stop a worker. \
                 Resource pressure is not a reason to stop workers; free memory another way or ask the owner."
            ),
            "how_to_fix": "if the owner asked you to, send X-Amux-Owner-Request: MSG-<id> naming their message",
        }),
    ))
}

/// The owner's message that asks `caller` to stop or pause workers, when the
/// request names one and the record agrees.
pub(super) fn owner_asked_to_stop(state: &AppState, headers: &HeaderMap, caller: &str) -> Option<i64> {
    let cited = headers.get("x-amux-owner-request")?.to_str().unwrap_or("").trim().to_string();
    if cited.is_empty() {
        return None;
    }
    // Every cited request that does not hold up is logged, so a stale, foreign
    // or forged citation shows in the server log (A4).
    let refuse = |why: &str| {
        tracing::warn!(caller = %caller, owner_request = %cited, why, verdict = "owner_request_rejected",
            measured = true, n_considered = 1, "a worker cited an owner message to stop another worker; it did not hold up");
        None
    };
    let Ok(id) = cited.trim_start_matches("MSG-").parse::<i64>() else { return refuse("not a message id") };
    let Ok(conn) = state.store.read() else { return refuse("store unreadable") };
    let Ok(text) = conn.query_row(
        "SELECT text FROM cmd_history WHERE id=?1 AND session=?2 AND source_kind='owner' \
         AND type IN ('user','chat','converse') AND ts > ?3",
        rusqlite::params![id, caller, ((now_f64() - 86_400.0) * 1000.0) as i64], |r| r.get::<_, String>(0)) else {
        return refuse("no owner message with that id to this worker in the last day");
    };
    let text = text.to_lowercase();
    if ["stop", "pause", "freeze"].iter().any(|w| text.contains(w)) {
        Some(id)
    } else {
        refuse("the owner's message does not ask to stop or pause")
    }
}

#[cfg(test)]
pub(super) mod worker_stop_refusal_tests {
    use super::*;

    fn state() -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("t.db")).unwrap();
        (
            AppState {
                store: std::sync::Arc::new(store),
                started: std::time::Instant::now(),
                build_hash: "test".into(),
                auth_token: None,
                reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            },
            dir,
        )
    }

    fn from(worker: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("x-amux-session", worker.parse().unwrap());
        h
    }

    #[test]
    fn a_signed_in_member_stops_what_their_invitation_covers() {
        let (st, _d) = state();
        // A member with the whole server (the e2e invitee pausing the worker it made).
        let mut h = crate::api::org::test_member_headers("guest@example.com", false);
        assert!(worker_stop_refusal(&st, &h, "e2e-member-worker", None).is_none());
        // A member limited to one worker stops that worker and no other.
        h.insert(crate::api::org::MEMBER_SCOPE_LEVEL_HEADER, "worker".parse().unwrap());
        h.insert(crate::api::org::MEMBER_SCOPE_NAME_HEADER, "mine".parse().unwrap());
        assert!(worker_stop_refusal(&st, &h, "mine", None).is_none());
        assert!(worker_stop_refusal(&st, &h, "someone-else", None).is_some(), "outside the member's scope");
        // A worker naming itself a member, without the verified-member header, is still a worker.
        let mut forged = from("amux");
        forged.insert("x-amux-local-member-actor", "member:x@y".parse().unwrap());
        assert!(worker_stop_refusal(&st, &forged, "mixpeek-legal", None).is_some());
    }

    #[test]
    fn a_worker_cannot_stop_a_peer() {
        // 2026-12-10: `amux` stopped seven peers to free swap. Never again.
        let (st, _d) = state();
        let r = worker_stop_refusal(&st, &from("amux"), "mixpeek-legal", None)
            .expect("a peer stop must be refused");
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let mut h = HeaderMap::new();
        h.insert("x-amux-worker", "amux".parse().unwrap());
        assert!(worker_stop_refusal(&st, &h, "amux-helper", None).is_some(), "X-Amux-Worker too");
    }

    #[test]
    fn a_worker_may_stop_itself() {
        let (st, _d) = state();
        assert!(worker_stop_refusal(&st, &from("amux"), "amux", None).is_none());
        assert!(
            worker_stop_refusal(&st, &from("amux"), "wk_01abc", Some("amux")).is_none(),
            "a durable worker addressed by id is still itself"
        );
    }
}

/// The request is the owner's own dashboard: a verified invited member, or
/// the UI token the dashboard page carries. Unlike
/// `session_destructive_allowed`, no environment switch widens it.
pub(crate) fn owner_ui_proof(state: &AppState, headers: &HeaderMap) -> bool {
    if super::super::org::is_verified_local_member(headers) {
        return true;
    }
    headers
        .get("x-amux-ui-token")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == ui_token(state))
}

/// Memory and instructions are composed into a worker's context, and a
/// change to them is announced to the running worker as its owner's. So who
/// may write them follows the scope layers' rule (`scope::scope_write_allowed`):
/// the owner (proven as `is_owner_request` proves it, admin-group workers
/// included), or a worker writing its own. A worker rewriting a peer's, the
/// global layer every worker reads, or a write that names nobody and proves
/// nothing, is refused and logged. Returns the refusal, or None when the write
/// may go ahead.
pub(crate) fn context_write_refused(headers: &HeaderMap, level: &str, name: &str, what: &str) -> Option<Response> {
    if super::super::standing_approvals::is_owner_request(headers) {
        return None;
    }
    let origin = hdr_worker(headers);
    let (ok, why) = if origin.is_empty() {
        (false, format!("changing {what} needs the owner's proof; this request carried neither a worker name nor that proof"))
    } else {
        super::super::scope::scope_write_allowed(level, name, &origin)
    };
    if ok {
        return None;
    }
    tracing::warn!(origin = %origin, level, target = %name, what, measured = true, n_considered = 1,
        verdict = "context_write_refused",
        "a worker tried to rewrite memory or instructions that are not its own");
    Some(jresp(
        StatusCode::FORBIDDEN,
        json!({"error": why, "code": "context_write_owner_only", "what": what}),
    ))
}

/// Origin header, py:15208 _hdr_worker precedence (X-Amux-Worker first,
/// legacy X-Amux-Session).
pub(crate) fn hdr_worker(headers: &HeaderMap) -> String {
    for k in ["x-amux-worker", "x-amux-session"] {
        if let Some(v) = headers.get(k).and_then(|v| v.to_str().ok()) {
            let v = v.trim();
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    String::new()
}

// ---------------------------------------------------------------------------
// Steering DELIVERY loop (py:8959 _steer_deliver_tick + py:8811
// _steer_try_deliver). AMUX-2617.
//
// The producer shipped without its consumer. `steer_enqueue` is wired at three
// call sites and writes durable `steering_queue` rows; nothing ever took a row
// OUT except an explicit user cancel or a session delete, and `send_text_inner`
// carries a `from_steering` parameter that NOTHING passed `true`. So a message
// queued to a busy lane was stored perfectly and never delivered: amux-rust sat
// IDLE with 9 QUEUED, the oldest 2h6m old, all of them the owner's.
//
// This is the same shape as the pickup outage (AMUX-2616) — the cutover carried
// the API surface across and left the background loops behind. Both present as
// "idle with work waiting", which is the state the fleet should never be in.
//
// STATE COMES FROM THE HARNESS FIRST, scrape only as fallback. Python's tick was
// hardwired to the Claude pane detector, which is why a Gemini lane sat 2h at
// IDLE with 1 QUEUED (its comment says so). Since the fleet now runs herdr and
// opencode as well as tmux+claude, keying delivery on a pane regex would rebuild
// that bug for every new backend. `session_status` already resolves the D1
// reported state and falls back to the scrape for hookless lanes, and
// `send_text_inner` already dispatches herdr via `herdr_send` — so delivery is
// backend-agnostic by construction rather than by a per-backend branch here.
// pub so lib.rs registers this loop's REAL cadence with runtime_jobs::registry
// rather than a copy of it — a displayed interval that can disagree with the
// sleep is how a healthy job reads as stalled (or worse, the reverse).
pub const STEER_TICK_SECS: u64 = 5;

/// Is this lane at a turn boundary — i.e. may a queued message be delivered NOW?
///
/// Report-first, scrape as fallback. The harness KNOWS its turn boundaries and
/// posts them (D1); the pane regex only infers them, and infers nothing at all
/// for a non-Claude frame — which is exactly how a Gemini lane sat 2h at IDLE
/// with 1 QUEUED under Python. So a lane that reports its own state is believed,
/// and only a lane with no report falls back to the pane.
///
/// Fails CLOSED: anything not positively known to be idle returns false. A
/// message that waits one more 5s tick costs nothing; a message delivered
/// mid-turn is the bug this whole path exists to prevent.
/// How a queued message may be delivered right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SteerDelivery {
    /// The lane is at a turn boundary: deliver normally.
    AtBoundary,
    /// The lane is mid-turn but the message is OVERDUE — deliver into the
    /// running turn and let Claude Code fold it in at its own boundary.
    OverdueMidTurn,
    /// Not now.
    Hold,
}

/// WHY A LANE CANNOT RECEIVE AT ALL — as distinct from being merely BUSY.
///
/// AMUX-2785. To a sender these two look identical (silence) and they are
/// nothing alike. "Busy" resolves on its own: the lane reaches a boundary, or
/// the `AMUX_STEER_MAX_AGE_S` deadline forces the message in mid-turn. "Not
/// running" and "no env file" resolve NEVER — no deadline can rescue a lane
/// that cannot receive, which is precisely what AMUX-2642 did not anticipate
/// when it added the deadline. Three lanes sat 4-15h in that state
/// (`amux-agent` no-env-file, `amux-rust-execution` not-running,
/// `mixpeek-orchestrator` not-running) while every sender believed the message
/// had landed, because the send response says "queued for next turn boundary"
/// for both cases.
///
/// Pure, so the regression corpus is those three real lanes rather than a
/// convenient fixture; [`lane_block_reason`] is the I/O wrapper.
pub(crate) fn lane_block_reason_from(
    env_exists: bool,
    archived: bool,
    paused: bool,
    running: bool,
    rate_limited: bool,
) -> Option<&'static str> {
    if !env_exists {
        return Some("no-env-file");
    }
    if archived {
        return Some("archived");
    }
    // AMUX-4574. After archived (archived outranks paused, as /api/sessions
    // labels it) and before not-running: a paused lane is stopped ON PURPOSE,
    // and "not running" would tell a sender to start something the owner paused.
    if paused {
        return Some("paused");
    }
    if !running {
        return Some("not-running");
    }
    // HOLD A SEND FOR A RATE-LIMITED LANE (AMUX-2238, the owner 2026-08-03:
    // "commands sent to a rate-limited session must queue and deliver only
    // after the limit is confirmed released").
    //
    // LAST of the four, and the order is the claim. A lane that is not running
    // is not-running whether or not it is also rate-limited, and that is the
    // more actionable sentence for a sender. This fires only for a lane that is
    // UP and cannot take work.
    //
    // NOT DEAD-LETTERED: `steer_dead_letter_verdict` covers the two permanent
    // reasons only, and a rate limit is by definition temporary. The row waits,
    // which is the whole point of the card.
    if rate_limited {
        return Some("rate-limited");
    }
    None
}

/// A time-window limit blocks only until its provider-reported reset. Limits
/// with no clock (notably credit caps) remain parked until their banner clears.
pub(super) fn rate_limit_still_blocks(since: i64, reset_at: i64, now: i64) -> bool {
    since > 0 && (reset_at <= 0 || now < reset_at)
}

/// Keep an arrived reset stable when Claude's old clock-only banner remains on
/// screen. Re-parsing "4:10pm" at 4:11pm rolls it to tomorrow; that used to
/// postpone every queued message by a full day. Before arrival, a refreshed
/// provider clock wins, while a transient parse miss keeps the known clock.
pub(crate) fn effective_rate_limit_reset(recorded: i64, parsed: i64, now: i64) -> i64 {
    if recorded > 0 && (recorded <= now || parsed <= 0) {
        recorded
    } else {
        parsed
    }
}

// ---------------------------------------------------------------------------
// HOLD INPUT WHILE CLAUDE WAITS OUT A USAGE LIMIT (mxp-gs12 review, 2026-10-18)
//
// While a lane waits on a limit, Claude Code shows
// "⚠ Usage limit reached · continuing automatically at 2am · esc to cancel".
// The lane reads idle (no generating bar, no picker), so every delivery path
// took the idle branch of `send_text_inner_bound`, whose first keystroke is a
// leading Escape. Escape is the banner's own cancel key: two deliveries into
// mxp-gs12 cancelled the auto-continue that way and the worker stayed stopped
// until a human resumed it. The queue gate (`lane_block_reason`) did not stop
// them, because owner sends never consult it, the scheduler's boundary fast
// path skips it, and it releases exactly at the reset while the banner is
// still counting down.
//
// So the hold sits where every producer converges, before the Escape. Steering
// rows stay queued; direct sends are parked on the same steering queue, and the
// drain delivers them once the banner is gone or the reset has passed by
// `AUTO_RESUME_RESET_GRACE_S`, the same grace amux's own auto-resume uses, so
// that continuation is never held by this.
// ---------------------------------------------------------------------------

/// The verdict a held delivery carries, in its message, its log line and the
/// send response (`verdict`). Grep this to count holds.
pub(crate) const RATE_LIMIT_HOLD_VERDICT: &str = "held_rate_limited";

/// A person's direct send goes through a usage-limit hold; schedules, peers
/// and the steering drain stay held until the reset (2026-10-20).
pub(crate) fn owner_passes_rate_limit_hold(origin: SendOrigin, from_steering: bool) -> bool {
    origin == SendOrigin::Owner && !from_steering
}

/// Why [`rate_limit_delivery_hold`] held a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RateLimitHold {
    /// Claude's auto-continue banner is live and its reset (plus grace) has
    /// not passed. Any keystroke risks cancelling it.
    AutoContinuePending { reset_at: i64 },
    /// No banner on screen, but the sweep recorded a time-window limit whose
    /// reset is still in the future: a prompt now only meets the same limit.
    ProviderClock { reset_at: i64 },
}

impl RateLimitHold {
    pub(crate) fn source(self) -> &'static str {
        match self {
            RateLimitHold::AutoContinuePending { .. } => "auto-continue-banner",
            RateLimitHold::ProviderClock { .. } => "provider-clock",
        }
    }
    pub(crate) fn reset_at(self) -> i64 {
        match self {
            RateLimitHold::AutoContinuePending { reset_at } | RateLimitHold::ProviderClock { reset_at } => reset_at,
        }
    }
}

/// Should a delivery into this lane wait for the limit to clear? Pure.
///
/// `banner_reset` is `None` when no auto-continue banner is on screen, and
/// `Some(parsed)` when one is (`parsed` 0 = its clock did not parse). The meta
/// values are the sweep's `rate_limited_since` / `_until` / `_by` stamps.
///
/// Deliberately narrower than the queue gate on the meta side: only a KNOWN
/// future clock holds. A stale stamp with no clock would otherwise hold the
/// owner's own sends forever, and a credit banner means the lane is working on
/// credits, not waiting.
pub(crate) fn rate_limit_delivery_hold(
    banner_reset: Option<i64>,
    meta_since: i64,
    meta_until: i64,
    meta_kind: &str,
    now: i64,
) -> Option<RateLimitHold> {
    if let Some(parsed) = banner_reset {
        let reset_at = effective_rate_limit_reset(meta_until, parsed, now);
        if reset_at <= 0 || now < reset_at.saturating_add(AUTO_RESUME_RESET_GRACE_S) {
            return Some(RateLimitHold::AutoContinuePending { reset_at: reset_at.max(0) });
        }
        return None;
    }
    if meta_since > 0 && meta_kind != "credit-banner" && meta_until > now {
        return Some(RateLimitHold::ProviderClock { reset_at: meta_until });
    }
    None
}

/// The sentence a held delivery reports. Starts with the verdict so
/// [`is_rate_limit_hold`] and a log grep both find it.
pub(crate) fn rate_limit_hold_message(hold: RateLimitHold) -> String {
    let when = chrono::DateTime::from_timestamp(hold.reset_at(), 0)
        .filter(|_| hold.reset_at() > 0)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| "an unreported time".into());
    let why = match hold {
        RateLimitHold::AutoContinuePending { .. } => {
            "Claude Code is waiting to continue automatically after its usage limit resets, and a keystroke now would cancel that"
        }
        RateLimitHold::ProviderClock { .. } => "the worker is at its usage limit until the provider's reset",
    };
    format!(
        "{RATE_LIMIT_HOLD_VERDICT} ({}): {why}; the limit resets at {when}. The message stays queued and \
         delivers once the worker has resumed.",
        hold.source()
    )
}

/// Is this send verdict / drain skip reason a rate-limit hold?
pub(crate) fn is_rate_limit_hold(reason: &str) -> bool {
    reason.contains(RATE_LIMIT_HOLD_VERDICT)
}

/// Was the machine's Claude login switched after this lane hit its limit? Then
/// the limit, and its reset clock, belong to the previous account, and holding
/// the lane until that clock is a wait for nothing. Pure.
pub(crate) fn account_switched_since_limit(limited_since: i64, account_changed_at: i64) -> bool {
    limited_since > 0 && account_changed_at >= limited_since
}

/// [`rate_limit_delivery_hold`] against a live frame and the lane's meta.
pub(super) fn rate_limit_hold_for(name: &str, pane: &str) -> Option<RateLimitHold> {
    let meta = load_meta(name);
    let since = meta_i64(&meta, "rate_limited_since");
    let changed_at = observe_claude_account_change(chrono::Utc::now().timestamp());
    if limit_released_by_account_switch(&meta_str(&meta, "rate_limited_by"), since, changed_at) {
        // mixpeek-frustrations, 2026-10-20: limited on one account at 10:30Z,
        // the rotator moved the login to an account with 97% left at 12:07Z,
        // and the owner's "continue" was still held for the OLD account's
        // Oct 25 reset.
        tracing::info!(session = %name, rate_limited_since = since, account_changed_at = changed_at,
            measured = true, n_considered = 1, verdict = "rate_limit_hold_cleared_account_switched",
            "the usage limit belongs to the previous Claude account; delivery is not held");
        return None;
    }
    rate_limit_hold_in_frame(
        pane,
        meta_i64(&meta, "rate_limited_since"),
        meta_i64(&meta, "rate_limited_until"),
        &meta_str(&meta, "rate_limited_by"),
        chrono::Local::now(),
    )
}

/// The frame half of [`rate_limit_hold_for`], with the clock passed in.
pub(crate) fn rate_limit_hold_in_frame(
    pane: &str,
    meta_since: i64,
    meta_until: i64,
    meta_kind: &str,
    now: chrono::DateTime<chrono::Local>,
) -> Option<RateLimitHold> {
    let banner_reset = crate::backend::adapter::claude_auto_resume_banner(pane)
        .map(|b| parse_rate_limit_reset_at(&b, now).unwrap_or(0));
    rate_limit_delivery_hold(banner_reset, meta_since, meta_until, meta_kind, now.timestamp())
}

/// Forget a lane's last drain refusal after a delivery, saying so when that
/// refusal was a rate-limit hold: the release half of the hold's log signal.
pub(super) fn clear_steer_skip(session: &str) {
    let prev = steer_skips().lock().unwrap_or_else(|e| e.into_inner()).remove(session);
    if let Some((id, reason, at)) = prev {
        if is_rate_limit_hold(&reason) {
            tracing::info!(session, id = %id, last_hold_age_s = (now_f64() - at) as i64, measured = true,
                n_considered = 1, verdict = "rate_limit_hold_released",
                "a delivery held for a usage limit went out after the worker resumed");
        }
    }
}

#[cfg(test)]
pub(super) mod rate_limit_hold_tests {
    use super::*;
    use chrono::TimeZone;

    // gs12-planes, 2026-10-08: Claude waiting to continue at 4:50am.
    const BANNER: &str = "✻ Crunched for 27m 16s · done 2:16 AM\n────────────────\n❯\u{a0}\n────────────────\n  ⚠ Usage limit reached · limit resets 4:50am · clau.de/wrap-up\n    Continuing automatically at 4:50am · esc to cancel · /usage-credits to continue now\n  ⏵⏵ bypass permissions on · ↓ to manage";
    const IDLE: &str = "⏺ done\n────────────────\n❯\u{a0}\n────────────────\n  ⏵⏵ bypass permissions on";

    fn at(h: u32, m: u32, s: u32) -> chrono::DateTime<chrono::Local> {
        chrono::Local.with_ymd_and_hms(2026, 10, 8, h, m, s).single().unwrap()
    }

    #[test]
    fn a_live_auto_continue_banner_holds_delivery_until_reset_plus_grace() {
        let reset = at(4, 50, 0).timestamp();
        let held = rate_limit_hold_in_frame(BANNER, 0, 0, "", at(2, 20, 0));
        assert_eq!(held, Some(RateLimitHold::AutoContinuePending { reset_at: reset }));
        // Still held inside the grace Claude gets to continue on its own.
        let just_after = at(4, 50, 0) + chrono::Duration::seconds(AUTO_RESUME_RESET_GRACE_S - 1);
        assert!(rate_limit_hold_in_frame(BANNER, 1, reset, "auto-resume", just_after).is_some());
        // Released at the grace, the moment amux's own auto-resume speaks, so
        // that continuation is never held by this gate.
        let grace = at(4, 50, 0) + chrono::Duration::seconds(AUTO_RESUME_RESET_GRACE_S);
        assert_eq!(rate_limit_hold_in_frame(BANNER, 1, reset, "auto-resume", grace), None);
    }

    #[test]
    fn a_banner_whose_clock_does_not_parse_still_holds() {
        let frame = BANNER.replace("4:50am", "soon");
        let held = rate_limit_hold_in_frame(&frame, 0, 0, "", at(2, 20, 0));
        assert_eq!(held, Some(RateLimitHold::AutoContinuePending { reset_at: 0 }));
    }

    #[test]
    fn a_resumed_or_generating_lane_is_not_held() {
        let resumed = format!("{BANNER}\n⏺ Resumed\n❯\n⏵⏵ bypass permissions on");
        assert_eq!(rate_limit_hold_in_frame(&resumed, 0, 0, "", at(4, 51, 0)), None);
        let working = format!("{BANNER}\n❯\n⏵⏵ bypass permissions on · esc to interrupt");
        assert_eq!(rate_limit_hold_in_frame(&working, 0, 0, "", at(2, 20, 0)), None);
        assert_eq!(rate_limit_hold_in_frame(IDLE, 0, 0, "", at(2, 20, 0)), None);
    }

    #[test]
    fn without_a_banner_only_a_known_future_clock_holds() {
        let now = 1_000_000;
        assert_eq!(
            rate_limit_delivery_hold(None, now - 60, now + 600, "session-limit", now),
            Some(RateLimitHold::ProviderClock { reset_at: now + 600 })
        );
        // Past clock, no stamp, no clock, and a credit banner (working on
        // credits) all deliver: a stale stamp must not hold the owner forever.
        assert_eq!(rate_limit_delivery_hold(None, now - 60, now - 1, "session-limit", now), None);
        assert_eq!(rate_limit_delivery_hold(None, 0, now + 600, "session-limit", now), None);
        assert_eq!(rate_limit_delivery_hold(None, now - 60, 0, "menu", now), None);
        assert_eq!(rate_limit_delivery_hold(None, now - 60, now + 600, "credit-banner", now), None);
    }

    #[test]
    fn the_hold_message_is_a_deferred_queue_verdict_the_drain_recognises() {
        let msg = rate_limit_hold_message(RateLimitHold::AutoContinuePending { reset_at: 1_791_442_200 });
        assert!(msg.starts_with(RATE_LIMIT_HOLD_VERDICT), "{msg}");
        assert!(msg.contains("auto-continue-banner") && msg.contains("2026-"), "{msg}");
        assert!(is_rate_limit_hold(&format!("send-refused: {msg} (durable message remains queued)")));
        // The direct-send form is a deferral, never a confirmed delivery.
        assert_eq!(submission_verdict(true, &format!("queued — {msg}")), (None, "deferred"));
        assert!(!is_rate_limit_hold("composer contains a draft; durable message remains queued"));
    }

    #[test]
    fn a_delivery_after_a_hold_clears_the_skip_and_counts_as_a_release() {
        let lane = "rl-hold-release-test";
        let reason = format!("send-refused: {}", rate_limit_hold_message(RateLimitHold::ProviderClock { reset_at: 5 }));
        skip(lane, "row-1", &reason);
        assert!(steer_skips().lock().unwrap().get(lane).is_some_and(|(_, r, _)| is_rate_limit_hold(r)));
        clear_steer_skip(lane);
        assert!(steer_skips().lock().unwrap().get(lane).is_none());
    }

    /// A limit recorded before the login moved to another account does not hold.
    #[test]
    fn a_limit_from_the_previous_account_does_not_hold() {
        assert!(account_switched_since_limit(1_792_492_215, 1_792_498_029), "switched after the limit");
        assert!(!account_switched_since_limit(1_792_498_100, 1_792_498_029), "limited again on the new account");
        assert!(!account_switched_since_limit(0, 1_792_498_029), "no limit recorded");
        assert!(!account_switched_since_limit(1_792_492_215, 0), "no switch observed");
    }

    /// The owner's own message is typed in; nothing automated is.
    #[test]
    fn only_the_owners_direct_send_passes_a_usage_limit_hold() {
        assert!(owner_passes_rate_limit_hold(SendOrigin::Owner, false));
        assert!(!owner_passes_rate_limit_hold(SendOrigin::Owner, true), "the steering drain waits for the reset");
        assert!(!owner_passes_rate_limit_hold(SendOrigin::Automation, false), "peers and schedules are held");
        let src = crate::api::session_verbs::SOURCE;
        let body = &src[src.find("async fn send_text_inner_bound_body(").unwrap()..];
        assert!(body.contains("if owner_passes_rate_limit_hold(origin, from_steering) {"), "the send path uses the rule");
    }

    /// The hold must run before the idle branch's leading Escape, which is
    /// the banner's cancel key, and before the paste. A hold placed after
    /// either would pass every predicate test above and fix nothing.
    #[test]
    fn the_send_path_checks_the_hold_before_its_first_keystroke() {
        let src = crate::api::session_verbs::SOURCE;
        let body = &src[src.find("async fn send_text_inner_bound_body(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let hold = body.find("rate_limit_hold_for(name,").expect("send path must call the hold");
        let esc = body.find("esc_at = Some(std::time::Instant::now());").expect("the leading Escape records esc_at");
        let clear = body.find("send_key(name, \"C-u\")").unwrap();
        let paste = body.find("paste_into_composer(name,").unwrap();
        assert!(hold < esc && hold < clear && hold < paste);
        // And after the menu is answered, which is itself the way out of a limit.
        let menu = body.find("session.rate_limit_answered").unwrap();
        assert!(menu < hold);
    }
}

/// [`lane_block_reason_from`] against the real filesystem and tmux.
///
/// ONE predicate, shared by the drain loop, the point of send, the queue
/// listing and the debug endpoint. It exists because those disagreed: the drain
/// loop asked the question inline and the SEND PATH DID NOT ASK IT AT ALL, so
/// the response promised delivery the loop would never make. That is the
/// ethos-1 view/predicate split — a view must share the predicate of the
/// mechanism it claims to describe, and a send response is a view of the
/// delivery loop.
/// Is this lane archived? Extracted so `steer_enqueue_store` can ask WITHOUT
/// paying `lane_block_reason`'s tmux query, and without re-deriving the
/// predicate in a fourth place (AF-188).
///
/// Archived is the only PERMANENT condition of the three. `not-running` is what
/// the queue exists for, and `no-env-file` is deliberately NOT refused here: a
/// lane can be registered later and the row would then drain, so it is
/// unrecoverable-looking rather than unrecoverable. Refusing it would trade this
/// bug for the opposite one.
pub(crate) fn lane_is_archived(name: &str) -> bool {
    env_path(name).exists() && parse_env(name).get("CC_ARCHIVED") == Some("1")
}

/// Is this lane paused (AMUX-4574)? Same shape as `lane_is_archived` and the same
/// flag `/api/sessions` reads (`CC_PAUSED=1`, see `lifecycle_label`). Paused is
/// not permanent (resume clears it), so a held row waits rather than being
/// dead-lettered, but no AUTOMATION is queued for, typed into, or woken in a
/// paused lane: only active workers do work (owner, 2026-09-14).
pub(crate) fn lane_is_paused(name: &str) -> bool {
    env_path(name).exists() && parse_env(name).get("CC_PAUSED") == Some("1")
}

pub(crate) async fn lane_block_reason(name: &str) -> Option<&'static str> {
    let env_exists = env_path(name).exists();
    let archived = lane_is_archived(name);
    let paused = env_exists && !archived && lane_is_paused(name);
    // Don't pay a tmux query for a lane already known unreachable.
    let running = env_exists && !archived && !paused && is_running(name).await;
    let meta = load_meta(name);
    let since = meta_i64(&meta, "rate_limited_since");
    let reset_at = meta_i64(&meta, "rate_limited_until");
    let kind = meta_str(&meta, "rate_limited_by");
    // A known provider clock opens the queue gate exactly at reset; requiring
    // the banner to disappear first stranded headless lanes whose first new
    // prompt is what makes Claude move again. Credit caps still have no clock
    // and remain presence-gated until payment/banner clear.
    let rate_limited = env_exists
        && !archived
        && !paused
        && if kind == "credit-banner" {
            since > 0
        } else {
            rate_limit_still_blocks(since, reset_at, now_i64())
        }
        // A limit recorded on the account the login has since moved away
        // from does not gate the queue either (same rule as the send path).
        && !limit_released_by_account_switch(&kind, since, observe_claude_account_change(now_i64()));
    lane_block_reason_from(env_exists, archived, paused, running, rate_limited)
}

/// When this lane's rate limit lifts, or 0 if unknown (AMUX-3815).
///
/// The companion to [`lane_block_reason`]'s `rate-limited`, kept separate
/// because that predicate returns a `&'static str` by design — one shared
/// answer, no per-lane text. This is the WHEN used by the block decision for a
/// time-window limit; a credit cap has no reset and stays presence-gated.
///
/// 0 means "no reset time known", never "resets at the epoch". A credit cap has
/// no clock at all, so a caller that reads 0 as a past time would treat every
/// capped lane as overdue.
/// WHICH kind of limit this lane is under: `"menu"` (the usage-limit selector,
/// which carries a reset time), `"credit-banner"` (a credit cap, which has none),
/// or `""` when unknown (MC-1458).
///
/// [`lane_rate_limit_reset`] returning 0 cannot answer this and never could. A
/// zero there means "no reset time known", and the two ways to arrive at it want
/// OPPOSITE responses: a cap has no clock to read and there is nothing to fix,
/// while a menu does have one and a zero means the parse failed. The steering
/// detector was asserting the second about every instance of the first, which is
/// a false lead pointed at real code (`parse_rate_limit_reset`).
///
/// EMPTY IS "UNKNOWN", NOT "CAP". A lane stamped before this field existed, or
/// one whose meta predates the current sweep, has no value here, and a reader
/// that defaults it to either kind manufactures the certainty this exists to
/// remove.
pub(crate) fn lane_rate_limit_kind(name: &str) -> String {
    if !env_path(name).exists() {
        return String::new();
    }
    meta_str(&load_meta(name), "rate_limited_by")
}

pub(crate) fn lane_rate_limit_reset(name: &str) -> i64 {
    if !env_path(name).exists() {
        return 0;
    }
    meta_i64(&load_meta(name), "rate_limited_until")
}

/// The sentence a sender gets. It states what will HAPPEN, not merely what is
/// wrong: "queued" on its own is the string that manufactured the false belief,
/// and replacing it with a bare reason code would leave the sender to guess
/// whether waiting helps. For these reasons it does not.
/// Is this lane blocked PERMANENTLY, and by what? (AF-188, widened on review.)
///
/// Two of `lane_block_reason`'s three are permanent. `not-running` is what the
/// queue exists for and must never be refused.
///
/// `no-env-file` was originally left queuing on the argument that refusing it
/// "turns a typo into a dropped message". amux-frustrations overturned that on
/// review and the objection inverts on inspection: the refusal is not silent —
/// it returns the reason, WARNs with a stable token, and the send path answers
/// `refused: true` with a sentence that leads with "CHECK THE NAME". So a
/// mistyped send now tells the sender at the moment they can still fix it,
/// instead of parking a row nobody sees until a sweep. The typo case is the
/// strongest case for refusing, not the weakest, because it is the only one
/// where the sender is present.
///
/// Measured rather than argued, both ways: of 13 "steering queue stuck" reports
/// in the autofix backlog, 7 were lanes with NO env file (deleted test lanes)
/// and 2 were archived. And no producer anywhere does create-then-send — the
/// case the exception protected does not exist in this codebase.
pub(crate) fn permanently_blocked(name: &str) -> Option<&'static str> {
    if !env_path(name).exists() {
        return Some("no-env-file");
    }
    if parse_env(name).get("CC_ARCHIVED") == Some("1") {
        return Some("archived");
    }
    None
}

/// The same policy, but able to answer EXISTENCE for a rust-managed worker
/// (AMUX-3649, closing GitHub #134 — reported with a 42-verb inventory by an
/// external contributor).
///
/// `permanently_blocked` answers two questions at once: DOES THIS TARGET EXIST
/// (a resolution question) and MAY WE DELIVER TO IT (a policy question). It
/// answers the first with `env_path(name).exists()`, which encodes
/// `existence == has an env file` — true of the tmux fleet substrate and of
/// nothing else. A rust-managed worker is a `_amux_workers` row that has no env
/// file, so delivery refused with "no worker called '<name>' exists" about a
/// worker that demonstrably does.
///
/// That check is mine (AF-188) and it is RIGHT for fleet lanes: a typo is the
/// only block it can produce, and the refusal wording depends on it. So it stays
/// exactly as it is, and the row lookup is a SECOND way to prove existence,
/// consulted only when the first says no.
///
/// `archived` is deliberately NOT re-derived here. It is a policy about a target
/// that exists, and for a fleet lane it lives in the env file this branch has
/// already established is present.
///
/// Not a `Target` type yet, which is what the card proposed. That refactor
/// touches 18 call sites for a split this makes at the one call site where the
/// two questions are actually confused — delivery. The type is worth having when
/// a second caller needs it; building it now would be a wider blast radius than
/// the bug.
pub(crate) fn permanently_blocked_resolved(
    conn: &rusqlite::Connection,
    name: &str,
) -> Option<&'static str> {
    match permanently_blocked(name) {
        // The one case a `_amux_workers` row can overturn: the env file is
        // absent, which for a rust-managed worker is normal rather than fatal.
        Some("no-env-file") => match crate::db::queries::get_worker(conn, name) {
            // Existence proven from the row, which is a stronger proof than a
            // file on disk. `get_worker` excludes soft-deleted rows, so a
            // deleted worker is still correctly a non-target.
            Ok(Some(_)) => None,
            _ => Some("no-env-file"),
        },
        other => other,
    }
}

/// The sentence for a message that was REFUSED and never stored (AF-188).
///
/// Split from [`block_reason_explain`] because that one is written for a message
/// sitting IN the queue behind a permanent block, and every arm of it says "The
/// message is stored". Reusing it on a refusal asserts we kept something while
/// keeping nothing — which `steer_mutate` was already doing before this split,
/// in a response whose own `hint` said "Nothing was queued" three lines later.
/// One body, two contradictory claims.
///
/// The two reasons get DIFFERENT leads on purpose. `archived` cannot be reached
/// by a typo, so the lane really is the subject. `no-env-file` is the only block
/// a mistyped name produces, so it leads with the name. That distinction is the
/// one I argued should live in the DISPOSITION; the review's answer was to keep
/// it and move it into the WORDING, which is right: refuse both, explain them
/// differently.
pub(crate) fn block_reason_refused(reason: &str, name: &str) -> String {
    match reason {
        "no-env-file" => format!(
            "NOT SENT — no worker called '{name}' exists, so there is nothing to deliver to. \
             CHECK THE NAME first; if the name is right, create the worker and send again. \
             Nothing was queued, so nothing is sitting undelivered."
        ),
        "archived" => format!(
            "NOT SENT — '{name}' is archived and nothing wakes an archived lane, so this message \
             could never be delivered. Un-archiving is a human's call. Nothing was queued, so \
             nothing is sitting undelivered."
        ),
        "paused" => format!(
            "NOT SENT — '{name}' is paused, and only active workers receive automated work. \
             Resuming it is the owner's call (amux resume {name}). Nothing was queued."
        ),
        other => format!("NOT SENT — '{name}' is not deliverable ({other}). Nothing was queued."),
    }
}

pub(crate) fn block_reason_explain(reason: &str, name: &str) -> String {
    match reason {
        "no-env-file" => format!(
            "NOT DELIVERABLE — '{name}' has no session env file, so it is not a registered worker. \
             The message is stored, but it is not waiting for a turn boundary and no deadline will \
             force it through. Check the name, or create the worker."
        ),
        "archived" => format!(
            "NOT DELIVERABLE — '{name}' is archived. The message is stored, but nothing wakes an \
             archived lane; un-archiving it is a human's call."
        ),
        "not-running" => format!(
            "NOT DELIVERABLE — '{name}' is not running. The message is stored, but the delivery loop \
             skips stopped lanes, so it waits for the lane to be STARTED, not for it to be free. \
             No deadline will force it through."
        ),
        // AMUX-2238 + AMUX-4154. Says WHEN it goes, not merely that it is
        // stuck: time windows release on the provider's own clock, while a
        // clockless credit cap still waits for direct observation.
        "rate-limited" => format!(
            "HELD — '{name}' is rate-limited. The message is queued and will deliver once the limit \
             reaches its provider-reported reset. If the provider reports no clock — such as credit \
             caps — amux waits until the sweep confirms the banner is gone. Nothing is required of \
             you; the deadline that normally forces a message into a running turn does not apply, \
             because a rate-limited lane cannot act on it."
        ),
        "paused" => format!(
            "HELD — '{name}' is paused. The message is stored and delivers only after the owner \
             resumes the lane (amux resume {name}); nothing forces it through while it is paused."
        ),
        other => format!("NOT DELIVERABLE — '{name}': {other}."),
    }
}

/// How long a queued message may wait for an idle boundary before it is
/// delivered mid-turn anyway. `AMUX_STEER_MAX_AGE_S`, default 10 minutes.
pub(crate) fn steer_max_age_s() -> f64 {
    crate::environment::process("AMUX_STEER_MAX_AGE_S")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(600.0)
}

/// Grace before a permanently-unroutable steering row is dead-lettered
/// (AMUX-3110). One hour, not the 600s delivery deadline: the deadline is
/// about a LIVE lane being slow to reach a turn boundary, this is about a
/// TARGET that does not exist — the grace only covers the recreate/rename
/// race, after which no amount of waiting changes the verdict.
pub(crate) fn steer_dead_letter_s() -> f64 {
    crate::environment::process("AMUX_STEER_DEAD_LETTER_S")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v >= 60.0)
        .unwrap_or(3600.0)
}

/// The dead-letter decision, pure so the matrix is testable without a fleet
/// (AMUX-3110). Some(reason) = move the row to steering_history as
/// dead:<reason>; None = leave it queued.
///
/// Only `no-env-file` and `archived` qualify — the class actually measured
/// leaking (11 of 11 unroutable rows, oldest 10.3 days). `not-running` never
/// dead-letters on age: the 2026-08-19 panic held 41 REGISTERED lanes down
/// for 6.5h and every queued row delivered on restart, and no age threshold
/// can tell that outage from a dead lane.
pub(crate) fn steer_dead_letter_verdict(reason: &str, age_s: f64) -> Option<&'static str> {
    if !reason_is_reapable(reason) {
        return None;
    }
    if age_s <= steer_dead_letter_s() {
        return None;
    }
    match reason {
        "no-env-file" => Some("no-env-file"),
        "archived" => Some("archived"),
        _ => None,
    }
}

/// Which block reasons the reaper will EVER act on, regardless of age.
///
/// Split out because the reaper is not the only consumer (AMUX-3814): the
/// `queue.has_live_consumer` invariant reports a row as "PAST the dead-letter
/// deadline and the reaper did not reap it", and it was computing reapability
/// on its own by treating every reason except `not-running` as permanent. That
/// swept in `rate-limited`, which the reaper deliberately never reaps, so the
/// invariant went red for 56 evaluations over 8 days on a lane doing exactly
/// what it should — waiting out a limit that lifts by itself.
///
/// That is ethos rule 1, and this function's own docstring had already named
/// the shape: AMUX-3473 fixed the same view/predicate split for a different
/// reason and enumerated rather than shared, so the next reason re-broke it.
/// One list, two consumers.
///
/// PERMANENT ONLY. `not-running` cannot be told from a 6.5h outage by age (the
/// 2026-08-19 panic: 41 registered lanes down, every queued row delivered on
/// restart), and `rate-limited` lifts on a clock Claude publishes in its own
/// banner (AMUX-3815).
pub(crate) fn reason_is_reapable(reason: &str) -> bool {
    matches!(reason, "no-env-file" | "archived")
}

/// THE DELIVERY DECISION (AMUX-2642). Pure, so the case that matters — a lane
/// that is NEVER idle — is testable without a fleet.
///
/// Waiting for an idle boundary is right, and it is also how a continuously
/// busy lane starves forever: the `amux` session held five messages from 22:06
/// to 22:28 with a 6-second-old `active` self-report, correctly working the
/// whole time, while the sender watched nothing happen and concluded the lane
/// was hung. amux-rust did the same with ten.
///
/// Neither extreme is right, and the reason is recorded in this repo: shipping
/// "always send now" produced the owner's complaint that started the boundary
/// gate ("i sent as a queue but it looks like it was sent directly even though
/// this worker was still working"), and "always wait for idle" is the
/// starvation above. So: boundary first, and a deadline. Past the deadline the
/// message goes into the running turn, where CLAUDE CODE queues it and folds it
/// in at its own turn boundary — real queue semantics implemented by the agent
/// instead of by amux waiting indefinitely. A message the owner sent twenty
/// minutes ago that has never been seen is strictly worse than one that arrives
/// a turn early.
pub(crate) fn steer_decide(
    reported: Option<&str>,
    pane_idle: Option<bool>,
    age_s: f64,
    max_age_s: f64,
) -> SteerDelivery {
    // A blocked session is on a permission/approval dialog. Sending input
    // could accidentally answer the dialog, so delivery is held unconditionally
    // with no overdue escape. The agent must clear the block (by reporting idle
    // or active) before any queued message is delivered.
    if reported == Some("blocked") {
        return SteerDelivery::Hold;
    }
    let idle = match reported {
        // The lane's own report wins (D1): the harness knows its boundaries.
        Some(st) => st == "idle",
        // Hookless lane: the pane. `None` means "cannot tell" — for a herdr
        // lane mid-turn the capture is empty BY DESIGN — and must not read as
        // idle.
        None => pane_idle.unwrap_or(false),
    };
    if idle {
        return SteerDelivery::AtBoundary;
    }
    if age_s >= max_age_s {
        return SteerDelivery::OverdueMidTurn;
    }
    SteerDelivery::Hold
}

/// A live background agent/terminal is not ordinary mid-turn work. The normal
/// max-age escape deliberately hands an old message to the provider while a
/// long foreground turn continues; doing that while the provider says a
/// background child is live interrupted the parent conversation and killed the
/// very work status was protecting. Only the terminal edge clears this hold.
pub(super) fn steer_decide_with_background(
    reported: Option<&str>,
    pane_idle: Option<bool>,
    age_s: f64,
    max_age_s: f64,
    background_working: bool,
) -> SteerDelivery {
    // `reported` is already the shared, fully-derived lane verdict. A stale
    // transcript mtime or child-process sample must not overrule its explicit
    // idle boundary here, or the dashboard can truthfully show IDLE while the
    // steering queue silently holds forever. Real live background work is
    // folded into that verdict by `derive_status_explain`; keep the hard hold
    // only while the shared verdict still says the lane is not at a boundary.
    if background_working && reported != Some("idle") && pane_idle != Some(true) {
        SteerDelivery::Hold
    } else {
        steer_decide(reported, pane_idle, age_s, max_age_s)
    }
}

/// One lane's stored self-report, with the SHARED trust verdict already applied.
///
/// `None` means the lane has never reported — a hookless lane (gemini, codex),
/// or one whose hooks have not fired yet. It never means "idle".
pub(crate) struct LaneReport {
    pub state: String,
    pub age_s: f64,
    /// [`sessions_legacy::report_applies`] — the SAME predicate the status
    /// badge uses. When false the report is evidence of nothing and the caller
    /// must fall through to the pane.
    pub applies: bool,
    /// Identity-backed subagent count carried by the same report object. A
    /// positive value is a hard mid-turn hold even when the main state is idle.
    pub subagents_live: Option<i64>,
}

/// Read the report and judge it, in one place, for every mechanism that acts on
/// one. Two callers had their own copy of the read and NEITHER judged it
/// (AMUX-3756).
pub(crate) fn lane_report(state: &AppState, name: &str) -> Option<LaneReport> {
    let conn = state.store.read().ok()?;
    let raw: String = conn
        .query_row(
            "SELECT value FROM prefs WHERE key='session_reports'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let rep = v.get(name)?;
    let mut st = rep["state"].as_str()?.to_string();
    // ts is a FLOAT (time.time()); as_i64 reads every report as epoch-0.
    let mut ts = rep["ts"].as_f64().unwrap_or(0.0);
    if let Some(interrupted) = native_claude_interrupt(name, rep) {
        st = "idle".into();
        ts = interrupted;
    }
    let started: f64 = conn
        .query_row(
            "SELECT MAX(ts) FROM session_events WHERE type='session.started' AND session=?1",
            rusqlite::params![name],
            |r| r.get::<_, Option<f64>>(0),
        )
        .ok()
        .flatten()
        .unwrap_or(0.0);
    let started = super::super::native_status::launch_started_at(name, started);
    let now = crate::config::now_f64();
    let applies = crate::api::sessions_legacy::report_applies(&st, ts, started, now);
    if !applies {
        warn_stuck_report_once(name, &st, ts, now - ts);
    }
    let subagents_live = rep["subagents"]["count"].as_i64();
    Some(LaneReport {
        state: st,
        age_s: (now - ts).max(0.0),
        applies,
        subagents_live,
    })
}

/// Whether a lane's trusted self-report says it is blocked on a permission or
/// approval dialog. Sending input to a blocked session could accidentally
/// answer the dialog, so all automated delivery paths refuse.
pub(crate) fn lane_is_blocked(state: &AppState, name: &str) -> bool {
    lane_report(state, name).is_some_and(|r| r.applies && r.state == "blocked")
}

/// Exact provider-owned evidence that work continues behind an idle-looking
/// composer. This is intentionally narrower than generic pane activity: the
/// Claude row is spinner-chrome anchored, and the Codex row is structurally
/// adjacent to its newest prompt. A worker quoting either sentence in prose
/// does not match.
pub(crate) fn provider_background_working(raw: &str) -> bool {
    if crate::backend::adapter::codex_pane_background_working(raw) {
        return true;
    }
    let clean = crate::backend::adapter::strip_ansi(raw);
    let working = crate::backend::adapter::claude_background_agents_working(&clean);
    if !working && crate::backend::adapter::claude_background_wait_superseded(&clean) {
        use std::sync::atomic::{AtomicBool, Ordering};
        static ANNOUNCED: AtomicBool = AtomicBool::new(false);
        if !ANNOUNCED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                target: "status_truth",
                provider_signal = "claude_background_agent",
                verdict = "superseded_by_completed_turn",
                "stale provider background row ignored: a newer completed-turn boundary owns the pane"
            );
        }
    }
    working
}

/// A trusted idle report describes the parent prompt, not background work.
/// Kept pure because both board-drive and queued steering depend on this exact
/// override; the live Codex interruption must be a regression cell, not an
/// integration assumption.
#[cfg(test)]
pub(super) fn reported_idle_is_boundary(subagents_live: Option<i64>, raw: &str) -> bool {
    !subagents_live.is_some_and(|count| count > 0) && !provider_background_working(raw)
}

pub(super) fn warn_background_override_once(name: &str, raw: &str, authoritative_idle: bool) {
    use std::collections::BTreeSet;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    let kind = if crate::backend::adapter::codex_pane_background_working(raw) {
        "codex_background_terminal"
    } else {
        "claude_background_agent"
    };
    let verdict = if authoritative_idle {
        "ignored_at_idle_boundary"
    } else {
        "held"
    };
    let key = format!("{name}:{kind}:{verdict}");
    let mut seen = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if !seen.insert(key) {
        return;
    }
    if authoritative_idle {
        tracing::warn!(
            target: "status_truth",
            session = name,
            provider_signal = kind,
            verdict,
            "background activity hint contradicted the shared idle boundary and was ignored for steering delivery"
        );
    } else {
        tracing::warn!(
            target: "status_truth",
            session = name,
            provider_signal = kind,
            verdict,
            "provider_background_work_overrode_idle_report: board-drive and steering are held until the provider row clears"
        );
    }
}

/// WARN once per lane per stuck report, so a lane held out of the drive loop by
/// a report nothing will ever refresh SELF-ANNOUNCES (the two-fixes rule).
///
/// Keyed on the report's `ts`, not on the lane, for two reasons: the gate runs
/// every tick and an unkeyed WARN would be a per-tick spew, and a NEW stuck
/// report on the same lane is a new occurrence that must be heard. Silence here
/// means every lane's report is being honoured, which is a different fact from
/// "the gate never ran" — the board-drive trace carries the count either way.
pub(super) fn warn_stuck_report_once(name: &str, st: &str, ts: f64, age: f64) {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashMap<String, f64>>> = OnceLock::new();
    let mut g = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if g.get(name).copied() == Some(ts) {
        return;
    }
    g.insert(name.to_string(), ts);
    tracing::warn!(
        session = %name,
        report_state = %st,
        report_age_s = age,
        "stuck_self_report: this lane's stored report is no longer authoritative, so the \
         turn-boundary gate is falling through to the pane. A stuck `active` report used to \
         hold a lane out of auto-pickup, nudges and steering FOREVER (AMUX-3756) — the lane \
         only ever escaped when a human typed at it. GET /api/sessions/<name>/status-explain \
         for the trust evidence."
    );
}

/// One lane's recorded status decisions, newest first, with the timestamp of
/// the OLDEST row of this kind anywhere.
///
/// The second value is what makes an empty list honest. `history: []` means
/// "this lane has not changed status" when the job has been running, and "no
/// one has been sampling" when it has not, and the two are indistinguishable
/// from the array alone — the exact failure AMUX-3761 exists to close, which is
/// why it is not left for the reader to infer (ethos rule 4).
///
/// Deliberately NOT scoped to this lane: a fleet-wide floor answers "how far
/// back can this table see at all", where a per-lane floor would report a lane
/// that first appeared an hour ago as if the record started then.
pub(crate) fn status_decision_history(
    conn: &rusqlite::Connection,
    name: &str,
    limit: usize,
) -> (Vec<Value>, Option<f64>) {
    let ev = crate::runtime_jobs::status_history::EVENT;
    let mut out = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT ts, data FROM session_events WHERE type=?1 AND session=?2 \
         ORDER BY id DESC LIMIT ?3",
    ) {
        if let Ok(rows) = st.query_map(rusqlite::params![ev, name, limit as i64], |r| {
            Ok((r.get::<_, f64>(0)?, r.get::<_, String>(1)?))
        }) {
            let now = crate::config::now_f64();
            for (ts, data) in rows.flatten() {
                let mut v: Value = serde_json::from_str(&data).unwrap_or(json!({}));
                if let Some(o) = v.as_object_mut() {
                    o.insert("ts".into(), json!(ts));
                    o.insert("age_s".into(), json!((now - ts).max(0.0)));
                }
                out.push(v);
            }
        }
    }
    let since: Option<f64> = conn
        .query_row(
            "SELECT MIN(ts) FROM session_events WHERE type=?1",
            rusqlite::params![ev],
            |r| r.get::<_, Option<f64>>(0),
        )
        .ok()
        .flatten();
    (out, since)
}

/// Load on a blocking thread: tmux/process/rollout probes must not block an
/// async runtime worker. `None` means unmeasured, so callers hold delivery.
pub(crate) async fn boundary_signals(
    state: &AppState,
    lane: Option<&str>,
) -> Option<crate::api::sessions_legacy::FleetSignals> {
    let store = state.store.clone();
    let lane = lane.map(str::to_string);
    crate::db::interactions::spawn_blocking(move || {
        let conn = store.read().ok()?;
        Some(match lane.as_deref() {
            Some(name) => crate::api::sessions_legacy::FleetSignals::load_lane(&conn, name),
            None => {
                let mut signals = crate::api::sessions_legacy::FleetSignals::load(&conn);
                signals.capture_panes();
                signals
            }
        })
    })
    .await
    .ok()
    .flatten()
}

pub(crate) async fn steer_lane_at_boundary(state: &AppState, name: &str) -> bool {
    boundary_signals(state, Some(name))
        .await
        .and_then(|signals| signals.turn_boundary_status(name))
        .as_deref()
        == Some("idle")
}

/// Is this pane at a turn boundary? Composed so the GATE and the SEND PATH read
/// the same frame the same way.
///
/// They did not, for one build, and it produced a deadlock that looked like a
/// bug in neither half: `detect_claude_status` reports a bypass bar containing
/// "esc to interrupt" as IDLE (17c5a3c's inverse, still live in that function),
/// so the gate said "at a boundary", passed `allow_mid_turn = false`, and the
/// send path — which reads the bar correctly — refused with "session started
/// generating". Every tick, forever, with the overdue deadline never consulted
/// because the gate never believed the lane was busy. A view that disagrees
/// with the mechanism it describes is worse than no view (ethos rule 1).
pub(crate) fn pane_is_at_boundary(raw: &str) -> bool {
    if let Some(generating) = crate::backend::adapter::codex_pane_generation_state(raw) {
        return !generating && composer_state(raw).typed().is_none();
    }
    !pane_bar_says_generating(raw) && detect_claude_status(raw) == "idle"
}

/// The same two signals `steer_lane_at_boundary` reads, fed into
/// [`steer_decide`] together with the message's age.
/// How long a queued row may wait while the lane yields NO boundary signal at
/// all, before it is delivered anyway.
///
/// Separate from [`steer_max_age_s`] and much longer, because the two states
/// are different. The 600s deadline is about a LIVE lane being slow to reach a
/// boundary; this one is about a lane we cannot read at all, where a brief
/// signal outage must not interrupt real work. An hour is long enough that
/// every transient outage measured has resolved, and short enough that a
/// message cannot sit for a day.
pub(crate) fn steer_no_signal_max_age_s() -> f64 {
    crate::environment::process("AMUX_STEER_NO_SIGNAL_MAX_AGE_S")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(3600.0)
}

/// A lane with no readable boundary MUST still bound its queue.
///
/// Both signal-less paths below used to return `Hold` unconditionally, and
/// `Hold` has no age escape. Neither reaper covers the gap either:
/// [`steer_dead_letter_verdict`] only reaps `no-env-file` and `archived`, so a
/// lane that is RUNNING, reports idle to the dashboard, and yields no
/// `turn_boundary_status` held its queue forever with nothing able to clear it.
///
/// Measured 2026-09-10: mixpeek-oss held one row for 1368 minutes and
/// studio-plg three rows for 51, both `running=true` with `status='idle'` on
/// /api/sessions. `queue.has_live_consumer` had been red on it for 22578s and
/// the STALLED warning fired every two minutes — the condition was fully
/// observed and nothing acted on it, which is what the owner asked to change.
/// When each lane last used the no-signal escape, so it is attempted ONCE per
/// grace period instead of on every sweep.
pub(super) static NO_SIGNAL_LAST: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, f64>>,
> = std::sync::OnceLock::new();
