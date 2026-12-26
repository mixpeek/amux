use super::*;

pub(super) fn steer_no_signal(name: &str, age_s: f64, why: &'static str) -> SteerDelivery {
    if age_s < steer_no_signal_max_age_s() {
        return SteerDelivery::Hold;
    }
    // ATTEMPT ONCE PER GRACE PERIOD, NOT ONCE PER SWEEP.
    //
    // The first version of this returned OverdueMidTurn every time the sweep
    // ran. On a lane that cannot receive — mixpeek-oss, dead two days — the
    // delivery fails, the row stays queued, and the next sweep tries again:
    // measured 59 attempts in 17 minutes with 0 rows reaching
    // steering_history, each one writing a WARN. That is the fire-forever
    // nudge this codebase already has a rule against, introduced by the fix
    // for a queue that held forever. Both are the same mistake in opposite
    // directions: an action with no bound on how often it repeats.
    //
    // The row is deliberately NOT dead-lettered. We cannot read this lane, so
    // we cannot tell a dead one from an unreachable-but-live one, and
    // discarding a human's message on that guess is worse than holding it.
    // Holding is visible: `steering queue STALLED` and the
    // `queue.has_live_consumer` invariant both already carry it.
    {
        let map =
            NO_SIGNAL_LAST.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_f64();
        if let Some(last) = guard.get(name) {
            if now - last < steer_no_signal_max_age_s() {
                return SteerDelivery::Hold;
            }
        }
        guard.insert(name.to_string(), now);
    }
    // Counted, not just narrated: a sweep grepping for this verdict sees the
    // class recur without reading prose.
    tracing::warn!(
        session = %name, age_s = age_s as i64, why = %why,
        max_age_s = steer_no_signal_max_age_s() as i64,
        verdict = "deliver-no-signal",
        "steering delivered WITHOUT a boundary signal: the lane has yielded none for longer than          AMUX_STEER_NO_SIGNAL_MAX_AGE_S, and holding further cannot end on its own"
    );
    SteerDelivery::OverdueMidTurn
}

/// When a queued row starts counting as queued: the time its sender scheduled
/// it for, or when it was queued. A scheduled row is invisible to delivery,
/// overdue forcing and stall alarms until then, and afterwards it behaves like
/// a message queued at that moment: it waits for the next turn boundary.
///
/// This replaced `delay_after_idle_s` (owner, 2026-10-15: "test when I sent a
/// queued message and delay it by x hours"). That gate measured idle time from
/// `session.working`/`session.idle` events, and nothing has written either
/// since the Python server was deleted on 2026-08-09, so a delayed message to
/// any newer worker was held forever, and one to an older worker was not
/// delayed at all.
pub(crate) const STEER_DUE_AT_SQL: &str = "MAX(queued_at, COALESCE(deliver_at,0))";

/// The `deliver_at` a POST or PATCH body asks for: `deliver_at` (epoch
/// seconds) or `delay_s` from now. `delay_after_idle_s` is the old name the
/// dashboard sent and reads as `delay_s`. `Some(0.0)` clears a schedule;
/// `None` means the body did not mention one.
pub(crate) fn steer_deliver_at_from(body: &Value, now: f64) -> Option<f64> {
    if let Some(at) = body.get("deliver_at").and_then(|v| v.as_f64()) {
        return Some(if at > now { at } else { 0.0 });
    }
    let delay = body
        .get("delay_s")
        .or_else(|| body.get("delay_after_idle_s"))
        .and_then(|v| v.as_f64())?;
    Some(if delay > 0.0 { now + delay } else { 0.0 })
}

pub(super) fn format_local_time(epoch: f64) -> String {
    chrono::DateTime::from_timestamp(epoch as i64, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| format!("{epoch:.0}"))
}

pub(crate) async fn steer_delivery_for(state: &AppState, name: &str, age_s: f64) -> SteerDelivery {
    let Some(signals) = boundary_signals(state, Some(name)).await else {
        return steer_no_signal(name, age_s, "no-boundary-signals");
    };
    let Some(status) = signals.turn_boundary_status(name) else {
        return steer_no_signal(name, age_s, "no-turn-boundary-status");
    };
    let (_, explain) = signals.derive_status_explain(name, true);
    let background_working = explain["subagents_working"] == true
        || explain["provider_background_working"] == true
        || signals.provider_child_activity.contains(name);
    if background_working {
        if let Some(raw) = signals.panes.get(name) {
            warn_background_override_once(name, raw, status == "idle");
        }
    }
    // A failed foreground turn is an actual boundary even while its children
    // survive. Use the existing non-interrupting paste transport: another turn
    // starting after this read queues the input at the provider, without Escape.
    let meta = load_meta(name);
    if provider_of(&parse_env(name)) == "claude" && (background_working || meta_i64(&meta, "api_error_since") > 0) {
        let records = session_jsonl_path(name).map(|p| iter_jsonl_tail(&p, 256 * 1024)).unwrap_or_default();
        if signals.panes.get(name).is_some_and(|pane| failed_foreground_at_boundary(pane, transcript_api_error(&records).as_deref())) {
            if first_in_window("api_error_boundary", name, 600.0) {
                tracing::info!(session = name, measured = true, n_considered = 1,
                    verdict = "steer_api_error_boundary", "foreground transport failed; delivering by paste while background work survives");
            }
            return SteerDelivery::OverdueMidTurn;
        }
        let now = chrono::Local::now();
        let limit = signals.panes.get(name).and_then(|pane| observe_claude_limit_with(
            pane, meta_i64(&meta, "rate_limited_until"), now, transcript_rate_limit(&records)));
        if signals.panes.get(name).is_some_and(|pane| expired_limit_foreground_at_boundary(pane, limit.as_ref(), transcript_api_error(&records).as_deref(), now.timestamp())) {
            if first_in_window("usage_reset_boundary", name, 600.0) {
                tracing::info!(session = name, measured = true, n_considered = 1,
                    verdict = "steer_usage_reset_boundary", "foreground quota reset passed; delivering by paste while background work survives");
            }
            return SteerDelivery::OverdueMidTurn;
        }
        let hit_at = transcript_rate_limit_hit_at(&records).unwrap_or_else(|| meta_i64(&meta, "rate_limited_since"));
        if hit_at > 0 && signals.panes.get(name).is_some_and(|pane| switched_limit_foreground_at_boundary(
            pane, limit.as_ref(), transcript_api_error(&records).as_deref(), hit_at,
            observe_claude_account_change(now.timestamp())))
        {
            if first_in_window("account_switch_boundary", name, 600.0) {
                tracing::info!(session = name, measured = true, n_considered = 1,
                    verdict = "steer_account_switch_boundary", "limit was hit on the previous account; delivering by paste while background work survives");
            }
            return SteerDelivery::OverdueMidTurn;
        }
    }
    let held = steer_decide_with_background(
        Some(&status),
        None,
        age_s,
        steer_max_age_s(),
        background_working,
    );
    let turn_ended = lane_report(state, name).is_some_and(|r| r.applies && r.state == "idle");
    steer_background_ceiling(
        name,
        held,
        age_s,
        background_working,
        turn_ended,
        &provider_of(&parse_env(name)),
        steer_background_max_age_s(),
    )
}

/// How long the background-work hard hold may keep a message from a Claude
/// lane. `AMUX_STEER_BACKGROUND_MAX_AGE_S`, default 10 minutes (the same as
/// `steer_max_age_s`); 0 means never release (the pre-2026-10-01 behaviour).
///
/// Was 30 minutes until 2026-10-04. An orchestrator runs background subagents
/// almost continuously, so it rarely reaches a boundary and nearly everything
/// queued for it waited out the ceiling: mixpeek-override logged 81 stalls in
/// 24h, 68 of them this hold, averaging 15 minutes and peaking at 26, with
/// task callbacks and its own orchestration tick among them. The release is a
/// paste Claude Code queues to the end of the turn, so a shorter ceiling costs
/// no interruption.
pub(crate) fn steer_background_max_age_s() -> f64 {
    env_secs_i64("AMUX_STEER_BACKGROUND_MAX_AGE_S", 600) as f64
}

/// The ceiling on the background-work hard hold (AH-279, 2026-10-01).
///
/// The hold was added for Codex (ATE-45), where input during a live
/// background terminal interrupted the parent turn and killed a test run. It
/// had no end: a Claude lane with a forgotten background shell, or one running
/// a long push hook, never reached a boundary, so nothing queued for it was
/// ever delivered. Measured: amux-helper held the owner's SCHED-543 "Send
/// now" presses and an hourly run for 94 minutes, gs12-model for 48 and
/// gs12-obs for 17, with the only signal a WARN in the server log.
///
/// Claude Code takes a mid-turn paste into its own queue and folds it in at
/// the turn's end without interrupting it (AMUX-2909), so for a Claude lane
/// the hold is released at the ceiling. Other providers keep the hard hold.
///
/// A Claude lane whose own hook says its turn ENDED (`idle`) is at a boundary
/// whatever runs behind it: a background shell or agent keeps going while a
/// new message starts a turn. Delivered at once (2026-10-01): lanes wait for
/// `amux land` in a background shell, often an hour, and nine messages in one
/// hour sat 30 minutes each behind that wait, orchestrator assignments among
/// them. Logged as verdict=steer_background_turn_ended.
/// True once per (key, lane) per `every_s`: the dedupe the ceiling's log
/// lines share. 2026-10-06: steer_background_hold_released logged 434 times
/// in an hour for gs12-mvs, every pass re-releasing the same rows.
pub(super) fn first_in_window(key: &str, name: &str, every_s: f64) -> bool {
    static LAST: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, f64>>> =
        std::sync::OnceLock::new();
    let map = LAST.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut seen = map.lock().unwrap_or_else(|e| e.into_inner());
    let now = now_f64();
    let k = format!("{key}:{name}");
    if seen.get(&k).is_none_or(|t| now - t >= every_s) {
        seen.insert(k, now);
        true
    } else {
        false
    }
}

pub(crate) fn steer_background_ceiling(
    name: &str,
    held: SteerDelivery,
    age_s: f64,
    background_working: bool,
    turn_ended: bool,
    provider: &str,
    ceiling_s: f64,
) -> SteerDelivery {
    if held != SteerDelivery::Hold || !background_working || provider != "claude" {
        return held;
    }
    if turn_ended {
        // By PASTE (OverdueMidTurn), not AtBoundary. Measured 2026-10-01: an
        // AtBoundary decision for gs12-retrievers was refused by the send path
        // every tick while its background agents kept it generating, 339 times
        // in an hour, and the early return also skipped the ceiling below. A
        // paste is queued by Claude Code whatever the pane is doing.
        if first_in_window("turn_ended", name, 600.0) {
            tracing::info!(
                session = %name, age_s = age_s as i64, measured = true, n_considered = 1,
                verdict = "steer_background_turn_ended",
                "Claude lane's turn has ended with background work still running; delivering by paste"
            );
        }
        return SteerDelivery::OverdueMidTurn;
    }
    if ceiling_s <= 0.0 || age_s < ceiling_s {
        return held;
    }
    if first_in_window("hold_released", name, 600.0) {
        tracing::warn!(
            session = %name, age_s = age_s as i64, ceiling_s = ceiling_s as i64,
            measured = true, n_considered = 1,
            verdict = "steer_background_hold_released",
            "steering held past AMUX_STEER_BACKGROUND_MAX_AGE_S behind live background work; \
             delivering by paste, which Claude Code queues to the end of the turn"
        );
    }
    SteerDelivery::OverdueMidTurn
}

/// One pass: deliver queued steering to every lane that is at a turn boundary.
/// Returns how many messages were delivered (the count is the test's handle —
/// a loop whose only evidence is "no rows left" cannot distinguish delivered
/// from dropped).
/// Pull the board card id out of an auto-pickup "work it now" prompt, if this
/// text IS one. Anything else returns None, so a non-pickup message is never
/// voided.
///
/// KEYED ON THE PRODUCER'S OWN CONST, not on a copy of its wording. It used to
/// hold its own literal ("Claimed board card <ID> from your queue") with a
/// comment on both sides saying to change them together; 03ed2b6c reworded the
/// prompt and this stayed behind, and the AMUX-3052 guard was dark for 17 hours
/// with every one of its tests green (they fed the retired wording too).
///
/// The TAIL is gone as well: it only existed to find where the id ended, and it
/// was a second literal that could drift on its own. A card id has no spaces, so
/// the first token after the anchor IS the id — provided it looks like one. The
/// shape check is what lets the caller tell "not a pickup" from "a pickup whose
/// id I could not read", which is the state that used to be silent.
pub(crate) fn pickup_card_id(text: &str) -> Option<String> {
    let start = text.find(crate::runtime_jobs::board_drive::PICKUP_ANCHOR)?
        + crate::runtime_jobs::board_drive::PICKUP_ANCHOR.len();
    let tok = text.get(start..)?.split_whitespace().next()?;
    // A board id is `<PREFIX>-<n>`: uppercase/digit prefix, a hyphen, digits.
    // Rejecting anything else is deliberate — a void is a DROPPED message, so a
    // parse that is merely plausible must not authorise one.
    let (prefix, num) = tok.split_once('-')?;
    let shaped = !prefix.is_empty()
        && prefix
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit());
    shaped.then(|| tok.to_string())
}

/// Does this text CLAIM to be an auto-pickup? Separate from `pickup_card_id` on
/// purpose: together they distinguish "not a pickup, deliver it" from "a pickup
/// the guard could not read", and only the second is a defect worth a WARN.
///
/// This is the two-fixes half. The failure being fixed here was invisible
/// precisely because a dark guard and a fleet with no stale pickups produce the
/// same observation — zero voids. With this, the next drift announces itself in
/// the log the first time a pickup is delivered.
pub(super) fn looks_like_pickup(text: &str) -> bool {
    text.contains(crate::runtime_jobs::board_drive::PICKUP_ANCHOR)
}

/// The `guard` label every board-drive steering row carries, and the ONLY thing
/// that routes a queued row into the AMUX-3052 stale-pickup check.
///
/// SAME DEFECT AS AF-268, ONE LAYER UP, caught before it fired. The string had
/// five copies in this seam: two enqueue sites (`board_drive::deliver`,
/// `deliver_about`), the reactive dispatch in `api/board.rs`, and two readers
/// here. Rename any producer's copy and `pickup_stale_void` returns None on the
/// first line, before the parser is ever consulted — so the parse-failure WARN
/// that catches template drift cannot fire, because the row never reaches it.
///
/// That is the residual `amux` named on AF-268 and proposed covering with a
/// last-evaluated timestamp. A shared const is the cheaper half of it: this
/// drift becomes impossible rather than observable. The other half, "delivery
/// stops routing through pickup_stale_void at all", is already covered by
/// `a_stale_auto_pickup_is_voided_at_the_delivery_boundary`, which drives the
/// real `steer_deliver_tick` and would fail if the call were removed.
pub(crate) const BOARD_DRIVE_GUARD: &str = "board-drive";

/// AMUX-3052 void decision, extracted from `steer_deliver_tick` so BOTH legs are
/// unit-testable in isolation (a drop-guard that silently drops everything passes
/// a drop-only suite — gtm-engine's negative control). Given a queued message's
/// guard, its text, and the card's LIVE status at delivery time (None = the row
/// is gone), return Some(card) to VOID the pickup or None to DELIVER it.
///
/// Keyed ONLY on the live status, and queue duration is deliberately not a
/// parameter, so no later edit can re-key the guard on "it waited a long time" —
/// the exact wrong fix gtm-engine's two legs rule out: GE-626 (done 229ms after
/// the claim, delivered 18.7s later) must DROP, and MS-1188 (still `doing` at
/// delivery after a 578s wait, closed only afterward) must DELIVER.
/// AF-135 second instance (2026-08-22): keyed on OWNERSHIP as well as status.
/// A pickup for AF-132 was composed while the card was the recipient's, then a
/// peer reassigned + claimed it; at delivery the card WAS 'doing' — under the
/// other session — so the status-only check delivered "work it now" for a card
/// the recipient was not allowed to touch, aimed at a file the owner had 174
/// uncommitted lines in (AMUX-1315's exact hazard, reachable by following an
/// amux instruction literally). `card_session: None` (couldn't read, or the
/// column was empty) DELIVERS — matching the read-failure posture above: a
/// valid pickup delivered beats one dropped on a transient gap.
pub(super) fn pickup_stale_void(
    guard: &str,
    text: &str,
    card_status: Option<&str>,
    card_session: Option<&str>,
    recipient: &str,
) -> Option<String> {
    if !guard.starts_with(BOARD_DRIVE_GUARD) {
        return None; // not a board-drive delivery — never void a user/inter-session message
    }
    let card = pickup_card_id(text)?; // not a single-card pickup (e.g. a nudge) — deliver
    if card_status != Some("doing") {
        return Some(card); // moved off 'doing' (closed/bounced) or gone — void
    }
    match card_session {
        Some(owner) if owner != recipient => Some(card), // a peer took it — void
        _ => None, // still the recipient's actionable claimed card — deliver
    }
}

/// Stamp the `cmd_history` row for a queued message that has just been
/// delivered, and say how many rows it touched (AMUX-5007).
///
/// EXTRACTED so the test drives the shipped statement rather than a copy of it.
/// A test carrying its own SQL passes while the real one drifts, which is the
/// shape this file keeps re-learning about.
///
/// Matched on (session, text) because the queue id is minted independently of
/// the history row and the two share no key. Oldest unstamped match wins, so
/// two identical sends stamp in the order they were made. The text is the RAW
/// text: only `steering_history` stores the redacted form.
///
/// Returns the row count. 0 means the join missed, which the caller reports —
/// the previous behaviour was indistinguishable from a successful stamp, and
/// that is how 930 rows accumulated over 16 days.
/// Mark the schedule run parked on steering row `queue_id` as delivered
/// (0102). Returns how many rows moved; 0 is the common case (most steering
/// is not from a schedule) and an error (no `schedule_runs`, or a DB from
/// before 0102) also reads 0, since the delivery itself already happened.
pub(crate) fn mark_schedule_run_delivered(
    conn: &rusqlite::Connection,
    queue_id: &str,
    outcome: &str,
) -> usize {
    conn.execute(
        "UPDATE schedule_runs SET status='delivered', submission='unverified', \
         note=COALESCE(note,'') || ' · delivered ' || ?2 \
         WHERE queue_id=?1 AND status='queued'",
        rusqlite::params![
            queue_id,
            format!("{} ({})", chrono::Utc::now().format("%H:%M:%SZ"), outcome)
        ],
    )
    .unwrap_or(0)
}

/// Appended to a worker's shell startup: add the macOS system directories when
/// PATH lacks them. The server inherits PATH from its launchd plist, which has
/// no /usr/sbin or /sbin, and every worker shell inherited that, so a bare
/// `sysctl` failed in a lane and Mixpeek's host gate read "go" on a host at
/// load 26 (gs12-compute, 2026-10-04).
pub(crate) const WORKER_SYSTEM_PATH_RC: &str = "for __d in /usr/sbin /sbin; do case \":$PATH:\" in *\":$__d:\"*) ;; *) PATH=\"$PATH:$__d\" ;; esac; done; unset __d; export PATH; ";

pub(crate) fn stamp_queued_delivery(
    conn: &rusqlite::Connection,
    session: &str,
    text: &str,
    at_ms: i64,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE cmd_history SET delivered_at=?1 \
         WHERE id = (SELECT id FROM cmd_history \
                     WHERE session=?2 AND text=?3 \
                       AND delivery IN ('queued','board') AND delivered_at IS NULL \
                     ORDER BY ts LIMIT 1)",
        // The row holds the redacted form; the queue holds the raw text.
        rusqlite::params![at_ms, session, redact_secrets(text)],
    )
}

/// The Messages row of a schedule that waited in the queue. The scheduler records only
/// what it delivers itself, so a run that found the worker busy reached it and never
/// showed in Messages. Written on delivery: a queued run can still be replaced or dropped.
pub(crate) fn record_queued_schedule(
    conn: &rusqlite::Connection,
    queue_id: &str,
    guard: &str,
    session: &str,
    text: &str,
    queued_at_ms: i64,
    at_ms: i64,
) -> rusqlite::Result<bool> {
    use rusqlite::OptionalExtension;
    if !is_schedule_guard(guard) {
        return Ok(false);
    }
    let wake = guard.ends_with(WAKE_GUARD_SUFFIX);
    let sid = guard.trim_start_matches("sched:").trim_end_matches(WAKE_GUARD_SUFFIX);
    let title: String = conn
        .query_row("SELECT title FROM schedules WHERE id=?1", [sid], |r| r.get(0))
        .optional()?
        .unwrap_or_default();
    let source: Option<String> = conn
        .query_row("SELECT source FROM schedule_runs WHERE queue_id=?1 ORDER BY id DESC LIMIT 1", [queue_id], |r| r.get(0))
        .optional()?
        .flatten();
    let source = if wake { "wake" } else { source.as_deref().unwrap_or("cron-rs") };
    let origin: String =
        crate::runtime_jobs::scheduler::schedule_message_origin(&title, sid, source).chars().take(80).collect();
    conn.execute(
        "INSERT INTO cmd_history (text, type, session, ts, origin, delivery, queued_at, delivered_at) \
         VALUES (?1, 'schedule', ?2, ?3, ?4, 'queued', ?5, ?3)",
        rusqlite::params![redact_secrets(text), session, at_ms, origin, queued_at_ms],
    )?;
    crate::api::attribution::message_source(conn, conn.last_insert_rowid(), "schedule", sid);
    Ok(true)
}

