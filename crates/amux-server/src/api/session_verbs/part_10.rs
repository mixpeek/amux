use super::*;

/// The turn ended while this lane was still holding a card, and nothing was
/// recorded about where that card stands (RR-0052, Invariant 4).
///
/// The invariant's other half shipped in 8ed50510: `amux board needs` and
/// `amux board fail` gave a worker a first-class way to END a turn in BLOCKED
/// or FAILED instead of stalling. This is the detector for the case those verbs
/// exist to remove, and it runs on the one edge that proves a turn is over —
/// the lane's own idle report.
///
/// NOT an alarm, and deliberately not a nudge. Crossing one turn boundary
/// mid-card is ordinary: a lane works, stops, is told to continue, and resumes
/// on the same attempt. What nobody could measure before is the DEPTH: an
/// attempt on its fourteenth turn with no outcome is a stall, and it reads
/// exactly like its first. So each row carries `turn_ends`, and the population
/// is one row per turn boundary per held card rather than a rate that scales
/// with reports (a lane holding nothing records nothing, and a `tool-hook`
/// report is not a boundary).
///
/// WHAT ZERO MEANS HERE. The only producer of this edge is a lane's own Stop
/// hook, so the population is lanes whose hooks report. A hookless lane records
/// nothing no matter how long it sits on a card, and its silence is not
/// evidence that it is not stalling. Read a count from this as "of the lanes
/// that report", never as "of the fleet".
///
/// The caller gates this on the active -> idle TRANSITION, so a lane that
/// re-reports idle without having worked in between never reaches here. The
/// count-derived idem key is the second line: two transitions racing each other
/// compute the same key and `INSERT OR IGNORE` keeps one. It is not what makes
/// repeat reports harmless, and it cannot be — the key advances as soon as the
/// first row lands.
pub(super) async fn record_turn_end_without_outcome(state: &AppState, session: &str) {
    let holds = {
        let Ok(conn) = state.store.read() else { return };
        match crate::db::attempts::open_holds_for_worker(&conn, session) {
            Ok(h) => h,
            Err(error) => {
                tracing::warn!(
                    target: "amux::board", session, %error,
                    measured = false, n_considered = 0,
                    verdict = "turn_end_holds_unreadable",
                    "turn boundary: could not read what this lane is holding (RR-0052 Inv 4)"
                );
                return;
            }
        }
    };
    if holds.is_empty() {
        return;
    }
    let now = now_i64();
    for hold in holds {
        let prior: i64 = {
            let Ok(conn) = state.store.read() else { return };
            conn.query_row(
                "SELECT COUNT(*) FROM session_events \
                 WHERE session = ?1 AND type = 'task.turn_ended_without_outcome' \
                   AND idem LIKE ?2",
                rusqlite::params![
                    session,
                    format!("turn-end:{}:{}:%", hold.card, hold.attempt)
                ],
                |r| r.get(0),
            )
            .unwrap_or(0)
        };
        let idem = format!("turn-end:{}:{}:{}", hold.card, hold.attempt, prior);
        // Greppable beside the durable row, so `/api/logs/analyze` can group
        // these without a join and a sweep can see the distribution.
        //
        // INFO, not WARN, and deliberately no threshold yet: "deep enough to be
        // a stall" is a number nobody can honestly pick before this has run
        // long enough to show what normal looks like. Choosing one now would be
        // a guess wearing a measurement's clothes.
        tracing::info!(
            target: "amux::board", session, card = %hold.card, attempt = hold.attempt,
            status = %hold.status, turn_ends = prior + 1, held_s = (now - hold.started_at).max(0),
            measured = true, n_considered = 1,
            verdict = "turn_ended_without_outcome",
            "turn ended while this lane still held the card, with no outcome recorded (RR-0052 Inv 4)"
        );
        emit_event(
            state,
            session,
            "task.turn_ended_without_outcome",
            Some(json!({
                "issue": hold.card,
                "attempt": hold.attempt,
                "status": hold.status,
                "held_s": (now - hold.started_at).max(0),
                "turn_ends": prior + 1,
            })),
            Some(idem),
            "session-report",
        )
        .await;
    }
}

/// One Claude Code tool call, from the PostToolUse report the hook already
/// sends, into `_amux_tool_events` (until now filled only for OpenCode
/// workers, so a Claude worker's Bash, Edit and WebFetch calls left no record
/// at all, 2026-10-27). The input is a short summary the hook builds, passed
/// through the secret redactor again here and capped; never the tool output.
pub(crate) fn tool_event_detail(body: &Value, tool: &Value) -> (String, String) {
    let name: String = tool.get("name").and_then(Value::as_str).unwrap_or("unknown").chars().take(64).collect();
    let input = tool.get("input").and_then(Value::as_str).unwrap_or("");
    let input: String = redact_secrets(input).chars().take(400).collect();
    let detail = json!({
        "input": input,
        "ok": tool.get("ok").cloned().unwrap_or(Value::Null),
        "exit_code": tool.get("exit_code").cloned().unwrap_or(Value::Null),
        "tool_use_id": tool.get("use_id").cloned().unwrap_or(Value::Null),
        "conversation": body.get("session_id").cloned().unwrap_or(Value::Null),
        "agent_id": tool.get("agent_id").cloned().unwrap_or(Value::Null),
        "provider": body.get("provider").cloned().unwrap_or(Value::Null),
    });
    (name, detail.to_string())
}