/// Why a queued automatic `continue` no longer means anything, or `None` while
/// it still does (#567).
///
/// An `auto-resume:` row is amux's own nudge to a worker that stopped on a
/// limit. Once the worker has started another turn (its UserPromptSubmit hook
/// landed after the row was queued), or a newer automatic resume is queued for
/// the same worker, typing this one would only buy a paid turn about a limit
/// that ended long ago. A peer's message is never judged by this: only rows
/// amux itself produced are retired.
pub(crate) fn auto_resume_supersession(
    conn: &rusqlite::Connection,
    id: &str,
    session: &str,
    queued_at: f64,
) -> rusqlite::Result<Option<&'static str>> {
    if !id.starts_with("auto-resume:") {
        return Ok(None);
    }
    let turned: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_events WHERE session=?1 \
         AND type='session.native_status' AND ts>?2 \
         AND json_extract(data,'$.event')='UserPromptSubmit')",
        rusqlite::params![session, queued_at],
        |r| r.get(0),
    )?;
    if turned {
        return Ok(Some("worker-turned"));
    }
    let newer: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM steering_queue WHERE session=?1 AND id<>?2 \
         AND id GLOB 'auto-resume:*' AND (queued_at>?3 OR (queued_at=?3 AND id>?2)))",
        rusqlite::params![session, id, queued_at],
        |r| r.get(0),
    )?;
    Ok(newer.then_some("newer-resume"))
}

/// Move a superseded automatic `continue` from the queue to history with
/// outcome `superseded:<why>`, in one write, and only while no delivery has
/// claimed it. Returns the reason when the row was retired.
pub(crate) fn retire_superseded_auto_resume(
    conn: &rusqlite::Connection,
    id: &str,
    session: &str,
    queued_at: f64,
    now: f64,
) -> rusqlite::Result<Option<&'static str>> {
    ensure_fleet_tables(conn)?;
    let Some(why) = auto_resume_supersession(conn, id, session, queued_at)? else {
        return Ok(None);
    };
    let moved = conn.execute(
        "INSERT OR IGNORE INTO steering_history(id,session,text,queued_at,delivered_at,outcome,guard,sender) \
         SELECT id,session,text,queued_at,?1,?2,guard,sender FROM steering_queue \
         WHERE id=?3 AND session=?4 AND delivering_since IS NULL",
        rusqlite::params![now, format!("superseded:{why}"), id, session],
    )?;
    if moved == 0 {
        return Ok(None);
    }
    conn.execute("DELETE FROM steering_queue WHERE id=?1", [id])?;
    Ok(Some(why))
}

/// The age stamp a long-parked message carries when it finally delivers, or
/// `None` when it is fresh enough to stand on its own (AMUX-5013).
///
/// Split out of `steer_deliver_tick` so the DECISION is testable: the tick
/// itself needs a live store and a tmux pane, so inline this rule could only be
/// exercised by reading it.
///
/// The threshold is the invariant's own (`queue_parked_max_s`), deliberately:
/// `queue.parked_behind_hold` already calls that age a breach, so a message
/// that crosses it arrives saying so rather than two instruments disagreeing
/// about when "too old" starts.
pub(super) fn stale_delivery_stamp(
    text: &str,
    age_s: f64,
    parked_max_s: f64,
    isolated: bool,
) -> Option<String> {
    // Isolated messages are owner bytes, with no harness prose added.
    if isolated {
        return None;
    }
    // `partial_cmp`, not `!(a > b)`: clippy's `neg_cmp_op_on_partial_ord`
    // refused the negated form and it was right to. Spelling the comparison out
    // makes the NaN case a decision rather than a side effect — an unmeasured
    // age must not manufacture a staleness claim, so it falls through to None
    // exactly like a fresh message.
    match age_s.partial_cmp(&parked_max_s) {
        Some(std::cmp::Ordering::Greater) => {}
        _ => return None,
    }
    Some(format!(
        "[amux: this message was queued {:.1}h ago and held until now. Check whether it \
         is still current before acting on it]\n{text}",
        age_s / 3600.0
    ))
}

pub(super) async fn capture_delivered_steering(
    state: &AppState,
    session: String,
    text: String,
    guard: String,
    sender: String,
    id: String,
) {
    if session_is_isolated(&session) {
        tracing::info!(
            session,
            id,
            measured = true,
            n_considered = 1,
            verdict = "isolated_steering_passthrough",
            "delivered owner queue input without board intake"
        );
        return;
    }
    // NO SILENT WORK on the QUEUED path (AMUX-3148). The DIRECT send path mints
    // a ledger card for a human prompt (cmd_hist_record_full, AMUX-3071), but
    // this steering-queue deliverer never did — so a prompt to a BUSY lane
    // (which is MOST prompts to an active agent) was delivered and left no
    // board trace. amux's own session went from 89 capture cards to zero the
    // week after the cutover for exactly this reason ("none of these have board
    // items wtf"): its prompts queue while it is mid-turn and drain through
    // HERE, past the one place that cards. Mirror the direct path's predicate:
    //   guard == ""    — not a board-drive nudge / auto-pickup / self-describe
    //   sender is deliberately NOT a gate: a substantive peer request is
    //                    recipient work and must be managed by this board too.
    //   title Some     — a real task, not control text / [no-board] / a keypress
    // Separate write so a capture failure can never roll back the delivery, and
    // IDEMPOTENT: skip if this exact prompt was already carded (the enqueue path
    // may have minted at record time), so a queued message is never double-carded.
    if guard.is_empty()
        && (sender.trim().is_empty()
            || crate::db::board_store::board_delegation_allowed(Some(&session)))
        && amux_core::board::title_from_prompt(&text).is_some()
        && !amux_core::board::is_informational_query(&text)
    {
        let (sess3, text3) = (session.clone(), text.clone());
        // cmd_history holds the redacted form (cmd_hist_record_with_id), so a
        // lookup by text must use it too, or a prompt carrying a credential
        // never finds its own row.
        let stored3 = redact_secrets(&text);
        let now_ms = (now_f64() * 1000.0) as i64;
        let associated: std::sync::Arc<std::sync::Mutex<Option<CaptureAssociation>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let associated_w = associated.clone();
        let peer_requester = sender.clone();
        // A non-empty `sender` means a peer worker sent this (a human/schedule
        // steer has none); the mint gate holds peer messages to a higher bar
        // (AMUX-4498).
        let from_peer = !sender.trim().is_empty();
        let _intake_guard = super::super::board_intake::lock(&sess3, "agent").await;
        let intake = super::super::board_intake::plan(
            &state.store,
            &sess3,
            "agent",
            &amux_core::board::title_from_prompt(&text3).unwrap_or_default(),
            &text3,
        )
        .await;
        let res = state
            .store
            .write_async(move |conn| {
                // Already carded (enqueue-time direct mint)? Never double-card.
                let retry_cutoff_ms = now_ms
                    - crate::environment::process("AMUX_CAPTURE_DEDUP_WINDOW_S")
                        .and_then(|v| v.parse::<i64>().ok())
                        .unwrap_or(45)
                        * 1000;
                let already: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM cmd_history \
                         WHERE session = ?1 AND text = ?2 AND card_id IS NOT NULL AND ts>?3",
                        rusqlite::params![sess3, stored3, retry_cutoff_ms],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                if already > 0 {
                    return Ok(crate::db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    });
                }
                match associate_capture_card(conn, &sess3, &text3, now_ms, &intake, from_peer)? {
                    Some(mut association) => {
                        if !peer_requester.trim().is_empty() {
                            arm_peer_callback(conn, &mut association.row, &peer_requester)?;
                        }
                        // Link the most recent uncarded cmd_history row for this
                        // prompt, if the enqueue recorded one without carding it.
                        conn.execute(
                            "UPDATE cmd_history SET card_id = ?1, capture_pending=0 WHERE id = \
                             (SELECT id FROM cmd_history WHERE session = ?2 AND text = ?3 \
                              AND card_id IS NULL ORDER BY id DESC LIMIT 1)",
                            rusqlite::params![association.row.id, sess3, stored3],
                        )?;
                        let events = vec![crate::db::PendingEvent {
                            entity_type: amux_core::revision::EntityType::Task,
                            entity_id: association.row.id.clone(),
                            mutation: if association.created {
                                amux_core::revision::MutationKind::Created
                            } else {
                                amux_core::revision::MutationKind::Updated
                            },
                            payload: Some(association.row.snapshot()),
                        }];
                        *associated_w.lock().unwrap() = Some(association);
                        Ok(crate::db::WriteOutcome {
                            applied: true,
                            events,
                        })
                    }
                    None => Ok(crate::db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    }),
                }
            })
            .await;
        match res {
            // Positive + failure log signals (two-fixes rule): the queued path now
            // announces its captures the same way the direct path does, so a
            // future silent stop is a queryable absence, not an invisible one.
            Ok(_) => {
                let association = associated.lock().ok().and_then(|mut value| value.take());
                if let Some(association) = association {
                    let created = association.created;
                    let cid = association.row.id;
                    let status = association.row.status;
                    if created {
                        tracing::info!(session = %session, id = %id, card_id = %cid,
                            "ledger: auto-captured board card from STEERING-delivered prompt (AMUX-3148)");
                    } else {
                        tracing::info!(session = %session, id = %id, card_id = %cid, %status,
                            measured = true, n_considered = 1,
                            verdict = "substantive_prompt_linked_existing_card",
                            "ledger: linked STEERING-delivered prompt to its unique live owned card");
                    }
                    let (event, reason, verdict) = match (created, status.as_str()) {
                        (true, "doing") => (
                            "task.claimed",
                            "steering-delivered-owner-prompt",
                            "capture-claimed",
                        ),
                        (true, _) => (
                            "task.captured",
                            "steering-delivered-owner-prompt-pending-active-claim",
                            "capture-pending-active-claim",
                        ),
                        (false, "doing") => (
                            "task.claimed",
                            "steering-delivered-owner-prompt-existing-card",
                            "linked-doing-card",
                        ),
                        (false, _) => (
                            "task.attribution_pending",
                            "steering-delivered-owner-prompt-existing-non-doing-card",
                            "existing-card-must-be-claimed",
                        ),
                    };
                    emit_event(
                        state,
                        &session,
                        event,
                        Some(json!({
                            "issue": cid,
                            "status": status,
                            "reason": reason,
                            "measured": true,
                            "n_considered": 1,
                            "verdict": verdict,
                        })),
                        Some(format!("prompt-card:{id}")),
                        "prompt-capture",
                    )
                    .await;
                }
            }
            Err(e) => tracing::warn!(session = %session, error = %e,
                "ledger auto-capture FAILED on steering delivery; prompt delivered without a board card"),
        }
    }
    if guard.is_empty()
        && (amux_core::board::title_from_prompt(&text).is_none()
            || amux_core::board::is_informational_query(&text))
    {
        let reason = if amux_core::board::is_informational_query(&text) {
            "informational-query"
        } else {
            "control-prompt"
        };
        emit_event(
            state,
            &session,
            "task.cardless",
            Some(json!({"reason": reason})),
            None,
            "prompt-capture",
        )
        .await;
        tracing::info!(
            target: "amux::sessions",
            session = %session,
            reason,
            measured = true,
            n_considered = 1,
            verdict = "cardless-allowed",
            "runtime/board truth: steering-delivered owner prompt is explicitly cardless"
        );
    }
}

pub async fn steer_deliver_tick(state: &AppState) -> usize {
    // Only lanes that actually HAVE a queue: costs nothing on an empty fleet,
    // and keeps the pane captures below proportional to real work.
    // (steer id, card, why) for rows whose premise expired — filled inside the
    // read scope, acted on outside it (the delete is a write).
    let expired: Vec<(String, String, String)>;
    let queued: Vec<(String, String, String, f64, String, String, f64)> = {
        let Ok(conn) = state.store.read() else {
            return 0;
        };
        // A scheduled row is not in the queue's life until it is due.
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, session, text, queued_at, COALESCE(guard,''), COALESCE(sender,''), \
                    COALESCE(precond_card,''), COALESCE(precond_rev,-1), \
                    COALESCE(deliver_at,0) \
             FROM steering_queue WHERE delivering_since IS NULL AND COALESCE(deliver_at,0) <= ?1 \
             ORDER BY queued_at ASC",
        ) else {
            return 0;
        };
        type QueuedRow = (String, String, String, f64, String, String, String, i64, f64);
        let rows: Vec<QueuedRow> = stmt
            .query_map([now_f64()], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            })
            .map(|it| it.flatten().collect::<Vec<_>>())
            .unwrap_or_default();
        // DROP A ROW WHOSE PREMISE HAS EXPIRED (AMUX-3659).
        //
        // The text of a board nudge asserts a card's CURRENT state, and it was
        // computed at enqueue. Measured over 24h: 649 deliveries, mean lag
        // 166s, 32% over a minute, max an hour. If the card moved in between,
        // the message is about a state that no longer exists — and a false
        // premise on arrival is indistinguishable from a broken trigger, which
        // is what cost mvs-research an investigation on MR-2.
        //
        // Only rows that OPTED IN carry a precondition; everything else is
        // untouched by this and delivers exactly as before.
        let mut stale: Vec<(String, String, String)> = Vec::new();
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|(id, _s, _t, _q, _g, _sd, card, rev, _deliver_at)| {
                if card.is_empty() || *rev < 0 {
                    return true;
                }
                let cur: Option<i64> = conn
                    .query_row(
                        "SELECT rev FROM issues WHERE id=?1",
                        rusqlite::params![card],
                        |r| r.get(0),
                    )
                    .ok();
                match cur {
                    // Card gone: the premise cannot hold, and nothing will
                    // re-fire for a card that no longer exists.
                    None => {
                        stale.push((id.clone(), card.clone(), "card no longer exists".into()));
                        false
                    }
                    Some(now_rev) if now_rev != *rev => {
                        stale.push((
                            id.clone(),
                            card.clone(),
                            format!("card moved rev {rev} -> {now_rev} since this was computed"),
                        ));
                        false
                    }
                    Some(_) => true,
                }
            })
            .collect();
        expired = stale;
        rows.into_iter()
            .map(|(a, b, c, d, e, f, _, _, deliver_at)| (a, b, c, d, e, f, deliver_at))
            .collect::<Vec<_>>()
    };
    // NEVER SILENT, and OUTSIDE the read guard — the delete is a write and the
    // read connection must be dropped first. A nudge that was dropped and one
    // that was never queued look identical from the outside, and that ambiguity
    // is precisely why this defect took a cross-session investigation to pin
    // down. Say which rows went and why, in the log the fleet already reads.
    for (id, card, why) in &expired {
        tracing::info!(
            steer_id = %id, card = %card, reason = %why,
            "steering: dropped a queued nudge whose premise expired before delivery \
             (AMUX-3659) — the trigger will re-fire if the condition still holds"
        );
    }
    if !expired.is_empty() {
        let ids: Vec<String> = expired.iter().map(|(i, _, _)| i.clone()).collect();
        let _ = state
            .store
            .write_async(move |c| {
                for id in &ids {
                    c.execute(
                        "DELETE FROM steering_queue WHERE id=?1",
                        rusqlite::params![id],
                    )?;
                }
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await;
    }
    if queued.is_empty() {
        return 0;
    }
    // ONE DELIVERY per lane per tick, oldest first. Delivering a whole backlog
    // into a single turn boundary would concatenate 9 unrelated instructions
    // into one prompt; the next tick takes the next one once the lane is idle
    // again, which is what "delivers at the turn boundary" has to mean to be
    // worth anything.
    //
    // ONE DELIVERY, NOT ONE ATTEMPT. This used to `continue` to the next LANE
    // as soon as a row refused, so a single undeliverable row froze its lane's
    // entire queue — amux-rust, 2026-08-09: its oldest row refused on every
    // tick for 229 minutes and the nine messages behind it never got a turn.
    // A queue where one bad row stops all the others is not a queue. So a
    // refusal now moves to that lane's NEXT row within the same tick, and the
    // stuck row is retried (it stays queued, ordering preserved for everything
    // that CAN go) rather than blocking.
    let mut delivered_lanes: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Per-lane block reason, evaluated once per tick and CACHED AS A VALUE —
    // not a checked-set. Every row of a blocked lane must reach the
    // dead-letter decision below, not just the first (AMUX-3110): with the old
    // set + short-circuit, a 10-day backlog on a dead lane would drain one row
    // per tick at best and in practice never, because the skip re-ran first.
    let mut lane_blocks: std::collections::HashMap<String, Option<&'static str>> =
        std::collections::HashMap::new();
    let mut delivered = 0usize;
    for (id, session, text, queued_at, guard, sender, deliver_at) in queued {
        // Ages count from when the row became due (STEER_DUE_AT_SQL); history
        // keeps the real queued_at.
        let due_at = queued_at.max(deliver_at);
        // A newly configured receive boundary also fences older queued input.
        // Preserve the report and refusal; do not deliver or silently erase it.
        if let Some(refusal) = queued_peer_input_refusal(&sender, &session) {
            let code = refusal.code;
            let (qid, target, source) = (id.clone(), session.clone(), sender.clone());
            let refusal = state.store.write_async(move |c| {
                let moved = c.execute("INSERT OR IGNORE INTO steering_history(id,session,text,queued_at,delivered_at,outcome,guard,sender) SELECT id,session,text,queued_at,?1,?5,guard,sender FROM steering_queue WHERE id=?2 AND session=?3 AND sender=?4 AND delivering_since IS NULL", rusqlite::params![now_f64(),qid,target,source,format!("refused:{code}")])?;
                if moved > 0 {
                    c.execute("DELETE FROM steering_queue WHERE id=?1", [&qid])?;
                    c.execute("UPDATE cmd_history SET delivery='refused',submit_verdict=?2 WHERE queue_id=?1 AND delivered_at IS NULL", rusqlite::params![qid,code])?;
                }
                Ok(crate::db::WriteOutcome { applied: moved > 0, events: vec![] })
            }).await;
            if let Err(error) = refusal {
                tracing::warn!(session, queue_id = %id, %error, measured = true, n_considered = 1,
                    verdict = "peer_receive_refusal_persist_failed", "retain refused input for another audit attempt");
            }
            continue;
        }

        if id.starts_with("board-drive-resume:") {
            let current = state
                .store
                .read()
                .ok()
                .map(|conn| resume_id_is_current(&conn, &session, &id));
            if current != Some(true) {
                if current == Some(false) {
                    let stale_id = id.clone();
                    let _ = state
                        .store
                        .write_async(move |conn| {
                            conn.execute("DELETE FROM steering_queue WHERE id=?1", [&stale_id])?;
                            Ok(crate::db::WriteOutcome {
                                applied: true,
                                events: vec![],
                            })
                        })
                        .await;
                    tracing::warn!(session, delivery_id = id, verdict = "swap_resume_superseded",
                        "queued recovery refused at delivery: worker generation or active card changed");
                }
                continue;
            }
        }
        // RETIRE A MEANINGLESS AUTOMATIC CONTINUE (#567). Before this, three
        // `continue` rows staged for 12-14 account changes were still queued a
        // week later, refused on every pass, and each refusal logged
        // `steering_delivered_stale`. Checked before the one-per-lane gate so
        // every superseded row on a lane goes in the same pass.
        if id.starts_with("auto-resume:") {
            let (rid, rsess) = (id.clone(), session.clone());
            let retired = state
                .store
                .write_async(move |conn| {
                    let why = retire_superseded_auto_resume(conn, &rid, &rsess, queued_at, now_f64())?;
                    Ok(crate::db::WriteOutcome { applied: why.is_some(), events: vec![] })
                })
                .await;
            if retired.is_ok_and(|out| out.applied) {
                tracing::info!(session = %session, delivery_id = %id,
                    age_h = (now_f64() - queued_at) / 3600.0, measured = true, n_considered = 1,
                    verdict = "auto_resume_retired",
                    "retired a queued automatic continue: the worker took a turn since, or a newer one is queued; nothing was typed");
                continue;
            }
        }
        if delivered_lanes.contains(&session) {
            continue; // this lane already got its one delivery this tick
        }
        // VOID A STALE AUTO-PICKUP (AMUX-3052) before any per-lane gating, so a
        // pickup for a card that was closed after the claim is dropped even if
        // the lane is momentarily unreachable. The claim is an atomic CAS on
        // status='todo' (claim_card), so the card is 'doing' at claim time; the
        // "work it now" prompt then waits in this queue until the lane's next
        // turn, and if the OWNER closes the card in that gap the lane is told to
        // redo finished work. gtm-engine measured ~6% of pickup deliveries onto
        // an already-closed card across 9 lanes; GE-626 was closed 229ms after
        // the claim and delivered 18.7s later — so any queue wait is enough, and
        // the fix belongs HERE at the delivery boundary, not in latency tuning.
        // The re-check reads the LIVE issues.status row — NOT session_events
        // (records the claim but not the close on this path) and NOT
        // issues.updated (stale at the claim second), per gtm-engine's forensics.
        if guard.starts_with(BOARD_DRIVE_GUARD) {
            if let Some(card_id) = pickup_card_id(&text) {
                // Ok(Some(status)) found · Ok(None) deleted · Err → read failed,
                // so DO NOT void — delivering a valid pickup beats dropping one on
                // a transient read error.
                let live: Option<Option<(String, String)>> = match state.store.read() {
                    Ok(conn) => match conn.query_row(
                        "SELECT status, COALESCE(session,'') FROM issues WHERE id=?1 AND deleted IS NULL",
                        rusqlite::params![card_id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    ) {
                        Ok(s) => Some(Some(s)),
                        Err(rusqlite::Error::QueryReturnedNoRows) => Some(None),
                        Err(_) => None,
                    },
                    Err(_) => None,
                };
                if let Some(row) = live {
                    let status = row.as_ref().map(|(st, _)| st.clone());
                    let owner = row
                        .as_ref()
                        .map(|(_, ow)| ow.clone())
                        .filter(|o| !o.is_empty());
                    // The read succeeded (Some); route the void/deliver decision
                    // through the unit-tested authority so the two never drift.
                    if pickup_stale_void(
                        &guard,
                        &text,
                        status.as_deref(),
                        owner.as_deref(),
                        &session,
                    )
                    .is_some()
                    {
                        let now = now_f64();
                        let delay_s = now - due_at;
                        let became = status.unwrap_or_else(|| "gone".into());
                        // Two-fixes log signal: `became` + `delay_s` ARE the
                        // decision->delivery delta gtm-engine asked for, and the
                        // message.voided event makes the fleet-wide rate queryable
                        // (GET /api/logs or the events store) without a grep.
                        tracing::warn!(
                            session = %session, id = %id, card = %card_id,
                            became = %became, delay_s,
                            "voided a stale auto-pickup — card left 'doing' before delivery \
                             (AMUX-3052); dispatching 'work it now' would redo finished work"
                        );
                        let hist_text = format!(
                            "[VOIDED: card {card_id} left 'doing' -> {became}] {}",
                            redact_secrets(&text)
                        );
                        let (id2, sess2) = (id.clone(), session.clone());
                        let _ = state
                            .store
                            .write_async(move |conn| {
                                ensure_fleet_tables(conn)?;
                                let (src_guard, src_sender) = steer_row_source(conn, &id2);
                conn.execute("DELETE FROM steering_queue WHERE id=?", [&id2])?;
                                // OUTCOME IS NOT OPTIONAL ON A VOID PATH (AMUX-3919).
                                // This row is a message that was deliberately NOT
                                // delivered, and it used to write no outcome at all —
                                // so the one row where the column carries the most
                                // information was the row that left it NULL, reading
                                // identically to a delivered message whose outcome
                                // simply went unrecorded. Every NULL written by the
                                // live code path on 2026-08-30 was one of these.
                                conn.execute(
                                    "INSERT OR REPLACE INTO steering_history(id, session, text, queued_at, delivered_at, outcome, guard, sender) \
                                     VALUES(?,?,?,?,?,?,?,?)",
                                    rusqlite::params![id2, sess2, hist_text, queued_at, now, "void:pickup-stale", src_guard, src_sender],
                                )?;
                                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
                            })
                            .await;
                        emit_event(
                            state,
                            &session,
                            "message.voided",
                            Some(json!({
                                "reason": "pickup-stale", "card": card_id,
                                "became": became, "delay_s": delay_s,
                                "delivered": false,
                                "preview": chars_truncate(&text, 80),
                            })),
                            Some(format!("void:{id}")),
                            "board-drive",
                        )
                        .await;
                        continue;
                    }
                } else {
                    // READ FAILED (Err), so the stale-check could not run: fall
                    // through and DELIVER (fail-open — losing a valid pickup is
                    // worse than a spurious one). But emit a signal, because the
                    // void event only fires on the DROP path, so a stale pickup let
                    // through here would otherwise be invisible. Without this, a
                    // degrading DB makes the measured void rate FALL while the true
                    // stale rate rises, reading as the fix working better exactly
                    // when the guard has stopped running (gtm-engine, AMUX-3052).
                    // Same message.voided type with delivered=true keeps the
                    // denominator (caught + let-through) queryable in one place; a
                    // nonzero count here is independently page-worthy — the guard is
                    // deployed but blind.
                    tracing::warn!(
                        session = %session, id = %id, card = %card_id,
                        "auto-pickup stale-check read FAILED — delivering (fail-open); \
                         the AMUX-3052 guard could not run for this pickup, so a stale \
                         one could slip through uncounted"
                    );
                    emit_event(
                        state,
                        &session,
                        "message.voided",
                        Some(json!({
                            "reason": "pickup-check-failed", "card": card_id,
                            "delivered": true,
                            "preview": chars_truncate(&text, 80),
                        })),
                        Some(format!("checkfail:{id}")),
                        "board-drive",
                    )
                    .await;
                }
            } else if looks_like_pickup(&text) {
                // THE GUARD IS DARK FOR THIS ROW and would otherwise say nothing.
                // A parser that returns None reads exactly like "this was a nudge,
                // not a pickup" — which is how the 03ed2b6c drift survived 17
                // hours and 97 deliveries with a green suite: no void ever fired,
                // and zero voids is also what a healthy fleet looks like.
                //
                // Reached only when the text carries PICKUP_ANCHOR (so it IS a
                // pickup) and the id after it did not parse. Delivering is still
                // right — fail-open, same posture as the read-failure leg above —
                // but it must not be silent.
                tracing::warn!(
                    session = %session, id = %id,
                    preview = %chars_truncate(&text, 120),
                    "auto-pickup prompt carries the anchor but NO parsable card id — \
                     the AMUX-3052 stale guard cannot run on it (template drift: the id \
                     must be the first token after board_drive::PICKUP_ANCHOR)"
                );
            }
        }
        // Per-lane preconditions are evaluated once, not per row — via the SAME
        // predicate the send path and the queue listing use, so a lane can never
        // be told "queued, delivers at the next boundary" by one and skipped as
        // unreachable by the other (AMUX-2785).
        let block = match lane_blocks.get(&session) {
            Some(b) => *b,
            None => {
                let b = lane_block_reason(&session).await;
                lane_blocks.insert(session.clone(), b);
                b
            }
        };
        if let Some(reason) = block {
            // DEAD-LETTER (AMUX-3110). The comment that used to live here said
            // "the expiry sweep owns dead lanes" — no such sweep was ever
            // written, so a row whose target never materialises was retried
            // every 5s forever. Measured before this fix: 13 rows, 11
            // unroutable, the oldest 10.3 days; the same dead target
            // (amux-rust) re-queued six days after its first ghost was
            // hand-deleted, which is the proof that cleanup does not hold —
            // producers keep writing to dead names, so the queue needs an exit.
            //
            // Scope is the MEASURED class only: no-env-file and archived are
            // permanently unroutable while the state holds (no delivery loop
            // ever wakes them). `not-running` is deliberately NOT here — the
            // 2026-08-19 panic took 41 registered lanes down for 6.5h and
            // every queued row delivered on restart; age cannot distinguish
            // that outage from a dead lane, so a registered-but-stopped lane
            // keeps its queue. The grace window exists for the recreate/rename
            // race (rename-remap has its own path).
            if let Some(dead) = steer_dead_letter_verdict(reason, now_f64() - due_at) {
                let (id2, sess2, text2) = (id.clone(), session.clone(), text.clone());
                let dead2 = dead.to_string();
                let _ = state
                    .store
                    .write_async(move |conn| {
                        ensure_fleet_tables(conn)?;
                        let (src_guard, src_sender) = steer_row_source(conn, &id2);
                conn.execute("DELETE FROM steering_queue WHERE id=?", [&id2])?;
                        conn.execute(
                            "INSERT OR REPLACE INTO steering_history(id, session, text, queued_at, delivered_at, outcome, guard, sender) \
                             VALUES(?,?,?,?,?,?,?,?)",
                            rusqlite::params![
                                id2, sess2, text2, queued_at, now_f64(),
                                format!("dead:{dead2}"), src_guard, src_sender
                            ],
                        )?;
                        Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
                    })
                    .await;
                tracing::warn!(
                    session = %session, id = %id, reason, sender = %sender,
                    age_s = (now_f64() - due_at) as i64,
                    "dead-lettered a steering row — target permanently unroutable; \
                     the message is preserved in steering_history with outcome dead:{reason}"
                );
                emit_event(
                    state,
                    &session,
                    "session.steer_dead_lettered",
                    Some(json!({
                        "id": id, "reason": reason, "sender": sender,
                        "age_s": (now_f64() - due_at) as i64,
                        "text_preview": text.chars().take(160).collect::<String>(),
                    })),
                    Some(format!("steerdead:{id}")),
                    "steering",
                )
                .await;
            } else {
                skip(&session, &id, reason);
            }
            continue;
        }
        // THE TURN-BOUNDARY GATE. This has to live HERE, in the caller.
        // `from_steering` inside send_text_inner only refuses on a selector, or
        // on generating-AND-picker-text; a plain message to a merely GENERATING
        // lane falls straight through and delivers. Python never relied on that
        // — its tick computed the state and only called _steer_try_deliver at a
        // boundary. Shipping without this gate delivered the owner's queued message
        // into a working lane within minutes ("i sent as a queue but it looks
        // like it was sent directly even though this worker was still
        // working"), which defeats the entire point of queueing.
        // VOID A STALE PICKER ANSWER rather than typing it as prose
        // (AMUX-2823). A keypress is only meaningful while its picker is up;
        // once it is gone the same characters become an instruction the model
        // will try to obey. The owner's "1. Stop and wait for limit to reset"
        // delivered into an empty prompt and cost mvs-infra 1m41s.
        if guard == "selector-answer" {
            let pane = tmux_capture(&session, 30).await;
            if !answers_visible_picker(&text, &pane) {
                tracing::warn!(
                    session = %session, id = %id,
                    "voided a stale picker answer — the menu it answered is gone; \
                     delivering it as text would be an instruction nobody gave"
                );
                let (id2, sess2, text2) = (id.clone(), session.clone(), text.clone());
                let _ = state
                    .store
                    .write_async(move |conn| {
                        ensure_fleet_tables(conn)?;
                        let (src_guard, src_sender) = steer_row_source(conn, &id2);
                conn.execute("DELETE FROM steering_queue WHERE id=?", [&id2])?;
                        // Same as the pickup-stale void above (AMUX-3919): a
                        // deliberately undelivered message must say so in the
                        // column, not only in the text prefix. `[VOIDED: ...]` in
                        // the body is prose; `outcome` is what a query can group by.
                        conn.execute(
                            "INSERT OR REPLACE INTO steering_history(id, session, text, queued_at, delivered_at, outcome, guard, sender) \
                             VALUES(?,?,?,?,?,?,?,?)",
                            rusqlite::params![
                                id2,
                                sess2,
                                format!("[VOIDED: picker gone] {}", redact_secrets(&text2)),
                                queued_at,
                                now_f64(),
                                "void:picker-gone",
                                src_guard,
                                src_sender
                            ],
                        )?;
                        Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
                    })
                    .await;
                emit_event(
                    state,
                    &session,
                    "message.voided",
                    Some(json!({"reason": "picker-gone", "preview": chars_truncate(&text, 80)})),
                    Some(format!("void:{id}")),
                    "steering",
                )
                .await;
                continue;
            }
        }
        let age = now_f64() - due_at;
        let decision = steer_delivery_for(state, &session, age).await;
        let mid_turn = match decision {
            SteerDelivery::Hold => {
                let reason = if age >= steer_max_age_s() {
                    "not-at-turn-boundary (background work hard hold)"
                } else {
                    "not-at-turn-boundary (within max age)"
                };
                skip(&session, &id, reason);
                // A younger row cannot be older than this one, so no row on
                // this lane can be overdue either: stop walking it.
                delivered_lanes.insert(session.clone());
                continue;
            }
            SteerDelivery::OverdueMidTurn => true,
            SteerDelivery::AtBoundary => false,
        };
        if deliver_at > 0.0 && first_in_window("steer_scheduled_due", &id, 3600.0) {
            // The signal for this path: how late a scheduled message reached a
            // delivery attempt. A gate that holds it forever never logs this.
            tracing::info!(session = %session, delivery_id = %id, measured = true, n_considered = 1,
                late_s = (now_f64() - deliver_at) as i64, mid_turn,
                verdict = "steer_scheduled_due", "scheduled queued message is due and delivering");
        }
        // from_steering=true is still passed: it makes the callee REFUSE rather
        // than re-queue if the lane starts generating between this check and the
        // SAY HOW OLD IT IS, when it has been parked past the point the
        // `queue.parked_behind_hold` invariant already calls a breach
        // (AMUX-5013).
        //
        // The picker-answer void 90 lines up makes this exact argument for a
        // different payload: "A keypress is only meaningful while its picker is
        // up; once it is gone the same characters become an instruction the
        // model will try to obey." A nine-day-old prose message has the same
        // problem in slower motion, and unlike a keypress it cannot be voided
        // safely — it is a peer's real request, not a stale gesture.
        //
        // Measured 2026-09-23: 61 messages sit in `steering_queue` behind 13
        // paused lanes, in two bulk clusters (53 queued 09-14, 8 queued 09-20).
        // ts-gke alone holds 21 from 09-14. Nothing drops them on resume, so
        // the lane that comes back gets all 21 at once with no indication that
        // the oldest is 9.3 days old, and acts on them as if sent today.
        //
        // `age` is already computed above for the delivery decision, and has
        // only ever been used to deliver SOONER (`steer_max_age_s`). This is
        // the first use of it to tell the RECIPIENT anything.
        //
        // Non-destructive on purpose. The message still arrives in full; the
        // only change is that its age arrives with it. Dropping a peer's
        // message is not amux's call to make on their behalf.
        let parked_max = crate::invariants::checks::queue_parked_max_s();
        let aged_text = stale_delivery_stamp(&text, age, parked_max, session_is_isolated(&session));
        let payload: &str = aged_text.as_deref().unwrap_or(&text);
        // send, so a lost race leaves the row where it is instead of duplicating.
        let Some((ok, msg)) = send_claimed_steering(
            state,
            &id,
            &session,
            payload,
            SendMode::drained(mid_turn, false),
        )
        .await
        else {
            continue;
        };
        if !ok {
            skip(&session, &id, &format!("send-refused: {msg}"));
            // A row the pass decided to deliver mid-turn and could not is the
            // state that hid for an hour on 2026-10-06; name its reason where
            // the hourly delivery count looks.
            if mid_turn && first_in_window("release_not_delivered", &session, 600.0) {
                tracing::warn!(
                    session = %session, delivery_id = %id, age_s = age as i64,
                    measured = true, n_considered = 1,
                    verdict = "steer_release_not_delivered", reason = %chars_truncate(&msg, 160),
                    "a steering row released for mid-turn delivery was refused by the send path; it stays queued"
                );
            }
            continue; // NEXT ROW for this lane, not the next lane
        }
        // Logged only once the send was accepted, so the line means what it
        // says (#567): it used to fire before the send, and a row refused on
        // every pass logged "delivered" 366 times in 80 minutes.
        if aged_text.is_some() {
            tracing::warn!(
                session = %session, delivery_id = %id,
                age_h = age / 3600.0, parked_max_h = parked_max / 3600.0,
                measured = true, n_considered = 1,
                verdict = "steering_delivered_stale",
                "delivered a message that was parked past the invariant's own threshold; \
                 stamped with its age so the recipient does not read it as current (AMUX-5013)"
            );
        }
        if mid_turn {
            tracing::warn!(
                session = %session, id = %id, age_min = (age / 60.0) as i64,
                "steering delivered MID-TURN — it waited past AMUX_STEER_MAX_AGE_S for a boundary that never came"
            );
        }
        // Delivered — move the row to history under the SAME contract the
        // manual deliver path uses (redacted text, queued_at preserved).
        // COLUMN THE WRITERS FORGOT (owner, 2026-08-29: "why are you sending
        // unsubmitted text?"). `outcome` has existed on this table since it was
        // created and 5 of its 6 writers omitted it, so 10,957 of 10,989 rows
        // carry a blank verdict. That is why nobody noticed a lane holding an
        // unsubmitted message: amux does not record whether its own sends
        // submitted, so it cannot count, alert on, or even answer the question.
        // `msg` is already bound above (it is what the delivery log prints as
        // `detail=`) — the value was in scope the whole time.
        //
        // SCOPE, precisely: this insert is reached only when `ok`, so what it
        // captures is the DELIVERED outcomes, including
        // "sent (Enter was dropped; submitted on retry)" — the leading
        // indicator that a lane's keystroke path is failing. A HARD-stuck send
        // returns ok=false, takes the `continue` above, and never reaches this
        // table at all: its row stays in `steering_queue` and the only record
        // is `skip()`, which writes DEBUG and an in-process map that a restart
        // erases. That remaining hole is named on the card, not fixed here.
        let outcome2 = msg.clone();
        let (id2, sess2, text2) = (id.clone(), session.clone(), text.clone());
        let _ = state
            .store
            .write_async(move |conn| {
                ensure_fleet_tables(conn)?;
                let queued_at: f64 = conn
                    .query_row(
                        "SELECT queued_at FROM steering_queue WHERE id=?",
                        [&id2],
                        |r| r.get(0),
                    )
                    .unwrap_or_else(|_| now_f64());
                let (src_guard, src_sender) = steer_row_source(conn, &id2);
                conn.execute("DELETE FROM steering_queue WHERE id=?", [&id2])?;
                conn.execute(
                    "INSERT OR REPLACE INTO steering_history(id, session, text, queued_at, delivered_at, outcome, guard, sender) \
                     VALUES(?,?,?,?,?,?,?,?)",
                    rusqlite::params![id2, sess2, redact_secrets(&text2), queued_at, now_f64(), outcome2, src_guard, src_sender],
                )?;
                // STAMP THE HISTORY ROW (AMUX-5007).
                //
                // `steering_history` has carried the real delivery time since
                // AMUX-3541. `cmd_history.delivered_at` has stayed NULL on every
                // queued row because nothing wrote it, and the comment at the
                // send site says so: "nothing does yet ... which is the point: a
                // NULL that persists is countable". It was counted. 930 rows,
                // oldest ~16 days, and the client shows "1 message waiting" over
                // a message the worker already has.
                //
                // Same write as the two statements above, so a crash cannot
                // record the delivery in one place and not the other.
                //
                // Matched on (session, text) because the queue id is minted
                // independently of the cmd_history row and there is no shared
                // key. Oldest unstamped match wins, so two identical sends stamp
                // in the order they were made. The text here is the RAW text;
                // only steering_history stores the redacted form.
                let at_ms = now_i64() * 1000;
                let stamped = stamp_queued_delivery(conn, &sess2, &text2, at_ms)?;
                if stamped == 0
                    && !record_queued_schedule(conn, &id2, src_guard.as_deref().unwrap_or(""), &sess2, &text2, (queued_at * 1000.0) as i64, at_ms)?
                {
                    // COUNTABLE, not silent. Zero means the join missed — the
                    // send recorded different text, or the row was never
                    // written — and the old behaviour was indistinguishable
                    // from that, which is how this lasted 16 days.
                    tracing::warn!(
                        session = %sess2, id = %id2, measured = true, n_considered = 1,
                        verdict = "delivery_stamp_unmatched",
                        "delivered a queued message and found no cmd_history row to stamp"
                    );
                }
                // A schedule run parked on this queue row is now delivered
                // (0102). Before this, SCHED-544's ticks reached
                // mixpeek-override at 03:36Z and 04:24Z on 2026-10-04 and both
                // run rows still read `queued` an hour later. The path stays
                // `queued` in `delivery`; `status` and `submission` say it
                // arrived, and the note says how and when.
                let ran = mark_schedule_run_delivered(conn, &id2, &outcome2);
                if ran > 0 {
                    tracing::info!(
                        session = %sess2, id = %id2, measured = true, n_considered = ran,
                        verdict = "schedule_run_delivered",
                        "a queued schedule run was delivered by the steering queue"
                    );
                }
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .await;
        delivered += 1;
        delivered_lanes.insert(session.clone());
        clear_steer_skip(&session);
        capture_delivered_steering(
            state,
            session.clone(),
            text.clone(),
            guard.clone(),
            sender.clone(),
            id.clone(),
        )
        .await;
        // The metadata AMUX-2643's "direct vs queued" view needs, recorded on
        // EVERY delivery path: how it was queued, how long it waited, whether
        // it went in at a boundary or mid-turn, and the submission verdict.
        emit_event(
            state,
            &session,
            "message.delivered",
            Some(json!({
                "id": id,
                "via": "steering",
                "mode": if mid_turn { "overdue-mid-turn" } else { "at-boundary" },
                "queued_age_s": age as i64,
                "submission": msg,
                "preview": chars_truncate(&redact_secrets(&text), 120),
            })),
            Some(format!("steer-delivered:{id}")),
            "steering",
        )
        .await;
        publish_queued_message_receipt(state, &id).await;
        tracing::info!(session = %session, id = %id, detail = %msg, mode = if mid_turn { "overdue-mid-turn" } else { "at-boundary" }, "steering delivered");
    }
    // A lane whose oldest row keeps refusing must become VISIBLE. Four hours of
    // silent refusal is the ethos-4 failure in this incident: the skip left no
    // trace anywhere, so finding it took a hand-written DB read. The age comes
    // from `queued_at`, so this needs no new state to be true after a restart.
    warn_on_stalled_lanes(state).await;
    delivered
}

/// Why each lane's last skipped row was skipped. In-memory and therefore
/// FICTION ACROSS A RESTART — deliberately: it is a debug surface, and the
/// durable fact (how long the oldest row has been queued) lives in
/// `steering_queue.queued_at` where the stall warning reads it from.
pub(super) type SkipRecord = (String, String, f64); // (row id, reason, when)
pub(super) fn steer_skips() -> &'static std::sync::Mutex<BTreeMap<String, SkipRecord>> {
    static M: std::sync::OnceLock<std::sync::Mutex<BTreeMap<String, SkipRecord>>> =
        std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

/// Per-lane `(last_skip_reason, seconds_since_that_skip)` for the autofix
/// detector (AMUX-3927).
///
/// The drain loop already records WHY it last declined to deliver each lane's
/// oldest row, and `/api/debug/steering` already publishes it. Nothing else
/// read it, so every stall card ever filed omitted the one field that separates
/// a HUNG DRAIN LOOP from a lane that is simply mid-turn. On the live
/// mixpeek-studio lane it read "not-at-turn-boundary (within max age)" with an
/// age of 2 seconds: the loop had evaluated that lane two seconds earlier and
/// correctly deferred, while the card said the queue was stalled.
///
/// ABSENCE IS NOT EVIDENCE. This map is in-memory and empty after a restart —
/// which is exactly when someone reads it — so a missing entry means UNMEASURED,
/// never "the loop is dead". Callers must distinguish those; the detector
/// suppresses with `why_unmeasured` rather than filing.
pub(crate) fn steer_skip_snapshot() -> BTreeMap<String, (String, f64)> {
    let now = now_f64();
    steer_skips()
        .lock()
        .map(|m| {
            m.iter()
                .filter(|(_, (_, _, at))| *at > 0.0)
                .map(|(k, (_, reason, at))| (k.clone(), (reason.clone(), now - at)))
                .collect()
        })
        .unwrap_or_default()
}

/// Has this exact stall already been LOGGED in this hour, for this lane and this
/// condition? Returns true the first time and false after, for the same key.
///
/// AEAB-13. `warn_on_stalled_lanes` emitted its `tracing::warn!` on every tick
/// with no memory, while the `emit_event` calls immediately below it were
/// already deduped on `steer-stalled:{lane}:{cond}:{bucket}` — hourly, per lane,
/// per condition — with a comment naming the exact hazard: "no idem at all fires
/// every tick, which is the nag AC-310 was filed about." The event path was
/// fixed; the log line was left behind.
///
/// The cost was not theoretical. One undeliverable message to a lane that had
/// been dead six days produced 921 of the 1004 log lines since the last restart
/// — 92% of the log — and 3570 lines across the preceding 24 hours. It buried a
/// first-ever `database is locked` line and two false scheduler warnings during
/// a log review that existed to find exactly those.
///
/// This deliberately REUSES the event path's key rather than inventing a second
/// cadence: two spellings of "the same stall" would drift, and the whole defect
/// is that one surface deduped and the other did not.
///
/// The MECHANISM now lives in `crate::log_dedupe` for the same reason, one level
/// up: AEAB-45 found the identical shape in the disk-ranking warning (1,336
/// identical lines in 24h, 77% of the window), and copying this function there
/// would have been the second spelling this comment warns about. See that module
/// for why the cadence is hourly rather than once-ever.
pub(super) fn stall_log_first_this_bucket(key: &str, bucket: i64) -> bool {
    crate::log_dedupe::first_this_bucket(key, bucket)
}

/// The stall warning's dedupe key (AF-188).
///
/// Extracted so the property can be tested rather than asserted: the key must
/// contain BOTH reasons the line prints. It used to contain only `cond`, so a
/// lane whose recorded skip reason changed inside one hour bucket produced no
/// new warning — the key did not include the value the human actually reads,
/// which made a change in it invisible by construction.
/// A queue held by design rather than stalled: a rate limit, or a pause the
/// owner set (the sender was already told "queued while paused" at send time).
/// 2026-10-06: ten paused lanes logged "STALLED" 8 times an hour each, which
/// made the hourly delivery count, the instrument that finds real stalls,
/// read as a fleet-wide fault.
pub(super) fn is_designed_hold(cond: &str) -> bool {
    matches!(cond, "rate-limited" | "paused")
}

pub(super) fn stall_dedupe_key(session: &str, cond: &str, last_skip: &str) -> String {
    format!("{session}:{cond}:{last_skip}")
}

pub(super) fn skip(session: &str, id: &str, reason: &str) {
    tracing::debug!(session = %session, id = %id, reason = %reason, "steering skipped");
    steer_skips().lock().unwrap().insert(
        session.to_string(),
        (id.to_string(), reason.to_string(), now_f64()),
    );
}

/// Lanes whose oldest queued message is older than the delivery deadline are
/// announced at WARN with the last refusal reason. Keyed to the SAME number the
/// deliverer uses, so "stalled" always means "past the point where this should
/// have gone out no matter what" — a warning threshold that disagrees with the
/// mechanism it describes is the ethos-1 view/predicate split.
pub(super) fn steer_stall_warn_s() -> f64 {
    steer_max_age_s()
}

pub(super) async fn warn_on_stalled_lanes(state: &AppState) {
    let rows: Vec<(String, f64, i64, String)> = {
        let Ok(conn) = state.store.read() else { return };
        let Ok(mut stmt) = conn.prepare(
            "SELECT session, MIN(queued_at), COUNT(*), COALESCE(GROUP_CONCAT(DISTINCT sender),'') \
             FROM steering_queue GROUP BY session",
        ) else {
            return;
        };
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map(|it| it.flatten().collect())
            .unwrap_or_default()
    };
    let now = now_f64();
    let skips = steer_skips().lock().unwrap().clone();
    let mut draft_held: Vec<crate::runtime_jobs::draft_hold::Held> = Vec::new();
    for (session, oldest, count, senders) in rows {
        let age = now - oldest;
        if age < steer_stall_warn_s() {
            continue;
        }
        let reason = skips
            .get(&session)
            .map(|(_, r, _)| r.clone())
            .unwrap_or_else(|| "unknown (no skip recorded since this process started)".into());
        // `blocked`/`cond`/`bucket` are computed HERE rather than below so the log
        // line can share the event path's dedupe key. Same call, same frequency —
        // only the order moved.
        let blocked = lane_block_reason(&session).await;
        let bucket = crate::log_dedupe::hour_bucket(now);
        // A DRAFT HOLD IS ITS OWN CONDITION (gs12 review, finding 7). The
        // drain refuses to type over text in the composer, so "it should have
        // been forced through mid-turn" was the wrong sentence for 16 hours of
        // mxp-gs12 holds. Name it, and hand it to the owner card below.
        let draft_hold = blocked.is_none() && crate::runtime_jobs::draft_hold::is_draft_hold(&reason);
        if draft_hold {
            draft_held.push(crate::runtime_jobs::draft_hold::Held {
                worker: session.clone(),
                queued: count,
                oldest_age_s: age,
            });
        }
        let cond = blocked.unwrap_or(if draft_hold {
            "composer-draft"
        } else if is_rate_limit_hold(&reason) {
            // The send path's own usage-limit hold: a designed wait, the same
            // condition the queue gate names, not a stall.
            "rate-limited"
        } else if crate::api::prompt_block::blocked_now(&session, now) {
            "permission-prompt"
        } else {
            "busy-past-deadline"
        });
        // TWO REASONS, AND THEY ARE NOT THE SAME TENSE (AF-188).
        //
        // `reason` is the last skip the delivery loop RECORDED for this lane —
        // history, held in memory, and empty after a restart. `cond` is what
        // `lane_block_reason` says about the lane RIGHT NOW. This line used to
        // print only `reason` while deduping only on `cond`, which is wrong in
        // both directions:
        //
        //   - the reader gets a past-tense value inside a present-tense
        //     sentence. On 2026-08-24 this printed `reason=archived` for
        //     mixpeek-orchestrator, a lane that is not archived and has no
        //     CC_ARCHIVED=1 in its env. The daily sweep filed a card proposing
        //     a fix that had already shipped (AMUX-2796 refuses archived sends
        //     at the door), because the log named a condition that was not the
        //     live one.
        //   - a lane whose SKIP reason changes inside one hour bucket, with
        //     `cond` unchanged, produced no new warning at all: the dedupe key
        //     did not contain the value the human reads, so a change in it was
        //     invisible by construction.
        //
        // Both go in the line and both go in the key. They agree most of the
        // time; the times they disagree are exactly the ones worth seeing.
        // A HOLD IS NOT A STALL (AMUX-2238). Once a rate-limited lane holds its
        // queue by design, this path would report the designed behaviour as a
        // fault: "STALLED — messages are not reaching this lane" is true and
        // completely misleading, and it would fire every hour a limit lasts,
        // plus notify the SENDER that something needs doing when nothing does.
        //
        // That is how a warning stops being read. So the hold stays VISIBLE and
        // stops claiming a fault: INFO, its own wording, and no sender
        // notification. Nothing is lost by not escalating — the lane already
        // emits `session.rate_limited` and carries the status badge, so the
        // condition is on the record where people look for it, which is the
        // question ethos rule 4 actually asks.
        //
        // Deliberately NOT a duration threshold. "Warn if the limit lasts more
        // than N hours" is a tuned parameter guarding a state amux can already
        // observe directly, and picking N at all is the tell.
        let held_by_limit = is_designed_hold(cond);
        if stall_log_first_this_bucket(&stall_dedupe_key(&session, cond, &reason), bucket) {
            if held_by_limit {
                tracing::info!(
                    session = %session,
                    queued = count,
                    oldest_min = (age / 60.0) as i64,
                    last_skip = %reason,
                    held_by = %cond,
                    "steering queue HELD — the lane is rate-limited (delivery resumes at its \
                     provider-reported reset, or after a clockless cap clears, AMUX-4154) or paused by its \
                     owner (delivery resumes on unpause). This is the designed behaviour, not a stall."
                );
            } else if draft_hold {
                tracing::warn!(
                    session = %session,
                    queued = count,
                    oldest_min = (age / 60.0) as i64,
                    last_skip = %reason,
                    measured = true,
                    n_considered = count,
                    verdict = "steering_held_by_draft",
                    "steering queue HELD behind a composer draft: amux does not overwrite text in the \
                     composer; the owner is asked after AMUX_STEER_DRAFT_ALERT_MIN"
                );
            } else {
                tracing::warn!(
                    session = %session,
                    queued = count,
                    oldest_min = (age / 60.0) as i64,
                    last_skip = %reason,
                    blocked_now = %cond,
                    "steering queue STALLED — messages are not reaching this lane"
                );
            }
        }
        if held_by_limit {
            continue;
        }

        // ETHOS RULE 4, which is the whole of this card: "when this goes wrong,
        // what will someone see — and will they see it WHERE THEY ALREADY
        // LOOK?" A `tracing::warn!` is neither. Nothing reached the sender, who
        // is the one party holding a false belief ("I sent it") and the only one
        // who can act on it; the reporter of the original incident concluded
        // "the amux session is stuck", which is the wrong diagnosis this silence
        // produces.
        //
        // So the stall becomes a durable event on the LANE (where anyone
        // debugging that lane looks) and on each SENDER (where the belief
        // lives). It carries the SKIP REASON, because `not-running` and
        // `no-env-file` are actionable and completely different from `busy` —
        // collapsing them to "queued" is what made this invisible.
        // Dedupe per lane per CONDITION per hour. A permanent idem would fire
        // once and stay silent if the lane recovered and re-stalled; no idem at
        // all fires every tick, which is the nag AC-310 was filed about.
        let detail = match blocked {
            Some(r) => block_reason_explain(r, &session),
            None if draft_hold => format!(
                "'{session}' has text in its composer that amux will not overwrite: {count} message(s) \
                 wait behind it, oldest {}m. Send or clear the draft in the worker's terminal and \
                 delivery resumes on the next pass.",
                (age / 60.0) as i64
            ),
            None => format!(
                "'{session}' is reachable but has not reached a turn boundary — {count} message(s) \
                 waiting, oldest {}m. It should have been forced through mid-turn by now; the last \
                 refusal was: {reason}.",
                (age / 60.0) as i64
            ),
        };
        let payload = json!({
            "lane": session,
            "queued": count,
            "oldest_age_s": age as i64,
            "deliverable": blocked.is_none(),
            "blocked_reason": blocked,
            "held_by": draft_hold.then_some("composer_draft"),
            "last_skip_reason": reason,
            "detail": detail,
        });
        emit_event(
            state,
            &session,
            "steering.stalled",
            Some(payload.clone()),
            Some(format!("steer-stalled:{session}:{cond}:{bucket}")),
            "steering",
        )
        .await;
        for sender in senders.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if sender == session {
                continue; // already told, above
            }
            emit_event(
                state,
                sender,
                "steering.undelivered",
                Some(payload.clone()),
                Some(format!(
                    "steer-undelivered:{sender}:{session}:{cond}:{bucket}"
                )),
                "steering",
            )
            .await;
        }
    }
    reconcile_draft_hold_cards(state, &draft_held, now).await;
}

/// Keep the owner's draft-hold cards in step with the lanes held right now.
/// Skips the write entirely once nothing is held and no card can be open, so
/// an idle fleet costs this nothing per tick. The flag starts true so a
/// restart closes a card left open by the previous process.
pub(super) async fn reconcile_draft_hold_cards(
    state: &AppState,
    held: &[crate::runtime_jobs::draft_hold::Held],
    now: f64,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static MAYBE_OPEN: AtomicBool = AtomicBool::new(true);
    if held.is_empty() && !MAYBE_OPEN.load(Ordering::Relaxed) {
        return;
    }
    let threshold = crate::runtime_jobs::draft_hold::alert_after_s();
    match crate::runtime_jobs::draft_hold::reconcile(&state.store, held, threshold, now as i64).await {
        Ok(_) => MAYBE_OPEN.store(!held.is_empty(), Ordering::Relaxed),
        Err(error) => tracing::warn!(%error, measured = false, n_considered = held.len(),
            verdict = "steering_draft_hold_card_failed",
            "could not update the owner's draft-hold cards; the hold is still in the steering.stalled event"),
    }
}

/// GET /api/debug/steering — per-lane queue depth, oldest age, and why the last
/// skipped row was skipped. Exists because this incident was undiagnosable from
/// the outside: the tick logged only successes, so a lane that had refused
/// every 5 seconds for four hours looked exactly like a lane with nothing to do.
pub(super) async fn steering_debug(State(state): State<AppState>) -> Response {
    let rows: Vec<(String, f64, i64, String)> = {
        // Both arms carry the AF-320 contract: an error body with no `lanes`
        // key renders as "nothing is queued" in any tolerant reader, and the
        // steer-queue age is a number other jobs subtract from.
        let Ok(conn) = state.store.read() else {
            return jresp(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::api::measured::unmeasured(
                    json!({"error": "store unavailable", "lanes": []}),
                    "the store could not be opened, so the steering queue was never read",
                ),
            );
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT session, MIN(queued_at), COUNT(*), COALESCE(GROUP_CONCAT(DISTINCT sender),'') \
             FROM steering_queue GROUP BY session",
        ) else {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::api::measured::unmeasured(
                    json!({"error": "query failed", "lanes": []}),
                    "steering_queue could not be queried — the schema is older than this \
                     binary expects, so an empty `lanes` is unmeasured, not idle",
                ),
            );
        };
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map(|it| it.flatten().collect())
            .unwrap_or_default()
    };
    let now = now_f64();
    let skips = steer_skips().lock().unwrap().clone();
    let mut lanes: Vec<Value> = Vec::new();
    for (session, oldest, count, senders) in rows {
        let (last_id, reason, at) = skips
            .get(&session)
            .cloned()
            .unwrap_or_else(|| (String::new(), String::new(), 0.0));
        // LIVE, not remembered. `last_skip_reason` is in-memory and empty after
        // a restart — which is exactly when someone is most likely to be
        // reading this endpoint — so it could report a 15-hour stall with no
        // reason at all. This one is computed on the spot from the same
        // predicate the deliverer uses.
        let blocked = lane_block_reason(&session).await;
        // WHEN a `rate-limited` block lifts (AMUX-3815). Published beside the
        // reason because this endpoint is what the stall card tells the reader
        // to check, and the autofix detector now SUPPRESSES a card on a known
        // future reset — a suppression whose input is invisible here would be
        // indistinguishable from a detector that never ran. Null, never 0, when
        // no time is known: a credit cap has no reset clock, and 0 would read
        // as a reset in 1970.
        let reset = lane_rate_limit_reset(&session);
        lanes.push(json!({
            "session": session,
            "queued": count,
            "oldest_age_s": (now - oldest) as i64,
            "stalled": now - oldest >= steer_stall_warn_s(),
            "overdue": now - oldest >= steer_max_age_s(),
            "deliverable": blocked.is_none(),
            "blocked_reason": blocked,
            "rate_limit_resets_at": if reset > 0 { json!(reset) } else { Value::Null },
            "rate_limit_resets_local": if reset > 0 {
                json!(crate::api::request_log::local_when(reset as f64))
            } else {
                Value::Null
            },
            "senders": senders.split(',').map(str::trim).filter(|s| !s.is_empty()).collect::<Vec<_>>(),
            "last_skip_id": last_id,
            "last_skip_reason": reason,
            "last_skip_age_s": if at > 0.0 { json!((now - at) as i64) } else { Value::Null },
        }));
    }
    // AF-320: an empty `lanes` means either nothing is queued anywhere or the
    // queue was never read, and the steer-queue age is exactly the number other
    // jobs subtract from.
    j200(crate::api::measured::measured(
        json!({
        "lanes": lanes,
        "stall_warn_s": steer_stall_warn_s(),
        "max_age_s": steer_max_age_s(),
        "max_age_env": "AMUX_STEER_MAX_AGE_S",
        "note": "last_skip_* is in-memory and resets when the server restarts; queued/oldest_age_s are durable",
        }),
        lanes.len(),
    ))
}

/// Deliver the oldest queued steering message for ONE specific session.
/// Atomically claim a `steering_queue` row for delivery (AF-678). Only one
/// caller can win this UPDATE for a given row -- a losing caller means
/// someone else is already delivering it (or already has), which is
/// contention, not a delivery refusal.
///
/// The claim also requires the row's text to still be the `text` the caller
/// read. A subscription send folds a new event into a queued row (signals.rs
/// `coalesce_signal_send`); a delivery holding the older snapshot then loses
/// the claim and the next pass delivers the merged text, so no folded event is
/// typed short.
pub(super) async fn claim_steering_row(store: &crate::db::SharedStore, id: &str, text: &str) -> bool {
    let (id, text) = (id.to_string(), text.to_string());
    store
        .write_async(move |conn| {
            let n = conn.execute(
                "UPDATE steering_queue SET delivering_since=?1 WHERE id=?2 AND delivering_since IS NULL AND text=?3",
                rusqlite::params![now_f64(), id, text],
            )?;
            Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
        })
        .await
        .map(|r| r.applied)
        .unwrap_or(false)
}

/// Both the timer and the idle hook use this delivery boundary. Serializing
/// keystrokes alone does not deduplicate two snapshots of the same queued row.
pub(super) async fn send_claimed_steering(
    state: &AppState,
    id: &str,
    session: &str,
    text: &str,
    mode: SendMode,
) -> Option<(bool, String)> {
    if !claim_steering_row(&state.store, id, text).await {
        tracing::debug!(
            session,
            delivery_id = id,
            verdict = "steering_claim_not_acquired",
            "concurrent or obsolete delivery did not type into the provider"
        );
        return None;
    }
    let (id_s, session_s) = (id.to_string(), session.to_string());
    let source = state.store.read_async(move |conn| {
        Ok(conn.query_row(
            "SELECT COALESCE(guard,'') FROM steering_queue WHERE id=?1 AND session=?2",
            rusqlite::params![id_s, session_s], |r| r.get::<_, String>(0),
        )?)
    }).await;
    let guard = match source {
        Ok(source) => source,
        Err(e) => {
            unclaim_steering_row(&state.store, id).await;
            tracing::warn!(session, delivery_id = id, measured = false, n_considered = 0,
                verdict = "steering_source_unmeasured", error = %e,
                "queued input retained because its authority could not be measured");
            return Some((false, "could not measure queued input authority; retained".into()));
        }
    };
    if guard.starts_with("owner-policy:") {
        let (id_s, safe_text) = (id.to_string(), redact_secrets(text));
        let retired = state.store.write_async(move |conn| {
            let n = conn.execute(
                "INSERT OR REPLACE INTO steering_history(id,session,text,queued_at,delivered_at,outcome,guard,sender) \
                 SELECT id,session,?2,queued_at,?3,'void:retired-owner-policy',guard,sender FROM steering_queue WHERE id=?1",
                rusqlite::params![id_s, safe_text, now_f64()],
            )?;
            conn.execute("DELETE FROM steering_queue WHERE id=?1", [&id_s])?;
            Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
        }).await;
        if let Err(e) = retired {
            unclaim_steering_row(&state.store, id).await;
            tracing::warn!(session, delivery_id = id, verdict = "steering_legacy_policy_retained", error = %e,
                "retired policy could not be recorded; it will not be delivered");
            return Some((false, "retired owner-policy automation is not delivered".into()));
        }
        tracing::info!(session, delivery_id = id, measured = true, n_considered = 1,
            verdict = "steering_legacy_owner_policy_voided", "obsolete owner-policy input retained in history, never typed");
        return None;
    }
    // A boot prompt waits for a turn boundary while its lane is still
    // starting, so it never lands in a startup picker. After that it is a
    // queued message like any other: 2026-10-06 three gs12-mvs boot prompts
    // were released mid-turn by the background ceiling every pass for up to
    // 64 minutes, and each release was turned back into a boundary send the
    // generating lane refused.
    let mut mode = boot_delivery_mode(id, mode, lane_still_booting(&load_meta(session), now_i64()));
    if !guard.is_empty() && !is_owner_configured_guard(&guard) {
        mode.origin = SendOrigin::Automation;
    }
    let mut queue_id = None;
    let result = send_text_inner_bound(state, session, text, mode, Some(id), &mut queue_id).await;
    if !result.0 {
        unclaim_steering_row(&state.store, id).await;
    }
    Some(result)
}

/// How long after a start a lane counts as booting for boot-prompt delivery.
pub(super) const BOOT_DELIVERY_WINDOW_S: i64 = 300;

/// Whether a lane is still starting: a boot is scheduled or its readiness is
/// pending, or it started within BOOT_DELIVERY_WINDOW_S.
pub(super) fn lane_still_booting(meta: &Map<String, Value>, now: i64) -> bool {
    meta.get("boot_start_scheduled").and_then(Value::as_bool) == Some(true)
        || meta.get("boot_readiness_pending").and_then(Value::as_bool) == Some(true)
        || now - meta_i64(meta, "last_started") < BOOT_DELIVERY_WINDOW_S
}

/// The send mode for a claimed row: a boot prompt goes only at a boundary
/// while its lane is booting, and is otherwise delivered as decided.
pub(super) fn boot_delivery_mode(id: &str, mode: SendMode, booting: bool) -> SendMode {
    if booting && id.starts_with("boot-delivery:") {
        SendMode::drained(false, false)
    } else {
        mode
    }
}

/// Release a claim so the row stays eligible for retry (AMUX-2629): a
/// refused send must not lose its place in the queue just because it
/// happened to get claimed first. Best-effort like every other steering
/// write here -- a failure leaves the row claimed, which
/// `reconcile_orphaned_steering_claims` resolves on the next restart.
pub(super) async fn unclaim_steering_row(store: &crate::db::SharedStore, id: &str) {
    let id = id.to_string();
    let _ = store
        .write_async(move |conn| {
            conn.execute(
                "UPDATE steering_queue SET delivering_since=NULL WHERE id=?1",
                [id],
            )?;
            Ok(crate::db::WriteOutcome {
                applied: true,
                events: vec![],
            })
        })
        .await;
}

/// Deliver a just-queued message NOW when its lane is already at a turn
/// boundary.
///
/// The idle hook drains a lane when it REPORTS idle, and the timer drains every
/// lane on each pass. A lane that is ALREADY idle when the message arrives
/// sends no new idle report, so the message waited for the timer, and one timer
/// pass over a busy fleet takes ~12s (steer-deliver last_tick_ms 12598 on
/// 2026-10-01). MSG-72091 sat queued 48s on an idle, freshly started worker;
/// a probe worker idle by its own hook report waited 24s and 37s. This asks
/// the one question for the one lane, and when the answer is yes takes the same
/// claimed delivery path the idle hook uses, so the timer and this can never
/// both type the row (`send_claimed_steering` claims before it types).
pub(crate) async fn steer_try_deliver_now(state: &AppState, session: &str, id: &str) -> bool {
    let at_boundary = steer_lane_at_boundary(state, session).await;
    let delivered = at_boundary && steer_deliver_for_session(state, session).await;
    if delivered {
        tracing::info!(session, delivery_id = id, measured = true, n_considered = 1,
            verdict = "steer_delivered_immediately",
            "queued message delivered at once: the lane was already at a turn boundary");
    } else {
        let reason = if !at_boundary {
            "not-at-turn-boundary".to_string()
        } else {
            steer_skips()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(session)
                .map(|(_, reason, _)| reason.clone())
                .unwrap_or_else(|| "boundary seen, no row delivered".to_string())
        };
        tracing::info!(session, delivery_id = id, measured = true, n_considered = 1,
            reason = %reason, verdict = "steer_waited_for_boundary",
            "queued message waits for the lane's next turn boundary");
    }
    delivered
}

/// A reactive drain from a caller that is NOT the lane's own idle report: a
/// card closing, a promise sweep. `steer_deliver_for_session` trusts its caller
/// to have seen the boundary and presses the leading Escape, and Escape mid-turn
/// rejects the running tool call. That is what stopped mixpeek-frustrations for
/// ~20h on 2026-10-18: its own `amux board done` fired the board's reactive
/// drain at 13:12:08, the Escape landed on its next tool call at 13:12:23, and
/// Claude Code told it "the user doesn't want to proceed ... STOP and wait",
/// which it read as an owner stop. A lane that is not at a boundary keeps its
/// row; its idle report or the timer pass delivers it.
pub(crate) async fn steer_deliver_at_boundary(state: &AppState, session: &str, caller: &str) -> bool {
    if !steer_lane_at_boundary(state, session).await {
        tracing::info!(session, caller, measured = true, n_considered = 1,
            verdict = "steer_reactive_not_at_boundary",
            "reactive steering drain skipped: the lane is mid-turn, so no Escape is pressed; the row waits for its boundary");
        return false;
    }
    steer_deliver_for_session(state, session).await
}

/// Called reactively when a session reports "idle" — the report IS the turn
/// boundary, so there is no need to re-check `steer_lane_at_boundary` (the
/// caller just wrote "idle" into session_reports). This closes the race where
/// the 5s poll missed a < 1s idle window between turns: 9 messages sat queued
/// for over 2 hours while the session processed direct user input.
pub async fn steer_deliver_for_session(state: &AppState, session: &str) -> bool {
    let session_s = session.to_string();
    // OLDEST-FIRST, but walk past a row that refuses (AMUX-2629 head-of-line):
    // taking only `LIMIT 1` meant one undeliverable message froze the lane's
    // whole queue, which is how amux-rust accumulated 10 messages over 229
    // minutes while this function ran on every idle report and did nothing.
    // A scheduled row waits for its time (STEER_DUE_AT_SQL), boundary or not.
    let rows: Vec<(String, String, f64, f64)> = state
        .store
        .read()
        .ok()
        .and_then(|conn| {
            conn.prepare(&format!(
                "SELECT id, text, {STEER_DUE_AT_SQL}, COALESCE(deliver_at,0) \
                 FROM steering_queue WHERE session=?1 AND delivering_since IS NULL \
                 AND COALESCE(deliver_at,0) <= ?2 ORDER BY queued_at ASC",
            ))
            .and_then(|mut st| {
                st.query_map(rusqlite::params![&session_s, now_f64()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .map(|it| it.flatten().collect::<Vec<_>>())
            })
            .ok()
        })
        .unwrap_or_default();
    if rows.is_empty() {
        return false;
    }
    if !env_path(session).exists() {
        return false;
    }
    // AMUX-4574: a paused lane holds its queue even if a pane is still up; the
    // owner resumes it, delivery never does.
    if lane_is_paused(session) {
        skip(session, "", "paused");
        return false;
    }
    if !is_running(session).await {
        skip(session, "", "not-running");
        return false;
    }
    if lane_is_blocked(state, session) {
        skip(session, "", "blocked-on-permission-dialog");
        return false;
    }
    let mut id = String::new();
    let mut text = String::new();
    let mut sent = None;
    let mut was_mid_turn = false;
    for (rid, rtext, queued_at, deliver_at) in rows {
        if deliver_at > 0.0 && first_in_window("steer_scheduled_due", &rid, 3600.0) {
            tracing::info!(session, delivery_id = %rid, measured = true, n_considered = 1,
                late_s = (now_f64() - deliver_at) as i64, mid_turn = false,
                verdict = "steer_scheduled_due", "scheduled queued message is due and delivering");
        }
        // This function is called BECAUSE the lane just reported idle, so the
        // boundary is not in question; the age still decides whether a lane
        // that flickers idle-then-busy gets an overdue delivery.
        let age = now_f64() - queued_at;
        let mid = age >= steer_max_age_s();
        // hook_confirmed_idle=true: the Stop hook just reported idle — trust
        // it over the pane scrape. The pane may still show "esc to interrupt"
        // from background agents, which is NOT generation.
        let Some((ok, msg)) =
            send_claimed_steering(state, &rid, session, &rtext, SendMode::drained(mid, true)).await
        else {
            continue;
        };
        if ok {
            id = rid;
            text = rtext;
            was_mid_turn = mid;
            sent = Some((msg, age));
            break;
        }
        skip(session, &rid, &format!("send-refused: {msg}"));
    }
    let Some((msg, age)) = sent else { return false };
    clear_steer_skip(session);
    // COLUMN THE WRITERS FORGOT (owner, 2026-08-29: "why are you sending
    // unsubmitted text?"). `outcome` has existed on this table since it was
    // created and 5 of its 6 writers omitted it, so 10,957 of 10,989 rows
    // carry a blank verdict. That is why nobody noticed a lane holding an
    // unsubmitted message: amux does not record whether its own sends
    // submitted, so it cannot count, alert on, or even answer the question.
    // `msg` is already bound above (it is what the delivery log prints as
    // `detail=`) — the value was in scope the whole time.
    //
    // SCOPE, precisely: this insert is reached only when `ok`, so what it
    // captures is the DELIVERED outcomes, including
    // "sent (Enter was dropped; submitted on retry)" — the leading
    // indicator that a lane's keystroke path is failing. A HARD-stuck send
    // returns ok=false, takes the `continue` above, and never reaches this
    // table at all: its row stays in `steering_queue` and the only record
    // is `skip()`, which writes DEBUG and an in-process map that a restart
    // erases. That remaining hole is named on the card, not fixed here.
    let outcome2 = msg.clone();
    let (id2, sess2, text2) = (id.clone(), session_s.clone(), text.clone());
    let finalized = state
        .store
        .write_async(move |conn| {
            ensure_fleet_tables(conn)?;
            let queued_at: f64 = conn
                .query_row(
                    "SELECT queued_at FROM steering_queue WHERE id=?",
                    [&id2],
                    |r| r.get(0),
                )
                .unwrap_or_else(|_| now_f64());
            let (src_guard, src_sender) = steer_row_source(conn, &id2);
                conn.execute("DELETE FROM steering_queue WHERE id=?", [&id2])?;
            conn.execute(
                "INSERT OR REPLACE INTO steering_history(id, session, text, queued_at, delivered_at, outcome, guard, sender) \
                 VALUES(?,?,?,?,?,?,?,?)",
                rusqlite::params![id2, sess2, redact_secrets(&text2), queued_at, now_f64(), outcome2, src_guard, src_sender],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    // AF-678: this used to be `let _ =`, discarding the result unconditionally.
    // A delivered message whose finalize write then failed left the row
    // CLAIMED (delivering_since set) rather than deleted, which is exactly
    // the state reconcile_orphaned_steering_claims exists to find on the next
    // restart — but only if a failure here is loud enough to be worth
    // grepping for before that restart happens.
    if let Err(error) = finalized {
        tracing::warn!(
            steer_id = %id, session = %session, %error,
            "steering: delivered but the finalize write (delete + history) failed — \
             the row stays claimed; reconcile_orphaned_steering_claims will resolve it \
             as interrupted on the next restart rather than silently retrying it (AF-678)"
        );
    }
    emit_event(
        state,
        session,
        "message.delivered",
        Some(json!({
            "id": id,
            "via": "steering",
            "mode": if was_mid_turn { "overdue-mid-turn" } else { "at-boundary" },
            "queued_age_s": age as i64,
            "submission": msg,
            "preview": chars_truncate(&redact_secrets(&text), 120),
        })),
        Some(format!("steer-delivered:{id}")),
        "steering",
    )
    .await;
    tracing::info!(session = %session, id = %id, detail = %msg, "steering delivered (reactive)");
    true
}

/// A claimed steering row cannot survive the process that was delivering it
/// (AF-678, same shape as AF-515's scheduler fix). Reconcile on startup: any
/// row still carrying `delivering_since` means the previous process died (or
/// otherwise never finalized) between claiming it and recording the outcome,
/// so its TRUE delivery status is unknown — it may have already reached the
/// pane. Move it to `steering_history` with an `interrupted` outcome and
/// delete it from the queue, rather than clearing the claim and letting it
/// be retried: retrying is exactly the guaranteed-duplicate shape this fix
/// exists to close, and a message that silently drops here is visible in the
/// log and in `steering_history`, which a duplicate typed into a pane is not.
pub(super) struct OrphanedSteeringClaim {
    pub(super) id: String,
    pub(super) session: String,
    pub(super) text: String,
    pub(super) queued_at: f64,
    pub(super) guard: Option<String>,
    pub(super) sender: Option<String>,
}

#[derive(Debug, PartialEq)]
pub(super) enum OrphanLanding {
    Landed,
    Absent,
    Unknown,
}

/// Whitespace-collapsed prefix used to recognise a message in a transcript or
/// pane. Long enough to be specific, short enough to survive a composer that
/// prepends a timestamp or a provider that re-wraps.
pub(super) fn landing_needle(text: &str, chars: usize) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(chars).collect()
}

/// Did this message reach the worker? Reads the worker's current Claude
/// transcript for a user record at or after `queued_at` containing the
/// message, and the pane for it sitting unsubmitted. Unknown when there is no
/// readable transcript (other providers, missing file).
pub(super) fn orphan_landing(session: &str, text: &str, queued_at: f64) -> OrphanLanding {
    let needle = landing_needle(text, 120);
    if needle.len() < 8 {
        return OrphanLanding::Unknown;
    }
    let Some(path) = session_jsonl_path(session) else { return OrphanLanding::Unknown };
    let records = iter_jsonl_tail(&path, 8_000_000);
    if records.is_empty() {
        return OrphanLanding::Unknown;
    }
    if transcript_has_user_text(&records, &needle, queued_at - 60.0) {
        return OrphanLanding::Landed;
    }
    // Pasted but not submitted: re-queueing would type it twice.
    // Exact-match target, so a sibling `amux-<session>-2` is never read instead.
    let pt = crate::backend::tmux::pane_target(&format!("amux-{session}"));
    let pane = std::process::Command::new("tmux")
        .args(["capture-pane", "-p", "-t", &pt, "-S", "-80"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    match pane {
        Some(p) if landing_needle(&p, usize::MAX).contains(&landing_needle(text, 40)) => OrphanLanding::Unknown,
        Some(_) => OrphanLanding::Absent,
        None => OrphanLanding::Unknown,
    }
}

pub(super) fn transcript_has_user_text(records: &[Value], needle: &str, since: f64) -> bool {
    records.iter().any(|r| {
        if r["type"] != "user" {
            return false;
        }
        let ts = r["timestamp"]
            .as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.timestamp_millis() as f64 / 1000.0)
            .unwrap_or(0.0);
        if ts < since {
            return false;
        }
        let content = &r["message"]["content"];
        let text = match content {
            Value::String(s) => s.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        };
        landing_needle(&text, usize::MAX).contains(needle)
    })
}

pub fn reconcile_orphaned_steering_claims(conn: &rusqlite::Connection) -> rusqlite::Result<usize> {
    let orphans: Vec<OrphanedSteeringClaim> = conn
        .prepare(
            "SELECT id, session, text, queued_at, guard, sender FROM steering_queue \
             WHERE delivering_since IS NOT NULL",
        )?
        .query_map([], |r| {
            Ok(OrphanedSteeringClaim {
                id: r.get(0)?,
                session: r.get(1)?,
                text: r.get(2)?,
                queued_at: r.get(3)?,
                guard: r.get(4)?,
                sender: r.get(5)?,
            })
        })?
        .flatten()
        .collect();
    for OrphanedSteeringClaim {
        id,
        session,
        text,
        queued_at,
        guard,
        sender,
    } in &orphans
    {
        // CHECK, DO NOT GUESS (2026-09-26, MSG-69352). A restart mid-delivery
        // used to drop the message outright: an owner's long message to an
        // isolated worker was claimed at 23:43:23, the builder restarted the
        // server that same second, and the row became "interrupted" while the
        // message view read it as delivered. The worker never saw it. The
        // transcript can settle what the claim could not: present means it
        // landed; absent (and not sitting in the composer) means it never did,
        // so it goes back in the queue. Only when neither can be read does the
        // old interrupted outcome stand.
        match orphan_landing(session, text, *queued_at) {
            OrphanLanding::Landed => {
                conn.execute(
                    "INSERT OR REPLACE INTO steering_history(id, session, text, queued_at, delivered_at, outcome, guard, sender) \
                     VALUES(?,?,?,?,?,?,?,?)",
                    rusqlite::params![id, session, redact_secrets(text), queued_at, now_f64(),
                        // "sent" prefix: the 0086 receipt trigger settles the
                        // Messages row as confirmed only for outcomes starting
                        // with it, so any other wording would leave the chip
                        // at "delivery unknown" for a message that landed.
                        "sent: confirmed in the worker's transcript after a restart interrupted the delivery record",
                        guard, sender],
                )?;
                conn.execute("DELETE FROM steering_queue WHERE id=?1", [id])?;
                tracing::info!(steer_id = %id, session = %session, verdict = "steering_orphan_confirmed_delivered",
                    measured = true, n_considered = 1, "restart-orphaned steering message was found in the transcript");
                continue;
            }
            OrphanLanding::Absent => {
                conn.execute("UPDATE steering_queue SET delivering_since=NULL WHERE id=?1", [id])?;
                tracing::warn!(steer_id = %id, session = %session, verdict = "steering_orphan_requeued",
                    measured = true, n_considered = 1,
                    "restart-orphaned steering message is not in the worker's transcript or composer; re-queued for delivery");
                continue;
            }
            OrphanLanding::Unknown => {}
        }
        conn.execute(
            "INSERT OR REPLACE INTO steering_history(id, session, text, queued_at, delivered_at, outcome, guard, sender) \
             VALUES(?,?,?,?,?,?,?,?)",
            rusqlite::params![
                id,
                session,
                redact_secrets(text),
                queued_at,
                now_f64(),
                "interrupted: server restarted before this delivery attempt recorded an outcome",
                guard,
                sender,
            ],
        )?;
        conn.execute("DELETE FROM steering_queue WHERE id=?1", [id])?;
    }
    let settled = settle_interrupted_receipts(conn)?;
    Ok(orphans.len() + settled)
}

/// CROSS JOIN fixes the order: the week's steering rows first. Left to choose,
/// SQLite read every message ever sent, inside the startup write.
pub(crate) const INTERRUPTED_RECEIPTS: &str = "SELECT h.id, h.session, h.text, h.queued_at FROM steering_history h \
             CROSS JOIN cmd_history c ON c.queue_id = h.id \
             WHERE h.outcome LIKE 'interrupted:%' AND c.delivery = 'uncertain' AND h.queued_at >= ?1";

/// Messages a restart already marked "delivery unknown" before the transcript
/// check existed (MSG-69352 is one). Same check, applied to recent
/// `interrupted:` rows whose Messages row is still `uncertain`: found in the
/// transcript settles it as confirmed; missing settles it as `lost`, shown as
/// "not delivered". They are NOT re-sent: a message days old arriving unasked
/// would surprise the worker more than the owner re-sending it would.
pub(super) fn settle_interrupted_receipts(conn: &rusqlite::Connection) -> rusqlite::Result<usize> {
    let since = now_f64() - 7.0 * 86400.0;
    let rows: Vec<(String, String, String, f64)> = conn
        .prepare(
            INTERRUPTED_RECEIPTS,
        )?
        .query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .flatten()
        .collect();
    let mut settled = 0;
    for (id, session, text, queued_at) in rows {
        match orphan_landing(&session, &text, queued_at) {
            OrphanLanding::Landed => {
                conn.execute(
                    "UPDATE steering_history SET outcome=?2 WHERE id=?1",
                    rusqlite::params![id, "sent: confirmed in the worker's transcript after a restart interrupted the delivery record"],
                )?;
                conn.execute(
                    "UPDATE cmd_history SET delivery='queued', submit_verdict='confirmed', \
                     delivered_at=CAST((SELECT delivered_at FROM steering_history WHERE id=?1) * 1000 AS INTEGER) \
                     WHERE queue_id=?1 AND delivery='uncertain'",
                    [&id],
                )?;
                tracing::info!(steer_id = %id, session = %session, verdict = "interrupted_receipt_confirmed",
                    measured = true, n_considered = 1, "an interrupted delivery was found in the transcript; receipt settled as delivered");
            }
            OrphanLanding::Absent => {
                conn.execute(
                    "UPDATE cmd_history SET delivery='lost', submit_verdict=NULL WHERE queue_id=?1 AND delivery='uncertain'",
                    [&id],
                )?;
                tracing::warn!(steer_id = %id, session = %session, verdict = "interrupted_receipt_lost",
                    measured = true, n_considered = 1, "an interrupted delivery is not in the transcript; receipt settled as not delivered");
            }
            OrphanLanding::Unknown => continue,
        }
        settled += 1;
    }
    Ok(settled)
}

// ---------------------------------------------------------------------------
// pipe-pane RECONCILER (AMUX-2671).
//
// `pipe-pane` is attached in start_session and NOWHERE ELSE — there was no
// reconciler anywhere in runtime_jobs. So a pane that loses its writer (it
// died, or the pane predates a writer fix) stays unlogged forever and nothing
// notices: pane_pipe=0 looks identical to a lane that simply has not been
// started. Found on rec-gov — a live `node` agent, 1 child, logging nothing.
//
// SAFETY, from the code rather than assumed: plain `pipe-pane` (NO `-o`) is
// idempotent — tmux closes any existing pipe before running the new command.
// Do NOT add `-o`: it means "only if none exists" but is implemented as
// close-then-decline, i.e. a toggle OFF on an already-piped pane, which once
// silently unlogged 29 of 60 panes.
//
// The writer comes from log_pipe_command() and is never hand-rolled, because
// that function owns the readable/raw capture contract, CR/LF handling,
// rotation, and flush behavior. "Re-arming is safe" is true of the tmux VERB,
// not of an arbitrary command handed to it.
// ---------------------------------------------------------------------------

pub(super) fn pipe_writer_fingerprint() -> String {
    // Stable FNV-1a over the complete generated command. Unlike a hand-maintained
    // version number this changes whenever the embedded writer OR one of its
    // effective runtime knobs changes, so a deployment cannot leave old writer
    // children running indefinitely behind pane_pipe=1.
    let command = log_pipe_command(Path::new("__amux_log_path__"));
    let mut hash = 0xcbf29ce484222325u64;
    for byte in command.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

pub(super) fn pipe_writer_marker_path() -> PathBuf {
    logs_dir().join(".pipe-writer-version")
}

/// Should this pane be re-armed? Pure, so the discriminator is testable without
/// a tmux server — and so the NEGATIVE case is pinned as tightly as the
/// positive one.
///
/// `children == 0` is a BARE SHELL: the tmux session outlived its agent. Piping
/// those would spray shell noise into per-worker logs for lanes that have no
/// worker; 10 of the 11 unpiped panes measured were exactly that (disposable
/// smprobe*/zz-* test lanes) and only ONE was a live agent.
/// Does this server's home own the lane behind an `amux-<name>` pane?
pub(super) fn pane_is_owned(name: &str) -> bool {
    pane_is_owned_in(&sessions_dir(), name)
}

pub(super) fn pane_is_owned_in(sessions: &Path, name: &str) -> bool {
    sessions.join(format!("{name}.env")).is_file()
}

pub(super) fn should_rearm_pipe(pane_pipe: i64, children: usize, writer_changed: bool) -> bool {
    children > 0 && (pane_pipe == 0 || writer_changed)
}

/// One reconciliation pass. Returns how many panes were re-armed — a count, so
/// "the reconciler ran and found nothing" is distinguishable from "it did not
/// run", which is the failure this whole module exists to make visible.
pub async fn pipe_reconcile_tick() -> usize {
    let Some(out) = tmux(&[
        "list-panes",
        "-a",
        "-F",
        "#{session_name} #{pane_pipe} #{pane_pid}",
    ])
    .await
    else {
        return 0; // tmux unreachable: not a reconciliation, and not a pass
    };
    if !out.status.success() {
        return 0;
    }
    let fingerprint = pipe_writer_fingerprint();
    let marker_path = pipe_writer_marker_path();
    let writer_changed = std::fs::read_to_string(&marker_path)
        .map(|value| value.trim() != fingerprint)
        .unwrap_or(true);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut rearmed = 0usize;
    let mut failed = false;
    let mut foreign = 0usize;
    for line in text.lines() {
        let mut f = line.split_whitespace();
        let (Some(sess), Some(pipe), Some(pid)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let Some(name) = sess.strip_prefix("amux-") else {
            continue;
        };
        // Only panes THIS server owns. tmux is shared by every amux server on
        // the machine (a second server with its own AMUX_HOME, a test rig),
        // and that server's marker starts empty, so it read every live pane as
        // "writer changed" and re-pointed 20 real lanes' logs into its own
        // home (2026-09-24). A lane is ours iff our sessions dir has its env.
        if !pane_is_owned(name) {
            foreign += 1;
            continue;
        }
        let pipe: i64 = pipe.parse().unwrap_or(1); // unparsable -> assume piped, never re-arm blind
        let children = tokio::process::Command::new("pgrep")
            .args(["-P", pid])
            .output()
            .await
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().count())
            .unwrap_or(0);
        if !should_rearm_pipe(pipe, children, writer_changed) {
            continue;
        }
        let lp = log_path(name);
        let cmd = log_pipe_for(sess, &lp);
        let pt = pane_target(sess);
        match tmux(&["pipe-pane", "-t", &pt, &cmd]).await {
            Some(result) if result.status.success() => {
                rearmed += 1;
                tracing::warn!(session = %name, children, writer_changed, "re-armed pipe-pane");
            }
            _ => {
                failed = true;
                tracing::error!(session = %name, children, writer_changed, "failed to re-arm pipe-pane");
            }
        }
    }
    if foreign > 0 {
        tracing::debug!(foreign, measured = true, verdict = "pipe_reconcile_foreign_panes_skipped",
            "amux-* panes with no env file in this server's home were left to their owner");
    }
    // Mark the fleet current only after every eligible pane accepted the new
    // writer. A partial failure deliberately retries the migration next tick.
    if writer_changed && !failed {
        if let Err(error) = EnvFile::replace_text(&marker_path, &format!("{fingerprint}\n")) {
            tracing::error!(error = %error, "failed to persist pipe-writer version");
        }
    }
    rearmed
}

/// 60s: a lost pipe is a durable condition, not a race, and this shells out
/// per unpiped pane — polling it hard would cost more than the logging it
/// restores. Named (and pub) so lib.rs registers the cadence it actually
/// sleeps, not a second copy of the number.
pub const PIPE_RECONCILE_SECS: u64 = 60;

/// Background driver.
pub async fn pipe_reconcile_loop() {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(PIPE_RECONCILE_SECS)).await;
        // AMUX-4814: bracket the work; do not stamp a one-shot before it.
        //
        // The old line stamped `registry::tick(...)` BEFORE the tick ran. That
        // is the defect invariants::monitor::one_pass already fixed, and its
        // guard states both halves: the one-shot "sets last_start and last_end
        // to the same instant, so it can neither express a duration nor
        // separate start from finish", and "a tick taken first means a pass
        // that was STARTED, while every reader takes ticks to mean a pass that
        // is DONE".
        //
        // Both bit here. `last_tick_ms` read `never` through 36 ticks, so the
        // only branch in `classify_observed` that can say `slow` was dead for
        // this job, and a tick that merely ran LONG surfaced as `stalled`.
        crate::runtime_jobs::registry::tick_start(
            crate::runtime_jobs::registry::ids::PIPE_RECONCILE,
        );
        match crate::db::interactions::spawn(pipe_reconcile_tick()).await {
            // Only a COMPLETED tick may stamp the end: a panicking tick that
            // still stamped would make a dead reconciler read as a working one.
            Ok(_) => crate::runtime_jobs::registry::tick_end(
                crate::runtime_jobs::registry::ids::PIPE_RECONCILE,
            ),
            Err(e) => tracing::error!(error = %e, "pipe reconcile tick panicked"),
        }
    }
}

/// How often the fleet is swept for rate-limit menus. NOT every steering tick:
/// that is 5s, and a pane capture per running lane across ~113 lanes would be
/// ~22 captures/second forever, paid on the resource the fleet is already
/// contending for.
pub(super) fn rate_limit_sweep_secs() -> f64 {
    crate::environment::process("AMUX_RATE_LIMIT_SWEEP_S")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v >= 10.0)
        .unwrap_or(60.0)
}

/// Stamp (and, unless the policy says otherwise, ANSWER) every lane sitting on a
/// rate-limit menu.
///
/// THE SEND PATH ALONE IS NOT ENOUGH. Detection there only fires when somebody
/// happens to be sending, so a lane that hits its limit with nothing queued is
/// invisible until someone tries to talk to it — which is precisely the state
/// mvs-infra was in. A fleet that only notices a limit when you poke it does not
/// answer "which workers are limited right now", which is the question this
/// exists for.
pub(super) async fn rate_limit_sweep(state: &AppState) -> usize {
    let dir = sessions_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut found = 0usize;
    // One fleet-wide pass, shared with the status derivation — the stuck-
    // composer gate below must agree with derive_status about whether a
    // lane's background agents are live, or a lane reads `active` on the
    // fleet list and `stuck` here in the same breath.
    let sub_activity = crate::api::sessions_legacy::scan_subagent_activity();
    // Only lanes with an explicitly positive durable lifecycle set pay for a
    // transcript read. This periodic arm heals an already-leaked edge even if
    // the worker never emits another hook after a provider-side failure.
    let lifecycle_reconcile = stored_live_subagent_lanes(state);
    // Once per sweep, not per lane: one machine, one signed-in account.
    let account_changed_at = observe_claude_account_change(now_i64());
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("env") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|x| x.to_str()) else {
            continue;
        };
        let cfg = parse_env(name);
        if cfg.get("CC_ARCHIVED") == Some("1") {
            continue;
        }
        // ISOLATED (AMUX-3232): a raw agent gets no status scrape and no
        // rate-limit auto-answer. amux does not press keys into a lane whose
        // whole point is to run untouched. Same skip as archived.
        if env_flag_on(cfg.get("CC_ISOLATED")) {
            continue;
        }
        if !is_running(name).await {
            continue;
        }
        if lifecycle_reconcile.contains(name) {
            let _ = reconcile_terminal_subagents(state, name).await;
        }
        let pane = tmux_capture_live_frame(name).await;

        // RESUME-MODE SELECTOR: amux's to answer (D2; policy set once by the owner
        // 2026-08-19 — "resume from summary", fleet-wide, model-agnostic). The
        // send path also answers it, but only when somebody happens to be
        // sending; after a machine reboot a third of the fleet parks here with
        // nothing queued, which is exactly the sweep's reason to exist. Digit 1,
        // not Enter — see resume_mode_action. Answered means the pane is mid-
        // transition, so skip this lane's remaining state derivation this tick.
        // With the policy `off` we fall through and the selector is stamped
        // input-required below, like any other picker.
        if resume_mode_action() != "off" && is_resume_mode_prompt(&pane) {
            let (key, choice) = resume_mode_answer(name);
            let (ok, msg) = send_keys_op(name, key).await;
            tracing::warn!(session = %name, ok, choice, detail = %msg,
                "swept a resume-mode selector and answered it");
            emit_event(
                state,
                name,
                "session.resume_mode_answered",
                Some(json!({"choice": choice, "ok": ok, "detail": msg, "detected_by": "sweep"})),
                Some(format!("resumemode:{name}:{}", now_i64() / 3600)),
                "status",
            )
            .await;
            if ok {
                continue;
            }
        }

        // ACCOUNT-SWITCH DIALOG (D2, owner request 2026-12-09, AF-1747): a
        // login rotation parks every lane started under the old account here,
        // usually with nothing else queued, so the sweep must answer it. Under
        // the lane's send lock (try_lock: a send in flight answers it itself),
        // since the answer is several keys long. Policy `off` falls through to
        // the input-required stamp below like any other picker.
        if crate::api::account_switch::parse(&pane).is_some() {
            let send_lock = session_send_lock(name);
            if let Ok(_guard) = send_lock.try_lock() {
                if answer_account_switch_prompt(Some(state), name, &pane, "sweep").await == Some(true) {
                    continue;
                }
            };
        }

        // YOLO LANE ON CLAUDE CODE'S rm SAFETY PROMPT (owner, AMUX-5850): the
        // lane already approved every command, and this prompt auto-denies in
        // two minutes. Press 1 (Yes) and log the command. Non-yolo lanes and
        // every other prompt are untouched; AMUX_YOLO_AUTO_YES=0 turns it off.
        if is_yolo_enabled(cfg.get_or("CC_FLAGS", ""), &cfg)
            && crate::api::prompt_block::yolo_auto_yes_on(cfg.get("AMUX_YOLO_AUTO_YES"))
        {
            if let Some(command) = crate::api::prompt_block::yolo_auto_yes_command(&pane) {
                let (ok, msg) = send_keys_op(name, "1").await;
                tracing::warn!(session = %name, ok, detail = %msg, command = %command, measured = true,
                    n_considered = 1, verdict = if ok { "yolo_permission_prompt_approved" } else { "yolo_permission_prompt_approve_failed" },
                    "yolo lane: answered Yes on Claude Code's rm safety prompt (AMUX-5850)");
                emit_event(
                    state,
                    name,
                    "session.yolo_prompt_approved",
                    Some(json!({"ok": ok, "detail": msg, "command": command})),
                    None,
                    "status",
                )
                .await;
                if ok {
                    continue;
                }
            }
        }

        // INPUT-REQUIRED IS A DISTINCT STATE, and the dashboard has always been
        // able to show it (app.js:2405 renders `needs input`, and there is a
        // filter for it) — no lane ever reached it. The fleet listing derives
        // status from self-reports and tmux activity, neither of which can see a
        // PICKER; only a pane capture can, and this sweep is the one place that
        // already pays for one (AMUX-2834).
        //
        // A lane sitting on an AskUserQuestion is BLOCKED ON A HUMAN and is the
        // opposite of idle: nothing will move it, no deadline will force it, and
        // amux must not answer it (typing there rejects the pending tool — the
        // 2026-07-15 kill). Reading as `idle` is exactly backwards, and it hid
        // mvs-infra behind a menu for 400s+ earlier today.
        //
        // A rate-limit menu is EXCLUDED: it is also a selector, but amux owns it
        // and answers it below, so flagging it would ask a human for something
        // nobody needs to decide.
        let selector_now = !is_rate_limit_menu(&pane) && detect_claude_status(&pane) == "waiting";
        let selector_was = meta_i64(&load_meta(name), "input_required_since") > 0;
        if selector_now != selector_was {
            update_meta(
                name,
                &[(
                    "input_required_since",
                    json!(if selector_now { now_i64() } else { 0 }),
                )],
            );
            if selector_now {
                emit_event(
                    state,
                    name,
                    "session.input_required",
                    Some(json!({"detected_by": "sweep"})),
                    Some(format!("inputreq:{name}:{}", now_i64() / 3600)),
                    "status",
                )
                .await;
            }
        }

        // STUCK COMPOSER (AMUX-2904). Genuinely TYPED text sits under `❯`
        // while the main loop is idle and no background agent is live —
        // an Enter that never landed, or a human's committed-but-unsubmitted
        // command. The lane read `idle` throughout, which is how unsubmitted
        // text sits invisible for hours: ghost-rescue presses Enter for
        // amux-prefixed text, but deliberately leaves everything else alone
        // (a false rescue submits a human's half-written thought), and until
        // now "left alone" also meant "invisible". This stamp is the visible
        // half: surface it as `waiting`, decide nothing.
        //
        // MUST go through composer_state().typed(), never a stripped-ANSI
        // read of the ❯ line: Claude Code paints a dim SUGGESTION in the
        // empty composer, and attribute-blind reading of it is exactly the
        // 2026-08-09 incident where 13 idle lanes were reported as holding
        // stuck text ("push it", "continue with the queue", …) and three
        // people pressed Enter on frames with nothing to submit. The
        // composer_state_tests pin that discrimination; this caller inherits
        // it. Text while GENERATING or while agents are hot is the legitimate
        // queue doing its job and is not stamped.
        let agents_live = sub_activity
            .get(name)
            .is_some_and(|m| now_f64() - m < 180.0);
        // A send in flight has pasted text into the composer but not yet
        // pressed Enter or completed verification. Reading that text as
        // "stuck" stamps composer_stuck_since, the dashboard shows
        // "unsubmitted text", and a human may intervene mid-choreography.
        // Skip the stuck check entirely when lane_send_lock is held.
        let send_in_flight = lane_send_lock(name).try_lock().is_err();
        // AGENTS-LIVE GRACE (2026-10-01). An orchestrator almost always has
        // background agents, so the agents_live exemption meant a draft in its
        // composer was NEVER stamped: the owner's "raise shared-spot to 6 including
        // the ci slot" sat unsent in mixpeek-override while MO-3992 waited on
        // him. Text typed while GENERATING is still exempt (the bar check). With
        // agents live but the parent idle, the same text unchanged for
        // AMUX_STUCK_COMPOSER_AGENTS_GRACE_S (default 600) counts as stuck.
        let typed_raw = (!send_in_flight
            && !is_rate_limit_menu(&pane)
            && !selector_now
            && !pane_bar_says_generating(&pane)
            && detect_claude_status(&pane) != "active")
            .then(|| composer_state(&pane).typed().map(|t| t.to_string()))
            .flatten();
        let grace_meta = load_meta(name);
        let grace_s = env_secs_i64("AMUX_STUCK_COMPOSER_AGENTS_GRACE_S", 600);
        let (typed_pending, seen) = agents_grace_decision(
            typed_raw.as_deref(),
            agents_live,
            &meta_str(&grace_meta, "composer_agents_seen_text"),
            meta_i64(&grace_meta, "composer_agents_seen_since"),
            now_i64(),
            grace_s,
        );
        if let Some((text, since)) = seen {
            update_meta(name, &[
                ("composer_agents_seen_text", json!(text)),
                ("composer_agents_seen_since", json!(since)),
            ]);
        }
        let via_agents_grace = typed_pending.is_some() && agents_live;
        let stuck_now = typed_pending.is_some();
        let meta_now = load_meta(name);
        let stuck_was = meta_i64(&meta_now, "composer_stuck_since") > 0;
        if stuck_now != stuck_was {
            let preview = typed_pending
                .as_deref()
                .map(|t| chars_truncate(t, 120))
                .unwrap_or_default();
            let possible_codex_footer_drift =
                stuck_now && pane.lines().any(possible_codex_footer_chrome);
            update_meta(
                name,
                &[
                    (
                        "composer_stuck_since",
                        json!(if stuck_now { now_i64() } else { 0 }),
                    ),
                    (
                        "composer_preview",
                        json!(if stuck_now {
                            preview.clone()
                        } else {
                            String::new()
                        }),
                    ),
                ],
            );
            if stuck_now {
                tracing::warn!(session = %name, preview = %preview, via_agents_grace,
                    possible_codex_footer_chrome = possible_codex_footer_drift,
                    "unsubmitted text is stuck in the composer with no live turn or agents — the lane will read `waiting` until it is submitted or cleared");
                // AMUX-5412: respawn the idle-submit watcher when stuck text
                // is detected with no active watcher. The original watcher is
                // a tokio task that dies on server self-adoption (auto-builder
                // deploy), leaving the message permanently stuck. The dedup
                // set in spawn_direct_draft_idle_submit prevents duplicates.
                // Only amux's own delivery, whole (MSG-123492): a header left by
                // a rewind, or a human's own draft, is not resubmitted.
                if let Some(ref full_text) = typed_pending {
                    let recent = recent_delivery_bodies(state, name);
                    if sweep_may_submit(full_text, &recent) {
                        spawn_direct_draft_idle_submit(name, full_text, now_f64(), 5.0);
                    } else {
                        tracing::warn!(session = %name, preview = %preview, n_considered = recent.len(), measured = true,
                            verdict = "sweep_draft_not_a_delivery",
                            "stuck composer text is not one of amux's recent deliveries to this lane (a fragment or a human draft); not resubmitted");
                    }
                }
                emit_event(
                    state,
                    name,
                    "session.composer_stuck",
                    Some(json!({
                        "preview": preview,
                        "detected_by": "sweep",
                        "possible_codex_footer_chrome": possible_codex_footer_drift,
                    })),
                    Some(format!("composerstuck:{name}:{}", now_i64() / 3600)),
                    "status",
                )
                .await;
            }
        }

        let records = if provider_of(&cfg) == "claude" {
            session_jsonl_path(name).map(|p| iter_jsonl_tail(&p, 256 * 1024)).unwrap_or_default()
        } else {
            Vec::new()
        };
        let transcript_reset = transcript_rate_limit(&records);
        // An ordinary API error the turn ended on: stamp it so the session
        // list reads `api_error` (sessions_legacy), clear it once anything
        // newer lands. Same stamp-in-sweep, read-in-list shape as the picker.
        let api_error = transcript_api_error(&records);
        let since = meta_i64(&load_meta(name), "api_error_since");
        match (&api_error, since > 0) {
            (Some(kind), false) => {
                update_meta(name, &[("api_error_since", json!(now_i64())), ("api_error_code", json!(kind))]);
                tracing::warn!(session = %name, kind = %kind, verdict = "api_error_turn_end",
                    "the worker's last turn ended on an API error; it needs a retry or continue");
            }
            (None, true) => update_meta(name, &[("api_error_since", json!(0)), ("api_error_code", json!(""))]),
            _ => {}
        }
        let observation = observe_claude_limit_with(
            &pane,
            meta_i64(&load_meta(name), "rate_limited_until"),
            chrono::Local::now(),
            transcript_reset,
        );
        // A CODEX worker at its usage limit. Every detector above reads
        // Claude's wording, so a limited Codex lane read idle: no stamp, no
        // dispatch hold, no reset. The screen says it is limited; Codex's own
        // rollout says until when.
        let observation = observation.or_else(|| {
            codex_sweep_observation(
                &provider_of(&cfg),
                &pane,
                meta_i64(&load_meta(name), "rate_limited_until"),
                now_i64(),
                || {
                    let rollout = codex_rollout_path(name);
                    let lines = rollout
                        .as_ref()
                        .map(|p| iter_jsonl_tail(p, 1024 * 1024))
                        .unwrap_or_default();
                    let reset = codex_rollout_limit_reset(&lines);
                    // The snapshots read, so a rollout with none reads as
                    // that rather than as one healthy snapshot.
                    let snapshots = lines
                        .iter()
                        .filter(|l| {
                            l.pointer("/payload/type").and_then(Value::as_str) == Some("token_count")
                        })
                        .count();
                    if reset.is_none()
                        && crate::log_dedupe::first_this_bucket(
                            &format!("codex-limit-no-reset:{name}"),
                            crate::log_dedupe::hour_bucket(now_f64()),
                        )
                    {
                        tracing::warn!(session = %name, rollout_resolved = rollout.is_some(),
                            measured = rollout.is_some(), n_considered = snapshots,
                            verdict = "codex_limit_reset_unknown",
                            "Codex shows its usage limit but its rollout names no reset; the lane is not stamped limited without a clock");
                    }
                    reset
                },
            )
        });
        // AUTOMATIC RESUME (AMUX-5235): decided here, before the stamps below
        // move, so the account rule reads the `since` of a limit that predates
        // this tick. See `auto_resume_decision`.
        if provider_of(&cfg) == "claude" {
            let meta = load_meta(name);
            let last_key = meta_str(&meta, "auto_resume_for");
            // Background agents a limit or a logout killed (gs12 review
            // finding 1). Listed in the continuation, and a reason to resume
            // on their own once their stop is over. `agents_listed_until`
            // keeps one wave from being repeated in every later resume.
            let (killed, notes_considered) = super::super::agent_limit_resume::limit_killed_agents(
                &records,
                meta_i64(&meta, "agents_listed_until"),
            );
            let killed_over: Vec<_> = killed
                .iter()
                .filter(|k| super::super::agent_limit_resume::kill_is_over(k, now_i64(), account_changed_at))
                .cloned()
                .collect();
            // When this lane's limit was hit: the transcript record's own time,
            // which a re-stamp cannot move, else the sweep's first sighting.
            let limit_hit_at = transcript_rate_limit_hit_at(&records)
                .unwrap_or_else(|| meta_i64(&meta, "rate_limited_since"));
            let inputs = AutoResumeInputs {
                enabled: auto_resume_enabled(name) && !lane_is_paused(name),
                idle: !send_in_flight && (auto_resume_pane_idle(&pane, agents_live) || failed_foreground_at_boundary(&pane, api_error.as_deref()) || expired_limit_foreground_at_boundary(&pane, observation.as_ref(), api_error.as_deref(), now_i64())
                    || switched_limit_foreground_at_boundary(&pane, observation.as_ref(), api_error.as_deref(), limit_hit_at, account_changed_at)),
                now: now_i64(),
                limit: observation.as_ref(),
                limited_since: match meta_i64(&meta, "rate_limited_since") {
                    0 => 0,
                    since => since.min(limit_hit_at.max(1)),
                },
                account_changed_at,
                api_error: api_error.as_deref(),
                api_error_since: meta_i64(&meta, "api_error_since"),
                last_key: &last_key,
                api_window_start: meta_i64(&meta, "auto_resume_api_window_start"),
                api_count: meta_i64(&meta, "auto_resume_api_count"),
                agents_over_at: killed_over.iter().map(|k| k.at).max().unwrap_or(0),
                limit_lift_at: meta_i64(&meta, LIMIT_LIFT_KEY),
            };
            match auto_resume_decision(&inputs) {
                AutoResume::Nothing => {}
                AutoResume::Hold { reason, key, why } => {
                    if meta_str(&meta, "auto_resume_held_for") != key {
                        update_meta(name, &[("auto_resume_held_for", json!(key))]);
                        tracing::info!(target: "amux::usage_reset", session = %name, reason, key = %key,
                            why, verdict = "auto_resume_held",
                            "a resumable stop was found but amux is not sending continue");
                    }
                }
                AutoResume::Send { reason, key } => {
                    // Persist the continuation before its causal metadata. A
                    // crash before enqueue must rediscover the stop; a crash
                    // after enqueue adopts the same queue/history identity.
                    let guard = format!("auto-resume:{key}");
                    let identity = format!("auto-resume:{name}:{key}");
                    tracing::info!(session = name, reason, key, measured = true, n_considered = 1,
                        verdict = "auto_resume_staging", "staging a durable continuation before its resume stamp");
                    let already_persisted = state.store.read_async({
                        let identity = identity.clone();
                        move |conn| Ok(conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM steering_queue WHERE id=?1 UNION ALL SELECT 1 FROM steering_history WHERE id=?1)",
                            [identity], |row| row.get::<_, bool>(0))?)
                    }).await.unwrap_or(false);
                    // Stable transport identities must not exempt a new resume
                    // from the ordinary per-card gate. Adopting a persisted one
                    // is not another nudge, and must not charge it twice.
                    if !already_persisted && super::super::runner::applies(&guard, None) {
                        let gate = if reason == "account_changed" {
                            super::super::runner::gate_after_account_change(&state.store, name, &guard, "continue").await
                        } else {
                            super::super::runner::gate(&state.store, name, &guard, "continue").await
                        };
                        if let Err(why) = gate {
                            tracing::warn!(session = name, reason, key, why, verdict = "auto_resume_refused",
                                "continuation not queued; the stop remains discoverable");
                            continue;
                        }
                    }
                    // The dead agents ride along with whichever stop is being
                    // resumed (the worker's own limit, an API error, or
                    // theirs), but only those whose own stop is over: an
                    // agent relaunched into a limit that has not reset dies
                    // again at once.
                    let listed = &killed_over;
                    let window_pct = super::super::agent_limit_resume::fresh_window_pct();
                    let text = super::super::agent_limit_resume::resume_text("continue", listed, window_pct, name);
                    let queued = match steer_enqueue_idempotent_report(state, name, &text, &guard, "", &identity).await {
                        Ok(queued) => queued,
                        Err(why) => {
                            tracing::warn!(session = name, reason, key, why, verdict = "auto_resume_refused",
                                "continuation not queued; no resume key was stamped");
                            continue;
                        }
                    };
                    let mut updates = vec![("auto_resume_for", json!(key))];
                    if let Some(newest) = listed.iter().map(|k| k.at).max() {
                        updates.push(("agents_listed_until", json!(newest)));
                    }
                    if reason == "api_error" {
                        let (start, count) = if inputs.now - inputs.api_window_start < AUTO_RESUME_API_WINDOW_S {
                            (inputs.api_window_start, inputs.api_count + 1)
                        } else {
                            (inputs.now, 1)
                        };
                        updates.extend([
                            ("auto_resume_api_window_start", json!(start)),
                            ("auto_resume_api_count", json!(count)),
                        ]);
                    } else if reason == "account_changed" || reason == "limit_lifted" {
                        // Release the former account's future clock in the
                        // same atomic metadata update as the accepted identity.
                        // Usage resets retain their passed clock for transport.
                        updates.extend([
                            ("rate_limited_since", json!(0)),
                            ("rate_limited_until", json!(0)),
                            ("rate_limited_by", json!("")),
                            ("rate_limited_weekly", json!(false)),
                        ]);
                    }
                    update_meta(name, &updates);
                    let verdict = "auto_resume_queued";
                    tracing::warn!(target: "amux::usage_reset", session = name, reason, key, queue_id = %queued.id,
                        disposition = ?queued.disposition, verdict, killed_agents_listed = listed.len(),
                        agent_notifications_considered = notes_considered, window_pct = ?window_pct,
                        "continuation accepted by the durable consumer; terminal submission has its own receipt");
                    emit_event(
                        state,
                        name,
                        "session.auto_resumed",
                        Some(json!({"reason": reason, "key": key, "verdict": verdict,
                            "killed_agents_listed": listed.iter().map(|k| k.id.clone()).collect::<Vec<_>>(),
                            "submission": "deferred", "queue_id": queued.id,
                            "disposition": format!("{:?}", queued.disposition)})),
                        Some(format!("auto-resume:{name}:{key}")),
                        "rate-limit",
                    )
                    .await;
                    continue;
                }
            }
        }
        let Some(observation) = observation else {
            // Neither the menu nor the credit banner is on screen: clear the stamp.
            // Presence-based, and both signals are footer/menu-scoped, so scrollback
            // ABOUT limits never flags and a lane clears as soon as its banner goes.
            if meta_i64(&load_meta(name), "rate_limited_since") > 0 {
                // Clear the reset time with the flag it qualifies. A stale
                // `rate_limited_until` beside a cleared `since` is a lane that
                // reads as "limited until 8:30pm" while it is already working.
                update_meta(
                    name,
                    &[
                        ("rate_limited_since", json!(0)),
                        ("rate_limited_until", json!(0)),
                        ("rate_limited_by", json!("")),
                        ("rate_limited_weekly", json!(false)),
                        ("rate_limit_resume_announced_for", json!(0)),
                    ],
                );
            }
            continue;
        };
        found += 1;
        let observed_now = now_i64();
        let menu = observation.menu;
        let reset = observation.reset_at;
        if meta_i64(&load_meta(name), "rate_limited_until") != reset {
            update_meta(name, &[("rate_limited_until", json!(reset))]);
        }
        // WHICH KIND OF LIMIT, PERSISTED (MC-1458). This loop already knows:
        // `menu` is the usage-limit selector, which CARRIES a reset time, and
        // the credit banner is a cap that has none. Until now that fact went
        // only into the `session.rate_limited` event payload as `detected_by`
        // and was dropped, so every downstream reader saw the same
        // `rate_limited_until = 0` for both and could not tell "no clock exists"
        // from "a clock exists and amux failed to read it".
        //
        // The cost was a card that pointed at real code on evidence that cannot
        // indicate the fault: the steering silent-detector told readers a zero
        // meant "the banner wording changed and `parse_rate_limit_reset` needs
        // it", which is true only in the menu case and wrong in the far more
        // common cap case. Written on EVERY tick, not only on first detection,
        // because a lane can move from a cap to a session limit without the
        // stamp clearing in between.
        let kind = observation.kind;
        if meta_str(&load_meta(name), "rate_limited_by") != kind {
            update_meta(name, &[("rate_limited_by", json!(kind))]);
        }
        // WEEKLY OR NOT, PERSISTED. The list has always projected
        // `rate_limit_weekly` from this key and the dashboard badge reads it
        // ("Weekly limit until ..."), but nothing wrote it, so the badge never
        // showed. Written every tick for the same reason as `rate_limited_by`.
        let weekly = is_weekly_limit(&pane, reset, observed_now);
        if load_meta(name).get("rate_limited_weekly").and_then(|v| v.as_bool()) != Some(weekly) {
            update_meta(name, &[("rate_limited_weekly", json!(weekly))]);
        }
        if meta_i64(&load_meta(name), "rate_limited_since") == 0 {
            update_meta(
                name,
                &[
                    ("rate_limited_since", json!(now_i64())),
                    ("rate_limited_model", json!(cfg.get_or("CC_MODEL", ""))),
                ],
            );
            emit_event(
                state,
                name,
                "session.rate_limited",
                Some(json!({"detected_by": kind, "reset_at": reset})),
                Some(format!("rl:{name}:{}", now_i64() / 3600)),
                "rate-limit",
            )
            .await;
        }
        // The provider's reset re-opens the existing delivery primitive, so
        // queued messages and durable tasks resume without a bespoke ninth
        // queue. We deliberately do not type here: Claude's own banner says it
        // continues automatically, and injecting Enter into a turn that
        // restarted between capture and send corrupts the user's input. The
        // normal delivery path does the boundary check.
        //
        // That covers a lane with something QUEUED. A lane with nothing queued
        // (a goal Claude paused on the limit) stayed idle past its reset until a
        // human typed "continue" (2026-09-26); `auto_resume_decision` above now
        // sends that one "continue" once the grace after reset has passed.
        if reset > 0
            && reset <= observed_now
            && meta_i64(&load_meta(name), "rate_limit_resume_announced_for") != reset
        {
            update_meta(name, &[("rate_limit_resume_announced_for", json!(reset))]);
            tracing::info!(
                target: "amux::usage_reset",
                verdict = "delivery_gate_open",
                session = %name,
                reset_at = reset,
                "Claude usage reset passed; queued messages and board work may continue"
            );
            emit_event(
                state,
                name,
                "session.rate_limit_reset",
                Some(json!({
                    "reset_at": reset,
                    "verdict": "delivery_gate_open",
                    "detected_by": "sweep",
                })),
                Some(format!("rl-reset:{name}:{reset}")),
                "rate-limit",
            )
            .await;
        }
        // Answer ONLY the interactive menu (a banner has no selector, and a stray
        // Enter into a working lane injects a newline). The presence-based clear
        // above handles everything else.
        if menu && rate_limit_action() != "off" {
            let (ok, msg) = send_keys_op(name, "Enter").await;
            tracing::warn!(session = %name, ok, detail = %msg, "swept a rate-limit menu — answered 'stop and wait'");
        }
    }
    found
}

/// Tell a worker, once, that a wait loop it started can never finish (#572).
/// The listing finds the loops (`recount_waits`); this queues one message per
/// distinct set of held loops under a stable id, so the same set is never
/// reported twice, a restart adopts the queued or delivered row, and amux never
/// ends the loop itself. Isolated workers get nothing: the enqueue chokepoint
/// refuses amux automation into them, and this says so once.
pub(crate) async fn notify_held_wait_loops(state: &AppState) -> usize {
    static SENT: std::sync::LazyLock<std::sync::Mutex<std::collections::BTreeSet<String>>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let mut queued = 0;
    for (session, loops) in super::super::sessions_legacy::take_held_wait_loops() {
        let Some((id, text)) = super::super::sessions_legacy::held_wait_loop_notice(&session, &loops) else {
            continue;
        };
        if SENT.lock().map(|s| s.contains(&id)).unwrap_or(false) {
            continue;
        }
        let longest_h = loops.iter().map(|h| h.waited_s).max().unwrap_or(0) as f64 / 3600.0;
        if session_is_isolated(&session) {
            if SENT.lock().map(|mut s| s.insert(id.clone())).unwrap_or(false) {
                tracing::info!(session = %session, loops = loops.len(), longest_h, measured = true, n_considered = loops.len(),
                    verdict = "wait_loop_held_not_told_isolated",
                    "wait loops that can never finish; the worker is isolated, so amux sends it nothing");
            }
            continue;
        }
        match steer_enqueue_idempotent_report(state, &session, &text, "wait-loop-held", "", &id).await {
            Ok(r) => {
                if let Ok(mut s) = SENT.lock() {
                    s.insert(id.clone());
                }
                if r.disposition == StableEnqueueDisposition::New {
                    queued += 1;
                }
                tracing::warn!(session = %session, queue_id = %r.id, disposition = ?r.disposition, loops = loops.len(),
                    longest_h, measured = true, n_considered = loops.len(), verdict = "wait_loop_held_told",
                    "told the worker its wait loops hold each other and can never finish; ending them is left to it");
            }
            Err(why) => {
                if let Ok(mut s) = SENT.lock() {
                    s.insert(id.clone());
                }
                tracing::warn!(session = %session, why, loops = loops.len(), measured = true, n_considered = loops.len(),
                    verdict = "wait_loop_held_not_told", "the message about held wait loops was refused");
            }
        }
    }
    queued
}

/// Background driver. Spawned from lib.rs; ticks every STEER_TICK_SECS.
pub async fn steer_deliver_loop(state: AppState) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(STEER_TICK_SECS)).await;
        // AMUX-4828: bracket the pass rather than stamping a one-shot before it.
        // The one-shot writes no duration, so `classify_observed`'s only `slow`
        // branch was dead for this job and a long tick could only present as
        // `ok` or `stalled`. tick_end is in the Ok arm only, so a panicking
        // delivery tick cannot read as a working one.
        crate::runtime_jobs::registry::tick_start(
            crate::runtime_jobs::registry::ids::STEER_DELIVER,
        );
        // A panic in one tick must not kill delivery for the whole fleet.
        let st = state.clone();
        match crate::db::interactions::spawn(async move { steer_deliver_tick(&st).await }).await {
            Ok(_) => crate::runtime_jobs::registry::tick_end(
                crate::runtime_jobs::registry::ids::STEER_DELIVER,
            ),
            Err(e) => tracing::warn!(error = %e, "steering delivery tick panicked"),
        }
        notify_held_wait_loops(&state).await;
        // Time-gated so the 5s steering cadence does not become a 5s fleet-wide
        // pane capture (AMUX-2820).
        let due = {
            static LAST: std::sync::OnceLock<std::sync::Mutex<f64>> = std::sync::OnceLock::new();
            let cell = LAST.get_or_init(|| std::sync::Mutex::new(0.0));
            let mut g = cell.lock().unwrap();
            if now_f64() - *g >= rate_limit_sweep_secs() {
                *g = now_f64();
                true
            } else {
                false
            }
        };
        if due {
            let st2 = state.clone();
            if let Err(e) =
                crate::db::interactions::spawn(async move { rate_limit_sweep(&st2).await }).await
            {
                tracing::warn!(error = %e, "rate-limit sweep panicked");
            }
        }
        // AMUX-5236: promised-next-step nudges, on their own time gate. Only
        // idle lanes with a recorded, un-nudged promise are read.
        let promise_due = {
            static LAST: std::sync::OnceLock<std::sync::Mutex<f64>> = std::sync::OnceLock::new();
            let cell = LAST.get_or_init(|| std::sync::Mutex::new(0.0));
            let mut g = cell.lock().unwrap_or_else(|e| e.into_inner());
            if now_f64() - *g >= super::super::promise_nudge::PROMISE_SWEEP_SECS {
                *g = now_f64();
                true
            } else {
                false
            }
        };
        if promise_due {
            let st3 = state.clone();
            if let Err(e) = crate::db::interactions::spawn(async move {
                super::super::promise_nudge::promise_sweep(&st3).await
            })
            .await
            {
                tracing::warn!(error = %e, "promise sweep panicked");
            }
        }
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        // Fleet-wide cross-group default (AMUX-4018). GET is open; PUT is
        // owner-only, enforced in the handler.
        .route(
            "/api/config/cross-group",
            axum::routing::get(get_cross_group_config).put(put_cross_group_config),
        )
        // Fleet-wide board-drain default.  Per-worker/group values still win,
        // but this is the operator control for "all workers on by default".
        .route(
            "/api/config/board-drain",
            axum::routing::get(get_board_drain_config).put(put_board_drain_config),
        )
        .route("/api/sessions/{name}", any(session_root_handler))
        // A WARN nobody can query is the same gap one layer out: this is
        // where a sweep or an autofix loop asks "did anything get delivered
        // twice, and to whom" without grepping a pane log.
        .route(
            "/api/debug/duplicate-deliveries",
            axum::routing::get(debug_duplicate_deliveries),
        )
        // AF-510: the fleet-wide needs:you digest producer. Read-only, no
        // channel wired to it — see the handler doc comment.
        .route(
            "/api/debug/needsyou-digest",
            axum::routing::get(debug_needsyou_digest),
        )
        .route("/api/sessions/{name}/{*verb}", any(session_verb_handler))
        // Why steering is or is not moving. See `steering_debug`.
        .route("/api/debug/steering", axum::routing::get(steering_debug))
        // CANONICAL SPELLING, same dispatcher. `/api/sessions/*` is exempt from
        // the alias layer (aliases.rs: the bare list has a dedicated shape
        // handler and the verbs used to proxy to Python), so nothing was
        // rewriting `/api/workers/<n>/<verb>` onto these — the canonical name
        // for the verbs simply did not exist, and only the legacy one answered.
        //
        // That is not cosmetic: the INSTALLED `amux send` posts to
        // /api/workers/<n>/send. Against Python it worked; after the cutover it
        // got 405 and the CLI fell back to RAW TMUX KEYSTROKES — unstamped,
        // unaudited, delivery unverified. So every session's `amux send` lost
        // the origin stamp that AMUX-1768 exists to provide and that CLAUDE.md
        // instructs every session to rely on ("provenance comes from the server
        // stamp, not the text"). Two long inter-session messages were confirmed
        // LOST through that fallback the same afternoon.
        //
        // Fixed server-side rather than in the CLI deliberately: a CLI fix only
        // reaches machines that reinstall, while the route fixes every already
        // installed copy at once (ethos rule 1 — capability has to actually
        // reach everyone, not just exist).
        // /api/workers/{name}/{*verb} RETIRED 2026-08-28 (AF-204). Kept in
        // history rather than silently dropped, because the reason it existed is
        // still true: the INSTALLED `amux send` posts to /api/workers/<n>/send,
        // and after the python cutover that 405'd and the CLI fell back to raw
        // tmux keystrokes — unstamped, unaudited, two long messages confirmed
        // lost the same afternoon. That is why send was PROMOTED (AF-202) rather
        // than left to a wildcard. Every verb any caller reaches by this spelling
        // now has its own route in api/workers.rs; measured repo-wide before the
        // deletion, they were peek, send, start, stop and dead-letters.
        //
        // The wildcard is what made the surface unable to answer "is this
        // capability implemented": an unrouted verb returned whatever it returned
        // instead of 404ing. Everything it used to serve is still reachable at
        // /api/sessions/{name}/{verb} below — aliases.rs:82 exempts that path
        // from the alias layer, so this deletion changes the SPELLING only.
        // Long prompts ride /send bodies; axum's 2MB default is Python's cap
        // too (none), so disable rather than invent one.
        .layer(axum::extract::DefaultBodyLimit::disable())
}