pub(super) async fn record_tool_event(state: &AppState, worker: &str, body: &Value, tool: &Value) {
    use rusqlite::OptionalExtension;
    let (name, detail) = tool_event_detail(body, tool);
    // A file tool's write is kept as a version (docs/design/universal-versioning.md).
    if tool.get("ok").and_then(Value::as_bool) != Some(false) {
        let input = tool.get("input").and_then(Value::as_str).unwrap_or("");
        if let Some(p) = super::super::versions::edited_path(&name, input) {
            super::super::versions::record_worker_writes(vec![p], worker.to_string(), "edit_tool");
        }
    }
    let (w, n) = (worker.to_string(), name.clone());
    let use_id = tool.get("use_id").and_then(Value::as_str).unwrap_or("").to_string();
    let at = chrono::Utc::now().to_rfc3339();
    let since = (chrono::Utc::now() - chrono::Duration::hours(6)).to_rfc3339();
    let wrote = state
        .store
        .write_async(move |c| {
            if !use_id.is_empty() {
                let seen: Option<i64> = c
                    .query_row(
                        "SELECT 1 FROM _amux_tool_events WHERE worker_id=?1 AND created_at>=?2 AND instr(detail, ?3)>0 LIMIT 1",
                        rusqlite::params![w, since, format!("\"tool_use_id\":{}", json!(use_id))],
                        |r| r.get(0),
                    )
                    .optional()?;
                if seen.is_some() {
                    return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
                }
            }
            c.execute(
                "INSERT INTO _amux_tool_events(worker_id,task_id,turn_id,tool,detail,created_at) VALUES(?1,NULL,NULL,?2,?3,?4)",
                rusqlite::params![w, n, detail, at],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    if let Err(e) = wrote {
        tracing::warn!(target: "amux::audit", worker, tool = %name, verdict = "tool_event_dropped", error = %e,
            "a worker tool call happened but its audit record could not be written");
    }
}

/// A renamed worker's process keeps the name it was started with, so its
/// hooks stamp the OLD name on reports about the worker it became. The path
/// already follows the rename (`dispatch`); this lets the stamp follow it too.
/// Only when no worker holds the old name today and the rename journal leads
/// from it to `name`; a worker can already stamp `name` itself or nothing, so
/// accepting its former name widens nothing.
pub(super) async fn reports_as_its_old_name(state: &AppState, origin: &str, name: &str) -> bool {
    if env_path(origin).exists() {
        return false;
    }
    let (old, wanted) = (origin.to_string(), name.to_string());
    let follows = state
        .store
        .read_async(move |conn| Ok(origin_renamed_to(conn, &old, &wanted)))
        .await
        .unwrap_or(false);
    if follows {
        tracing::info!(old = %origin, target = %name,
            measured = true, n_considered = 1, verdict = "renamed_origin_followed",
            "a renamed worker reported under its old name; accepted as the worker it became");
    }
    follows
}

pub(crate) async fn report_post(
    state: &AppState,
    name: &str,
    headers: &HeaderMap,
    body: &Value,
) -> Response {
    // ATTRIBUTION (AMUX-2646). A self-report is the one write in amux that is
    // ONLY ever legitimate from inside the session it describes: the hooks
    // that produce it run in that process and post to
    // `/api/sessions/$AMUX_SESSION/report`. Everything downstream then treats
    // it as ground truth — the steering gate, the card, the board's `stale`.
    //
    // It was accepting any state, for any session, from any caller, with no
    // record of who wrote it. A hand-run hook test posted
    // `{"state":"idle","source":"stop-hook-test"}` onto a LIVE working lane
    // and it stuck for 1076s, and the store could not say where it came from:
    // `source` is a free string the CALLER chooses, so it is a label, not
    // provenance.
    //
    // So: the server-verified `X-Amux-Session` stamp (AMUX-1768, the same
    // mechanism `amux send` uses) must name this session or nothing. A
    // mismatch is refused; a stamped write records its origin.
    //
    // Why this and not "reject sources that look synthetic": a `*-test`
    // suffix check is a string match on a field the caller picks, so the
    // identical write named `stop-hook` sails through — a check that cannot
    // fail on a determined caller, which is the failure mode this repo keeps
    // paying for. Test ISOLATION (a throwaway AMUX_HOME) is the other half
    // and is necessary too, but it could not have prevented THIS write: it
    // came from a hand-run curl against the live server, not from a test
    // process, so no amount of test-side sandboxing sees it.
    //
    // Residual, stated plainly: the shipped hooks send no header, so an
    // UNSTAMPED write is still accepted (rejecting it would break every lane
    // on the next hook fire). This closes cross-session writes for every
    // caller that carries the stamp — the CLI, the dashboard, and any agent
    // following the documented curl recipe — and makes the rest attributable.
    // The stronger guarantee is that no report is unfalsifiable any more:
    // `derive_status` now lets physical evidence override a stale idle, so a
    // bad report costs one contradiction window instead of a day.
    let origin: String = hdr_worker(headers).trim().chars().take(64).collect();
    if !origin.is_empty() && origin != name && !reports_as_its_old_name(state, &origin, name).await {
        return jresp(
            StatusCode::FORBIDDEN,
            json!({
                "error": format!(
                    "session '{origin}' may not report state for '{name}' — a self-report \
                     is only valid from inside the session it describes"
                ),
                "origin": origin,
                "target": name,
            }),
        );
    }
    // A synchronous read from the current launch. Never enqueue it as a
    // lifecycle event or replay a context snapshot from the status spool.
    if let Some(action) = body["direction_check"].as_str() {
        if origin != name || origin.is_empty() || !valid_session_name(name) {
            return jresp(StatusCode::FORBIDDEN, json!({"error":"direction is private to this worker"}));
        }
        return j200(super::super::owner_direction::hook(state, name, body_str(body, "run_id"), action).await);
    }
    if body["native_status"].as_bool() == Some(true) {
        return super::super::native_status::post(state, name, body).await;
    }
    let report_provider = body_str(body, "provider");
    let configured_provider = provider_of(&parse_env(name));
    if !report_provider.is_empty() && report_provider != configured_provider {
        tracing::warn!(session=name, reported_provider=%report_provider,
            expected_provider=%configured_provider, verdict="report_provider_mismatch",
            "refused foreign provider status and conversation ownership");
        return jresp(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error":"report provider does not match worker"}),
        );
    }
    // `tools_pending` holds tool calls an earlier queued report carried
    // forward (the hook's state row is latest-wins); `tool` is this one.
    for tool in body.get("tools_pending").and_then(Value::as_array).into_iter().flatten()
        .chain(body.get("tool")).filter(|t| t.is_object())
    {
        record_tool_event(state, name, body, tool).await;
    }
    if let Some(n) = body.get("tools_dropped").and_then(Value::as_u64).filter(|n| *n > 0) {
        tracing::warn!(target: "amux::audit", worker = name, dropped = n, verdict = "tool_events_dropped_in_queue",
            "the hook queue held more tool calls than it carries; the oldest were not recorded");
    }
    // SELF-REPORTED CONVERSATION ID (AMUX-2936). Handled here, above the
    // subagent early-return, so EVERY report shape carries it — a lane that only
    // ever fires SubagentStart would otherwise never heal.
    //
    // Three spellings accepted because three producers exist: `conv_id` (amux's
    // own callers), `session_id` (Claude Code's hook payload field verbatim, so
    // the hook can forward stdin without renaming anything), and the stem of
    // `transcript_path` (the same payload's other field — belt and braces for a
    // provider that sends the path but not the id).
    //
    // Adoption is deliberately NOT gated on `state`: the id is a fact about the
    // lane regardless of what it is doing, and gating it would have made healing
    // depend on which hook fired first.
    let reported_conv = {
        let direct = body_str(body, "conv_id");
        let direct = if direct.trim().is_empty() {
            body_str(body, "session_id")
        } else {
            direct
        };
        if direct.trim().is_empty() {
            let tp = body_str(body, "transcript_path");
            Path::new(tp.trim())
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string()
        } else {
            direct
        }
    };
    let conv_adopt = if reported_conv.trim().is_empty() {
        ConvAdopt::Unchanged
    } else {
        adopt_reported_conv_id(name, &reported_conv)
    };

    // AMUX-3048: subagent LIFECYCLE events maintain an event-driven live count,
    // the durable exit for the mtime-window instruments cluster (AMUX-2646/2904/
    // 2959/2952/3022/3030/3047). A subagent transcript's mtime cannot tell
    // "finished 30s ago" from "thinking, will write in 90s"; a start/stop event
    // pair can. `{"subagent":"start"}` (SubagentStart) increments, `"stop"`
    // (SubagentStop) decrements. Handled BEFORE the main-state parse below so it
    // never touches state/model/tokens — it is orthogonal to the main turn.
    // Attribution (the origin==name check above) applies here too: a subagent
    // count is a self-report like any other.
    let sub_ev = body_str(body, "subagent").trim().to_lowercase();
    if !sub_ev.is_empty() {
        return subagent_event_post(state, name, &sub_ev, body).await;
    }
    let st_raw = body_str(body, "state").trim().to_lowercase();
    let st = match st_raw.as_str() {
        "working" | "busy" => "active",
        "done" => "idle",
        other => other,
    }
    .to_string();
    if !matches!(
        st.as_str(),
        "active" | "idle" | "waiting" | "blocked" | "error"
    ) {
        return jresp(
            StatusCode::BAD_REQUEST,
            json!({"error": format!("state must be one of active|idle|waiting|blocked|error (got '{st_raw}')")}),
        );
    }
    // A normal Stop report is the prompt terminal edge. Reconcile a provider
    // task-notification before preserving `subagents` below so a child that
    // failed without firing SubagentStop cannot hold the lane active until the
    // periodic sweep. Unknown or still-live children remain untouched.
    if st == "idle" {
        let _ = reconcile_terminal_subagents(state, name).await;
    }
    let src: String = {
        let s = body_str(body, "source");
        let s = if s.is_empty() { "hook".to_string() } else { s };
        s.chars().take(40).collect()
    };
    let detail: String = body_str(body, "detail").chars().take(200).collect();
    // AMUX-2676. The harness knows its own model and token spend; amux does
    // not, and the card's `active_model`/`tokens` have been hardcoded empty
    // fleet-wide (48/48) since the python scanner that held them in memory was
    // retired. Accepting them HERE rather than adding a scraper is D1's stated
    // exit: a better harness reports better, with no amux change.
    //
    // ABSENT != EMPTY. A heartbeat that carries no model must not wipe one a
    // previous report established, or the field would flicker on every
    // tool-hook fire. Only a present, non-empty value overwrites.
    let model_opt: Option<String> = {
        let m = body_str(body, "model");
        let m: String = m.trim().chars().take(60).collect();
        (!m.is_empty()).then_some(m)
    };
    // Captured BEFORE the writer closure moves `tokens_opt` — the compaction
    // check below runs after the write and would otherwise borrow a moved value.
    // FALL BACK TO THE TRANSCRIPT when the report body carries no tokens.
    //
    // This is the line that decided AMUX-2829. The whole auto-compact chain was
    // live and correct — pref on, compaction_action implemented, thresholds
    // tested — and it never fired once, because its ONE input came from a
    // report body that no lane sends. Measured: 292 report POSTs, 0 carrying
    // tokens; every real lane still runs the predecessor hook, whose body is
    // {state, source}, and hook config is loaded at session start so no edit on
    // disk can change that for a running process.
    //
    // Populating /api/sessions from the transcript (the sibling fix) makes the
    // DASHBOARD honest and does nothing for the trigger — the badge and the
    // decision read different inputs. That split is exactly the "producer with
    // no consumer" shape this repo keeps finding, so the fallback belongs on
    // both or the fix is cosmetic.
    //
    // AND THE REPORTED VALUE IS SANITY-CHECKED AGAINST THE WINDOW, because a
    // wrong token count here does not produce a wrong badge, it produces a
    // FORCED COMPACTION of a healthy lane — a lossy, user-visible action taken
    // on bad evidence. Found while wiring this: the stored report for my own
    // session said 3,156,510 tokens while its transcript said 217,359. Whatever
    // produced the first, a "current context" larger than the whole window is
    // not a context size, and feeding it to context_pct_remaining yields 0%
    // remaining and ForceCompact. So an over-window report is treated as
    // UNKNOWN and the transcript answers instead; if neither is plausible,
    // nothing fires, which is the correct default for a destructive action.
    let used_tokens: Option<u64> = body
        .get("tokens")
        .and_then(tokens_used)
        .filter(|t| *t <= context_window())
        .or_else(|| transcript_evidence(name).1)
        .filter(|t| *t <= context_window());
    let tokens_opt: Option<Value> = body.get("tokens").and_then(|t| {
        let get = |k: &str| t.get(k).and_then(Value::as_i64).unwrap_or(0).max(0);
        let (i, o) = (get("input"), get("output"));
        let total = match t.get("total").and_then(Value::as_i64) {
            Some(v) if v > 0 => v,
            _ => i + o,
        };
        // All-zero is what an uninstrumented caller sends; recording it would
        // replace "not reported" with a confident zero.
        (total > 0).then(|| json!({"input": i, "output": o, "total": total}))
    });
    let name_s = name.to_string();
    let st2 = st.clone();
    let src2 = src.clone();
    let origin2 = origin.clone();
    let reply = state
        .store
        .write_async(move |conn| {
            ensure_fleet_tables(conn)?;
            let mut reports: Value = conn
                .query_row("SELECT value FROM prefs WHERE key='session_reports'", [], |r| {
                    r.get::<_, String>(0)
                })
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| json!({}));
            let prev_state =
                reports[&name_s]["state"].as_str().unwrap_or("").to_string();
            if super::super::native_status::owns_report(&name_s, &reports[&name_s]) {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            // RR-0052 LEASE HEARTBEAT. Any self-report proves the process in this
            // lane is alive, so it renews the lease on every card the lane holds.
            // This runs BEFORE the resurrection guard below on purpose: that guard
            // stops a late tool-hook from flipping a finished turn back to active,
            // but the tool call still happened, and liveness is all a lease asks.
            // A failed renewal must not cost the report itself, so it is logged
            // and swallowed rather than rolled back with it.
            if let Err(error) =
                crate::db::board_store::refresh_lease_heartbeat(conn, &name_s, now_f64() as i64)
            {
                tracing::warn!(
                    target: "amux::board", session = %name_s, %error,
                    measured = false, n_considered = 0,
                    verdict = "lease_heartbeat_write_failed",
                    "report: lease heartbeat could not be written (RR-0052); held cards will age toward reclaim"
                );
            }
            // A HEARTBEAT MUST NOT RESURRECT A FINISHED TURN (AMUX-2538):
            // tool-hook only refreshes an already-active turn.
            if src2 == "tool-hook" && prev_state != "active" {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            // `origin` is the SERVER-VERIFIED writer; `source` is the label
            // the caller chose. Keeping both is the point — when a report is
            // wrong, "who wrote this" must be answerable from the store
            // itself rather than reconstructed from access logs nobody kept.
            // Carry forward anything this report did not carry (see
            // ABSENT != EMPTY above): the model does not change per tool call.
            let prev_model = reports[&name_s]["model"].clone();
            let prev_tokens = reports[&name_s]["tokens"].clone();
            // AND `subagents` (AMUX-4024 / #182 — both found this independently).
            //
            // This assignment REPLACES the lane's whole object, so every state
            // report deleted the live-subagent count: a Stop, a
            // UserPromptSubmit, or any tool-hook heartbeat. A subagent that
            // started had its count erased by the lane's very next tool call,
            // seconds later, and the card could flip idle while its children
            // were still running.
            //
            // Measured while verifying the producer: of 127 lanes only 3 still
            // had a `subagents` key, every one reading 0, while lanes seen
            // reporting a count minutes earlier had none. A count of 0 and a
            // count that was DELETED are the same null to every reader, which is
            // why this survived AMUX-3048's own tests: they drive
            // `subagent_event_post` back to back with no state report between.
            //
            // Set only when non-null, so a lane that has never reported one
            // keeps an ABSENT key rather than gaining an explicit null. Absent
            // means "this lane sends no lifecycle events" and 0 means "it sends
            // them and none are live"; the mtime fallback reads those
            // differently, so the distinction has to survive the write.
            let prev_subagents = reports[&name_s]["subagents"].clone();
            // Did the STATUS actually change? Only then is an SSE push worth it.
            let status_changed = prev_state != st2;
            let new_state = st2.clone();
            let mut next_report = json!({
                "model": model_opt.clone().map(Value::from).unwrap_or(prev_model),
                "tokens": tokens_opt.clone().unwrap_or(prev_tokens),
                "state": st2, "detail": detail, "source": src2,
                "origin": origin2, "ts": now_f64(),
            });
            if !prev_subagents.is_null() {
                next_report["subagents"] = prev_subagents;
            }
            reports[&name_s] = next_report;
            conn.execute(
                "INSERT INTO prefs(key, value) VALUES('session_reports', ?1) \
                 ON CONFLICT(key) DO UPDATE SET value=?1",
                [reports.to_string()],
            )?;
            // See subagent_event_post: invalidate inside the writer, before its
            // committed Session event is broadcast, so a reactive reader knows
            // the projection needs refresh. Under contention it may briefly
            // receive the preceding structurally safe snapshot while the ONE
            // builder catches up; runtime status may be stale during that
            // revalidation, but membership/isolation never is.
            crate::api::sessions_legacy::invalidate_sessions_runtime_cache();
            crate::api::sessions_legacy::note_status_report(&name_s, &st2, now_f64());
            // SNAPPY STATUS (owner, 2026-08-16). A self-report is the fast, durable
            // signal for active/idle/needs-input (the D1 exit), but this write used
            // events:vec![], so a hook state change pushed NO SSE and the dashboard
            // only caught it on the next 15s scan or a poll. Emit a Session event on
            // a real status change so the SSE sessions push fires immediately; the
            // scan stays the fallback for hookless lanes.
            let events = if status_changed {
                vec![crate::db::PendingEvent {
                    entity_type: amux_core::revision::EntityType::Session,
                    entity_id: name_s.clone(),
                    mutation: amux_core::revision::MutationKind::StatusChanged {
                        from: prev_state,
                        to: new_state,
                    },
                    payload: None,
                }]
            } else {
                vec![]
            };
            Ok(crate::db::WriteOutcome { applied: true, events })
        })
        .await;
    match reply {
        Ok(r) if !r.applied => {
            // Heartbeat ignored — report the stored state like Python.
            let prev = state
                .store
                .read()
                .ok()
                .and_then(|conn| {
                    conn.query_row(
                        "SELECT value FROM prefs WHERE key='session_reports'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                })
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .map(|v| v[name]["state"].as_str().unwrap_or("").to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".into());
            j200(json!({
                "ok": true, "state": prev,
                "note": "heartbeat ignored — no active turn to refresh",
                "conv_id": conv_adopt.as_json(),
            }))
        }
        Ok(r) => {
            // RR-0052 Invariant 4: the turn BOUNDARY, not every idle report.
            // The write above reports a status change as a Session event, and
            // that is the only thing here that can tell a lane which just
            // finished a turn from one that has been idle and re-reports it.
            // Counting reports instead would make the depth figure a function
            // of how chatty a lane's hooks are.
            let became_idle = st == "idle"
                && r.events.iter().any(|e| {
                    matches!(
                        &e.mutation,
                        amux_core::revision::MutationKind::StatusChanged { to, .. } if to == "idle"
                    )
                });
            if became_idle {
                record_turn_end_without_outcome(state, name).await;
                // AMUX-5238: a turn that ends citing `MSG-<n>` with a landed
                // sha closes the lane's auto-captured intake card for it. The
                // transcript is read only when the lane has an open capture.
                let (st_cap, lane) = (state.clone(), name.to_string());
                crate::db::interactions::spawn(async move {
                    let reader = lane.clone();
                    crate::runtime_jobs::capture_reconcile::on_turn_end(&st_cap, &lane, move || {
                        last_assistant_message(&reader, 20_000)
                    })
                    .await;
                });
                // AMUX-5234: classify what the turn ENDED on. Spawned, because
                // it reads the transcript and must never delay the hook's reply.
                let (st_te, name_te) = (state.clone(), name.to_string());
                let sid = reported_conv.trim().to_string();
                crate::db::interactions::spawn(super::super::turn_end::on_turn_end(st_te, name_te, sid));
            }
            // REACTIVE STEERING DELIVERY: if the session just went idle and has
            // queued steering, deliver the oldest one NOW rather than waiting up
            // to 5s for the poll tick. The report IS the turn boundary — the
            // caller just proved it by reporting "idle". A 5s poll missed a <1s
            // idle window between turns for 2+ hours (9 messages, AMUX-2617).
            if st == "idle" {
                let st_clone = state.clone();
                let name_clone = name.to_string();
                crate::db::interactions::spawn(async move {
                    steer_deliver_for_session(&st_clone, &name_clone).await;
                    let _ = crate::runtime_jobs::board_drive::drive_session(&st_clone, &name_clone)
                        .await;
                    steer_deliver_for_session(&st_clone, &name_clone).await;
                });
            }

            // AMUX-4366: context belongs to the provider's agent loop. The
            // old consumer injected /compact plus prose at every new low
            // reading, then called a queued message "compacted". Claude already
            // compacts automatically; those inputs just piled up during work.
            // Keep an observable low-context signal without sending instructions
            // or claiming the provider has completed a compaction.
            if let Some(used) = used_tokens {
                let pct = context_pct_remaining(used, context_window());
                if pct < crate::orchestrator::compaction::COMPACT_BELOW_PCT_REMAINING {
                    let provider = provider_of(&parse_env(name));
                    let compaction = crate::provider::default_registry()
                        .resolve(&provider)
                        .map(|a| a.compaction())
                        .unwrap_or(crate::provider::Compaction::Unsupported);
                    let mode = match compaction {
                        crate::provider::Compaction::Automatic => "provider-managed",
                        crate::provider::Compaction::Unsupported => "unsupported",
                    };
                    if compaction == crate::provider::Compaction::Unsupported {
                        tracing::warn!(target: "compaction", session = %name,
                            %provider, pct, used, verdict = mode,
                            "context low; no verified automatic compaction path");
                    } else {
                        tracing::debug!(target: "compaction", session = %name,
                            %provider, pct, used, verdict = mode,
                            "context low; native provider manages compaction, no reminder sent");
                    }
                    emit_event(
                        state,
                        name,
                        "session.context_low",
                        Some(json!({"pct_remaining": pct, "tokens": used,
                            "mode": mode, "provider": provider, "measured": true})),
                        Some(format!("context-low:{name}:{mode}:{}", now_i64() / 1800)),
                        "compaction",
                    )
                    .await;
                }
            }
            j200(json!({"ok": true, "state": st, "conv_id": conv_adopt.as_json()}))
        }
        Err(e) => jresp(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": e.to_string()}),
        ),
    }
}

// ---------------------------------------------------------------------------
// PATCH verbs: commit-guard (py:76319) + config (py:76327-76755).
// ---------------------------------------------------------------------------

pub(super) async fn patch_dispatch(state: &AppState, name: &str, action: &str, body: &Value, headers: &HeaderMap) -> Response {
    if let Some(refusal) = membership_patch_refusal(headers, body.get("tags").is_some() || body.get("tag_expires").is_some())
        .or_else(|| reach_patch_refusal(headers, body)) { return refusal; }
    if action == "config" && (body.get("board_enabled").is_some()
        || (body.get("board_force_adherence").is_some() && session_is_isolated(name)))
    {
        let caller = hdr_worker(headers);
        let owner = caller.is_empty() || super::super::org::local_member_actor(headers).is_some() || speaks_for_owner(&caller);
        match board_grant_decision(&caller, owner, name, body) {
            BoardGrant::Refuse(status, code, why) => {
                tracing::warn!(caller = %caller, target = %name, code, measured = true, n_considered = 1,
                    verdict = "board_grant_refused", "a worker's board switch change was refused: {why}");
                return jresp(status, json!({"ok": false, "code": code, "error": why}));
            }
            BoardGrant::Peer(reason) => {
                // THE RECORD: who turned this worker's board on, why and when,
                // kept in its own env file beside the switch (and logged), so
                // the owner can see it in the worker's settings and undo it.
                let f = env_path(name);
                let mut cfg = EnvFile::load(&f);
                let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
                cfg.set(BOARD_GRANT_KEY, &format!("{caller} at {stamp}: {}", reason.replace(['\n', '"'], " ")));
                if let Err(e) = cfg.write(&f) {
                    return jresp(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": env_write_error(&f, &e)}));
                }
                tracing::info!(caller = %caller, target = %name, reason = %reason, measured = true, n_considered = 1,
                    verdict = "board_granted_by_worker", "a worker turned on another worker's board (records only), with a reason");
            }
            BoardGrant::Allow => {}
        }
    }
    match action {
        "commit-guard" => commit_guard_patch_verb(name, body),
        "config" => config_patch(state, name, &with_desc_writer(body, headers)).await,
        _ => not_found(),
    }
}

pub(crate) fn set_work_title(name: &str, title: &str) -> bool {
    set_env_key(name, super::super::work::TITLE_KEY, title)
}

pub(crate) fn set_env_key(name: &str, key: &str, value: &str) -> bool {
    let mut cfg = parse_env(name);
    cfg.set(key, value);
    let ok = cfg.write(&env_path(name)).is_ok();
    crate::api::sessions_legacy::invalidate_sessions_cache();
    ok
}

/// Track a Work terminal under a worker, or under none ("").
pub(crate) fn set_work_for(name: &str, worker: &str) -> Result<(), String> {
    let f = env_path(name);
    let mut cfg = parse_env(name);
    if worker.is_empty() { cfg.remove(super::super::work::FOR_KEY); } else { cfg.set(super::super::work::FOR_KEY, worker); }
    cfg.write(&f).map_err(|e| env_write_error(&f, &e))?;
    crate::api::sessions_legacy::invalidate_sessions_cache();
    Ok(())
}

/// A Work terminal's env becomes an ordinary worker's; its title is what the
/// worker is for.
pub(crate) fn work_to_worker(name: &str) -> Result<(), String> {
    let f = env_path(name);
    let mut cfg = parse_env(name);
    let title = cfg.get(super::super::work::TITLE_KEY).unwrap_or("").to_string();
    for k in [super::super::work::WORK_KEY, super::super::work::TITLE_KEY, super::super::work::FOR_KEY, crate::runtime_jobs::board_drive::RETIRE_WHEN_DONE_KEY] {
        cfg.remove(k);
    }
    if !title.is_empty() && cfg.get("CC_DESC").unwrap_or("").is_empty() {
        cfg.set("CC_DESC", &title);
    }
    cfg.write(&f).map_err(|e| env_write_error(&f, &e))?;
    crate::api::sessions_legacy::invalidate_sessions_cache();
    Ok(())
}

/// The harness is attached at spawn, so a promoted terminal restarts into its
/// own conversation. One that is mid-turn is left to finish.
pub(crate) async fn apply_promotion(state: &AppState, name: &str) -> &'static str {
    if env_flag_on(parse_env(name).get("CC_ARCHIVED")) {
        return if wake_verb(state, name).await.status().is_success() { "woken" } else { "failed" };
    }
    if !is_running(name).await {
        return "next_start";
    }
    if super::super::work::last_event(state, name).is_none_or(|(s, _)| s != "ready") {
        return "after_turn";
    }
    if restart_for_swap(state, name, &provider_of(&parse_env(name))).await { "restarted" } else { "failed" }
}

/// The whole conversation as plain text, tool output included.
pub(crate) async fn plain_transcript(name: &str) -> String {
    keep_live_conversation(name).await;
    if let Some(path) = session_jsonl_path(name).filter(|_| provider_of(&parse_env(name)) == "claude") {
        return crate::backend::adapter::strip_ansi(&render_transcript_records(iter_jsonl_tail(&path, 20_000_000), usize::MAX, false));
    }
    // Another CLI keeps its conversation elsewhere: its terminal's text, live or
    // as saved when it shut down.
    let pt = pt(name);
    let live = match is_running(name).await {
        true => run_cmd("tmux", &["capture-pane", "-t", &pt, "-p", "-S", "-20000"], CAPTURE_TIMEOUT).await
            .filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned()),
        false => None,
    };
    let text = live.or_else(|| std::fs::read(log_path(name)).ok().map(|b| String::from_utf8_lossy(&b).into_owned())).unwrap_or_default();
    strip_ansi(&text).trim().to_string()
}

/// The provider/model/effort/yolo restart choreography shared by four config
/// keys (py:76470-76500 and friends): stash the live conversation id, stop
/// for restart, start.
pub(super) async fn restart_for_swap(state: &AppState, name: &str, provider: &str) -> bool {
    if provider == "claude" {
        // Python captures the LIVE conv id from process argv (py:20546
        // _live_conv_id). The argv walk is not ported; the meta id is what
        // start_session resumes from, so a stale meta id falls back to a
        // fresh --name start rather than resuming a neighbour's conversation.
        if meta_str(&load_meta(name), "cc_conversation_id").is_empty() {
            // Only a conversation that carries this worker's name. The newest
            // file in a SHARED work dir is whichever NEIGHBOUR spoke last: it
            // stamped the amux session with amux-rust's live conversation
            // during a model swap (2026-08-09), and a check of who had claimed
            // it still passed one nobody claimed.
            if let Some(sid) = own_conversation(name) {
                update_meta(name, &[("cc_conversation_id", json!(sid))]);
            }
        }
    }
    let _ = stop_session(state, name).await;
    kill_tmux_session(name).await;
    let (ok, why) = start_session_as("provider-swap", state, name, "", false).await;
    if !ok {
        tracing::warn!(session = name, why = %why, measured = true, n_considered = 1, verdict = "swap_restart_failed",
            "the worker did not come back after a provider or model change");
    }
    ok
}

// ---------------------------------------------------------------------------
// Rename — a CONVERGENT cascade, not a one-shot (py:76333-76432, upgraded per
// the owner addendum on AMUX-2598: "we should have some kind of idempotency
// for stuff like that under the hood").
//
// Design, in the addendum's three axes:
// 1. IDEMPOTENT + CONVERGENT: rename-to-self is an honest no-op (nothing
//    written, store rev unmoved — Invariant 37). Every step is
//    skip-if-already-done, and a RETRY of the same rename after a partial
//    failure (old env already moved, stragglers left) is admitted by
//    dispatch's resume exception and completes the remainder.
// 2. ATOMIC WHERE POSSIBLE, JOURNALED WHERE NOT: all DB reference
//    migrations run in ONE writer transaction. The fs/tmux steps cannot
//    join it, so the rename is journaled to session_events BEFORE the first
//    step (`session.rename.started` {old,new,resuming}) and confirmed after
//    (`session.renamed` {old,new,steps}) — a crash mid-cascade is
//    diagnosable from the journal (ethos rule 4), and a step failure
//    returns 500 NAMING the steps that completed.
// 3. COLLISION + CONCURRENCY: both-envs-exist → 409 (python parity, and the
//    one state a resume cannot disambiguate); concurrent renames serialize
//    on RENAME_LOCK; every success names the canonical `name` so callers
//    re-address.
//
// Beyond Python's cascade (issues/schedules/session_gates/saved_messages +
// steering queue/history), this also migrates rows Python ORPHANS on
// rename: share_tokens (share links died), cmd_history (Messages tab
// emptied), the prefs session_reports key (self-reported status lost, so
// the lane fell back to scrape-derived status), the transcripts backup dir
// and the plain-log mirror. Deliberately NOT migrated, named here rather
// than silently inherited: session_events rows (append-only audit — history
// keeps the name it happened under; the rename journal entry links the two)
// and send_dedup receipt retention (30 days; interrupted reservations remain explicit).
// ---------------------------------------------------------------------------

pub(super) static RENAME_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) fn sanitize_session_name(raw: &str) -> String {
    let re = cached_re!(r"[^a-zA-Z0-9_-]");
    re.replace_all(raw.trim(), "-").into_owned()
}

/// Move old→new if old exists and new doesn't; report the state either way.
/// An fs error is a hard failure (the caller returns 500 naming the steps).
pub(super) fn move_if(old: &Path, new: &Path, label: &str, steps: &mut Vec<String>) -> Result<(), String> {
    if old.exists() && !new.exists() {
        std::fs::rename(old, new).map_err(|e| format!("{label}: rename failed: {e}"))?;
        steps.push(format!("{label}: moved"));
    } else if new.exists() {
        steps.push(format!("{label}: already at target"));
    } else {
        steps.push(format!("{label}: nothing to move"));
    }
    Ok(())
}

/// Env keys whose value names WORKERS (one, or a comma/space separated list).
/// A rename rewrites the renamed worker's name inside these keys in EVERY
/// worker's env file and in the group and global scope files, because they
/// are live routing and identity: CC_PEERS decides who a worker may message,
/// CC_PARENT and CC_SPAWNED_BY its lineage, AMUX_GOAL_LOOP_NOTIFY who hears
/// about its goal loop. Left on the old name they address a worker that no
/// longer exists (2026-12-10: amux-helper -> amux-orchestrator left
/// CC_PEERS="amux-helper,..." on mxp-gs12 and tailspin-parity, and the
/// worker's own CC_DESC_BY on the old name).
///
/// CC_TAGS is deliberately absent: a tag is a GROUP name, and a group can
/// share a worker's name without being that worker.
pub(crate) const NAME_LIST_ENV_KEYS: &[&str] = &[
    "CC_PEERS",
    "CC_PARENT",
    "CC_SPAWNED_BY",
    "CC_CREATOR",
    "CC_SEND_ALLOW",
    "CC_DESC_BY",
    "CC_ORCHESTRATION_SOURCE",
    "AMUX_GOAL_LOOP_NOTIFY",
    "AMUX_ISOLATED_HANDOFF",
];

/// Keys in the renamed worker's OWN env that the "value is exactly my old
/// name" rule never rewrites: free text and group tags.
pub(super) const OWN_ENV_NAME_EXEMPT: &[&str] = &["CC_TAGS", "CC_DESC", "CC_DESC_PREV"];

/// `value` with every separator-delimited token equal to `old` replaced by
/// `new`, separators kept byte for byte. `None` when nothing matched.
pub(crate) fn replace_name_token(value: &str, old: &str, new: &str) -> Option<String> {
    let is_sep = |c: char| matches!(c, ',' | ' ' | '\t' | ';');
    let mut out = String::with_capacity(value.len());
    let mut changed = false;
    let mut tok = String::new();
    let flush = |tok: &mut String, out: &mut String, changed: &mut bool| {
        if tok == old {
            out.push_str(new);
            *changed = true;
        } else {
            out.push_str(tok);
        }
        tok.clear();
    };
    for c in value.chars() {
        if is_sep(c) {
            flush(&mut tok, &mut out, &mut changed);
            out.push(c);
        } else {
            tok.push(c);
        }
    }
    flush(&mut tok, &mut out, &mut changed);
    changed.then_some(out)
}

/// Every array of strings in a boundary table that names `old`, as
/// (dotted path, the `env` key of the table holding it).
pub(super) fn boundary_name_refs(
    t: &toml::Table,
    prefix: &str,
    old: &str,
    out: &mut Vec<(String, Option<String>)>,
) {
    for (k, v) in t {
        let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match v {
            toml::Value::Array(a) if a.iter().any(|x| x.as_str() == Some(old)) => {
                out.push((path, t.get("env").and_then(|e| e.as_str()).map(str::to_string)));
            }
            toml::Value::Table(sub) => boundary_name_refs(sub, &path, old, out),
            _ => {}
        }
    }
}

/// Record one reference the rename cascade could NOT move: one WARN line
/// (`rename_reference_left`) so a sweep finds a rename that left a worker
/// half-addressed, and the same entry goes back in the response.
pub(super) fn rename_left(left: &mut Vec<Value>, old: &str, new: &str, place: String, key: &str, why: &str) {
    tracing::warn!(old_session = old, new_session = new, place = %place, key,
        reason = why, measured = true, n_considered = 1, verdict = "rename_reference_left",
        "a rename left a reference to the worker's old name in place");
    left.push(json!({"place": place, "key": key, "why": why}));
}

/// Top-level home dirs whose entries are keyed by worker name, with why the
/// cascade leaves an old-name entry where it is.
pub(super) const NAME_KEYED_DIRS_LEFT: &[(&str, &str)] = &[
    ("rules", "generated per worker at launch; the new name's copy is regenerated and the old one is no longer read"),
    ("sandbox", "generated per worker at launch; regenerated under the new name"),
    ("worker-tokens", "the running process holds the token minted for its old name until it restarts"),
    ("hook-report-queue", "the running process's hooks queue under the old AMUX_SESSION until it restarts; the server follows the rename on drain"),
    ("trace", "written by the running process under its launch-time AMUX_SESSION until it restarts"),
    ("status-events", "a record of status events under the old name"),
    ("test-receipts", "a record of test runs under the old name"),
    ("tmux-watchdog-restarts", "a record of watchdog restarts under the old name"),
    ("tmp", "the worker's scratch directory; its own files may name the path, so it is not moved under a running process"),
];

/// Rewrite the name-keyed references amux owns outside the database, after
/// the worker's files have moved to `new`, and report every one it leaves.
///
/// Root cause it fixes (2026-12-10, owner: "make sure renaming a worker
/// degrades nothing"): the cascade moved the worker's own files and DB rows,
/// but references written BY NAME elsewhere kept the old one. The guard's
/// orchestrator list lost the worker (it could open AskUserQuestion again,
/// the 2026-10-24 8 h stall), meta.json's cc_session_name made the Tasks tab
/// read the worker as "cross-linked to" its own old name, and peers' CC_PEERS
/// addressed nobody.
pub(crate) fn rename_name_references(old: &str, new: &str) -> (Vec<String>, Vec<Value>) {
    let mut steps = Vec::new();
    let mut left = Vec::new();
    let home = home();
    // 1. The worker's own env: name-list keys, and any key whose whole value
    //    is the old name (CC_DESC_BY, AMUX_SESSION), except free text and tags.
    let own_path = env_path(new);
    let mut own = EnvFile::load(&own_path);
    let mut own_changed: Vec<String> = Vec::new();
    for k in own.keys() {
        if OWN_ENV_NAME_EXEMPT.contains(&k.as_str()) {
            continue;
        }
        let v = own.get_or(&k, "").to_string();
        let next = if NAME_LIST_ENV_KEYS.contains(&k.as_str()) {
            replace_name_token(&v, old, new)
        } else if v.trim() == old {
            Some(new.to_string())
        } else {
            None
        };
        if let Some(n) = next {
            own.set(&k, &n);
            own_changed.push(k);
        }
    }
    // 2. The guard's name-keyed registry. boundaries.toml is owner-tier, so it
    //    is not rewritten here. A list the old name was in is carried by that
    //    list's own scoped env switch on the worker, which the guard reads
    //    from this env file on every call and which wins over the list.
    let (registry, _, _) = super::super::boundaries::load();
    for b in &registry {
        let id = b.get("id").and_then(|v| v.as_str()).unwrap_or("?").to_string();
        let mut refs = Vec::new();
        boundary_name_refs(b, "", old, &mut refs);
        for (path, env_key) in refs {
            let place = format!("boundaries.toml [{id}] {path}");
            match env_key {
                Some(ek) if path.ends_with("orchestrators") => {
                    if own.get(&ek).map(str::trim).unwrap_or("").is_empty() {
                        own.set(&ek, "1");
                        own_changed.push(ek.clone());
                        steps.push(format!("boundary {id}: {ek}=1 set, the old name was in {path}"));
                    } else {
                        steps.push(format!("boundary {id}: {ek} already set on the worker"));
                    }
                    rename_left(&mut left, old, new, place, &path,
                        &format!("owner-tier registry still lists the old name; {ek}=1 on the worker carries it until the owner replaces the name"));
                }
                _ => rename_left(&mut left, old, new, place, &path,
                    "owner-tier registry lists the old name and has no per-worker switch; the owner must replace the name"),
            }
        }
    }
    if !own_changed.is_empty() {
        match own.write(&own_path) {
            Ok(()) => steps.push(format!("env.self: {} rewritten", own_changed.join(","))),
            Err(e) => rename_left(&mut left, old, new, own_path.display().to_string(),
                &own_changed.join(","), &format!("write failed: {e}")),
        }
    }
    // 3. meta.json's cc_session_name is the Claude conversation's name; a
    //    value that is not the worker's own name reads as "cross-linked".
    let mut meta = load_meta(new);
    if meta.get("cc_session_name").and_then(Value::as_str) == Some(old) {
        meta.insert("cc_session_name".into(), json!(new));
        save_meta(new, &meta);
        steps.push("meta.cc_session_name: rewritten".into());
    }
    // 4. Every OTHER worker's env file: the name-list keys.
    if let Ok(rd) = std::fs::read_dir(sessions_dir()) {
        let mut n_files = 0usize;
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("env") || p == own_path {
                continue;
            }
            let mut ef = EnvFile::load(&p);
            let mut changed = false;
            for k in NAME_LIST_ENV_KEYS {
                if let Some(n) = ef.get(k).and_then(|v| replace_name_token(v, old, new)) {
                    ef.set(k, &n);
                    changed = true;
                }
            }
            if changed {
                match ef.write(&p) {
                    Ok(()) => n_files += 1,
                    Err(e) => rename_left(&mut left, old, new, p.display().to_string(),
                        "name-list keys", &format!("write failed: {e}")),
                }
            }
        }
        steps.push(format!("env.peers: {n_files} other worker file(s) rewritten"));
    }
    // 5. Group and global scope files, comments and order kept.
    let mut scope_files: Vec<PathBuf> = std::fs::read_dir(home.join("env"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("env"))
                .collect()
        })
        .unwrap_or_default();
    scope_files.push(home.join("amux.env"));
    for p in scope_files.iter().filter(|p| p.exists()) {
        let ef = EnvFile::load(p);
        let updates: Vec<(String, Option<String>)> = NAME_LIST_ENV_KEYS
            .iter()
            .filter_map(|k| {
                ef.get(k)
                    .and_then(|v| replace_name_token(v, old, new))
                    .map(|n| (k.to_string(), Some(n)))
            })
            .collect();
        if updates.is_empty() {
            continue;
        }
        match EnvFile::merge_plain(p, &updates) {
            Ok(()) => steps.push(format!("env.scope {}: rewritten", p.display())),
            Err(e) => rename_left(&mut left, old, new, p.display().to_string(),
                "name-list keys", &format!("write failed: {e}")),
        }
    }
    // 6. The owner's process env file: reported, never rewritten.
    let owner_env = EnvFile::load(&home.join("server.env"));
    for k in owner_env.keys() {
        if owner_env.get(&k).and_then(|v| replace_name_token(v, old, new)).is_some() {
            rename_left(&mut left, old, new, "server.env".into(), &k,
                "the owner's process env file; amux does not rewrite it");
        }
    }
    // 7. Name-keyed files the cascade leaves, each with why.
    for (dir, why) in NAME_KEYED_DIRS_LEFT {
        let Ok(rd) = std::fs::read_dir(home.join(dir)) else { continue };
        for e in rd.flatten() {
            let fname = e.file_name().to_string_lossy().to_string();
            let hit = fname == old
                || [".", "@"].iter().any(|sep| fname.starts_with(&format!("{old}{sep}")));
            if hit {
                rename_left(&mut left, old, new, format!("{dir}/{fname}"), "file", why);
            }
        }
    }
    (steps, left)
}

pub(super) async fn rename_session(state: &AppState, name: &str, raw_new: &str) -> Response {
    let new_name = sanitize_session_name(raw_new);
    if new_name.is_empty() {
        return jresp(StatusCode::BAD_REQUEST, json!({"error": "invalid name"}));
    }
    if new_name == name {
        // Honest no-op: nothing written anywhere, rev unmoved (Invariant 37).
        return j200(json!({
            "ok": true, "noop": true, "name": name,
            "message": format!("already named {name} — nothing to do"),
        }));
    }
    let _serialize = RENAME_LOCK.lock().await;
    let old_env = env_path(name);
    let new_env = env_path(&new_name);
    let resuming = !old_env.exists() && new_env.exists();
    if old_env.exists() && new_env.exists() {
        return jresp(
            StatusCode::CONFLICT,
            json!({"error": format!("'{new_name}' already exists")}),
        );
    }
    if !old_env.exists() && !new_env.exists() {
        return jresp(
            StatusCode::NOT_FOUND,
            json!({"error": format!("session '{name}' not found")}),
        );
    }
    let work_dir = if resuming {
        parse_env(&new_name).get_or("CC_DIR", "").to_string()
    } else {
        parse_env(name).get_or("CC_DIR", "").to_string()
    };
    // JOURNAL FIRST: a crash mid-cascade must be diagnosable from the event
    // log, not discovered as orphaned cards weeks later (ethos rule 4).
    emit_event(
        state,
        name,
        "session.rename.started",
        Some(json!({"old": name, "new": new_name, "resuming": resuming})),
        None,
        "config-rename",
    )
    .await;
    let mut steps: Vec<String> = Vec::new();
    let fail = |steps: &[String], err: String| {
        jresp(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({
                "error": err,
                "old": name, "new": new_name.clone(),
                "steps_completed": steps,
                "retry": format!("re-run PATCH config {{\"rename\": \"{new_name}\"}} — every step is skip-if-done, the retry completes the remainder"),
            }),
        )
    };
    // 1. tmux — session-level rename, skip-if-done. Runs before the env
    //    moves so a failure here leaves the registry untouched.
    {
        let running = tmux_sessions_set().await;
        if running.contains(&tmux_name(name)) {
            let stq = st(name);
            let new_tmux = tmux_name(&new_name);
            match tmux(&["rename-session", "-t", &stq, &new_tmux]).await {
                Some(o) if o.status.success() => steps.push("tmux: renamed".into()),
                Some(o) => {
                    return fail(
                        &steps,
                        format!(
                            "tmux rename-session failed: {}",
                            String::from_utf8_lossy(&o.stderr).trim()
                        ),
                    )
                }
                None => return fail(&steps, "tmux rename-session timed out".into()),
            }
        } else if running.contains(&tmux_name(&new_name)) {
            steps.push("tmux: already renamed".into());
        } else {
            steps.push("tmux: not running".into());
        }
    }
    // 2-6. Registry + per-session files, each convergent.
    if let Err(e) = move_if(&old_env, &new_env, "env", &mut steps) {
        return fail(&steps, e);
    }
    if let Err(e) = move_if(&mem_file(name), &mem_file(&new_name), "memory", &mut steps) {
        return fail(&steps, e);
    }
    if let Err(e) = move_if(&meta_path(name), &meta_path(&new_name), "meta", &mut steps) {
        return fail(&steps, e);
    }
    let draft = |n: &str| super::super::rt_y::draft_path(&home(), n);
    if let Err(e) = move_if(&draft(name), &draft(&new_name), "draft", &mut steps) {
        return fail(&steps, e);
    }
    if let Err(e) = move_if(&log_path(name), &log_path(&new_name), "log", &mut steps) {
        return fail(&steps, e);
    }
    if let Err(e) = move_if(
        &plain_log_path(name),
        &plain_log_path(&new_name),
        "plain-log",
        &mut steps,
    ) {
        return fail(&steps, e);
    }
    if let Err(e) = move_if(
        &transcripts_dir().join(name),
        &transcripts_dir().join(&new_name),
        "transcript-backups",
        &mut steps,
    ) {
        return fail(&steps, e);
    }
    if port_block_update(name, Some(&new_name)) {
        steps.push("port-block: moved".into());
    }
    // 7. Claude project symlink repair (py:76354) — best-effort, reported.
    if !work_dir.is_empty() {
        let link = claude_home()
            .join("projects")
            .join(project_name(&work_dir))
            .join("memory/MEMORY.md");
        if link
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(&link);
            #[cfg(unix)]
            let _ = std::os::unix::fs::symlink(mem_file(&new_name), &link);
            steps.push("claude-memory-symlink: repointed".into());
        }
    }
    // 8. Every DB reference, ONE transaction. Python's four tables may be
    //    absent on a fresh rust-only home — reported as absent, never a
    //    silent skip. UPDATE ... WHERE session=old is naturally convergent
    //    (a retry matches 0 rows).
    let counts: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let counts_c = counts.clone();
    let old_s = name.to_string();
    let new_s = new_name.clone();
    let db_result = state
        .store
        .write_async(move |conn| {
            ensure_fleet_tables(conn)?;
            let mut out = Vec::new();
            // Python's cascade (py:76375-76437). issues: active only —
            // historical/deleted keep the old name, matching Python.
            let python_tables = RENAME_MIGRATIONS;

            for (table, sql) in python_tables {
                match conn.execute(sql, rusqlite::params![new_s, old_s]) {
                    Ok(n) => out.push(format!("db.{table}: {n} row(s)")),
                    Err(_) => out.push(format!("db.{table}: table absent (fresh home)")),
                }
            }
            // FROM THE DECLARED LIST, not a second hand-maintained array
            // (AMUX-4033). This used to name four tables inline while the
            // schema had seventeen that a rename must carry; the missing ones
            // were not excluded, they were forgotten, and nothing said so.
            for table in simple_rename_tables() {
                match conn.execute(
                    &format!("UPDATE {table} SET session=?1 WHERE session=?2"),
                    rusqlite::params![new_s, old_s],
                ) {
                    Ok(n) => out.push(format!("db.{table}: {n} row(s)")),
                    // A table can legitimately be absent on an older home that
                    // has not run every migration. Reported, never skipped in
                    // silence — the whole failure being fixed here is a
                    // silent skip.
                    Err(e) => out.push(format!("db.{table}: not migrated ({e})")),
                }
            }
            // prefs session_reports is keyed by NAME inside a JSON blob —
            // Python orphans it and the renamed lane loses its self-reported
            // status until the next hook fires.
            let reports: Option<String> = conn
                .query_row(
                    "SELECT value FROM prefs WHERE key='session_reports'",
                    [],
                    |r| r.get(0),
                )
                .ok();
            if let Some(raw) = reports {
                if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                    if let Some(obj) = v.as_object_mut() {
                        if let Some(rep) = obj.remove(&old_s) {
                            obj.insert(new_s.clone(), rep);
                            conn.execute(
                                "UPDATE prefs SET value=?1 WHERE key='session_reports'",
                                [v.to_string()],
                            )?;
                            out.push("prefs.session_reports: key migrated".into());
                        } else {
                            out.push("prefs.session_reports: no report under old name".into());
                        }
                    }
                }
            }
            *counts_c.lock().unwrap() = out;
            Ok(crate::db::WriteOutcome {
                applied: true,
                events: vec![crate::db::PendingEvent {
                    entity_type: amux_core::revision::EntityType::Other("issue".into()),
                    entity_id: new_s.clone(),
                    mutation: amux_core::revision::MutationKind::Updated,
                    payload: None,
                }],
            })
        })
        .await;
    if let Err(e) = db_result {
        return fail(
            &steps,
            format!("db reference migration failed (transaction rolled back): {e}"),
        );
    }
    steps.extend(counts.lock().unwrap().iter().cloned());
    // Say WHICH tables kept the old name and WHY, rather than naming one of
    // them and leaving the rest to look like an oversight.
    for (t, d) in SESSION_SCOPED_FIELDS {
        if let RenameDisposition::KeepForAudit(why) = d {
            steps.push(format!("db.{t}: keeps the old name — {why}"));
        }
    }
    let overlap_outcomes: Vec<&str> = steps
        .iter()
        .filter(|step| step.starts_with("db.board_overlap_"))
        .map(String::as_str)
        .collect();
    tracing::info!(
        marker = "session_rename_overlap_lineage",
        old_session = name,
        new_session = %new_name,
        n_fields = overlap_outcomes.len(),
        outcomes = ?overlap_outcomes,
        "session rename reconciled live overlap addresses and retained historical attribution"
    );
    // 8b. Name-keyed references outside the DB (env values, peers' lists,
    //     meta, the guard's orchestrator list), plus what could not move.
    let wf = home().join("worker-files");
    if let Err(e) = move_if(
        &wf.join(format!("{name}.json")),
        &wf.join(format!("{new_name}.json")),
        "worker-files-index",
        &mut steps,
    ) {
        return fail(&steps, e);
    }
    let (ref_steps, mut left) = rename_name_references(name, &new_name);
    steps.extend(ref_steps);
    // Enabled schedules whose PROMPT names the old worker ("send amux-helper
    // one line"). Prompt text is the author's words and is not rewritten; a
    // send to the old name follows the rename journal, so it still arrives.
    let old_s = name.to_string();
    let prompt_refs: Vec<String> = state
        .store
        .read_async(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, command FROM schedules WHERE enabled=1 AND instr(command, ?1) > 0",
            )?;
            let rows = stmt.query_map([&old_s], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            Ok(rows
                .flatten()
                .filter(|(_, c)| {
                    c.split(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.')))
                        .any(|t| t.trim_end_matches('.') == old_s)
                })
                .map(|(id, _)| id)
                .collect())
        })
        .await
        .unwrap_or_default();
    for id in prompt_refs {
        rename_left(&mut left, name, &new_name, format!("schedules {id}"), "command",
            "the schedule's prompt text names the old worker; it is the author's words and is not rewritten, and a send to the old name follows the rename");
    }
    // 9. Re-export AMUX_SESSION for future panes (py:76416) — best-effort;
    //    the RUNNING shell keeps its env until restart, same as Python.
    if is_running(&new_name).await {
        let stq = st(&new_name);
        let _ = tmux(&["setenv", "-t", &stq, "AMUX_SESSION", &new_name]).await;
        steps.push("tmux-env: AMUX_SESSION re-exported for future panes".into());
    }
    emit_event(
        state,
        &new_name,
        "session.renamed",
        Some(json!({"old": name, "new": new_name, "resuming": resuming, "steps": steps})),
        None,
        "config-rename",
    )
    .await;
    j200(json!({
        "ok": true,
        "name": new_name,
        "message": format!("renamed to {new_name}"),
        "resumed_partial": resuming,
        "steps": steps,
        "left": left,
    }))
}

// ---------------------------------------------------------------------------
// Hot model switching (AMUX-2617)
// ---------------------------------------------------------------------------
//
// A model/effort change on a LIVE claude session is delivered as an in-session
// `/model <id>` slash command instead of a restart. The conversation, its
// context, and the loaded logs all survive — which is the whole ask: The owner
// switched models inside Claude Code mid-conversation and "didn't have to
// re-load all logs and stuff".
//
// Why this had to be built rather than turned on: the capability was DECLARED
// and never reached a session (ethos rule 1). provider/claude.rs has answered
// `hot_model_switch: true` since RR-0043, and amux-core's
// classify_config_change returns `NextTurn` for a same-provider model change
// on a provider with that capability — but every fleet model change still went
// through restart_for_swap (graceful /exit, kill tmux, relaunch --resume),
// paying a restart, a resume, and the whole boot choreography.
//
// SYNTAX, verified against Claude Code v2.1.226 in a throwaway tmux pane on
// 2026-08-09 (transcript on the card) — not read off a doc:
//   /model sonnet                    -> "Set model to Sonnet 5 and saved as
//                                       your default for new sessions"
//   /model claude-haiku-4-5-20251001 -> full dated ids are accepted
//   /model claude-opus-5[1m]         -> "Set model to Opus 5 (1M context)…"
//   /effort high                     -> "Set effort level to high (saved as
//                                       your default for new sessions): …"
//   /model definitely-not-a-model    -> "Model 'definitely-not-a-model' not
//                                       found"
// So the SPA's picker VALUES (crates/amux-dashboard/static/app.js: `opus`,
// `claude-opus-5[1m]`, `claude-haiku-4-5-20251001`, …) go through verbatim and
// no id-mapping table is needed. One would be a second place to keep in step
// with a list amux does not own, and it would silently mistranslate every id
// added after it was written.
//
// The rejection line matters as much as the ack: it is what makes a bad id
// VISIBLE, so a hot switch that the agent refuses falls back to a restart and
// says so, instead of leaving the config and the agent disagreeing about which
// model is running (ethos rule 4).
//
// `/model` with NO argument opens an interactive picker ("Enter to set as
// default · s to use this session only"). amux does not drive it: a
// keystroke-driven picker is exactly the terminal-driving D1 exists to retire,
// and it cannot express an arbitrary model id anyway. A change BACK to the
// provider default (empty value) therefore keeps the restart path.
//
// KNOWN SIDE EFFECT, accepted and named rather than discovered later: the
// argument form of `/model` also writes `model` into ~/.claude/settings.json
// ("saved as your default for new sessions"); the picker's `s` key is the only
// session-scoped alternative and it cannot take an arbitrary id. This is inert
// for the fleet because every amux claude launch passes an explicit --model
// (the session's CC_FLAGS, or CC_DEFAULT_FLAGS when it has none — see
// dedupe_default_flags), which overrides the global default. It does change
// the default for a bare `claude` a human starts by hand.

// THE CONFIRMATION DIALOG, and how it was found. A mid-conversation model
// switch is not silent — Claude Code asks:
//
//     Switch model?                      | Change effort level?
//     Your next response will be slower and use more tokens
//     This conversation is cached for the current model. Switching to Haiku
//     4.5 means the full history gets re-read on your next message.
//   ❯ 1. Yes, switch to Haiku 4.5           | 1. Yes, switch to high
//     2. No, go back                        | 2. No, go back
//
// — one dialog per changed key, and the TITLES differ while the body does not.
//
// It is in no `--help` output and it does not appear on a fresh pane, so the
// only way to find it was to run the shipped path against a session with a
// real conversation. The first two live runs fell back to a restart on
// switches that had ALREADY landed — the delivery was fine, the pane was
// sitting on an unanswered dialog — and the fallback's own log line (the pane
// tail, added for exactly this reason) is what showed it. Without that tail
// the symptom is "hot switching does not work", and the natural next move is
// to widen the timeout, which would never have helped.
//
// amux answers it. That is not amux deciding something that was the user's to
// decide (D2 / ethos rule 8): the switch was requested explicitly through the
// API by whoever operated the picker, and this dialog asks only whether they
// meant the thing they just asked for. Leaving it unanswered would park the
// session on a selector amux itself opened, and would make the feature useless
// on precisely the sessions it exists for — the ones with a conversation worth
// keeping.

/// Is `id` a model a Claude worker can run: an alias, or a Claude id in the
/// live catalog (static catalog when the live one has not loaded), with or
/// without the `[1m]` long-context suffix.
pub(crate) fn claude_model_known(id: &str) -> bool {
    let base = id.trim().trim_end_matches("[1m]");
    if matches!(base, "opus" | "sonnet" | "haiku" | "fable" | "opusplan" | "default") {
        return true;
    }
    let live: Vec<String> = crate::provider::live_catalog::current()
        .map(|snap| snap.entries.iter()
            .filter_map(|e| serde_json::to_value(e).ok())
            .filter(|v| v.get("provider").and_then(Value::as_str) == Some("claude"))
            .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
            .collect())
        .unwrap_or_default();
    if !live.is_empty() {
        return live.iter().any(|m| m == base);
    }
    crate::provider::model_catalog::catalog().into_iter().any(|m| m.provider == "claude" && m.id == base)
}

/// The global defaults a `/model` or `/effort` argument rewrites.
pub(super) const CLAUDE_DEFAULT_KEYS: [&str; 2] = ["model", "effortLevel"];

/// The current values of [`CLAUDE_DEFAULT_KEYS`] in `<claude_home>/settings.json`
/// (`None` for an absent key or an unreadable file).
pub(crate) fn claude_global_defaults(claude_home: &std::path::Path) -> Vec<Option<Value>> {
    let v: Value = std::fs::read_to_string(claude_home.join("settings.json"))
        .ok()
        .and_then(|r| serde_json::from_str(&r).ok())
        .unwrap_or(Value::Null);
    CLAUDE_DEFAULT_KEYS.iter().map(|k| v.get(*k).cloned()).collect()
}

/// Put [`CLAUDE_DEFAULT_KEYS`] back to `prev`, touching nothing else in the
/// file (it is shared with hooks and with the owner's own edits). A string value
/// already present is replaced IN PLACE, so the file keeps its key order and
/// formatting; only adding or removing a key rewrites the whole object.
pub(crate) fn restore_claude_global_defaults(claude_home: &std::path::Path, prev: &[Option<Value>], session: &str) {
    let path = claude_home.join("settings.json");
    let Ok(raw) = std::fs::read_to_string(&path) else { return };
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) else { return };
    let mut text = raw.clone();
    let mut rewrite = obj.clone();
    let mut changed = Vec::new();
    let mut needs_full = false;
    for (k, want) in CLAUDE_DEFAULT_KEYS.iter().zip(prev) {
        if obj.get(*k) == want.as_ref() {
            continue;
        }
        changed.push(*k);
        match (obj.get(*k), want) {
            (Some(Value::String(_)), Some(Value::String(w))) => {
                let re = regex::Regex::new(&format!(r#"("{}"\s*:\s*)"(?:[^"\\]|\\.)*""#, regex::escape(k))).expect("static pattern");
                let lit = serde_json::to_string(w).unwrap_or_default();
                text = re.replacen(&text, 1, |c: &regex::Captures| format!("{}{}", &c[1], lit)).into_owned();
            }
            _ => needs_full = true,
        }
        match want {
            Some(v) => { rewrite.insert(k.to_string(), v.clone()); }
            None => { rewrite.remove(*k); }
        }
    }
    if changed.is_empty() {
        return;
    }
    let body = if needs_full {
        serde_json::to_string_pretty(&Value::Object(rewrite)).unwrap_or_default() + "\n"
    } else {
        text
    };
    // Never write something that is not the intended JSON.
    let Ok(check) = serde_json::from_str::<Value>(&body) else { return };
    if CLAUDE_DEFAULT_KEYS.iter().zip(prev).any(|(k, w)| check.get(*k) != w.as_ref()) {
        return;
    }
    let tmp = path.with_extension("json.amux-tmp");
    if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
        tracing::info!(session, keys = ?changed, measured = true, n_considered = changed.len(),
            verdict = "claude_global_default_restored",
            "a worker's live model/effort switch rewrote the global claude default; restored it");
    }
}

/// What Claude Code prints when a slash config command lands.
pub(super) const CC_MODEL_ACK: &str = "Set model to ";
pub(super) const CC_EFFORT_ACK: &str = "Set effort level to ";
/// …and when it refuses the id ("Model 'x' not found").
pub(super) const CC_SLASH_REJECT: &str = "not found";
/// The body every mid-conversation config-change confirmation shares — the
/// model dialog and the effort dialog differ in TITLE but not in this line.
pub(super) const CC_CONFIG_CONFIRM_BODY: &str = "This conversation is cached for the current";
/// How far below the echoed command the answer may sit. Claude renders it on
/// the very next line (`  ⎿  Set model to …`); the slack absorbs a wrap.
pub(super) const SLASH_ACK_WINDOW: usize = 6;
/// The slash command is handled locally by the CLI, so the ack renders in well
/// under a second — but a mid-conversation switch interposes the confirmation
/// dialog above, which amux has to see and answer first. Poll rather than
/// sleeping a fixed budget so a loaded machine does not turn a working switch
/// into a restart.
pub(super) const HOT_ACK_TIMEOUT: Duration = Duration::from_secs(12);
/// How long to watch for the confirmation dialog of a switch that was QUEUED
/// on the steering queue rather than delivered immediately.
pub(super) const QUEUED_CONFIRM_WATCH: Duration = Duration::from_secs(300);

/// How a model/effort change reaches a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SwapMode {
    /// Delivered to the running agent — conversation kept, no restart.
    Hot,
    /// Stop + relaunch with --resume: the pre-AMUX-2617 behaviour, still the
    /// fallback for everything the hot path cannot do honestly.
    Restart,
    /// Nothing is running, so rewriting the env file IS the whole change.
    EnvOnly,
}

impl SwapMode {
    /// The wire tag the SPA toasts on.
    pub(super) fn tag(self) -> &'static str {
        match self {
            SwapMode::Hot => "hot",
            SwapMode::Restart => "restart",
            SwapMode::EnvOnly => "env_only",
        }
    }
}