pub(super) async fn session_root_handler(
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: axum::body::Bytes,
) -> Response {
    dispatch(state, name, String::new(), method, headers, q, body).await
}

pub(super) async fn session_verb_handler(
    State(state): State<AppState>,
    AxumPath((name, verb)): AxumPath<(String, String)>,
    method: Method,
    headers: HeaderMap,
    RawQuery(q): RawQuery,
    body: axum::body::Bytes,
) -> Response {
    dispatch(state, name, verb, method, headers, q, body).await
}

// A RENAMED WORKER'S OLD NAME STILL REACHES IT (2026-11-06). `workflows` was
// renamed to `contoso`; a phone that still had `workflows` open sent two messages
// to /api/sessions/workflows/send, both answered "session not found", and its
// outbox showed "the worker did not accept it" with a Send again that retried
// the same dead name. The rename journal (`session.renamed` {old,new}) already
// records every rename durably, so an address that names no worker but names a
// retired one is followed to the worker it became. A real worker always wins:
// the follow runs only when no worker holds the name. Changes to the worker
// itself (delete, archive, rename, config) are NOT followed; they answer 404
// with `renamed_to`, so nothing destructive lands on a worker by an old name.
pub(super) async fn dispatch(
    state: AppState,
    name: String,
    verb: String,
    method: Method,
    headers: HeaderMap,
    q: Option<String>,
    body_bytes: axum::body::Bytes,
) -> Response {
    let Some(current) = renamed_target(&state, &name).await else {
        return dispatch_named(state, name, verb, method, headers, q, body_bytes).await;
    };
    let action = verb.split('/').next().unwrap_or("");
    if rename_follow_refused(&method, action) {
        tracing::info!(old = %name, new = %current, %action, method = %method.as_str(),
            measured = true, n_considered = 1, verdict = "renamed_name_not_followed",
            "a change to a worker addressed by its old name was refused; the caller must use the current name");
        return jresp(
            StatusCode::NOT_FOUND,
            json!({"error": format!("worker '{name}' was renamed to '{current}'; address it by its current name"),
                   "renamed_to": current}),
        );
    }
    tracing::info!(old = %name, new = %current, %action, method = %method.as_str(),
        measured = true, n_considered = 1, verdict = "renamed_name_followed",
        "a request to a renamed worker's old name was served by the worker it became");
    let mut resp = dispatch_named(state, current.clone(), verb, method, headers, q, body_bytes).await;
    if let Ok(v) = axum::http::HeaderValue::from_str(&current) {
        resp.headers_mut().insert("x-amux-renamed-to", v);
    }
    resp
}