/// Pick the weakest mode that honestly applies the change. Pure, so the choice
/// is unit-testable without tmux, a provider process, or a live session.
///
/// `expressible` = "this change can be stated as a slash command with an
/// argument" — false for a reset to the provider default (see the module note
/// on the argument-less picker).
pub(super) fn plan_config_swap(
    provider: &str,
    caps: &ProviderCapabilities,
    running: bool,
    expressible: bool,
) -> SwapMode {
    if !running {
        return SwapMode::EnvOnly;
    }
    // `provider == "claude"` is NOT redundant with the capability. The
    // capability says "this provider can change model without a restart"; the
    // provider check says "and amux knows the syntax to ask it to". An adapter
    // can legitimately set the flag before anyone has taught session_verbs its
    // slash command, and over-restarting is the honest fallback for a
    // capability nobody has wired a delivery path for.
    if caps.hot_model_switch && provider == "claude" && expressible {
        SwapMode::Hot
    } else {
        SwapMode::Restart
    }
}

/// What the agent did about one delivered slash config command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HotOutcome {
    /// Acknowledged in the agent's own UI.
    Applied,
    /// Accepted but parked on the steering queue — it lands at the next turn
    /// boundary. NOT a failure: restarting a mid-turn session to apply a model
    /// change is precisely the cost this feature removes, and `NextTurn` is
    /// what amux-core classifies this change as anyway.
    Queued,
    /// Not delivered, or delivered and refused. The caller MUST fall back to
    /// the restart path and say that it did.
    Failed(String),
}

/// Count "`cmd` was echoed and answered with `marker`" pairs in a pane.
///
/// Anchored on the ECHOED command, not on a bare substring search for the ack:
/// a pane still showing an earlier "Set model to …" would match a bare search
/// forever, and a filter that matches everything returns a confident wrong
/// answer rather than silence (ethos rule 7). The shape being matched is what
/// Claude Code actually renders:
///     ❯ /model sonnet
///       ⎿  Set model to Sonnet 5 and saved as your default for new sessions
pub(super) fn slash_answer_count(pane: &str, cmd: &str, marker: &str) -> usize {
    let clean = strip_ansi(pane);
    let lines: Vec<&str> = clean.lines().collect();
    let mut hits = 0;
    for (i, l) in lines.iter().enumerate() {
        if !l.contains(cmd) {
            continue;
        }
        if lines
            .iter()
            .skip(i + 1)
            .take(SLASH_ACK_WINDOW)
            .any(|c| c.contains(marker))
        {
            hits += 1;
        }
    }
    hits
}

/// The rejection line for `cmd`, if the pane shows one.
pub(super) fn slash_reject_line(pane: &str, cmd: &str) -> Option<String> {
    let clean = strip_ansi(pane);
    let lines: Vec<&str> = clean.lines().collect();
    for (i, l) in lines.iter().enumerate() {
        if !l.contains(cmd) {
            continue;
        }
        if let Some(c) = lines
            .iter()
            .skip(i + 1)
            .take(SLASH_ACK_WINDOW)
            .find(|c| c.contains(CC_SLASH_REJECT))
        {
            return Some(
                c.trim()
                    .trim_start_matches(['⎿', '│', ' '])
                    .trim()
                    .to_string(),
            );
        }
    }
    None
}

/// Read the pane's verdict on a slash config command, comparing AFTER against
/// BEFORE so a stale ack left on screen by an earlier switch cannot be
/// mistaken for this one. `None` = no verdict yet, keep polling.
///
/// The comparison is deliberately asymmetric: a scrolled-off older pair can
/// hide a real ack (count stays level -> `None` -> an unnecessary restart),
/// but nothing can manufacture one. False negatives cost a restart; a false
/// positive would leave the agent on the old model while amux reported
/// success, which is the failure this whole path exists to avoid.
pub(super) fn slash_verdict(before: &str, after: &str, cmd: &str, ack: &str) -> Option<HotOutcome> {
    if slash_answer_count(after, cmd, ack) > slash_answer_count(before, cmd, ack) {
        return Some(HotOutcome::Applied);
    }
    if slash_answer_count(after, cmd, CC_SLASH_REJECT)
        > slash_answer_count(before, cmd, CC_SLASH_REJECT)
    {
        return Some(HotOutcome::Failed(
            slash_reject_line(after, cmd).unwrap_or_else(|| "rejected by the agent".into()),
        ));
    }
    None
}

/// The key that CONFIRMS a pending config-change dialog, if one is on screen.
///
/// Anchored on the dialog's BODY, not its title. The model dialog is titled
/// "Switch model?" and the effort one "Change effort level?" — pinning the
/// title made `/effort` fall back to a restart on its first live run while
/// `/model` worked, with the two failures looking nothing alike. The body line
/// is the invariant across the family, and it is also what identifies the
/// dialog as "this config change re-reads the conversation, confirm?" rather
/// than some other selector amux must not touch.
///
/// The choice is read from the OPTION TEXT ("Yes"), never hardcoded to `1`, so
/// a reordering of the two options cannot silently turn a confirm into a
/// cancel — the failure mode where amux reports a switch and presses "No".
pub(super) fn config_switch_confirm_key(pane: &str) -> Option<String> {
    let clean = strip_ansi(pane);
    if !clean.contains(CC_CONFIG_CONFIRM_BODY) {
        return None;
    }
    let re = cached_re!(r"(?i)(?:^|\s)(\d+)\.\s*yes\b");
    clean
        .lines()
        .find_map(|l| re.captures(l).map(|c| c[1].to_string()))
}

/// Watch for the confirmation dialog of a switch that went onto the STEERING
/// QUEUE instead of being delivered inline, and answer it once.
///
/// A queued `/model` lands at the next turn boundary, long after this request
/// has returned — and the dialog then opens with nobody to answer it, parking
/// the session on a selector amux itself asked for. Bounded, single-shot, and
/// narrow: it only ever answers a "Switch model?" dialog. If the window
/// expires the dialog is still on screen and the session reads as `waiting` on
/// the dashboard — stalled and SEEN, never stalled and silent.
pub(super) fn spawn_switch_confirm_watcher(name: &str) {
    let name = name.to_string();
    crate::db::interactions::spawn(async move {
        let deadline = std::time::Instant::now() + QUEUED_CONFIRM_WATCH;
        while std::time::Instant::now() < deadline {
            sleep_ms(2000).await;
            let pane = tmux_capture(&name, 40).await;
            if let Some(key) = config_switch_confirm_key(&pane) {
                send_key(&name, &key).await;
                tracing::info!(session = %name, key, "hot config: confirmed a queued config change");
                return;
            }
        }
        tracing::warn!(
            session = %name,
            "hot config: a queued config change never showed its confirmation inside the watch window"
        );
    });
}

/// Deliver one slash config command to a live session and report what the
/// agent did about it.
///
/// Delivery goes through `send_text` — the SAME choreography the send verb
/// uses (resume-picker guard, status-gated Escape discipline with the 1.3s
/// double-Escape rule, C-u clear, the @/slash picker close before Enter,
/// steering enqueue at a selector) — never hand-rolled send-keys. Every one of
/// those guards was paid for by an incident; a second, thinner copy of the
/// choreography here would rediscover all of them.
pub(super) async fn deliver_hot_config(state: &AppState, name: &str, cmd: &str, ack: &str) -> HotOutcome {
    let before = tmux_capture(name, 40).await;
    // HOLD A MID-TURN SWITCH UNTIL THE TURN ENDS (AMUX-5759, live test
    // 2026-10-08). Sent while generating, `/model haiku` went through the
    // steering queue, which Claude Code consumes MID-turn: the rest of the
    // running turn was answered by the new model, which misread the moment
    // ("There's no pending request in this message"). The API said "applies
    // at the next turn boundary"; now it does.
    if detect_claude_status(&before) == "active" {
        let (st, n, c, a) = (state.clone(), name.to_string(), cmd.to_string(), ack.to_string());
        tokio::spawn(async move {
            for _ in 0..900 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if detect_claude_status(&tmux_capture(&n, 40).await) != "active" {
                    tracing::info!(session = %n, cmd = %c, measured = true, n_considered = 1,
                        verdict = "hot_config_held_to_turn_end", "a mid-turn config switch was delivered at the turn boundary");
                    let before = tmux_capture(&n, 40).await;
                    let outcome = deliver_hot_config_now(&st, &n, &c, &a, before).await;
                    // The change was reported as "applies when the turn ends";
                    // say whether it did, so the card and a sweep can tell.
                    if let Some(model) = c.strip_prefix("/model ") {
                        match outcome {
                            HotOutcome::Applied => {
                                set_confirmed_active_model(&n, "claude", Some(model));
                                record_model_change(&n, "claude", model, "applied", "delivered when the turn ended");
                            }
                            // Not refused: still wanted, and tried again (retry_model_change).
                            HotOutcome::Failed(why) => record_model_change(&n, "claude", model, if why.contains(CC_SLASH_REJECT) { "refused" } else { "turn_end" },
                                &format!("delivered when the turn ended, but {why}")),
                            HotOutcome::Queued => {}
                        }
                    }
                    return;
                }
            }
            tracing::warn!(session = %n, cmd = %c, measured = true, n_considered = 1,
                verdict = "hot_config_turn_never_ended", "the turn did not end in 30 min; delivering the switch anyway");
            let _ = send_text(&st, &n, &c, true, SendOrigin::Automation).await;
            spawn_switch_confirm_watcher(&n);
            if let Some(model) = c.strip_prefix("/model ") {
                record_model_change(&n, "claude", model, "turn_end",
                    "the turn did not end in 30 minutes; the switch was sent anyway and is unconfirmed");
            }
        });
        return HotOutcome::Queued;
    }
    deliver_hot_config_now(state, name, cmd, ack, before).await
}

/// Try again to put an idle Claude worker on the model its owner chose. One try at the
/// end of a turn, held in this process's memory, lost the switch to a full input box or a
/// server restart: a worker ran 28 h on the old model (owner, 2026-12-25). Typed first;
/// with `restart` (nothing in hand to lose) a worker that cannot be typed to starts again
/// on the model, in its conversation. What it said, for the log.
pub(crate) async fn retry_model_change(state: &AppState, name: &str, model: &str, restart: bool) -> &'static str {
    if composer_state(&tmux_capture_live_frame(name).await).typed().is_some() {
        return "unsent_text";
    }
    let cmd = format!("/model {model}");
    let (now, why) = if restart {
        let rep = apply_live_config_change(state, name, "claude", true, &[(cmd, CC_MODEL_ACK)], true, "model swap").await;
        let why = rep.hot_error.clone().unwrap_or_else(|| rep.note.trim().trim_matches(|c| c == '(' || c == ')').to_string());
        (if rep.rejected { "refused" } else if rep.applied { "applied" } else { "turn_end" }, why)
    } else {
        // A live /model also rewrites the default every other session starts on: put it back.
        let (home, defaults) = (claude_home(), claude_global_defaults(&claude_home()));
        let said = deliver_hot_config(state, name, &cmd, CC_MODEL_ACK).await;
        restore_claude_global_defaults(&home, &defaults, name);
        match said {
            HotOutcome::Applied => ("applied", "switched when the worker was next idle".to_string()),
            HotOutcome::Queued => ("turn_end", "the worker is mid-turn; it switches when the turn ends".to_string()),
            HotOutcome::Failed(w) => (if w.contains(CC_SLASH_REJECT) { "refused" } else { "turn_end" }, w),
        }
    };
    if now == "applied" {
        set_confirmed_active_model(name, "claude", Some(model));
    }
    record_model_change(name, "claude", model, now, &why);
    now
}

/// Deliver one config slash command to a pane that is not mid-turn and wait
/// for its acknowledgement (answering the confirmation dialog).
pub(super) async fn deliver_hot_config_now(state: &AppState, name: &str, cmd: &str, ack: &str, before: String) -> HotOutcome {
    let (sent, msg) = send_text(state, name, cmd, true, SendOrigin::Automation).await;
    tracing::info!(session = name, cmd, sent, result = %msg, "hot config: delivered");
    if !sent {
        return HotOutcome::Failed(msg);
    }
    // send_text says exactly "sent" only when the keys landed and Enter was
    // pressed against a live prompt. Every other success string ("queued
    // (steering) …", "sent (auto-woke)", "sent (waiting for in-flight boot)")
    // means delivery is deferred, so there is nothing to confirm yet — and
    // claiming a verdict we cannot see is what rule 4 forbids.
    if msg != "sent" {
        spawn_switch_confirm_watcher(name);
        return HotOutcome::Queued;
    }
    let deadline = std::time::Instant::now() + HOT_ACK_TIMEOUT;
    let mut last = String::new();
    let mut confirmed = false;
    while std::time::Instant::now() < deadline {
        sleep_ms(250).await;
        last = tmux_capture(name, 40).await;
        if let Some(v) = slash_verdict(&before, &last, cmd, ack) {
            return v;
        }
        // The switch is waiting on its confirmation dialog: answer it once and
        // keep polling for the ack that follows.
        if !confirmed {
            if let Some(key) = config_switch_confirm_key(&last) {
                send_key(name, &key).await;
                confirmed = true;
                tracing::info!(
                    session = name,
                    cmd,
                    key,
                    "hot config: confirmed the config-change dialog"
                );
            }
        }
    }
    // A fallback that leaves no trace is indistinguishable from a switch that
    // never happened (ethos rule 4) — and the first live run of this path fell
    // back on a switch that HAD landed, which was only diagnosable because the
    // restart's --resume replayed the ack into the new pane. Log what the pane
    // actually said, so the next timeout is decidable from the log alone.
    let clean = strip_ansi(&last);
    let tail: String = clean.lines().rev().take(12).collect::<Vec<_>>().join(" | ");
    tracing::warn!(
        session = name,
        cmd,
        ack,
        echo_seen = clean.contains(cmd),
        ack_seen = clean.contains(ack),
        pane_tail = %tail,
        "hot config: no acknowledgement, falling back to a restart"
    );
    HotOutcome::Failed(format!(
        "no acknowledgement in the pane within {}s",
        HOT_ACK_TIMEOUT.as_secs()
    ))
}

/// The verdict on a whole change once every slash command has been delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HotFold {
    /// Every command was acknowledged by the agent.
    AllApplied,
    /// Nothing failed, but at least one command is parked for the next turn.
    SomeQueued,
    /// At least one command did not land. Carries the reason so the caller can
    /// report WHY it fell back, not merely that it did.
    Failed(String),
}