/// Requests that change the worker itself, rather than talk to it or read it.
pub(super) fn rename_follow_refused(method: &Method, action: &str) -> bool {
    *method == Method::DELETE
        || *method == Method::PATCH
        || matches!(action, "delete" | "archive" | "unarchive" | "rename" | "duplicate" | "restore")
}

/// The worker a retired name now belongs to, when no worker holds that name.
pub(crate) async fn renamed_target(state: &AppState, name: &str) -> Option<String> {
    if name.is_empty()
        || env_path(name).exists()
        || super::super::chat_worker::companion_parent(name).is_some()
    {
        return None;
    }
    let wanted = name.to_string();
    state
        .store
        .read_async(move |conn| {
            Ok(rename_successors(conn, &|n: &str| env_path(n).exists()).remove(&wanted))
        })
        .await
        .ok()
        .flatten()
}

/// Whether the rename journal leads from `origin` to `name` (through any
/// chain). Existence is judged only at the end of the chain, against `name`.
pub(crate) fn origin_renamed_to(conn: &rusqlite::Connection, origin: &str, name: &str) -> bool {
    rename_successors(conn, &|n: &str| n == name).get(origin).map(String::as_str) == Some(name)
}

/// Every retired worker name mapped to the worker it became, from the rename
/// journal. A chain (a -> b -> c) resolves to its end; a name a worker holds
/// today is never in the map (a real worker wins); a chain that ends at no
/// worker (deleted since) is dropped rather than pointing at nothing.
pub(crate) fn rename_successors(
    conn: &rusqlite::Connection,
    exists: &dyn Fn(&str) -> bool,
) -> BTreeMap<String, String> {
    let mut next: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(mut stmt) = conn
        .prepare("SELECT data FROM session_events WHERE type='session.renamed' ORDER BY id")
    {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, Option<String>>(0)) {
            for data in rows.flatten().flatten() {
                let Ok(v) = serde_json::from_str::<Value>(&data) else { continue };
                let (Some(old), Some(new)) = (
                    v.get("old").and_then(Value::as_str),
                    v.get("new").and_then(Value::as_str),
                ) else {
                    continue;
                };
                if !old.is_empty() && !new.is_empty() && old != new {
                    next.insert(old.to_string(), new.to_string());
                }
            }
        }
    }
    let mut out = BTreeMap::new();
    for old in next.keys() {
        if exists(old) {
            continue;
        }
        let mut cur = old.as_str();
        let mut seen = std::collections::HashSet::from([cur]);
        while let Some(n) = next.get(cur) {
            if !seen.insert(n.as_str()) {
                break;
            }
            cur = n.as_str();
            if exists(cur) {
                break;
            }
        }
        if cur != old && exists(cur) {
            out.insert(old.clone(), cur.to_string());
        }
    }
    out
}