/// Fold per-command outcomes. Failure dominates queued, which dominates
/// applied — a change is only "live" when all of it is.
pub(super) fn fold_hot_outcomes(outcomes: &[HotOutcome]) -> HotFold {
    if let Some(HotOutcome::Failed(why)) =
        outcomes.iter().find(|o| matches!(o, HotOutcome::Failed(_)))
    {
        return HotFold::Failed(why.clone());
    }
    if outcomes.contains(&HotOutcome::Queued) {
        return HotFold::SomeQueued;
    }
    HotFold::AllApplied
}

/// THE fallback rule, as one pure function the delivery path actually calls:
/// a hot switch that did not land becomes a restart. Never a silent stay on
/// the old model, and never a "hot" report for a switch nobody confirmed.
pub(super) fn mode_after_delivery(fold: &HotFold) -> SwapMode {
    match fold {
        HotFold::Failed(_) => SwapMode::Restart,
        HotFold::AllApplied | HotFold::SomeQueued => SwapMode::Hot,
    }
}

/// The restart path queues a compact, structured re-hydration from the board.
/// Terminal scrollback is diagnostic evidence, not a context protocol: replay
/// leaked secrets and stale instructions across providers in the live audit.
pub(super) async fn restart_with_structured_resume(
    state: &AppState,
    name: &str,
    provider: &str,
    reason: &str,
) -> bool {
    if !mark_pending_structured_resume(state, name, reason) {
        return false;
    }
    restart_for_swap(state, name, provider).await
}

/// What a config change did, in the shape the API reports it.
pub(super) struct SwapReport {
    pub(super) mode: SwapMode,
    /// The agent itself refused the value ("Model 'x' not found"): nothing was
    /// changed, and the caller must put the env file back (AMUX-5759).
    pub(super) rejected: bool,
    /// Is the RUNNING agent on the new config now? False for a change parked
    /// on the steering queue, for a failed restart, and for `EnvOnly` (there
    /// is no agent; the next start picks it up).
    pub(super) applied: bool,
    /// Appended to the human message so the response says what happened
    /// instead of leaving the caller to infer it.
    pub(super) note: &'static str,
    /// Set when the hot path was tried and did not land — the fallback must
    /// leave a trace, not just a different outcome (ethos rule 6).
    pub(super) hot_error: Option<String>,
}

/// Apply a model/effort change whose new CC_FLAGS are already on disk: hot
/// when the provider can take it, restart otherwise, restart as the fallback
/// when the hot delivery does not land.
///
/// `cmds` are the slash commands (with the ack each one prints), in the order
/// they must be delivered. An EMPTY list means nothing has to reach the agent.
/// `expressible` is false when any part of the change has no argument form.
pub(super) async fn apply_live_config_change(
    state: &AppState,
    name: &str,
    provider: &str,
    running: bool,
    cmds: &[(String, &'static str)],
    expressible: bool,
    reason: &str,
) -> SwapReport {
    let caps = super::super::workers::provider_caps(provider);
    let mode = plan_config_swap(provider, &caps, running, expressible && !cmds.is_empty());
    match mode {
        SwapMode::EnvOnly => SwapReport {
            mode,
            applied: false,
            note: "",
            hot_error: None,
            rejected: false,
        },
        SwapMode::Hot => {
            // `/model x` and `/effort x` also save x as the GLOBAL default in
            // ~/.claude/settings.json ("saved as your default for new
            // sessions"), so a worker's switch changed the model of every
            // claude the owner starts by hand (2026-10-08: a test switch rewrote
            // claude-opus-5-5 to sonnet). Snapshot the defaults, put them back.
            let defaults = (provider == "claude").then(|| claude_global_defaults(&claude_home()));
            let mut outcomes = Vec::with_capacity(cmds.len());
            for (cmd, ack) in cmds {
                let o = deliver_hot_config(state, name, cmd, ack).await;
                let failed = matches!(o, HotOutcome::Failed(_));
                outcomes.push(o);
                if failed {
                    // Stop delivering: the agent's config and the env file
                    // already disagree, and a second command layered on top of
                    // an unknown state only widens the gap.
                    break;
                }
            }
            let fold = fold_hot_outcomes(&outcomes);
            if let Some(prev) = defaults {
                let home = claude_home();
                restore_claude_global_defaults(&home, &prev, name);
                if !matches!(fold, HotFold::AllApplied) {
                    // Queued mid-turn: the command runs at the next boundary
                    // and saves again then. Watch for it, then restore.
                    let name = name.to_string();
                    tokio::spawn(async move {
                        // Covers the 30-minute turn-end hold in deliver_hot_config.
                        for _ in 0..400 {
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            if claude_global_defaults(&home) != prev {
                                restore_claude_global_defaults(&home, &prev, &name);
                                break;
                            }
                        }
                    });
                }
            }
            match mode_after_delivery(&fold) {
                SwapMode::Restart => {
                    let why = match fold {
                        HotFold::Failed(w) => w,
                        _ => String::new(),
                    };
                    // AMUX-5759 live test: a bad model id was REFUSED by the
                    // agent, and amux restarted the worker ON that id anyway,
                    // breaking it. A refusal is an answer, not a missing ack:
                    // keep the running session and say so.
                    if why.contains(CC_SLASH_REJECT) {
                        tracing::warn!(session = name, reason, why = %why, measured = true, n_considered = 1,
                            verdict = "hot_config_rejected_kept_running",
                            "the agent refused the new value; nothing changed and no restart");
                        return SwapReport {
                            mode: SwapMode::Hot,
                            rejected: true,
                            applied: false,
                            note: " (refused by the agent; nothing changed, no restart)",
                            hot_error: Some(why),
                        };
                    }
                    let restarted =
                        restart_with_structured_resume(state, name, provider, reason).await;
                    SwapReport {
                        mode: SwapMode::Restart,
                        applied: restarted,
                        note: if restarted {
                            " (live switch failed; session restarted to apply the change)"
                        } else {
                            " (live switch failed AND the restart failed — the session may still be on the old model)"
                        },
                        hot_error: Some(why),
                        rejected: false,
                    }
                }
                _ => SwapReport {
                    mode: SwapMode::Hot,
                    applied: matches!(fold, HotFold::AllApplied),
                    note: if matches!(fold, HotFold::AllApplied) {
                        " (switched live — conversation kept, no restart)"
                    } else {
                        " (session is mid-turn — queued, applies at the next turn boundary; no restart)"
                    },
                    hot_error: None,
                rejected: false,
                },
            }
        }
        SwapMode::Restart => {
            let restarted = restart_with_structured_resume(state, name, provider, reason).await;
            if !restarted {
                tracing::warn!(
                    session = name,
                    provider,
                    reason,
                    measured = true,
                    n_considered = 1,
                    verdict = "config_restart_failed",
                    "config was saved but the worker did not restart"
                );
            }
            SwapReport {
                mode,
                applied: restarted,
                note: if restarted {
                    " (session restarted)"
                } else {
                    " (restart failed)"
                },
                hot_error: None,
                rejected: false,
            }
        }
    }
}

/// Every config write drops the cached session list (AMUX-2926).
///
/// A WRAPPER, not a call at each return: `config_patch_inner` returns from a
/// dozen places — one per field — so invalidating inside it would mean adding
/// the same line to each, and the next field added would silently not get it.
/// One choke point cannot be missed.
///
/// Deliberately unconditional, including on the error paths. A 400 usually
/// means nothing was written, but "usually" is doing load-bearing work there:
/// several branches write one field and then reject a second. Clearing a cache
/// that did not need clearing costs one rebuild; NOT clearing one that did is
/// the bug this fixes.
/// Who a description edit comes from: the worker named by the request's
/// session header, else the owner. Carried in the body as `_desc_by` so
/// `config_patch` keeps its one signature.
pub(crate) fn with_desc_writer(body: &Value, headers: &HeaderMap) -> Value {
    let mut b = body.clone();
    if let Some(o) = b.as_object_mut() {
        if o.contains_key("desc") || o.contains_key("desc_revert") {
            let w = super::super::groups::hdr_worker(headers);
            o.insert("_desc_by".into(), json!(if w.is_empty() { "owner".to_string() } else { w }));
        }
    }
    b
}

pub(super) fn desc_writer(body: &Value) -> String {
    body.get("_desc_by").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("owner").to_string()
}

/// Who turned a worker's board on, when another worker did it.
pub(crate) const BOARD_GRANT_KEY: &str = "AMUX_BOARD_GRANTED_BY";

#[derive(Debug, PartialEq)]
pub(crate) enum BoardGrant {
    Allow,
    /// Another worker turns this worker's board on, with this reason.
    Peer(String),
    Refuse(StatusCode, &'static str, String),
}

/// A WORKER MAY TURN ON ANOTHER WORKER'S BOARD, EXPLICITLY (owner,
/// 2026-12-13: "workers should if they need to be able to turn on the board
/// of another worker, but that should obviously be explicit"). One shared task
/// record beats private ledgers that drift (docs/design/task-handoff.md), so a
/// worker with no board is not told to keep its own files when a peer needs to
/// hand it work. The board this turns on records only: it never types into the
/// worker unless the owner set AMUX_BOARD_STEERS.
///
/// - The owner (no worker header, a signed-in member, or a lane that speaks
///   for the owner) may set it any way: unchanged.
/// - A worker may turn its OWN board on or off.
/// - A worker may turn ANOTHER worker's board on only with a reason, only for
///   a worker in its reach (the send path's check), and never for an isolated
///   worker (isolation is the owner's). The grant is recorded on the target.
/// - Turning another worker's board off, or back to inherited, is the owner's.
///   Before this, any worker could flip any worker's board silently.
pub(crate) fn board_grant_decision(caller: &str, owner: bool, target: &str, body: &Value) -> BoardGrant {
    let on = ["board_enabled", "board_force_adherence"].iter()
        .any(|k| body.get(*k).is_some_and(|v| !v.is_null() && py_truthy(v)));
    // An isolated worker's board is the owner's to turn on, for itself too.
    if !owner && caller == target && on && session_is_isolated(target) && !is_admin_worker(target) {
        return BoardGrant::Refuse(StatusCode::FORBIDDEN, "board_grant_isolated_owner_only",
            format!("{target} is isolated; only the owner can turn its board on, in its Board tab"));
    }
    if owner || caller == target {
        return BoardGrant::Allow;
    }
    if !on {
        return BoardGrant::Refuse(StatusCode::FORBIDDEN, "board_off_owner_only",
            format!("only the owner or {target} itself can turn {target}'s board off; you may turn it on, with a reason"));
    }
    let reason = body.get("reason").and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
    if reason.chars().count() < 10 {
        return BoardGrant::Refuse(StatusCode::BAD_REQUEST, "board_grant_reason_required",
            format!("turning on {target}'s board needs a reason (\"reason\": what you are handing it and why), which is recorded on {target}"));
    }
    if session_is_isolated(target) && !is_admin_worker(target) {
        return BoardGrant::Refuse(StatusCode::FORBIDDEN, "board_grant_isolated_owner_only",
            format!("{target} is isolated; only the owner can give it a board"));
    }
    if let Err(why) = cross_group_send_ok(caller, target) {
        return BoardGrant::Refuse(StatusCode::FORBIDDEN, "board_grant_out_of_reach", why);
    }
    BoardGrant::Peer(reason.chars().take(300).collect())
}

pub(crate) fn membership_patch_refusal(headers: &HeaderMap, membership_named: bool) -> Option<Response> {
    if !membership_named { return None; }
    if hdr_worker(headers).is_empty() { return unproven_config_refusal(headers); }
    if super::super::org::local_member_actor(headers).is_some() { return None; }
    if is_admin_worker(&hdr_worker(headers)) { return unproven_admin_refusal(headers, "group_membership"); }
    tracing::warn!(verdict="worker_group_membership_refused", measured=true, n_considered=1,
        "worker cannot widen messaging authority by editing group membership");
    Some(jresp(StatusCode::FORBIDDEN,json!({"ok":false,"code":"worker_group_membership_refused",
        "error":"Group membership changes require direct owner input."})))
}

/// An admin-group worker keeps the owner's reach over these fields, and proves
/// it is that worker with its own token. A name in a header is anybody's, so a
/// lane with no token yet is refused too (mixpeek-security, 2026-12-18).
pub(crate) fn unproven_admin_refusal(headers: &HeaderMap, gate: &str) -> Option<Response> {
    use super::super::worker_identity::{check, Check, TOKEN_ENV, TOKEN_HEADER};
    let lane = hdr_worker(headers);
    let token = headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok());
    let why = match check(&super::super::groups::amux_home(), &lane, token) {
        Check::Valid => {
            admin_origin(headers, gate); // records who passed, and at which gate
            return None;
        }
        Check::Unminted => "this worker has no token yet; it gets one the next time it starts",
        Check::Unenforced => "worker tokens are switched off on this server (AMUX_WORKER_IDENTITY=off)",
        Check::Invalid => "the request carried no valid token for this worker",
    };
    tracing::warn!(caller = %lane, gate, why, verdict = "admin_worker_unproven_refused", measured = true, n_considered = 1,
        "a request in an admin worker's name did not prove it; refused");
    Some(jresp(StatusCode::FORBIDDEN, json!({"ok": false, "code": "admin_worker_unproven", "gate": gate,
        "error": format!("only the owner, or admin worker '{lane}' proving who it is, may change this: {why}"),
        "how_to_fix": format!("send X-Amux-Worker-Token: ${TOKEN_ENV} from the worker's own shell (the amux CLI does)")})))
}

/// No worker name on a change to groups or reach: the owner, or a worker that
/// left its name off. Only proof tells them apart (human_proof.rs).
pub(crate) fn unproven_config_refusal(headers: &HeaderMap) -> Option<Response> {
    matches!(super::super::human_proof::check(headers, "worker_config"), super::super::human_proof::Verdict::Refused)
        .then(|| super::super::human_proof::refusal("worker_config"))
}

/// The other config fields that decide who a worker reaches or what it may do
/// unasked. The scope layer refuses a worker the same keys (`WORKER_ENV_KEYS`);
/// this route wrote them for any worker that asked, its own or a peer's.
pub(super) const OWNER_ONLY_CONFIG_FIELDS: &[&str] = &["external_email_allowed", "peers", "isolated", "send_allow", "spans_groups",
    "toggle_yolo", "toggle_auto_continue"];

pub(crate) fn reach_patch_refusal(headers: &HeaderMap, body: &Value) -> Option<Response> {
    let field = OWNER_ONLY_CONFIG_FIELDS.iter().find(|k| body.get(**k).is_some())?;
    let caller = hdr_worker(headers);
    if caller.is_empty() { return unproven_config_refusal(headers); }
    if super::super::org::local_member_actor(headers).is_some() { return None; }
    if is_admin_worker(&caller) { return unproven_admin_refusal(headers, "worker_reach"); }
    tracing::warn!(caller = %caller, field, verdict = "worker_reach_change_refused", measured = true, n_considered = 1,
        "a worker tried to change who a worker may reach or what it may do unasked");
    Some(jresp(StatusCode::FORBIDDEN, json!({"ok": false, "code": "owner_only_setting", "field": field,
        "error": format!("'{field}' is the owner's to set, from the dashboard.")})))
}

pub(crate) async fn config_patch(state: &AppState, name: &str, body: &Value) -> Response {
    let board_before = vec![(name.to_string(), super::super::board_lifecycle::board_unused(name))];
    let out = config_patch_inner(state, name, body).await;
    refresh_if_board_flipped(state, board_before, "config").await;
    // A groups-only edit does not throw the session list away. Invalidating
    // made the next caller wait for a full fleet build (11 to 16 s live), so
    // the dashboard kept showing the removed group while its refresh hung
    // (owner, 2026-10-20). The new groups are laid over the served snapshot
    // instead (overlay_session_fields, set on a successful write) and the next
    // routine build reads them from the env file. Message reach is enforced
    // from the env file itself, never from this list.
    let tags_only = body.as_object().is_some_and(|o| !o.is_empty() && o.keys().all(|k| k == "tags" || k == "tag_expires"));
    if !tags_only {
        crate::api::sessions_legacy::invalidate_sessions_cache();
    }
    out
}

/// A provider, worker-type or model change can stop and restart the worker,
/// and a rename moves its files; none may end halfway because the client left.
pub(super) async fn config_patch_inner(state: &AppState, name: &str, body: &Value) -> Response {
    let (state, name_owned, body) = (state.clone(), name.to_string(), body.clone());
    crate::db::interactions::run_to_completion("config", name, async move {
        config_patch_live(&state, &name_owned, &body).await
    })
    .await
}

pub(super) async fn config_patch_live(state: &AppState, name: &str, body: &Value) -> Response {
    let changes_runtime = [
        "provider",
        "worker_type",
        "model",
        "effort",
        "toggle_yolo",
        "toggle_auto_continue",
    ]
    .iter()
    .any(|key| body.get(*key).is_some());
    let running = changes_runtime && is_running(name).await;
    config_patch_with_liveness(state, name, body, running).await
}

// The observed liveness is an input so refusal tests exercise the whole config
// branch, including its ordering, without restarting a real fleet worker.
/// Every key a config PATCH reads, flattened from [`config_patch_operations`]'s
/// table plus `create` (sent with `branch`).
pub(super) fn config_patch_operations_keys() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = CONFIG_PATCH_OPS.iter().flat_map(|k| k.iter().copied()).collect();
    v.push("create");
    v
}

pub(super) const CONFIG_PATCH_OPS: &[&[&str]] = &[
    &["worktree_verify"], &["worktree_base"], &["rename"], &["worker_type"],
    &["provider"], &["model", "effort"], &["dir"], &["task_summary"], &["desc"],
    &["toggle_pin"], &["isolated"], &["peers"], &["toggle_yolo"], &["external_email_allowed"],
    &["send_allow", "spans_groups"], &["worktree_profile"], &["branch"], &["tags", "tag_expires"],
    &["mcp"], &["new_conversation", "restart"],
];

/// The settings a config PATCH body names. Keys handled together by one
/// branch count as one setting: model with effort, send_allow with
/// spans_groups, new_conversation with restart.
pub(super) fn config_patch_operations(body: &Value) -> Vec<String> {
    CONFIG_PATCH_OPS.iter()
        .filter(|keys| keys.iter().any(|k| body.get(*k).is_some()))
        .map(|keys| keys.join("+"))
        .collect()
}

pub(super) async fn config_patch_with_liveness(
    state: &AppState,
    name: &str,
    body: &Value,
    running: bool,
) -> Response {
    if !body.is_object() {
        return jresp(
            StatusCode::BAD_REQUEST,
            json!({"error": "payload must be a JSON object"}),
        );
    }
    // ONE SETTING PER PATCH, said out loud (2026-09-30). Every branch below
    // applies its field and returns, so a body naming two settings applied the
    // first one the branch order reached and answered ok:true. Measured:
    // {"isolated":false,"tags":[...],"desc":"..."} on mixpeek-override
    // updated the description and silently kept CC_ISOLATED=1 and the old
    // tags. Refuse instead, naming every setting, so nothing is dropped.
    let named = config_patch_operations(body);
    if named.len() > 1 {
        tracing::warn!(session = name, settings = ?named, verdict = "config_patch_multi_refused",
            "a config PATCH named more than one setting; refused rather than applying one");
        return jresp(
            StatusCode::BAD_REQUEST,
            json!({
                "error": format!("one setting per request: this body names {}; send each as its own PATCH", named.join(", ")),
                "code": "one_setting_per_patch",
                "settings": named,
            }),
        );
    }
    let f = env_path(name);
    let mut cfg = parse_env(name);

    // Fan-out integration configuration is durable and takes effect at the
    // next boundary; changing it never restarts a worker or weakens its gates.
    if let Some(value) = body.get("worktree_verify") {
        let Some(command) = value
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 8192)
        else {
            return jresp(
                StatusCode::BAD_REQUEST,
                json!({"error":"worktree_verify must be a nonempty command (maximum 8192 bytes)"}),
            );
        };
        if let Some(workspace) = crate::fanout_workspace::load(&home(), name) {
            if let Err(error) =
                crate::fanout_workspace::validate_verification_command(&workspace, command)
            {
                return jresp(StatusCode::BAD_REQUEST, json!({"error":error}));
            }
        }
        cfg.set("CC_WORKTREE_VERIFY", command);
        return match cfg.write(&f) {
            Ok(()) => j200(json!({"ok":true,"worktree_verify":command})),
            Err(e) => jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error":env_write_error(&f,&e)}),
            ),
        };
    }
    if let Some(value) = body.get("worktree_base") {
        let Some(base) = value
            .as_str()
            .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            return jresp(
                StatusCode::BAD_REQUEST,
                json!({"error":"worktree_base must be an exact reviewed 40-character commit SHA"}),
            );
        };
        let Some(mut workspace) = crate::fanout_workspace::load(&home(), name) else {
            return jresp(
                StatusCode::CONFLICT,
                json!({"error":"No durable fan-out workspace is registered"}),
            );
        };
        for tip in ["HEAD", "origin/main"] {
            if crate::fanout_workspace::git(
                &workspace.path,
                &["merge-base", "--is-ancestor", base, tip],
            )
            .await
            .is_err()
            {
                return jresp(
                    StatusCode::CONFLICT,
                    json!({"error":format!("Reviewed base is not an ancestor of {tip}")}),
                );
            }
        }
        workspace.base = base.to_string();
        return match crate::fanout_workspace::save(&home(), name, &workspace) {
            Ok(()) => j200(json!({"ok":true,"worktree_base":base})),
            Err(e) => jresp(StatusCode::INTERNAL_SERVER_ERROR, json!({"error":e})),
        };
    }

    // Rename — convergent cascade with journaling (owner addendum on
    // AMUX-2598: "if we change a name of a worker nothing happens — we
    // should have some kind of idempotency for stuff like that under the
    // hood"). See rename_session below.
    if let Some(rename) = body.get("rename") {
        return rename_session(state, name, rename.as_str().unwrap_or("")).await;
    }

    // Change worker type (ACW-2/5). The type picks the execution adapter, so
    // a running worker is stopped by its CURRENT adapter before the type is
    // written and started by the NEW one after: the worker (name, board,
    // history, groups) survives; only the execution is swapped.
    if let Some(tv) = body.get("worker_type") {
        let Some(tv) = tv.as_str() else {
            return jresp(
                StatusCode::BAD_REQUEST,
                json!({"error": "worker_type must be a string"}),
            );
        };
        let new_type = match amux_core::worker_type::WorkerTypeId::parse(tv) {
            Ok(t) => t,
            Err(e) => return jresp(StatusCode::BAD_REQUEST, json!({"error": e})),
        };
        let old_type = crate::api::worker_exec::worker_type_of_env(cfg.get("CC_WORKER_TYPE"));
        if new_type == old_type {
            return j200(json!({"ok": true, "worker_type": new_type,
                "message": format!("worker type already {new_type}")}));
        }
        let descriptor = new_type.descriptor();
        if let Err(e) =
            descriptor.validate(&provider_of(&cfg), cfg.get_or("CC_WORKTREE", "") == "1")
        {
            return jresp(StatusCode::BAD_REQUEST, json!({"error": e}));
        }
        if running {
            let (ok, detail) = stop_session_process(name).await;
            if !ok {
                return jresp(
                    StatusCode::CONFLICT,
                    json!({"error": format!("could not stop the {old_type} session before switching type: {detail}")}),
                );
            }
        }
        if new_type.as_str() == amux_core::worker_type::WorkerTypeId::CODING {
            cfg.remove("CC_WORKER_TYPE");
        } else {
            cfg.set("CC_WORKER_TYPE", new_type.as_str());
        }
        if cfg.get_or("CC_DIR", "").trim().is_empty()
            && descriptor.project_dir != amux_core::worker_type::Requirement::Required
        {
            let dir = crate::api::chat_worker::default_chat_dir(name);
            let _ = std::fs::create_dir_all(&dir);
            cfg.set("CC_DIR", &dir);
        }
        if let Err(e) = cfg.write(&f) {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": format!("could not write worker env: {e}")}),
            );
        }
        crate::api::sessions_legacy::invalidate_sessions_cache();
        let restarted = running && start_session_as("config-restart", state, name, "", false).await.0;
        emit_event(
            state,
            name,
            "worker.type_changed",
            Some(json!({"from": old_type, "to": new_type, "was_running": running, "restarted": restarted})),
            None,
            "api-config",
        )
        .await;
        tracing::info!(session = %name, from = %old_type, to = %new_type, restarted,
            measured = true, n_considered = 1, verdict = "worker_type_changed",
            "worker type changed; execution adapter swapped, worker identity kept");
        return j200(json!({"ok": true, "worker_type": new_type, "renderer": descriptor.renderer,
            "restarted": restarted,
            "message": format!("worker type set to {}", descriptor.label)}));
    }

    // Change provider (py:76434).
    if let Some(pv) = body.get("provider") {
        let Some(pv) = pv.as_str() else {
            return jresp(
                StatusCode::BAD_REQUEST,
                json!({"error": "provider must be a string"}),
            );
        };
        let provider_val = pv.trim().to_lowercase();
        if !SESSION_PROVIDERS.contains(&provider_val.as_str()) {
            // Listed FROM the constant being tested. The literal that used to
            // sit here named three providers while the check accepted five, so
            // a caller refused for a typo was told `ollama` was not a provider
            // — a refusal cannot advertise a different set than it enforces.
            return jresp(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("provider must be one of: {}", SESSION_PROVIDERS.join(", "))}),
            );
        }
        let old_provider = provider_of(&cfg);
        if provider_val == old_provider {
            return j200(
                json!({"ok": true, "message": format!("provider already set to {provider_val}")}),
            );
        }
        let current_flags = cfg.get_or("CC_FLAGS", "").to_string();
        let flags_no_model = match strip_model_from_flags(&current_flags) {
            Ok(v) => v,
            Err(e) => {
                return jresp(
                    StatusCode::BAD_REQUEST,
                    json!({"error": format!("existing CC_FLAGS for session '{name}' is malformed ({e}); fix the .env file manually before updating the provider")}),
                );
            }
        };
        let was_yolo = is_yolo_enabled(&current_flags, &cfg);
        let flags_no_yolo = strip_provider_yolo_flags(&flags_no_model);
        let default_model = default_model_for_provider(&provider_val);
        // Route the new provider's default to the key that provider LAUNCHES
        // from. Writing `--model` into CC_FLAGS unconditionally is what made a
        // swap to ollama inert: that arm reads CC_MODEL, so the worker came up
        // on the ollama default no matter what this wrote (AMUX-4607).
        let mut flags = route_model_to_env(&mut cfg, &provider_val, &default_model, &flags_no_yolo);
        if was_yolo {
            flags = format!("{flags} {}", provider_yolo_flag(&provider_val))
                .trim()
                .to_string();
            cfg.set("CC_AUTO_CONTINUE", "1");
        }
        cfg.set("CC_PROVIDER", &provider_val);
        cfg.set("CC_FLAGS", &flags);
        let was_running = running;
        // Gemini keeps no transcript amux reads: its screen's scrollback stands in.
        let screen = if running && !matches!(old_provider.as_str(), "claude" | "codex" | "ollama") {
            strip_ansi(&tmux_capture(name, 3000).await)
        } else {
            String::new()
        };
        super::super::conversation_carry::save_before_switch(name, &old_provider, &provider_val, session_is_isolated(name), &screen);
        if let Err((status, error)) =
            write_swap_config(state, name, &cfg, was_running, "provider swap")
        {
            return jresp(status, json!({"error": error}));
        }
        let restarted = if was_running {
            restart_for_swap(state, name, &old_provider).await
        } else {
            false
        };
        if restarted {
            set_confirmed_active_model(name, &provider_val, Some(&default_model));
        } else if !was_running {
            set_confirmed_active_model(name, &provider_val, None);
        }
        let (change_state, change_why) = if restarted {
            ("applied", "restarted on the new provider".to_string())
        } else if !was_running {
            ("next_start", "the worker is not running; it starts on this provider".to_string())
        } else {
            ("failed", "the config was saved but the worker did not restart onto the new provider".to_string())
        };
        record_model_change(name, &provider_val, &default_model, change_state, &change_why);
        let suffix = if restarted {
            " (session restarted)"
        } else if was_running {
            " (saved, but the worker did not restart: it is still on the old provider)"
        } else {
            ""
        };
        let body = json!({"ok": restarted || !was_running, "applied": restarted,
            "provider": provider_val, "model": default_model,
            "message": format!("provider set to {}{suffix}", provider_label(&provider_val)),
            "change": {"state": change_state, "why": change_why}});
        return if restarted {
            j200_slow_ok(body, "worker-restart")
        } else if was_running {
            jresp(StatusCode::SERVICE_UNAVAILABLE, body)
        } else {
            j200(body)
        };
    }

    // Change model (py:76496), with optional inline effort.
    if let Some(mv) = body.get("model") {
        let model_val = match validate_model_name(mv) {
            Ok(v) => v,
            Err(e) => return jresp(StatusCode::BAD_REQUEST, json!({"error": e})),
        };
        // An id nobody knows must not reach the worker (AMUX-5759 live test 5):
        // a failed hot switch falls back to a RESTART on the new value, so an
        // unknown id became a worker that cannot call its API. Checked against
        // the model catalog before anything is written; `force` admits an id
        // newer than the catalog.
        if provider_of(&cfg) == "claude" && !model_val.is_empty()
            && !claude_model_known(&model_val)
            && body.get("force").and_then(Value::as_bool) != Some(true)
        {
            tracing::warn!(session = %name, model = %model_val, measured = true, n_considered = 1,
                verdict = "model_switch_unknown_id_refused", "a model id absent from the catalog was refused before any change");
            return jresp(StatusCode::UNPROCESSABLE_ENTITY, json!({
                "ok": false, "applied": false, "model": model_val,
                "error": format!("'{model_val}' is not a known Claude model (GET /api/models); nothing changed. Send \"force\": true to use an id newer than the catalog."),
            }));
        }
        // The env as it was, so an agent's refusal can put it back.
        let cfg_before_model = cfg.clone();
        let flags_no_model = match strip_model_from_flags(cfg.get_or("CC_FLAGS", "")) {
            Ok(v) => v,
            Err(e) => {
                return jresp(
                    StatusCode::BAD_REQUEST,
                    json!({"error": format!("existing CC_FLAGS for session '{name}' is malformed ({e}); fix the .env file manually before updating the model")}),
                );
            }
        };
        // Resolved BEFORE the write, because where the model goes depends on
        // it. This branch never changes CC_PROVIDER, so reading it here is the
        // same answer the post-write read used to give.
        let current_provider = provider_of(&cfg);
        let old_effort = if current_provider == "codex" {
            codex_effort_from_flags(cfg.get_or("CC_FLAGS", ""))
        } else {
            flag_value(cfg.get_or("CC_FLAGS", ""), "--effort")
        };
        // Give an EXISTING session an ollama model. Pre-fix this always built
        // `--model X` into CC_FLAGS, which the ollama launch arm ignores, so
        // the PATCH reported success and the worker relaunched on the same
        // model it was already running (AMUX-4607).
        let mut flags =
            route_model_to_env(&mut cfg, &current_provider, &model_val, &flags_no_model);
        // The slash commands this change needs the LIVE agent to run, in
        // delivery order. `expressible` goes false the moment any part of the
        // change is a reset-to-default, which has no argument form.
        let mut cmds: Vec<(String, &'static str)> = Vec::new();
        let mut expressible = !model_val.is_empty();
        cmds.push((format!("/model {model_val}"), CC_MODEL_ACK));
        if let Some(ev) = body.get("effort") {
            let effort_val = match validate_effort(ev) {
                Ok(v) => v,
                Err(e) => return jresp(StatusCode::BAD_REQUEST, json!({"error": e})),
            };
            flags = match set_effort_flag(&current_provider, &flags, &effort_val) {
                Ok(v) => v,
                Err(e) => {
                    return jresp(
                        StatusCode::BAD_REQUEST,
                        json!({"error": format!("existing CC_FLAGS for session '{name}' is malformed ({e}); fix the .env file manually before updating effort")}),
                    );
                }
            };
            // The SPA always sends `effort` alongside `model` (app.js
            // `payload.effort = _effortVal`), usually re-stating the value the
            // session already carries. Asking the agent to re-apply the effort
            // it is already on would add a second delivery — and a second way
            // to fail — for no change at all; worse, an UNCHANGED empty effort
            // would make the whole change inexpressible and force a restart on
            // every model swap from the picker.
            if effort_val != old_effort {
                if effort_val.is_empty() {
                    expressible = false;
                } else {
                    cmds.push((format!("/effort {effort_val}"), CC_EFFORT_ACK));
                }
            }
        }
        cfg.set("CC_FLAGS", &flags);
        let was_running = running;
        // Python also clears its in-memory credit-limit flag here (AF-14) —
        // process state this origin does not hold.
        // The env rewrite is the DURABLE half and happens either way: whatever
        // the live agent does, the next cold start must come up on the new
        // model. A restart resumes from structured board state, never from a
        // raw terminal transcript.
        if let Err((status, error)) =
            write_swap_config(state, name, &cfg, was_running, "model swap")
        {
            return jresp(status, json!({"error": error}));
        }
        // M10: opencode can switch a LIVE session's model over its own HTTP API
        // (the measured `POST /api/session/{id}/model`, 204). Doing it here, in
        // the door that already exists, keeps ONE way to change a model instead
        // of two that disagree — the alternative (a second route) is exactly the
        // drift this repo's rules are about.
        //
        // Only when nothing else is in the request: an `effort` change has no
        // opencode equivalent here, so that case keeps the old path rather than
        // half-applying a two-part change.
        if current_provider == "opencode"
            && was_running
            && !model_val.is_empty()
            && body.get("effort").is_none()
        {
            if let Some(protocol) = crate::opencode::process_protocol() {
                let row = state.store.read().ok().and_then(|conn| {
                    crate::db::queries::get_worker(&conn, name).ok().flatten()
                });
                let worker = row.and_then(|r| amux_core::ids::WorkerId::parse(&r.id).ok());
                if let Some(worker) = worker {
                    match protocol.set_model(&worker, &model_val).await {
                        Ok(live) => {
                            // `live` is the difference between "the running
                            // session now uses it" and "the next session will".
                            // Reporting `live: true` for both was a claim the
                            // door could not keep (the protocol returns Ok for
                            // an override with no session at all).
                            if live {
                                tracing::info!(
                                    session = %name, model = %model_val, measured = true, n_considered = 1,
                                    verdict = "opencode_model_switched_live",
                                    "opencode model switched on the live session; subsequent turns use it"
                                );
                            } else {
                                tracing::info!(
                                    session = %name, model = %model_val, measured = true, n_considered = 1,
                                    verdict = "opencode_model_next_session",
                                    "no live opencode session yet; the switch applies when the next one is created"
                                );
                            }
                            set_confirmed_active_model(name, &current_provider, Some(&model_val));
                            if live {
                                record_model_change(name, &current_provider, &model_val, "applied", "switched on the live session");
                            } else {
                                record_model_change(name, &current_provider, &model_val, "next_start", "no live session yet; the next one uses it");
                            }
                            return jresp(StatusCode::OK, json!({
                                "ok": true, "applied": true,
                                "mode": if live { "hot" } else { "next_session" },
                                "live": live,
                                "model": model_val,
                            }));
                        }
                        Err(e) => {
                            tracing::warn!(
                                session = %name, model = %model_val, error = %e, measured = true, n_considered = 1,
                                verdict = "opencode_model_switch_failed",
                                "the live opencode session refused the model switch; the durable config still changed"
                            );
                            record_model_change(name, &current_provider, &model_val, "next_start",
                                &format!("the live session refused the switch ({e}); the next session uses it"));
                            return jresp(StatusCode::UNPROCESSABLE_ENTITY, json!({
                                "ok": false, "applied": false, "mode": "next_session", "live": false,
                                "model": model_val,
                                "error": format!("the live session could not switch model ({e}); the next session will use it"),
                            }));
                        }
                    }
                }
            }
        }
        let rep = apply_live_config_change(
            state,
            name,
            &current_provider,
            was_running,
            &cmds,
            expressible,
            "model swap",
        )
        .await;
        let shown_model = if model_val.is_empty() { default_model_for_provider(&current_provider) } else { model_val.clone() };
        let (change_state, change_why) = if rep.rejected {
            ("refused", format!("the agent refused it: {}", rep.hot_error.clone().unwrap_or_default()))
        } else if rep.applied {
            ("applied", rep.note.trim().trim_matches(|c| c == '(' || c == ')').to_string())
        } else {
            match rep.mode {
                SwapMode::Hot => ("turn_end", "the worker is mid-turn; it switches when the turn ends".to_string()),
                SwapMode::EnvOnly => ("next_start", "the worker is not running; it starts on this model".to_string()),
                SwapMode::Restart => ("failed", format!("the restart did not happen{}",
                    rep.hot_error.as_deref().map(|e| format!(" (live switch: {e})")).unwrap_or_default())),
            }
        };
        record_model_change(name, &current_provider, &shown_model, change_state, &change_why);
        if rep.rejected {
            // Nothing changed in the running agent; the durable half must not
            // claim otherwise, or the next start comes up on a model that does
            // not exist.
            if let Err((status, error)) = write_swap_config(state, name, &cfg_before_model, was_running, "model swap reverted") {
                return jresp(status, json!({"error": error}));
            }
            return jresp(StatusCode::UNPROCESSABLE_ENTITY, json!({
                "ok": false,
                "applied": false,
                "mode": rep.mode.tag(),
                "model": model_val,
                "error": format!("the agent refused model '{model_val}': {}; nothing changed, the worker keeps its current model", rep.hot_error.clone().unwrap_or_default()),
            }));
        }
        if rep.applied {
            let confirmed = if model_val.is_empty() {
                default_model_for_provider(&current_provider)
            } else {
                model_val.clone()
            };
            set_confirmed_active_model(name, &current_provider, Some(&confirmed));
        } else if !was_running {
            set_confirmed_active_model(name, &current_provider, None);
        }
        let mut out = json!({
            "ok": true,
            "applied": rep.applied,
            "mode": rep.mode.tag(),
            "model": model_val,
            "message": format!("model set to {model_val}{}", rep.note),
            "change": {"state": change_state, "why": change_why},
        });
        // The RESTART here is legitimate: the model is a launch argument for
        // this provider, so it genuinely changed. The effort riding along in the
        // same request still did not, and a caller who sent both would otherwise
        // read one success as covering the other (AMUX-4729).
        if effort_is_model_derived(&current_provider) && body.get("effort").is_some() {
            out["effort_governed_by"] = json!("model_capability");
        }
        if let Some(e) = rep.hot_error {
            out["hot_error"] = json!(e);
        }
        // A RESTART that actually happened is the expensive path (AMUX-3801).
        // `applied` alone is not the test: an EnvOnly or hot swap also applies
        // and costs milliseconds — only Restart tears down and relaunches.
        return if matches!(rep.mode, SwapMode::Restart) && !rep.applied {
            out["ok"] = json!(false);
            jresp(StatusCode::SERVICE_UNAVAILABLE, out)
        } else if matches!(rep.mode, SwapMode::Restart) && rep.applied {
            j200_slow_ok(out, "worker-restart")
        } else {
            j200(out)
        };
    }

    // Change effort only (py:76570).
    if let Some(ev) = body.get("effort") {
        let effort_val = match validate_effort(ev) {
            Ok(v) => v,
            Err(e) => return jresp(StatusCode::BAD_REQUEST, json!({"error": e})),
        };
        let current_provider = provider_of(&cfg);
        let flags = match set_effort_flag(
            &current_provider,
            cfg.get_or("CC_FLAGS", ""),
            &effort_val,
        ) {
            Ok(v) => v,
            Err(e) => {
                return jresp(
                    StatusCode::BAD_REQUEST,
                    json!({"error": format!("existing CC_FLAGS for session '{name}' is malformed ({e}); fix the .env file manually before updating effort")}),
                );
            }
        };
        cfg.set("CC_FLAGS", &flags);
        let was_running = running;
        if let Err((status, error)) =
            write_swap_config(state, name, &cfg, was_running, "effort change")
        {
            return jresp(status, json!({"error": error}));
        }
        let shown_effort = if effort_val.is_empty() {
            "default".to_string()
        } else {
            effort_val.clone()
        };
        // AMUX-4729. For a provider whose effort the MODEL decides, the env
        // write above is the whole of what this request can honestly do. The
        // live apply below would send a running worker through
        // `plan_config_swap`, which gives a non-claude provider Restart, so the
        // pre-fix behaviour was to tear down and relaunch a worker in order to
        // apply a flag its launch arm never reads.
        //
        // The request is ACCEPTED rather than refused, on purpose: the SPA sends
        // `effort` alongside `model` on every model change (app.js
        // `payload.effort = _effortVal`), so a 400 here would break changing an
        // ollama worker's model from the UI, which is the very thing AMUX-4607
        // just made possible. Stored, disclosed, and not paid for with a
        // restart.
        if effort_is_model_derived(&current_provider) {
            return j200(json!({
                "ok": true,
                "applied": false,
                "mode": SwapMode::EnvOnly.tag(),
                "effort": shown_effort,
                "effort_governed_by": "model_capability",
                "message": format!(
                    "effort recorded as {shown_effort}, and it does not change what this worker runs: \
                     an ollama worker's reasoning effort is derived from its model's own capability at \
                     launch, so no restart was taken"
                ),
            }));
        }
        // `/effort <level>` is hot on the same slash surface as `/model`
        // (verified 2026-08-09: "Set effort level to high (saved as your
        // default for new sessions)"), so an effort change costs no restart
        // either. Reset-to-default has no argument form, so it does.
        let cmds: Vec<(String, &'static str)> = if effort_val.is_empty() {
            Vec::new()
        } else {
            vec![(format!("/effort {effort_val}"), CC_EFFORT_ACK)]
        };
        let rep = apply_live_config_change(
            state,
            name,
            &current_provider,
            was_running,
            &cmds,
            !effort_val.is_empty(),
            "effort change",
        )
        .await;
        let shown = if effort_val.is_empty() {
            "default".to_string()
        } else {
            effort_val
        };
        let mut out = json!({
            "ok": true,
            "applied": rep.applied,
            "mode": rep.mode.tag(),
            "effort": shown,
            "message": format!("effort set to {shown}{}", rep.note),
        });
        if let Some(e) = rep.hot_error {
            out["hot_error"] = json!(e);
        }
        // A RESTART that actually happened is the expensive path (AMUX-3801).
        // `applied` alone is not the test: an EnvOnly or hot swap also applies
        // and costs milliseconds — only Restart tears down and relaunches.
        return if matches!(rep.mode, SwapMode::Restart) && !rep.applied {
            out["ok"] = json!(false);
            jresp(StatusCode::SERVICE_UNAVAILABLE, out)
        } else if matches!(rep.mode, SwapMode::Restart) && rep.applied {
            j200_slow_ok(out, "worker-restart")
        } else {
            j200(out)
        };
    }

    // Toggle YOLO (py:76608).
    if body.get("toggle_yolo").map(py_truthy).unwrap_or(false)
        || body
            .get("toggle_auto_continue")
            .map(py_truthy)
            .unwrap_or(false)
    {
        let provider = provider_of(&cfg);
        let flags = cfg.get_or("CC_FLAGS", "").to_string();
        let enabled;
        let new_flags;
        if is_yolo_enabled(&flags, &cfg) {
            new_flags = strip_provider_yolo_flags(&flags);
            cfg.set("CC_AUTO_CONTINUE", "0");
            enabled = false;
        } else {
            new_flags = format!("{flags} {}", provider_yolo_flag(&provider))
                .trim()
                .to_string();
            cfg.set("CC_AUTO_CONTINUE", "1");
            enabled = true;
        }
        cfg.set("CC_FLAGS", &new_flags);
        let was_running = running;
        if let Err((status, error)) =
            write_swap_config(state, name, &cfg, was_running, "YOLO mode change")
        {
            return jresp(status, json!({"error": error}));
        }
        let restarted = if was_running {
            restart_for_swap(state, name, &provider).await
        } else {
            false
        };
        let state_word = if enabled { "enabled" } else { "disabled" };
        let suffix = if restarted {
            " (session restarted)"
        } else {
            ""
        };
        let body = json!({"ok": true, "message": format!("yolo {state_word}{suffix}")});
        return if restarted {
            j200_slow_ok(body, "worker-restart")
        } else {
            j200(body)
        };
    }

    // Change directory (py:76646): hard restart in the new dir when running.
    if let Some(dv) = body.get("dir") {
        let new_dir = dv.as_str().unwrap_or("").trim().to_string();
        let old_dir = cfg.get_or("CC_DIR", "").to_string();
        // Refused before anything is written or stopped: a mistyped path used
        // to be saved, and the running worker was killed and could not start.
        if new_dir != old_dir && !new_dir.is_empty() && !expanduser(&new_dir).is_dir() {
            tracing::warn!(session = name, dir = %new_dir, measured = true, n_considered = 1,
                verdict = "directory_change_refused",
                "directory change refused: that folder does not exist; the worker was left as it was");
            return jresp(StatusCode::BAD_REQUEST,
                json!({"error": format!("no such folder: {new_dir}"), "dir": old_dir}));
        }
        // Explicit owner directory change supersedes the previous runtime cwd.
        let mut meta = load_meta(name);
        meta.remove("cc_cwd");
        meta.remove("pending_structured_resume_context");
        save_meta(name, &meta);
        cfg.set("CC_DIR", &new_dir);
        if let Err(e) = cfg.write(&f) {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": env_write_error(&f, &e)}),
            );
        }
        if new_dir != old_dir && is_running(name).await {
            // Answered when it is done, as a provider change is. The restart used
            // to run after the answer, so a message sent next met a stopped
            // worker and waited a minute in its queue (owner, 2026-12-17).
            let _ = stop_session(state, name).await;
            kill_tmux_session(name).await;
            let (ok, why) = start_session_as("config-restart", state, name, "", false).await;
            let out = json!({"ok": ok, "applied": ok, "message": if ok { "directory updated (session restarted)".to_string() }
                else { format!("directory saved, but the worker did not start there: {why}") }});
            return if ok { j200_slow_ok(out, "worker-restart") } else { jresp(StatusCode::SERVICE_UNAVAILABLE, out) };
        }
        return j200(json!({"ok": true, "message": "directory updated"}));
    }

    // Task label override (py:76662).
    if let Some(ts) = body.get("task_summary") {
        // Stamp WHEN, not just what (AMUX-2676). The card renders task_name
        // regardless of source, but task_updated was only set for BOARD-sourced
        // tasks — so a summary task showed a label with no age and no way to
        // tell it was stale. The owner's card read "Review Recent Work" during
        // hours of unrelated work and looked authoritative.
        //
        // The meta file's mtime is NOT a substitute: unrelated writes
        // (last_send on every inbound message) rewrite the file, so mtime would
        // report a stale task as fresh — a confidently wrong answer, which is
        // worse than the missing one.
        update_meta(
            name,
            &[
                ("task_summary", json!(ts.as_str().unwrap_or("").trim())),
                ("task_summary_ts", json!(now_i64())),
            ],
        );
        return j200(json!({"ok": true, "message": "task label updated"}));
    }

    // Lock or unlock the description against the automatic refresh
    // (runtime_jobs::desc_refresh). Unlocking hands it back to amux.
    if let Some(lock) = body.get("desc_lock") {
        if py_truthy(lock) { cfg.set("CC_DESC_LOCK", "1") } else { cfg.remove("CC_DESC_LOCK") }
        if let Err(e) = cfg.write(&f) {
            return jresp(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": env_write_error(&f, &e)}));
        }
        return j200(json!({"ok": true, "message": if py_truthy(lock) { "description locked" } else { "description unlocked: amux keeps it current" }}));
    }

    // Description (py:76667). A hand edit records who wrote it and keeps the
    // text it replaced; the owner's own edit also locks it, so the automatic
    // refresh never overwrites what the owner wrote. `desc_revert` puts the
    // previous text back the same way.
    let revert = body.get("desc_revert").map(py_truthy).unwrap_or(false);
    if body.get("desc").is_some() || revert {
        let old = cfg.get_or("CC_DESC", "").to_string();
        let new = if revert {
            // An empty previous text is a real state to restore: a worker that
            // had no description before amux wrote one.
            match cfg.get("CC_DESC_PREV") {
                Some(p) => p.to_string(),
                None => return jresp(StatusCode::CONFLICT, json!({"error": "there is no previous description to restore"})),
            }
        } else {
            body["desc"].as_str().unwrap_or("").trim().to_string()
        };
        let by = desc_writer(body);
        if new != old {
            cfg.set("CC_DESC_PREV", &old);
        }
        cfg.set("CC_DESC", &new);
        cfg.set("CC_DESC_BY", &by);
        cfg.set("CC_DESC_AT", &now_i64().to_string());
        if by == "owner" {
            cfg.set("CC_DESC_LOCK", "1");
        }
        if let Err(e) = cfg.write(&f) {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": env_write_error(&f, &e)}),
            );
        }
        // A description is AUTO-DISCOVERY DATA, not a private label: every other
        // worker's roster names this one. Refresh the fleet so the change is
        // visible where peers actually read it, rather than only in this
        // worker's env file where nobody looks.
        let refreshed = refresh_fleet_rosters();
        emit_event(state, name, "session.desc_updated",
            Some(json!({"from": old, "to": new, "by": by, "revert": revert})), None, "config").await;
        return j200(json!({
            "ok": true,
            "message": if revert { "previous description restored" } else { "description updated" },
            "rosters_refreshed": refreshed,
        }));
    }

    // Toggle pin (py:76673).
    if body.get("toggle_pin").map(py_truthy).unwrap_or(false) {
        let now_pinned = cfg.get("CC_PINNED") == Some("1");
        cfg.set("CC_PINNED", if now_pinned { "" } else { "1" });
        if let Err(e) = cfg.write(&f) {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": env_write_error(&f, &e)}),
            );
        }
        return j200(json!({"ok": true, "message": "pin toggled"}));
    }

    // PEERS from the Configurations tab (owner, 2026-10-22: "i want to be able
    // to do in the ui", "make it multiselect/search"). CC_PEERS opens a channel
    // only when both workers name each other (bilateral_peers), so one side
    // alone does nothing: the dashboard writes both. A worker added here gets
    // this one in its own list, and a worker removed here loses it. Both lists
    // are read on every send, so nothing restarts.
    if let Some(pv) = body.get("peers") {
        let Some(arr) = pv.as_array() else {
            return jresp(StatusCode::BAD_REQUEST, json!({"error": "peers must be a list of worker names"}));
        };
        let mut want: Vec<String> = Vec::new();
        let mut unknown: Vec<String> = Vec::new();
        for v in arr {
            let p = v.as_str().unwrap_or("").trim().to_string();
            if p.is_empty() || p.eq_ignore_ascii_case(name) || want.iter().any(|w| w.eq_ignore_ascii_case(&p)) {
                continue;
            }
            if env_path(&p).exists() { want.push(p) } else { unknown.push(p) }
        }
        if !unknown.is_empty() {
            return jresp(StatusCode::BAD_REQUEST,
                json!({"error": format!("no such worker: {}", unknown.join(", ")), "unknown": unknown}));
        }
        want.sort();
        let before = lane_peers(name);
        let split = |v: Option<&str>| -> Vec<String> {
            v.unwrap_or("").split(',').map(|t| t.trim().trim_matches('"').to_string()).filter(|t| !t.is_empty()).collect()
        };
        // This worker's own list.
        if want.is_empty() { cfg.remove("CC_PEERS") } else { cfg.set("CC_PEERS", &want.join(",")) }
        if let Err(e) = cfg.write(&f) {
            return jresp(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": env_write_error(&f, &e)}));
        }
        // The other side of each pairing.
        let mut added = 0usize;
        let mut removed = 0usize;
        let mut failed: Vec<String> = Vec::new();
        let removed_peers: Vec<String> = before.iter()
            .filter(|b| !want.iter().any(|w| w.eq_ignore_ascii_case(b)))
            .cloned().collect();
        for (peer, add) in want.iter().map(|p| (p.clone(), true)).chain(removed_peers.into_iter().map(|p| (p, false))) {
            let pf = env_path(&peer);
            if !pf.exists() { continue; }
            let mut pc = EnvFile::load(&pf);
            let mut list = split(pc.get("CC_PEERS"));
            let has = list.iter().any(|x| x.eq_ignore_ascii_case(name));
            if add && !has { list.push(name.to_string()); added += 1; }
            else if !add && has { list.retain(|x| !x.eq_ignore_ascii_case(name)); removed += 1; }
            else { continue; }
            if list.is_empty() { pc.remove("CC_PEERS") } else { pc.set("CC_PEERS", &list.join(",")) }
            if let Err(e) = pc.write(&pf) {
                tracing::warn!(session = %name, peer = %peer, error = %env_write_error(&pf, &e), verdict = "peers_other_side_unwritten",
                    "peers: could not update the other worker's list; the pairing is one-sided");
                failed.push(peer);
            }
        }
        let mutual: serde_json::Map<String, Value> = want.iter().map(|p| (p.clone(), json!(bilateral_peers(name, p)))).collect();
        tracing::info!(session = %name, peers = %want.join(","), added, removed, failed = failed.len(),
            measured = true, n_considered = want.len(), verdict = "peers_set",
            "peers set from the dashboard; both sides written");
        return j200(json!({
            "ok": failed.is_empty(),
            "peers": want,
            "mutual": mutual,
            "failed": failed,
            "message": if !failed.is_empty() {
                format!("Peers saved, but could not update {}: those pairings are one-sided", failed.join(", "))
            } else if want.is_empty() {
                "No peers: this worker messages only its groups".to_string()
            } else {
                format!("Peers: {} (both sides set; applies to the next send)", want.join(", "))
            },
        }));
    }

    // Isolated (raw agent, no amux harness), AMUX-3232. Persisted as the env
    // key CC_ISOLATED (the environment primitive, not a new store), so it
    // survives reload and is read on the NEXT spawn: the harness (AMUX_SESSION /
    // AMUX_URL env, the self-report hooks that key on them, --mcp-config) is not
    // injected, and the worker becomes undiscoverable to peers (fleet list,
    // roster, peer-send guard). The owner still controls it from the dashboard.
    // Explicit boolean rather than a toggle, so the UI switch is idempotent.
    if let Some(iv) = body.get("isolated") {
        let on = py_truthy(iv);
        // KEEP THE CONVERSATION (2026-09-30). An isolated worker is a raw CLI,
        // so amux never recorded which conversation it was on. Turning
        // isolation off and restarting then minted a NEW conversation:
        // mixpeek-override lost its 12 MB orchestration history that way, and
        // the owner's answers landed in a conversation that had never seen the
        // questions. Read the live process's conversation now, while it runs.
        let mut conversation: Option<String> = None;
        if !on && env_flag_on(cfg.get("CC_ISOLATED")) {
            conversation = keep_live_conversation(name).await;
            tracing::info!(session = %name, conversation = ?conversation, measured = true, n_considered = 1,
                verdict = if conversation.is_some() { "isolation_off_conversation_kept" } else { "isolation_off_conversation_unknown" },
                "isolation off: the next start resumes this conversation, or starts a new one when none is known");
        }
        cfg.set("CC_ISOLATED", if on { "1" } else { "" });
        if let Err(e) = cfg.write(&f) {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": env_write_error(&f, &e)}),
            );
        }
        // The roster peers read is fleet-wide data; toggling isolation adds or
        // removes this worker from it, so refresh like desc/tags do.
        let refreshed = refresh_fleet_rosters();
        tracing::info!(
            session = %name, isolated = on,
            "config: isolated toggled; harness suppression + peer-undiscoverable apply at next spawn"
        );
        return j200(json!({
            "ok": true,
            "isolated": on,
            "rosters_refreshed": refreshed,
            "conversation": conversation,
            "message": if on {
                "isolated on (raw agent, no amux harness); restart the worker to apply".to_string()
            } else if let Some(c) = &conversation {
                format!("isolated off; restart the worker to apply (it resumes conversation {c})")
            } else {
                "isolated off; restart the worker to apply. No running conversation was found, so the restart starts a new one".to_string()
            },
        }));
    }

    // SPANS GROUPS (AMUX-4016): the per-worker standing allowance, written as
    // the env key `CC_SEND_ALLOW` — the environment primitive the gate already
    // reads, not a new store.
    //
    // Two shapes on purpose:
    //   `spans_groups: true`      -> "*", may reach any group
    //   `send_allow: "gtm,canvas"` -> exactly those groups
    // A bare toggle covers the common case; the string covers "these, not all",
    // which a checkbox cannot express and which is the honest default for a
    // permission.
    //
    // WRITES THE WORKER LAYER ONLY. Group and global layers are Configurations'
    // to set, and silently writing one from a per-worker menu would change every
    // lane in that group from a control labelled with one worker's name.
    // ONE BOARD SWITCH (owner, 2026-10-17: "update the board settings on worker
    // page to just have a single toggle enable/disable board. that should do
    // all the board stuff"). `board_enabled` writes every board key below in
    // one env write: steering, planning, pickup, continue, their master and
    // backlog refill. `null` removes all six worker overrides. The response's
    // `board_enabled` is the RESOLVED steering switch, because with steering
    // off the board is not used at all, whatever the others say (board_unused_in).
    if let Some(v) = body.get("board_enabled") {
        let keys = [
            super::super::board_lifecycle::FORCE_ADHERENCE_KEY,
            super::super::board_lifecycle::DECOMPOSE_KEY,
            "CC_AUTO_PICKUP",
            BOARD_CONTINUE_KEY,
            // The legacy spelling of Keep going: left at 1, it kept a
            // switched-off worker's board in use (2026-10-31).
            "CC_AUTO_CONTINUE",
            "CC_STANDING_ORDERS",
            crate::runtime_jobs::board_drive::DISPATCH_BACKLOG_KEY,
        ];
        let inherit = v.is_null();
        let on = !inherit && py_truthy(v);
        for key in keys {
            if inherit { cfg.remove(key); } else { cfg.set(key, if on { "1" } else { "0" }); }
        }
        if let Err(e) = cfg.write(&f) {
            return jresp(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": env_write_error(&f, &e)}));
        }
        let isolated = session_is_isolated(name);
        // An isolated worker's board follows its own switch alone; pickup and
        // refill never run for it, so they do not decide whether it worked.
        let effective = if isolated { super::super::board_lifecycle::lane_has_board(name) } else { super::super::board_lifecycle::force_adherence(name) };
        let pickup = standing_orders_on(name, "CC_AUTO_PICKUP");
        let drain = crate::runtime_jobs::board_drive::dispatch_backlog_when_idle(name);
        let agrees = inherit || (effective == on && (isolated || (pickup == on && drain == on)));
        if agrees {
            tracing::info!(session = %name, isolated, requested = ?v, effective, measured = true, n_considered = keys.len(),
                verdict = "board_switch_set", "worker board switch written to every board key");
        } else {
            tracing::warn!(session = %name, requested = ?v, effective, pickup, drain, measured = true, n_considered = keys.len(),
                verdict = "board_switch_not_effective", "worker board switch written but a board key resolves differently");
        }
        return j200(json!({
            "ok": true,
            "board_enabled": effective,
            "inherited": inherit,
            "message": if inherit {
                format!("Board: worker overrides removed; resolved {}", if effective { "on" } else { "off" })
            } else if agrees && on && isolated {
                "Board on for this worker. Restart it when you are ready, so it learns how to use the board".to_string()
            } else if agrees {
                format!("Board {} for this worker", if on { "on" } else { "off" })
            } else {
                format!("Board set {} but it resolves {}: a process-wide setting outranks the worker", if on { "on" } else { "off" }, if effective { "on" } else { "off" })
            },
        }));
    }
    // BOARD AUTOMATION CONFIGURATION. These are the same scoped env keys the
    // runtime reads on every drive tick, now exposed as first-class worker UI
    // controls from backlog -> todo -> doing -> terminal rather than requiring
    // somebody to know implementation-specific environment names.
    //
    // `null` removes the worker override and restores group/global/default
    // inheritance. A boolean writes an explicit worker value. The response is
    // the RESOLVED value after the write: a false master switch can still make
    // an explicitly enabled pickup/continue class resolve false, and claiming
    // otherwise would make the UI disagree with the next runtime tick.
    let automation = [
        (
            "auto_drain_backlog",
            crate::runtime_jobs::board_drive::DISPATCH_BACKLOG_KEY,
            "Backlog to To Do",
        ),
        ("board_auto_pickup", "CC_AUTO_PICKUP", "To Do pickup"),
        (
            "board_auto_continue",
            BOARD_CONTINUE_KEY,
            "Continue unfinished work",
        ),
        (
            "board_standing_orders",
            "CC_STANDING_ORDERS",
            "Pickup / continue master",
        ),
        (
            "board_decompose",
            super::super::board_lifecycle::DECOMPOSE_KEY,
            "Decompose onto board",
        ),
        (
            "board_force_adherence",
            super::super::board_lifecycle::FORCE_ADHERENCE_KEY,
            "Force board adherence",
        ),
    ];
    if let Some((field, key, label, v)) = automation
        .iter()
        .find_map(|(field, key, label)| body.get(*field).map(|v| (*field, *key, *label, v)))
    {
        let inherit = v.is_null();
        if inherit {
            cfg.remove(key);
        } else {
            cfg.set(key, if py_truthy(v) { "1" } else { "0" });
        }
        // Pickup and Continue live under the CC_STANDING_ORDERS master, which
        // the Board tab no longer shows on its own: turning either ON turns the
        // master on, so the switch the owner flips is the one that takes effect.
        let master_raised = !inherit
            && py_truthy(v)
            && (key == "CC_AUTO_PICKUP" || key == BOARD_CONTINUE_KEY)
            && !auto_continue_on(scoped_setting_in(&home(), name, "CC_STANDING_ORDERS").as_deref());
        if master_raised {
            cfg.set("CC_STANDING_ORDERS", "1");
        }
        if let Err(e) = cfg.write(&f) {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": env_write_error(&f, &e)}),
            );
        }
        if master_raised {
            tracing::info!(session = %name, key, measured = true, n_considered = 1,
                verdict = "board_master_raised", "turning on a board drive switch also turned on CC_STANDING_ORDERS");
        }
        let effective = if key == crate::runtime_jobs::board_drive::DISPATCH_BACKLOG_KEY {
            crate::runtime_jobs::board_drive::dispatch_backlog_when_idle(name)
        } else if key == super::super::board_lifecycle::DECOMPOSE_KEY {
            super::super::board_lifecycle::enabled(name)
        } else if key == super::super::board_lifecycle::FORCE_ADHERENCE_KEY {
            super::super::board_lifecycle::force_adherence(name)
        } else if key == BOARD_CONTINUE_KEY {
            board_continue_on(name)
        } else {
            standing_orders_on(name, key)
        };
        let mut out = json!({
            "ok": true,
            "effective": effective,
            "inherited": inherit,
            "message": if inherit {
                format!("{label}: worker override removed; resolved {} from inherited/default configuration", if effective { "on" } else { "off" })
            } else {
                format!("{label}: worker override set {}; effective value is {}", if py_truthy(v) { "on" } else { "off" }, if effective { "on" } else { "off" })
            },
        });
        out[field] = json!(effective);
        return j200(out);
    }
    // EXTERNAL EMAIL AUTHORIZATION. This is a standing worker policy, not a
    // provider startup flag, so it is resolved on every send and takes effect
    // immediately. `null` restores worker > group > global inheritance; an
    // explicit false at the worker layer can close a broader group/global
    // allowance. The email gate reads this exact scoped key.
    if let Some(v) = body.get("external_email_allowed") {
        let key = "AMUX_EMAIL_EXTERNAL_ALLOW";
        let inherit = v.is_null();
        if inherit {
            cfg.remove(key);
        } else {
            cfg.set(key, if py_truthy(v) { "1" } else { "0" });
        }
        if let Err(e) = cfg.write(&f) {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": env_write_error(&f, &e)}),
            );
        }
        let effective =
            crate::api::email_approval::external_email_allowed(&crate::config::amux_home(), name);
        tracing::warn!(
            session = %name,
            effective,
            inherited = inherit,
            "config: external-email standing authorization changed"
        );
        return j200(json!({
            "ok": true,
            "external_email_allowed": effective,
            "inherited": inherit,
            "message": if inherit {
                format!("external email authorization: worker override removed; effective value is {}", if effective { "on" } else { "off" })
            } else if effective {
                "this worker may send external email without per-message approval".to_string()
            } else {
                "this worker's external email still requires per-message approval".to_string()
            },
        }));
    }
    if body.get("spans_groups").is_some() || body.get("send_allow").is_some() {
        let value = if let Some(sv) = body.get("send_allow").and_then(Value::as_str) {
            sv.trim().to_string()
        } else if py_truthy(body.get("spans_groups").unwrap_or(&Value::Null)) {
            "*".to_string()
        } else {
            String::new()
        };
        if !value.is_empty() {
            return jresp(StatusCode::FORBIDDEN, json!({"ok":false,"code":"worker_group_boundary",
                "error":"Workers may message only workers in a shared group; cross-group allowances are inactive."}));
        }
        cfg.set("CC_SEND_ALLOW", &value);
        if let Err(e) = cfg.write(&f) {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": env_write_error(&f, &e)}),
            );
        }
        tracing::info!(session = %name, verdict = "worker_group_boundary",
            "config: obsolete cross-group allowance cleared; shared-group gate remains enforced");
        return j200(json!({"ok":true,"spans_groups":false,"send_allow":"",
            "effective":"","source":"shared-group-only","explicit_deny":true,
            "reason":"Workers may automatically message only workers in a shared group.",
            "message":"Legacy allowance cleared. Direct owner input remains permitted."}));
    }

    // Sparse worktree profile (AMUX-5341): used the next time the worker's
    // worktree is CREATED. An existing worktree keeps its folders; widen it
    // with POST .../worktree instead.
    if let Some(pv) = body.get("worktree_profile") {
        let p = pv.as_str().unwrap_or("").trim();
        if !p.is_empty() && !valid_worktree_profile(p) {
            return jresp(StatusCode::BAD_REQUEST,
                json!({"error": format!("worktree_profile {p:?} is not a profile name")}));
        }
        if p.is_empty() {
            cfg.remove("CC_WORKTREE_PROFILE");
        } else {
            cfg.set("CC_WORKTREE_PROFILE", p);
        }
        if let Err(e) = cfg.write(&f) {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": env_write_error(&f, &e)}),
            );
        }
        return j200(json!({"ok": true, "message": "worktree profile updated; applies when the worktree is next created"}));
    }

    // Branch (py:76679).
    if let Some(bv) = body.get("branch") {
        cfg.set("CC_BRANCH", bv.as_str().unwrap_or("").trim());
        if let Err(e) = cfg.write(&f) {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": env_write_error(&f, &e)}),
            );
        }
        return j200(json!({"ok": true, "message": "branch updated"}));
    }

    // Tags (py:76685). Python invalidates its sessions cache here, and so do
    // we now — see config_patch's wrapper.
    //
    // This comment used to say the opposite: "this origin computes the list per
    // request, so the write IS the refresh". That was TRUE when written and was
    // falsified by a LATER commit (7ca14b5, a 2s cache on GET /api/sessions)
    // which had no reason to look here. Nothing broke loudly — the list just
    // served the pre-write value for up to 2s, while the group-isolation gate
    // read the new tags immediately, so the two disagreed about the same fact
    // (AMUX-2926). A comment asserting the ABSENCE of a mechanism elsewhere is
    // a claim that ages badly; this one is now pointed at the wrapper that
    // makes it true instead.
    //
    // ACCEPT AN ARRAY, WHICH IS WHAT THE DASHBOARD SENDS. This was
    // `tv.as_str().unwrap_or("")`: on the `{"tags":["amux"]}` the client
    // actually sends, `as_str()` on an Array is None, so it wrote CC_TAGS=""
    // and answered {"ok":true,"message":"tags updated"}. Every group edit from
    // the UI silently CLEARED the worker's groups and reported success —
    // The owner, 2026-08-11: "i just tried to add a group but nothing happened".
    // Worse than a no-op, because groups are DERIVED from CC_TAGS
    // (GET /api/groups: "derived_from: CC_TAGS across workers"), so a wiped
    // tag removes the worker from every group it belonged to.
    //
    // An unrecognised shape is now a 400 rather than a silent clear. Clearing
    // stays reachable, but only by ASKING for it (`[]`, `""` or null) — the
    // rule being that destroying data must be requested, never inferred from a
    // type the handler failed to understand.
    // `tag_expires` alone sets deadlines on the groups the worker already has.
    let tags_value = body.get("tags").cloned().or_else(|| {
        body.get("tag_expires").map(|_| Value::String(cfg.get_or("CC_TAGS", "").to_string()))
    });
    if let Some(tv) = tags_value.as_ref() {
        let joined = match tv {
            Value::Array(items) => {
                let mut bad = None;
                let parts: Vec<String> = items
                    .iter()
                    .filter_map(|x| match x.as_str() {
                        Some(s) => Some(s.trim().to_string()),
                        None => {
                            bad = Some(x.clone());
                            None
                        }
                    })
                    .filter(|s| !s.is_empty())
                    .collect();
                if let Some(b) = bad {
                    return jresp(
                        StatusCode::BAD_REQUEST,
                        json!({"error": format!("tags must be strings; got {b}"), "wrote": false}),
                    );
                }
                parts.join(",")
            }
            Value::String(s) => s.trim().to_string(),
            Value::Null => String::new(),
            other => {
                return jresp(
                    StatusCode::BAD_REQUEST,
                    json!({
                        "error": format!("tags must be an array of strings, a comma-separated string, or null; got {other}"),
                        "wrote": false,
                    }),
                );
            }
        };
        cfg.set("CC_TAGS", &joined);
        // Expiring membership (owner, 2026-12-08): `tag_expires` names a
        // deadline per group (unix seconds, or null for never). Deadlines of
        // groups the worker no longer has are forgotten, so a group re-added
        // later starts without one. runtime_jobs::group_expiry removes a
        // group whose deadline passed through this same handler.
        {
            use crate::runtime_jobs::group_expiry as gx;
            let asked = match body.get("tag_expires") {
                None => Default::default(),
                Some(v) => match gx::asked_from(v) {
                    Ok(a) => a,
                    Err(e) => return jresp(StatusCode::BAD_REQUEST, json!({"error": e, "wrote": false})),
                },
            };
            let now = chrono::Utc::now().timestamp();
            if let Some((g, _)) = asked.iter().find(|(_, t)| t.is_some_and(|t| t <= now)) {
                return jresp(StatusCode::BAD_REQUEST, json!({"error": format!("tag_expires.{g} is already in the past"), "wrote": false}));
            }
            let tags: Vec<String> = joined.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
            let exp = gx::merged(&gx::parse(cfg.get_or(gx::KEY, "")), &asked, &tags);
            if exp.is_empty() { cfg.remove(gx::KEY) } else { cfg.set(gx::KEY, &gx::render(&exp)) }
        }
        if let Err(e) = cfg.write(&f) {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": env_write_error(&f, &e)}),
            );
        }
        let tag_expires = crate::runtime_jobs::group_expiry::parse(cfg.get_or(crate::runtime_jobs::group_expiry::KEY, ""));
        // The list the dashboard polls can be a snapshot built before this
        // write; carry the new groups over it until a newer build lands.
        let mut f = serde_json::Map::new();
        f.insert(
            "tags".into(),
            json!(joined.split(',').map(str::trim).filter(|t| !t.is_empty()).collect::<Vec<_>>()),
        );
        crate::api::sessions_legacy::overlay_session_fields(name, f);
        // Echo what was stored: the caller sent an array and a bare "ok" is what
        // let the silent clear go unnoticed for as long as it did.
        return j200(json!({"ok": true, "message": "tags updated", "tags": joined, "tag_expires": tag_expires}));
    }

    // MCP config (py:76731).
    if let Some(mv) = body.get("mcp") {
        let mcp_val = mv.as_str().unwrap_or("").trim().to_lowercase();
        if !mcp_val.is_empty() && mcp_val != "chrome" {
            return jresp(
                StatusCode::BAD_REQUEST,
                json!({"error": "mcp must be 'chrome' or '' (empty)"}),
            );
        }
        cfg.set("CC_MCP", &mcp_val);
        if let Err(e) = cfg.write(&f) {
            return jresp(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": env_write_error(&f, &e)}),
            );
        }
        let msg = if mcp_val.is_empty() {
            "mcp disabled".to_string()
        } else {
            format!("mcp set to {mcp_val}")
        };
        return j200(json!({"ok": true, "message": format!("{msg} (restart session to apply)")}));
    }

    // New conversation (py:76741), extended to RUNNING workers (AMUX-3742).
    //
    // Why this had to change: a lane's conversation is immortal. Every start
    // resumes (all 8 `start_session` call sites pass skip_conv_id=false; the
    // one `true` is the `--fork-session` duplicate path), so a lane
    // accumulates compaction generations forever. Measured over every
    // transcript active since 2026-08-05: amux lanes median 17 compactions,
    // max 430; raw terminal sessions median 0. The median lane answers from a
    // 17th-generation lossy summary while a raw terminal answers from primary
    // sources — the whole "same model, same prompt, worse output" report.
    //
    // The remedy already existed and reached NOBODY (ethos rule 1): this
    // handler refused while running, and `app.js` rendered the menu item only
    // when `!s.running`. Every live lane is running, so the one control that
    // fixes a degraded conversation was hidden and refused on all of them.
    //
    // `restart: true` does it live. NOT the default: recycling discards the
    // lane's accumulated context, which is its work, so the caller says so
    // explicitly (ethos rule 8). The 409 for the bare form now NAMES its own
    // escape in the sanctioned tooling rather than in HTTP terms only —
    // ethos rule 6, the constraint whose documented escape was unwalkable.
    if body.get("new_conversation").map(py_truthy).unwrap_or(false) {
        let restart = body.get("restart").map(py_truthy).unwrap_or(false);
        let running = is_running(name).await;
        if running && !restart {
            return jresp(
                StatusCode::CONFLICT,
                json!({
                    "error": "worker is running: a fresh conversation needs it restarted",
                    "running": true,
                    "escape": format!("amux fresh {name}  (or re-send with {{\"new_conversation\":true,\"restart\":true}})"),
                }),
            );
        }
        // Own the same lane boundary as direct sends BEFORE accepting reset.
        // Otherwise a fast next send can land in the old process during the
        // asynchronous stop and vanish when that process is finally killed.
        let restart_send_guard = if running {
            Some(lane_send_lock(name).lock_owned().await)
        } else {
            None
        };
        let restart_notice = running.then(|| ConversationRestart::begin(name));
        let generations = conversation_generations(name);
        // Clear BEFORE the stop. Safe in this order because stop_session
        // writes only `cc_session_name`; it is `restart_for_swap` that
        // re-stashes this worker's own conversation id, which is
        // exactly why this path does its own stop/start instead of reusing it.
        let mut meta = load_meta(name);
        let previous = meta_str(&meta, "cc_conversation_id");
        meta.remove("cc_conversation_id");
        meta.remove("gemini_session_id");
        meta.remove("codex_session_id");
        save_meta(name, &meta);
        // Greppable, because the point of the fix is that the degradation was
        // invisible: `conversation_recycled` carries how many generations deep
        // the discarded conversation was, so a log sweep can see both that
        // lanes are being recycled and how bad they get before anyone acts.
        tracing::warn!(
            session = %name,
            generations = generations.map(|g| g as i64).unwrap_or(-1),
            restarted = running,
            previous_conv = %chars_truncate(&previous, 8),
            provider = %provider_of(&parse_env(name)),
            "conversation_recycled: worker keeps its env/cards/memory, the conversation starts fresh"
        );
        emit_event(
            state,
            name,
            "session.conversation_recycled",
            Some(json!({"generations": generations, "restarted": running})),
            None,
            "api-config",
        )
        .await;
        if !running {
            return j200(json!({
                "ok": true, "restarted": false, "generations": generations,
                "message": "conversation reset — next start will be a fresh conversation",
            }));
        }
        let st2 = state.clone();
        let n = name.to_string();
        // Recorded before the detached task: a deploy exec() inside the stop
        // window kills the task and nothing else finishes it (gs12-extra-2,
        // 2026-10-08: restart 18 s into a recycle left Claude on its exit
        // dialog and the lane refused every message for 4 h).
        update_meta(&n, &[(RECYCLE_IN_PROGRESS_KEY, json!(now_i64())), ("recycle_resume_attempts", json!(0))]);
        crate::db::interactions::spawn(async move {
            let _restart_notice = restart_notice;
            let _send_guard = restart_send_guard;
            tracing::info!(session = %n, verdict = "conversation_restart_send_boundary",
                "new sends wait for the replacement provider instead of entering the retiring process");
            run_recycle(&st2, &n).await;
        });
        return jresp(
            StatusCode::ACCEPTED,
            json!({
                "ok": true, "restarted": true, "generations": generations,
                "message": "restarting on a fresh conversation",
            }),
        );
    }

    // SAY WHERE THE SETTING LIVES (2026-09-30). The goal-spec-12 orchestrator
    // PATCHed an env key (AMUX_DISPATCH_BACKLOG_WHEN_IDLE) here and got a bare
    // "nothing to update", which names neither the key nor the route that sets
    // it. Name what was not recognised, and point env keys at /api/scope.
    let known: std::collections::HashSet<&str> = config_patch_operations_keys().into_iter().collect();
    let unrecognized: Vec<String> = body
        .as_object()
        .map(|o| o.keys().filter(|k| !known.contains(k.as_str())).cloned().collect())
        .unwrap_or_default();
    let env_like = unrecognized.iter().any(|k| k == "env" || k.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'));
    if !unrecognized.is_empty() {
        tracing::info!(session = name, keys = ?unrecognized, measured = true, n_considered = unrecognized.len(),
            verdict = "config_patch_unrecognized", "config PATCH carried keys this endpoint does not set");
    }
    jresp(
        StatusCode::BAD_REQUEST,
        json!({
            "error": "nothing to update",
            "unrecognized": unrecognized,
            "hint": if env_like {
                "Environment keys are set with PUT /api/scope {\"level\":\"worker|group|global\",\"name\":...,\"capability\":\"env\",\"value\":{KEY: value}}. A worker may write its own worker layer; group and global layers are the owner's (dashboard Scope tab)."
            } else {
                "This endpoint sets one of: worktree_verify, worktree_base, rename, worker_type, provider, model/effort, dir, task_summary, desc, toggle_pin, isolated, toggle_yolo, external_email_allowed, send_allow/spans_groups, worktree_profile, branch, tags, mcp, new_conversation/restart."
            },
        }),
    )
}