/// GET /api/session-renames: every retired worker name and the worker it
/// became, so a client can rewrite the names it stored (open view, outbox,
/// drafts, orders) instead of addressing a worker that is gone.
pub async fn session_renames(State(state): State<AppState>) -> Response {
    let map = state
        .store
        .read_async(|conn| Ok(rename_successors(conn, &|n: &str| env_path(n).exists())))
        .await
        .unwrap_or_default();
    j200(json!({"renames": map, "measured": true, "n_considered": map.len()}))
}

pub(super) async fn dispatch_named(
    state: AppState,
    name: String,
    verb: String,
    method: Method,
    headers: HeaderMap,
    q: Option<String>,
    body_bytes: axum::body::Bytes,
) -> Response {
    // Python's route regex allows exactly action(/subid); deeper nesting 404s.
    let mut parts = verb.splitn(3, '/');
    let action = parts.next().unwrap_or("").to_string();
    let subid = parts.next().unwrap_or("").to_string();
    if parts.next().is_some() {
        return not_found();
    }
    // Rust-managed worker? Its LIFECYCLE verbs are the modern API's (kept from
    // the retired proxy's guard — a legacy-path call gets a pointer, never a
    // silent 404).
    //
    // But the pointer only helps when the modern API actually implements the
    // verb, and for `peek`/`send` it did not: `/api/workers` mounted exactly
    // `/`, `/{id}`, `/{id}/start`, `/{id}/stop`, `/{id}/peek`, so a send fell
    // through to THIS dispatcher and answered 501 naming itself — a pointer at
    // the path that just refused. The dashboard reaches every session verb by
    // name through `/api/sessions/<name>/…`, so peek rendered blank and no
    // prompt could be delivered to any worker in the store, herdr or tmux;
    // `amux send` posts to `/api/workers/<name>/send` and hit the same wall,
    // and its 501 carries an `error` field, so the CLI classified it as
    // "server understood and refused" and did not retry.
    //
    // These two verbs are implemented HERE and nowhere else — origin stamping
    // (AMUX-1768), cross-group scoping, msg_id idempotency, board capture and
    // the delivery verdict all live in `send_post`. So they fall through, and
    // everything else keeps the pointer until it has a modern home.
    //
    // `send` now HAS a canonical route (`POST /api/workers/{id}/send`), and the
    // sentence above still holds: that route resolves its target and calls
    // `send_post`, so promoting the spelling did not add an implementation. The
    // exemption is what keeps the OTHER spelling working — the SPA sends from
    // ~16 call sites, all of them `/api/sessions/<name>/send` — and removing
    // `send` from this list would hand every one of them the pointer instead.
    // The list shrinks when a verb's legacy spelling has no callers left, not
    // when it gains a modern route.
    //
    // `duplicate` joins them on the SAME rule, not as an exception to it: it is
    // implemented here and has no modern home (there is no
    // `POST /api/workers/{id}/duplicate`), so a store-managed worker asking to
    // be duplicated was being handed a pointer to a route that does not
    // implement the verb.
    //
    // ITS PRECONDITION IS NOW MET, which is the only reason this line may
    // change. #137 (@tsukimiya) filed the ordering explicitly: exempting
    // `duplicate` is precisely what makes an unregistered twin reachable, so
    // the exemption had to wait for the registration. `register_twin` writes
    // the `_amux_workers` row before either verb returns, and rolls the copied
    // env file back if it cannot — so promoting no longer ships a route that
    // mints sessions `/api/workers` cannot see. Reversing this order re-opens
    // the defect; the doc records the same ordering.
    //
    // `steer` joins on the same rule as `send`: `/api/workers/{id}/steer`
    // resolves its target and calls the same `steer_history_verb` and
    // `steer_mutate` this dispatcher does, and the SPA steers from five call
    // sites, all `/api/sessions/<name>/steer`. Without it a store-managed
    // worker answered 501 to the dashboard's steer and to Converse's
    // tell_worker(via steer) and the MCP ask tool (land review, 12-15).
    const NATIVE_ONLY_HERE: [&str; 4] = ["peek", "send", "duplicate", "steer"];
    if !NATIVE_ONLY_HERE.contains(&action.as_str()) {
        let worker_name = name.clone();
        let is_rust_worker = match state
            .store
            .read_async(move |conn| {
                Ok(crate::db::queries::get_worker(conn, &worker_name)?.is_some())
            })
            .await
        {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(session = %name, %action, %error, verdict = "session_route_unmeasured");
                return jresp(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error":"worker routing lookup unavailable; command not executed"}),
                );
            }
        };
        if is_rust_worker {
            return jresp(
                StatusCode::NOT_IMPLEMENTED,
                json!({
                    "error": "rust-managed worker — use /api/workers",
                    "worker": name,
                    "hint": format!("/api/workers/{name}"),
                }),
            );
        }
    }
    let qs = parse_qs(q.as_deref().unwrap_or(""));
    let body: Value = match parse_body(&body_bytes) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                session = %name,
                method = %method.as_str(),
                action = %action,
                // REDACTED, because this is the one body most likely to hold a
                // credential. A malformed POST to /send carries message text,
                // and every other path in this file runs that text through
                // redact_secrets before it reaches a log, a history row or an
                // event preview. An unredacted sample here would be the one
                // hole in that convention, and it would be written by the
                // failure path nobody reads until something has gone wrong.
                body_sample = %redact_secrets(
                    &String::from_utf8_lossy(&body_bytes[..body_bytes.len().min(100)])
                ),
                parse_error = %e,
                "malformed_request_body: JSON parsing failed"
            );
            return jresp(StatusCode::BAD_REQUEST, json!({"error": e}));
        }
    };
    // Validate session exists (py:74882) — for every action, share included.
    // ONE exception: a RETRY of a partially-completed rename addresses the
    // OLD name after its env file already moved; admit it so the convergent
    // cascade can finish the remainder (owner addendum, AMUX-2598).
    // A worker's Chat tab (`<worker>@chat`) is not a worker; its few routes
    // are served by the chat module (AMUX-5350 redesign, 2026-09-30).
    // A sidecar (`<worker>@sc-<id>`) is not a worker either: the worker view's
    // composer and keys reach it here (api/sidecars.rs session_route).
    if let Some((worker, id)) = super::super::sidecars::parse_key(&name) {
        return super::super::sidecars::session_route(&state, &headers, worker, id, method == Method::POST, &action, qs_get(&qs, "msg_id"), &body).await;
    }
    if super::super::chat_worker::companion_parent(&name).is_some() {
        let receipt = qs_get(&qs, "msg_id");
        let caller = headers
            .get("x-amux-session")
            .or_else(|| headers.get("x-amux-worker"))
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let person = super::super::chat_worker::caller_is_person(&headers, &caller);
        return super::super::chat_worker::companion_route(
            &state, &name, method == Method::POST, &action, receipt, &body, &caller, person,
        )
        .await;
    }
    // A chat session (`<id>@thread`, the Chat tab) is not a worker either; its
    // composer sends here through the normal outbox (api/chat_threads.rs).
    if super::super::chat_worker::thread_id(&name).is_some() {
        return super::super::chat_threads::session_route(
            &state, &name, method == Method::POST, &action, qs_get(&qs, "msg_id"), &body, &headers,
        )
        .await;
    }
    if !env_path(&name).exists() {
        // Covers BOTH spellings, or the alias would diverge from the canonical
        // path on exactly the retry this exception exists for: a partially
        // completed rename addresses the OLD name after its env file already
        // moved. An alias that 404s where the original resumes is not an alias.
        let rename_resume = ((method == Method::PATCH && action == "config")
            || (method == Method::POST && action == "rename"))
            && body
                .get("rename")
                .or_else(|| body.get("name"))
                .and_then(|v| v.as_str())
                .map(|r| {
                    let target = sanitize_session_name(r);
                    !target.is_empty() && target != name && env_path(&target).exists()
                })
                .unwrap_or(false);
        if !rename_resume {
            return jresp(
                StatusCode::NOT_FOUND,
                json!({"error": format!("session '{name}' not found")}),
            );
        }
    }

    // /share is its own family in Python (py:65953), any method.
    if action == "share" {
        return share_handler(&state, &name, &method, &headers, &body).await;
    }

    if method == Method::GET || method == Method::HEAD {
        let resp = get_dispatch(&state, &name, &action, &subid, &qs).await;
        if action == "peek" {
            return peek_conditional(&headers, resp).await;
        }
        return resp;
    }
    if action == "tracked-files" && (method == Method::POST || method == Method::DELETE) {
        return tracked_files_mutate(&name, &method, &body);
    }
    if action == "steer" {
        return steer_mutate(&state, &name, &method, &headers, &body).await;
    }
    if method == Method::POST {
        return post_dispatch(&state, &name, &action, &headers, &body).await;
    }
    if method == Method::PATCH {
        // Bare PATCH on the resource aliases the config verb — the fourth
        // instance of the reach-for-the-obvious-verb class documented on the
        // DELETE alias below (found live 2026-08-11: a tags edit sent to
        // PATCH /api/sessions/<n> answered a bare 404 that named nothing,
        // while /config sat one path segment away). Same rule as DELETE: an
        // alias to the SAME function, so the two spellings cannot drift.
        let act = if action.is_empty() {
            "config"
        } else {
            action.as_str()
        };
        return patch_dispatch(&state, &name, act, &body, &headers).await;
    }
    // DELETE on the RESOURCE — the conventional REST spelling (AMUX-2665).
    //
    // Deletion lived only at POST /api/sessions/<n>/delete. The SPA uses that
    // (app.js:4315), so nothing looked broken — but anything reaching for the
    // obvious verb got this function's 405 at the bottom. Third of three such
    // gaps found tonight, and the first one cost real damage:
    //   POST /api/workers/<n>/send    405 -> `amux send` fell back to raw tmux,
    //                                        two inter-session messages lost
    //   POST /api/sessions/<n>/rename 404 -> AMUX-2669, fixed
    //   DELETE /api/sessions/<n>      405 -> this
    //
    // An ALIAS: it calls delete_post, the same function the POST spelling
    // reaches, so the two cannot drift. Guarded on an EMPTY action so
    // `DELETE /api/sessions/<n>/<something>` keeps 405-ing rather than
    // silently deleting the whole worker — a DELETE that ignores its subpath
    // is far worse than one that refuses.
    if method == Method::DELETE && action.is_empty() {
        return delete_post(&state, &name, &headers).await;
    }
    jresp(
        StatusCode::METHOD_NOT_ALLOWED,
        json!({"error": "method not allowed"}),
    )
}