// ---------------------------------------------------------------------------
// share (py:65953-65999) — token CRUD over the shared share_tokens table.
// ---------------------------------------------------------------------------

pub(crate) async fn share_handler(
    state: &AppState,
    name: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &Value,
) -> Response {
    match *method {
        Method::POST => {
            let perms = {
                let p = body_str(body, "perms");
                if p.is_empty() {
                    "output".to_string()
                } else {
                    p
                }
            };
            let expires_hours = body.get("expires_hours").and_then(|v| v.as_i64());
            let label = body_str(body, "label");
            let token = {
                // secrets.token_urlsafe(16) parity: 16 random bytes, base64url.
                use base64::Engine as _;
                let mut buf = [0u8; 16];
                getrandom_fill(&mut buf);
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
            };
            let now = now_i64();
            let expires_at = expires_hours.map(|h| now + h * 3600);
            let (t2, s2, p2, l2) = (
                token.clone(),
                name.to_string(),
                perms.clone(),
                label.clone(),
            );
            let reply = state
                .store
                .write_async(move |conn| {
                    ensure_fleet_tables(conn)?;
                    conn.execute(
                        "INSERT INTO share_tokens (token, session, perms, created_at, expires_at, label) VALUES (?,?,?,?,?,?)",
                        rusqlite::params![t2, s2, p2, now, expires_at, l2],
                    )?;
                    Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
                })
                .await;
            if let Err(e) = reply {
                return jresp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": e.to_string()}),
                );
            }
            // Fall back to the port this server actually answers on. A share
            // link minted with the retired 8822 literal points a recipient at a
            // bind that is being removed (see crate::legacy_port).
            let self_host = format!("localhost:{}", crate::config::canonical_port());
            let host = headers
                .get("x-forwarded-host")
                .or_else(|| headers.get("host"))
                .and_then(|v| v.to_str().ok())
                .unwrap_or(&self_host)
                .to_string();
            // "It is one of OUR ports, so it is TLS." Both the canonical port
            // and the legacy bind qualify while the latter exists — pinning
            // this to a literal would emit http:// share links the day the
            // canonical port moved.
            let is_own_port = [
                Some(crate::config::canonical_port().to_string()),
                crate::environment::process("AMUX_RS_LEGACY_PORT"),
            ]
            .into_iter()
            .flatten()
            .any(|p| host.ends_with(&format!(":{p}")));
            let scheme = if headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                == Some("https")
                || !host.contains(':')
                || is_own_port
            {
                "https"
            } else {
                "http"
            };
            j200(
                json!({"token": token, "url": format!("{scheme}://{host}/s/{token}"), "expires_at": expires_at}),
            )
        }
        Method::GET => {
            let conn = match state.store.read() {
                Ok(c) => c,
                Err(e) => {
                    return jresp(
                        StatusCode::SERVICE_UNAVAILABLE,
                        json!({"error": e.to_string()}),
                    )
                }
            };
            let mut out = vec![];
            if let Ok(mut stmt) = conn.prepare(
                "SELECT token, perms, created_at, expires_at, label FROM share_tokens WHERE session=?",
            ) {
                if let Ok(rows) = stmt.query_map([name], |r| {
                    Ok(json!({
                        "token": r.get::<_, String>(0)?,
                        "perms": r.get::<_, String>(1)?,
                        "created_at": r.get::<_, i64>(2)?,
                        "expires_at": r.get::<_, Option<i64>>(3)?,
                        "label": r.get::<_, String>(4)?,
                    }))
                }) {
                    out = rows.flatten().collect();
                }
            }
            j200(json!(out))
        }
        Method::DELETE => {
            let token = body_str(body, "token");
            let s2 = name.to_string();
            let reply = state
                .store
                .write_async(move |conn| {
                    ensure_fleet_tables(conn)?;
                    if token.is_empty() {
                        conn.execute("DELETE FROM share_tokens WHERE session=?", [&s2])?;
                    } else {
                        conn.execute(
                            "DELETE FROM share_tokens WHERE token=? AND session=?",
                            rusqlite::params![token, s2],
                        )?;
                    }
                    Ok(crate::db::WriteOutcome {
                        applied: true,
                        events: vec![],
                    })
                })
                .await;
            match reply {
                Ok(_) => j200(json!({"ok": true})),
                Err(e) => jresp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": e.to_string()}),
                ),
            }
        }
        _ => not_found(),
    }
}

/// Random bytes without a new dependency: /dev/urandom, falling back to a
/// time+pid hash (share tokens are convenience links, not crypto keys — but
/// urandom is present on every platform this server targets).
pub(super) fn getrandom_fill(buf: &mut [u8]) {
    use std::io::Read;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(buf).is_ok() {
            return;
        }
    }
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(
        format!(
            "{}-{}-{:?}",
            std::process::id(),
            now_f64(),
            std::time::Instant::now()
        )
        .as_bytes(),
    );
    let d = h.finalize();
    let n = buf.len().min(d.len());
    buf[..n].copy_from_slice(&d[..n]);
}
