//! `[board-drive]` — the board→worker drive loop (AMUX-2637).
//!
//! # The outage this restores
//!
//! Python owned the entire loop that turns a board into work: `_pickup_next_
//! board_task` (py:14418), `_advance_open_card` (py:13325) and the level sweep
//! that drives both (`_pickup_level_sweep`, py:14305). The cutover carried the
//! board API across and left the loop behind, and the Rust orchestrator only
//! ever dispatches to RUST-managed workers (`pickup_unowned=false`; a
//! python-owned card carries a `foreign_worker_id` and is never assigned). Every
//! fleet session is python-owned, so since the cutover: no assignments, no
//! advance nudges. Cards sat in `todo`, workers sat idle, and NOTHING errored.
//!
//! Pure absence is the failure mode this module is shaped against. Every tick
//! writes a trace (`/api/debug/board-drive`) naming, per lane, what it did and
//! **why it declined** — because a skip that leaves no trace is
//! indistinguishable from a loop that is not running, which is exactly the state
//! the fleet was in for hours (ethos rule 4; Python learned the same thing at
//! py:14208, `_pickup_skip`, after the owner had to read source to answer "why is
//! this idle lane sitting on 4 todos?").
//!
//! # LEVEL-triggered, never edge-triggered
//!
//! Python fired pickup from `status == "idle" and prev in ("active","waiting")`
//! — an EDGE — and then had to add `_pickup_level_sweep` because the edge is
//! fragile in exactly this process: it re-execs on every deploy, which clears
//! the previous-status map, so an already-idle lane waits for a transition that
//! may never come (wingtip: IDLE 142 minutes on 3 pickable todos, py:14308).
//! Only the LEVEL sweep is ported. There is no edge to keep in step with it, so
//! the asymmetry that let one half of the edge (advance) go unbackstopped for
//! months (py:14326) cannot recur here.
//!
//! # Delivery is the steering queue, not a second send path
//!
//! Nothing here types into a pane. A nudge or an assignment is
//! `steer_enqueue`'d and the EXISTING delivery loop
//! (`session_verbs::steer_deliver_tick`) applies the turn-boundary gate
//! (`steer_lane_at_boundary`) and the send choreography. Two consequences, both
//! deliberate:
//!
//! 1. A nudge can never land mid-turn. Interrupting a working model to tell it
//!    something it could have read at its next boundary is the interruption the
//!    ethos warns about, and it was a live bug in the steering path four days
//!    ago ("i sent as a queue but it looks like it was sent directly even though
//!    this worker was still working").
//! 2. Delivery is DURABLE. Python called `send_text(...)` and stamped its
//!    cooldown on the return value; a failed send meant the lane got nothing.
//!    Here the row survives a restart and is delivered at the lane's next
//!    boundary.
//!
//! # What is durable, and why that is not a detail
//!
//! Python held the per-session advance cooldown and the per-lane sweep stamp in
//! process memory, on a server that re-execs many times a day — its own comment
//! (py:14627) calls an in-memory cooldown "fiction" after one was wiped by the
//! first reload and re-fired at the same lane within minutes. Every cooldown
//! here reads `session_events`:
//!
//! | bound                     | key                                    |
//! |---------------------------|----------------------------------------|
//! | re-claim (24h, per card)  | `task.claimed`                         |
//! | advance (15m, per lane)   | `advance.nudged` / `needsyou.renag` / `capture.decompose_ask` |
//! | decompose (6h, per lane)  | `pickup.decompose_nudge`               |
//! | claim reconcile (5m→1h)   | `task.claim_reconcile_requested` per exact card set |
//! | needs:you re-nag (3d)     | `needsyou.renag` per card id           |
//!
//! `advance.nudged` additionally records the card's STATUS at nudge time, which
//! Python kept only in memory (`_advance_last_card`, py:12960). That is what
//! makes "did this lane make progress since we spoke?" survive a restart, so a
//! lane that moved the card it was nudged about gets the next one immediately
//! instead of waiting out a cooldown it already earned its way past.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{OnceLock, RwLock};

use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};

use crate::api::AppState;
use crate::db::board_store as bs;
use crate::db::PendingEvent;
use amux_core::board::TaskStatus;
use amux_core::revision::{EntityType, MutationKind};

/// Sweep cadence. Python's level sweep ran every 300s behind an idle EDGE that
/// fired immediately; with no edge, 300s would mean a lane finishing a turn
/// waits up to five minutes for its next card. Volume is bounded by the
/// cooldowns above, not by the tick, so the tick can be honest about latency.
const JOB: &str = "board-drive";
pub const BOARD_DRIVE_TICK_SECS: u64 = 60;

/// Local alias for the steering guard these deliveries carry. The string
/// lives once, in session_verbs, because that is where it is READ.
use crate::api::session_verbs::BOARD_DRIVE_GUARD as GUARD;

/// py:12961 `_ADVANCE_COOLDOWN` — never push the same lane twice inside this.
const ADVANCE_COOLDOWN_S: f64 = 15.0 * 60.0;
/// py:12855 `_DECOMPOSE_NUDGE_COOLDOWN`.
const DECOMPOSE_COOLDOWN_S: f64 = 6.0 * 3600.0;
/// Optional compatibility gate for operators that deliberately expire untouched
/// To Do cards. Disabled by default: age is a priority signal, not a hidden status.
pub(crate) fn pickup_freshness_s() -> i64 {
    std::env::var("AMUX_PICKUP_FRESHNESS_S")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(0)
}
pub(crate) fn pickup_fresh_cut(now: f64) -> i64 {
    match pickup_freshness_s() {
        seconds if seconds > 0 => (now as i64).saturating_sub(seconds),
        _ => i64::MIN / 2,
    }
}
/// Per-card re-claim cooldown (py:14515 / AMUX-1857), now a knob and much
/// SHORTER (AMUX-2987). It exempts a card from re-pickup for this long after it
/// was last claimed — so a card that was dispatched, returned to `todo`, and is
/// still todo cannot be re-dealt immediately. The inherited value was 86400
/// (24h), and that is what STALLED idle lanes: the bounce-breaker (the actual
/// anti-thrash mechanism) fires on 3 returns within 2h, so once a card rolls
/// out of that 2h window it is no longer a "recent bounce" — but the 24h
/// per-card cooldown kept it undispatchable for another 22 hours, during which
/// a running, idle, ready lane sat doing nothing while holding cards it could
/// not be handed (measured 2026-08-12: backend idle 80min on 8 todo cards, ALL
/// claimed 1-24h ago; 9 lanes fleet-wide in the same state). Violates the
/// no-stall guarantee (Invariant 10). Five minutes prevents an immediate hot
/// loop without turning one model lifecycle decision into a lane-wide stall.
/// A lane that truly cannot do a card moves it
/// to backlog-with-a-trigger or review (the honest exits the pickup prompt
/// names; a BARE backlog is not one on a drain-enabled lane, AF-579), so it never
/// re-enters this loop; only a card left in `todo` gets another turn.
fn reclaim_cooldown_s() -> f64 {
    std::env::var("AMUX_RECLAIM_COOLDOWN_S")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v >= 0.0)
        .unwrap_or(300.0)
}
/// Verify-nudge cooldown: once per 24h per session. A session that has no
/// todo/doing/review work but holds `done` cards gets a batched nudge to
/// verify them. 24h because verification requires prod evidence, and
/// checking more often than once a day for a low-priority idle task is the
/// nag shape that got the `done` tier removed in the first place.
const VERIFY_NUDGE_COOLDOWN_S: f64 = 24.0 * 3600.0;
/// Continue-nudge cooldown: when a session has no todo/doing cards but still
/// holds blocked/done work, nudge it to re-assess and keep going. 30 minutes
/// — short enough that a worker doesn't sit idle for long, long enough that
/// it's not a nag. Only fires for sessions with CC_AUTO_CONTINUE=1.
const CONTINUE_NUDGE_COOLDOWN_S: f64 = 30.0 * 60.0;
/// Backlog-triage nudge cooldown: once per 72h per session. Sessions with
/// 10+ backlog cards older than 14 days get a prompt to triage them
/// (archive stale ones, promote actionable ones to todo).
const BACKLOG_TRIAGE_COOLDOWN_S: f64 = 72.0 * 3600.0;
/// Minimum stale backlog cards before the triage nudge fires.
const BACKLOG_TRIAGE_THRESHOLD: usize = 10;
/// Cards older than this (created_at) are considered stale backlog.
const BACKLOG_STALE_AGE_S: i64 = 14 * 86400;
/// A `source_ref` trigger not re-verified within this window is STALE, and the
/// idle-drain gate now treats it exactly like no trigger at all. Matches the
/// dashboard's `is:sourcestale` definition (app.js) so "detectable by search"
/// and "detectable by the drain nudge" agree on what stale means.
///
/// Without this, `--trigger` is a one-way switch: a lane nudged to drain its
/// backlog can silence the nudge forever by writing ANY text into source_ref —
/// including a self-note ("do this later") rather than a genuine external
/// blocker — because `parked_on_live_trigger`-style checks only ever asked
/// "is source_ref non-empty", never "is it still true". Measured 2026-08-27:
/// 509 of 514 fleet-wide backlog cards carried a source_ref, 450 of those
/// (88%) had gone unverified >24h, several past 50 days — the idle-drain gate
/// built for exactly this stall (AMUX-3006) had been silently defeated by its
/// own escape hatch on nearly the whole fleet's backlog. This constant does
/// NOT touch `parked_on_live_trigger` (the depends_on auto-promotion guard,
/// board_drive.rs:1102) — that path stays conservative on purpose (MG-1388,
/// 2026-08-15: auto-promoting a parked card re-activated it five times against
/// the owner's explicit re-park). This only widens what counts as
/// un-drained for a NON-destructive NUDGE, which the owning session can
/// answer by either re-confirming the trigger (bumps `last_verified_at`) or
/// finally acting on the card — never by an automated status change.
pub(crate) const SOURCE_REF_STALE_S: i64 = 24 * 3600;

/// TRIAGE (owner, 2026-10-31: "something where i can tell the worker to
/// capture the task in a issue and keep it there dont automatically flush
/// it"; "triage sounds right"). Like Linear's Triage, a card tagged `triage`
/// waits to be accepted: it stays in backlog, no drain offers it, no promotion
/// moves it, no blocker review or backlog-triage nudge asks about it, and an
/// isolated lane's hand-off leaves it. `amux board accept` (the tag removed)
/// releases it to the backlog, where auto-dispatch takes it. A tag, not a
/// status, so every status query stays as it is.
pub(crate) const TRIAGE_TAG: &str = "triage";

pub(crate) fn in_triage(row: &bs::IssueRow) -> bool {
    row.tags.iter().any(|t| t.trim().eq_ignore_ascii_case(TRIAGE_TAG))
}

/// SQL: the card whose id is `col` is not in triage.
fn not_in_triage_sql(col: &str) -> String {
    format!("NOT EXISTS (SELECT 1 FROM issue_tags tt WHERE tt.issue_id={col} AND lower(trim(tt.tag))='{TRIAGE_TAG}')")
}

/// A source ref is an external-trigger block only while the owner has recently
/// verified it. Older refs still preserve message/provenance links but do not
/// make an otherwise actionable card undispatchable.
pub(crate) fn fresh_source_ref_trigger(row: &bs::IssueRow, now: i64) -> bool {
    row.source_ref
        .as_deref()
        .is_some_and(|v| !v.trim().is_empty())
        && row
            .last_verified_at
            .is_some_and(|at| at > now - SOURCE_REF_STALE_S)
}
/// Idle-backlog DRAIN nudge cooldown, SCALED TO THE BACKLOG SIZE. Distinct from
/// the 72h stale-triage above — this fires when a lane is idle (no doing) with an
/// empty todo and a non-empty backlog OF ANY AGE, the "board doesn't drive to
/// completion" case (a lane holding only backlog sits idle forever because
/// board_drive dispatches `todo`, not `backlog`).
///
/// A flat 2h drained big idle backlogs far too slowly (The owner 2026-08-13: backend
/// 207, mvs-infra 127 "just sit"). A lane idle on 200 un-worked cards should be
/// re-nudged far more often than one idle on 5, so the cadence scales with the
/// drainable backlog: base 2h for a small one, down to a 20m floor for a large
/// one. Still a NUDGE and nothing more — the worker chooses which cards to pull
/// and in what order (the ethos line: amux surfaces the stall, the model drives);
/// only the reminder frequency scales, never any server-side auto-promotion.
/// A hard `AMUX_IDLE_BACKLOG_DRAIN_COOLDOWN_S` override still wins for tuning.
/// AF-334 follow-up, AF-333-adjacent: the lane-activity map, computed ONCE per
/// tick instead of once per lane.
///
/// The first cut ran the activity query inside `drive_lane`, so it executed
/// once for each of ~50 lanes. Measured on the live DB: 62ms per lane against
/// 32,569 `task` rows, whether the lane was active or not, because the
/// `(entity_type, entity_id)` index selects on entity_type and `at` is not
/// indexed. That is ~3.1 SECONDS of DB work per tick, held under a read lock,
/// on a box where `/api/board` p95 is already 4.5s and AF-333's leading
/// hypothesis for that latency is "a cache or a lock". Adding three seconds of
/// lock-held scanning while investigating a lock-shaped latency bug is the
/// kind of thing that gets found later and attributed to something else.
///
/// One GROUP BY answers every lane in 68ms, so the cache exists to turn N
/// queries into one. The TTL only has to outlive a single tick's pass over the
/// lanes; 15s against a 30-minute window is a staleness of 0.8%, which cannot
/// flip the `> 0` test that consumes it.
static LANE_ACTIVITY: std::sync::Mutex<Option<(f64, std::collections::HashMap<String, i64>)>> =
    std::sync::Mutex::new(None);

const LANE_ACTIVITY_CACHE_TTL_S: f64 = 15.0;

/// `+e.entity_type` keeps the planner off idx_amux_state_events_entity, which
/// matches nearly every row; the `at` range is the selective one.
const LANE_ACTIVITY_SQL: &str = "SELECT i.session, COUNT(*) FROM _amux_state_events e \
     JOIN issues i ON i.id = e.entity_id \
     WHERE e.at >= ?2 AND +e.entity_type='task' \
       AND datetime(e.at) > datetime('now', ?1) \
     GROUP BY i.session";

fn lane_card_activity(
    conn: &rusqlite::Connection,
    window_min: i64,
) -> std::collections::HashMap<String, i64> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    if let Ok(g) = LANE_ACTIVITY.lock() {
        if let Some((at, map)) = g.as_ref() {
            if now - at < LANE_ACTIVITY_CACHE_TTL_S {
                return map.clone();
            }
        }
    }
    let mut map = std::collections::HashMap::new();
    // datetime() on BOTH sides: `at` is RFC3339 with an explicit +00:00, and
    // comparing it to a localtime string applies a silent 4-hour skew that
    // reads every lane as inactive (see the AF-334 note at the call site).
    //
    // datetime(e.at) alone cannot use idx_amux_state_events_at, so every miss
    // scanned all 1.2M rows, on several threads at once (Mac hog RCA
    // 20261014-112244: amux-server-rs at 626% CPU). `e.at >= ?2` is a coarse
    // indexed range a day wider than the window, so no timezone offset falls
    // outside it; the datetime() comparison stays as the exact filter.
    let started = std::time::Instant::now();
    let coarse = (chrono::Utc::now() - chrono::Duration::minutes(window_min + 24 * 60))
        .format("%Y-%m-%d")
        .to_string();
    let rows = conn
        .prepare(LANE_ACTIVITY_SQL)
        .and_then(|mut st| {
            st.query_map(rusqlite::params![format!("-{window_min} minutes"), coarse], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, i64>(1)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        });
    let elapsed_ms = started.elapsed().as_millis();
    if elapsed_ms > 500 {
        tracing::warn!(target: "board_drive", verdict = "lane_activity_probe_slow", elapsed_ms,
            measured = true, "lane-activity probe was slow; check the plan uses idx_amux_state_events_at");
    }
    match rows {
        Ok(v) => {
            for (sess, n) in v {
                map.insert(sess, n);
            }
            if let Ok(mut g) = LANE_ACTIVITY.lock() {
                *g = Some((now, map.clone()));
            }
        }
        // A failed probe must not read as "every lane is idle", which would
        // restore the exact over-nudging this fixes. Return an empty map WITHOUT
        // caching it, so the next tick retries rather than inheriting a blank.
        Err(e) => {
            tracing::warn!(
                target: "board_drive",
                "[drain-nudge AF-334] lane-activity probe failed: {e}. Lanes will \
                 read as inactive this tick, so drain nudges may over-fire."
            );
        }
    }
    map
}

/// AF-334: does the drain nudge fire? Pure, and extracted for the reason
/// AF-342 taught the hard way two hours earlier: a correct decision living as
/// one line inside an async job is a decision no test can reach, and that is
/// exactly where a fix ships inert with a green suite.
///
/// The fourth term is the new one. The first three are the original predicate
/// and they conflate "no card is in `doing`" with "the lane is doing nothing".
pub(crate) fn should_drain_nudge(
    doing_count: i64,
    eligible: i64,
    drainable_backlog: i64,
    recent_card_events: i64,
) -> bool {
    doing_count == 0 && eligible == 0 && drainable_backlog > 0 && recent_card_events == 0
}

fn idle_backlog_drain_cooldown_s(drainable_backlog: i64) -> f64 {
    if let Some(v) = std::env::var("AMUX_IDLE_BACKLOG_DRAIN_COOLDOWN_S")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
    {
        return v;
    }
    drain_cooldown_scaled(
        drainable_backlog,
        2.0 * 3600.0,
        env_f64("AMUX_IDLE_BACKLOG_DRAIN_FLOOR_S", 20.0 * 60.0),
        env_f64("AMUX_IDLE_BACKLOG_DRAIN_PER", 25.0),
    )
}

/// Per-lane nudge feedback state plus the cost the loop is actually charging.
///
/// `unheeded` is the count this tick would act on; `suppressed` is the set the
/// cap has silenced. `chars_24h` is the number that made AF-319 a card rather
/// than an opinion — drain nudges were 42% of all fleet messages over 34 hours,
/// and nothing in amux could say so without reading cmd_history by hand.
fn nudge_feedback_report(conn: &Connection) -> Value {
    let mut lanes: Vec<Value> = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT session, COALESCE(unheeded,0), COALESCE(escalated_card,''), \
         COALESCE(last_nudge_at,0) FROM board_drive_nudge_state ORDER BY unheeded DESC, session",
    ) {
        if let Ok(rows) = st.query_map([], |r| {
            let card: String = r.get(2)?;
            Ok(json!({
                "session": r.get::<_, String>(0)?,
                "unheeded": r.get::<_, i64>(1)?,
                // Null, not "", so "never escalated" and "escalated to a card
                // whose id we lost" are not the same value.
                "escalated_card": if card.is_empty() { Value::Null } else { json!(card) },
                "last_nudge_at": r.get::<_, f64>(3)?,
            }))
        }) {
            lanes.extend(rows.flatten());
        }
    }
    let cap = nudge_unheeded_cap();
    let suppressed = lanes
        .iter()
        .filter(|l| l["unheeded"].as_i64().unwrap_or(0) >= cap)
        .count();
    // The cost, from the message ledger. `ts` there is MILLISECONDS — reading it
    // as seconds silently matches all history and reports ~3x the real volume,
    // which is exactly the mistake made while measuring this card.
    let cutoff_ms = (crate::config::now_f64() - 24.0 * 3600.0) * 1000.0;
    let (msgs, chars): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(text)),0) FROM cmd_history \
             WHERE ts > ?1 AND (text LIKE '%[amux]%Idle with%' \
                 OR text LIKE '%[amux auto-pickup]%' OR text LIKE '%[amux auto-continue]%')",
            rusqlite::params![cutoff_ms],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((0, 0));
    let all_24h: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM cmd_history WHERE ts > ?1",
            rusqlite::params![cutoff_ms],
            |r| r.get(0),
        )
        .unwrap_or(0);
    crate::api::measured::measured(
        json!({
            "cap": cap,
            "suppressed_lanes": suppressed,
            "tracked_lanes": lanes.len(),
            "nudges_24h": msgs,
            "chars_24h": chars,
            "share_of_fleet_messages_24h": if all_24h > 0 {
                json!(((msgs as f64 / all_24h as f64) * 1000.0).round() / 10.0)
            } else {
                Value::Null
            },
            "lanes": lanes,
            "note": "`unheeded` counts consecutive drain nudges after which NO card in the \
                     lane changed. At `cap` the loop stops nudging and files one escalation \
                     card instead; any card movement resets it to 0 and nudging resumes with \
                     no action needed. Cadence doubles per unheeded repeat rather than \
                     staying at the 20m floor (AF-319).",
        }),
        all_24h.max(0) as usize,
    )
}

/// File the ONE card that replaces a nudge nobody is reading (AF-319).
///
/// Owner is the LANE, because the lane is who can dispose of its own backlog —
/// but the card is `chore` and says plainly that the nudging has stopped, so a
/// human reading the board sees a queue that has been declared stuck rather
/// than a lane that has merely gone quiet.
///
/// Exactly one per stuck stretch: `escalated_card` gates it, and the counter
/// resets to 0 the moment any card in the lane moves, which clears the gate.
async fn file_nudge_escalation(state: &AppState, lane: &str, backlog: i64, unheeded: i64) {
    let title =
        format!("{lane}'s backlog has not moved across {unheeded} nudges — nudging stopped");
    let desc = format!(
        "board_drive nudged this lane {unheeded} times in a row about its {backlog}-card \
         backlog and not one card changed in between. It has stopped nudging.\n\n\
         That is deliberate. Measured fleet-wide over 34h to 2026-08-30, drain nudges were \
         42% of all messages (419 of 988, ~143k tokens), and the hardest-nudged lanes moved \
         ZERO cards while the two least-nudged lanes did all the work. More nudges was not \
         the missing ingredient.\n\n\
         Nudging resumes automatically the moment ANY card in this lane changes. Nothing \
         here needs to be answered to restore it.\n\n\
         If the backlog is real work, pull one card. If it is not, this is the moment to say \
         so:\n\n\
         \x20 amux board discard <ID>                       not a unit of work\n\
         \x20 amux board backlog <ID> --trigger \"<cond>\"    real, waiting on something\n\
         \x20 amux board doing <ID>                         you are picking it up\n"
    );
    let new = crate::db::board_store::NewIssue {
        acceptance_criteria: None,
        next_action: None,
        title,
        desc,
        status: "todo".into(),
        session: Some(lane.to_string()),
        // `chore`: nothing to implement or merge, so a code gate could not be
        // satisfied honestly (ethos rule 3).
        item_type: "chore".into(),
        // Exempt from the AF-317 todo WIP limit by name, for the same reason the
        // queue-disposition card is: this card exists BECAUSE the queue is too
        // long, so refusing it for queue depth would suppress its own alarm.
        creator: crate::api::board::WIP_EXEMPT_CREATOR.into(),
        owner_type: "agent".into(),
        due: None,
        due_time: None,
        reviewer: None,
        shepherd: None,
        gate: vec![],
        depends_on: vec![],
        tags: vec!["nudge:escalated".to_string()],
        // Not an ask: this producer files ordinary cards, and a card
        // filed into needsyou without one is what AMUX-3929 is about.
        ask_type: None,
        ask_question: None,
        ask_unblocks: None,
        ask_actor: None,
        // AF-367: filed by the board drive loop.
        source: Some("board_drive".into()),
        requested_by: None,
        callback_session: None,
        callback_prompt: None,
    };
    let l = lane.to_string();
    let _ = state
        .store
        .write_async(move |conn| {
            let row =
                crate::db::board_store::create_issue(conn, &new, crate::config::now_f64() as i64)?;
            conn.execute(
                "UPDATE board_drive_nudge_state SET escalated_card=?1 WHERE session=?2",
                rusqlite::params![row.id, l],
            )?;
            Ok(crate::db::WriteOutcome {
                applied: true,
                events: vec![],
            })
        })
        .await;
}

/// After this many consecutive drain nudges that moved nothing, STOP nudging
/// the lane and escalate once (AF-319).
///
/// Three, because the first repeat is a reasonable retry and the second is a
/// reasonable doubt.
///
/// SCOPE, corrected 2026-08-30: this catches a genuinely DEAD lane, and it is
/// NOT what drives the measured nudge volume. The claim it originally cited —
/// "mvs-infra took 80 nudges and moved 0 cards" — came from joining
/// `_amux_state_events` on entity_type='issue' (87 rows fleet-wide) when card
/// events are entity_type='task' (6,777). Corrected, mvs-infra logged 3,682
/// card events against 72 nudges and is the busiest board user in the fleet.
/// The hardest-nudged lanes are the most ACTIVE ones, so this cap will rarely
/// fire on them — by design, not by accident.
fn nudge_unheeded_cap() -> i64 {
    env_f64("AMUX_NUDGE_UNHEEDED_CAP", 3.0) as i64
}

/// The lane's board watermark: the newest `updated` across the cards a drain
/// nudge is asking it to work.
///
/// This is the FEEDBACK SIGNAL, and it is deliberately "did anything at all
/// change" rather than "did a card change status". A lane that retitled, retyped
/// or commented on one of its cards has engaged with the queue, and nudging it
/// again on the same cadence would be punishing a response we asked for.
fn lane_board_mark(conn: &Connection, lane: &str) -> i64 {
    conn.query_row(
        "SELECT COALESCE(MAX(updated),0) FROM issues WHERE session=?1 \
         AND deleted IS NULL AND COALESCE(archived,0)=0 AND owner_type='agent'",
        rusqlite::params![lane],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// What the nudge loop knows about a lane between ticks.
#[derive(Debug, Clone, Copy, Default)]
struct NudgeState {
    unheeded: i64,
    board_mark: i64,
    has_escalated: bool,
}

fn read_nudge_state(conn: &Connection, lane: &str) -> NudgeState {
    conn.query_row(
        "SELECT COALESCE(unheeded,0), COALESCE(board_mark,0), \
         COALESCE(LENGTH(escalated_card),0) > 0 \
         FROM board_drive_nudge_state WHERE session=?1",
        rusqlite::params![lane],
        |r| {
            Ok(NudgeState {
                unheeded: r.get(0)?,
                board_mark: r.get(1)?,
                has_escalated: r.get(2)?,
            })
        },
    )
    .unwrap_or_default()
}

/// Decide what this tick means, given the watermark then and now.
///
/// Split from the IO so the curve is testable without a store — the same reason
/// `drain_cooldown_scaled` is split out just below.
///
/// Returns (unheeded_after, moved). A first sighting (`prev_mark == 0`) counts
/// as movement so a lane is never escalated on the strength of a tick that had
/// nothing to compare against — ethos rule 4, applied to this function's own
/// first run.
fn nudge_feedback(prev_mark: i64, mark_now: i64, unheeded_before: i64) -> (i64, bool) {
    if prev_mark == 0 || mark_now > prev_mark {
        (0, true)
    } else {
        (unheeded_before + 1, false)
    }
}

/// Back off while the lane is not responding, instead of speeding up.
///
/// The bug this closes: cadence scaled with backlog SIZE and nothing scaled with
/// the OUTCOME, so the largest backlogs pinned themselves to the 20-minute floor
/// and stayed there. Doubling per unheeded repeat means an ignored lane goes
/// 20m, 40m, 80m and then stops, rather than 20m forever.
fn unheeded_backoff(cooldown_s: f64, unheeded: i64) -> f64 {
    cooldown_s * 2f64.powi(unheeded.clamp(0, 8) as i32)
}

/// Pure scaling: gentle `base` for a small backlog, halving roughly every `per`
/// cards, never below `floor`. Split out so the cadence curve is tested without
/// touching process env (the env-race trap the ethos file records).
fn drain_cooldown_scaled(drainable_backlog: i64, base: f64, floor: f64, per: f64) -> f64 {
    let divisor = (drainable_backlog as f64 / per.max(1.0)).max(1.0);
    (base / divisor).max(floor)
}
/// py:15673 `_DEFAULT_ITEM_TYPE` — strictest by default.
const DEFAULT_ITEM_TYPE: &str = "code";

use crate::config::env_f64;
use crate::config::env_i64;

/// py:14453 `AMUX_MAX_DOING_PER_SESSION`.
///
/// PUBLIC so the ready-frontier query reports the SAME capacity the drive loop
/// enforces (AMUX-3948). A frontier computing its own cap would offer a card the
/// gate then refuses, which is the view/mechanism split ethos rule 1 names.
pub(crate) fn wip_cap() -> i64 {
    env_i64(WIP_CAP_KEY, 1).max(1)
}

/// Scope key for the per-lane WIP cap. The process env still wins (the same
/// precedence every scoped gate uses), then worker > group > global, then 1.
pub const WIP_CAP_KEY: &str = "AMUX_MAX_DOING_PER_SESSION";

/// This lane's WIP cap. Per lane because one cap of 1 idled a lane whose
/// `doing` card was its own hour-long background job while todo cards waited
/// (MSG-99658: "skipped wip-cap holding 1/1 in doing: TP-140").
pub(crate) fn wip_cap_for(session: &str) -> i64 {
    wip_cap_in(&crate::api::session_verbs::home(), session, crate::environment::process(WIP_CAP_KEY).as_deref())
}

pub(crate) fn wip_cap_in(home: &std::path::Path, session: &str, process_value: Option<&str>) -> i64 {
    let parse = |v: &str| v.trim().parse::<i64>().ok();
    process_value
        .and_then(parse)
        .or_else(|| {
            (!session.is_empty())
                .then(|| crate::api::session_verbs::scoped_setting_in(home, session, WIP_CAP_KEY))
                .flatten()
                .as_deref()
                .and_then(parse)
        })
        .unwrap_or(1)
        .max(1)
}
/// py:6885 `AMUX_NEEDSYOU_RENAG_DAYS`.
fn needsyou_renag_days() -> f64 {
    env_f64("AMUX_NEEDSYOU_RENAG_DAYS", 3.0)
}

use crate::config::now_f64;

// ---------------------------------------------------------------------------
// The trace. This is the product, not a byproduct.
// ---------------------------------------------------------------------------

/// What the tick did for ONE lane, and if it did nothing, WHY.
///
/// `reason` is a small closed vocabulary so it can be grepped and counted;
/// `detail` carries the specifics a human needs. A lane always produces exactly
/// one of these per tick — there is no path out of `drive_lane` that returns
/// without one, which is what makes "the loop is running but this lane is
/// skipped" distinguishable from "the loop is not running".
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LaneTrace {
    pub session: String,
    /// `assigned` | `advance-nudged` | `review-routed` | `decompose-asked` |
    /// `claim-reconcile` | `renag` | `verify-nudge` | `backlog-triage` |
    /// `skipped`
    pub outcome: String,
    pub reason: String,
    pub detail: String,
    /// Cards this lane could be handed RIGHT NOW, by the pickup predicate
    /// itself — not a re-derivation of it (ethos rule 1: a view must share the
    /// predicate of the mechanism it describes).
    pub eligible_todos: i64,
    /// Agent-owned, non-archived doing/review cards — what the advance half
    /// selects over.
    pub open_cards: i64,
    pub card: Option<String>,
}

impl LaneTrace {
    fn skip(session: &str, reason: &str, detail: impl Into<String>) -> Self {
        Self {
            session: session.to_string(),
            outcome: "skipped".into(),
            reason: reason.into(),
            detail: detail.into(),
            eligible_todos: 0,
            open_cards: 0,
            card: None,
        }
    }
    fn acted(session: &str, outcome: &str, card: &str, detail: impl Into<String>) -> Self {
        Self {
            session: session.to_string(),
            outcome: outcome.into(),
            reason: String::new(),
            detail: detail.into(),
            eligible_todos: 0,
            open_cards: 0,
            card: Some(card.to_string()),
        }
    }
    fn with_counts(mut self, eligible: i64, open: i64) -> Self {
        self.eligible_todos = eligible;
        self.open_cards = open;
        self
    }
    fn with_card(mut self, card: &str) -> Self {
        self.card = Some(card.to_string());
        self
    }
}

/// One sweep's worth of traces.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DriveReport {
    pub tick: u64,
    pub started_at: f64,
    pub finished_at: f64,
    pub assigned: usize,
    pub nudged: usize,
    /// Cards re-activated from `backlog` to `todo` this tick because every one
    /// of their `depends_on` dependencies reached a terminal status. Surfaced
    /// here so a promotion (or its absence) is visible in
    /// `/api/debug/board-drive` without reading logs (ethos rule 4).
    pub promoted: usize,
    /// Cards whose `depends_on` are all terminal but which stayed parked in
    /// `backlog` because the owner set a live `source_ref` trigger (a wake
    /// condition that is not "deps done"). Counted so the promotion pass HOLDING
    /// a card is as visible as a promotion — the interaction that made MG-1388
    /// look like it "wouldn't stay parked" was invisible in this report until
    /// the field existed (ethos rule 4).
    pub held_on_trigger: usize,
    /// Cards re-activated this tick because their own revisit date arrived.
    pub promoted_due: usize,
    /// Every backlog card whose revisit date has arrived, promoted or not.
    /// Published beside `promoted_due` because the two come apart on purpose:
    /// the drain fills a lane's `todo` to a ceiling and stops, so a large
    /// `revisit_due_total` with a small `promoted_due` is the rate limit
    /// working, and is indistinguishable from a broken scan without this field
    /// (ethos rule 4 — a count that can read zero must publish whether the
    /// measurement ran).
    pub revisit_due_total: usize,
    /// Epic capture roots completed this tick because every linked child is in
    /// a terminal state. Without this, the original Messages chip remains
    /// permanently non-terminal after all of the actual work has finished.
    pub completed_epics: usize,
    /// `doing` cards moved back to `backlog` because an explicit blocker or
    /// unfinished dependency means no worker can honestly be working them.
    /// Published so a zero can be distinguished from a sweep that never ran.
    pub normalized_blocked_doing: usize,
    /// The RR-0052 lease reaper's pass this tick: expired leases reclaimed to
    /// todo or renewed because the holder is live, over how many it considered.
    pub lease_reaper: LeaseReaperReport,
    /// `blocked` cards moved back to `todo` this tick because every one of their
    /// `depends_on` resolved (RR-0052 Invariant 5). `promote_ready_backlog`
    /// only ever scanned `backlog`, so a dependency-blocked card stayed blocked
    /// after its blocker finished; this count is how that pass is watched.
    pub unblocked_blocked: usize,
    pub ephemeral_reaper: EphemeralReaperReport,
    pub intent_retirement: EphemeralReaperReport,
    pub lanes: Vec<LaneTrace>,
}

static LAST_REPORT: OnceLock<RwLock<Option<DriveReport>>> = OnceLock::new();
static TICK_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
type LaneDriveKey = (usize, String);
type LaneDriveMutex = std::sync::Arc<tokio::sync::Mutex<()>>;
static LANE_DRIVE_LOCKS: OnceLock<std::sync::Mutex<HashMap<LaneDriveKey, LaneDriveMutex>>> =
    OnceLock::new();

/// A periodic fleet sweep and an event-driven wake can reach the same lane at
/// once. The board claim itself is a CAS, but the losing pass can observe the
/// winner's fresh `task.claimed` marker and mistake it for restart recovery,
/// producing a second prompt. Serialize the complete decide→claim→enqueue
/// operation per store and lane; different workers and test stores still run
/// independently.
fn lane_drive_lock(state: &AppState, lane: &str) -> LaneDriveMutex {
    let key = (
        std::sync::Arc::as_ptr(&state.store) as usize,
        lane.to_string(),
    );
    LANE_DRIVE_LOCKS
        .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .entry(key)
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn report_slot() -> &'static RwLock<Option<DriveReport>> {
    LAST_REPORT.get_or_init(|| RwLock::new(None))
}

fn publish(report: &DriveReport) {
    if let Ok(mut slot) = report_slot().write() {
        *slot = Some(report.clone());
    }
}

/// The last completed sweep, or None if the loop has never run — which is
/// itself the answer to "is the drive loop alive?", and the question nobody
/// could answer during the outage.
pub fn last_report() -> Option<DriveReport> {
    report_slot().read().ok().and_then(|s| s.clone())
}

// ---------------------------------------------------------------------------
// The fleet seam. A trait so every guard is testable against a planted fleet
// without a tmux server — mocking `subprocess` proves only that the mock was
// called (the D6 lesson).
// ---------------------------------------------------------------------------

#[allow(async_fn_in_trait)]
pub trait Fleet: Send + Sync {
    /// Lane names to consider: every non-archived session env.
    fn lanes(&self) -> Vec<String>;
    /// py:14444 — OPT-OUT, not opt-in. `CC_AUTO_PICKUP=0|false|no|off` declines
    /// the autonomous loop; anything else (including absent) enrolls. As opt-IN
    /// this reached 4 of 101 sessions, so 97 lanes went idle on a full queue and
    /// stayed there (py:14437).
    fn auto_pickup_enabled(&self, lane: &str) -> bool;
    /// Whether the board may steer this lane at all: pickups, resumes,
    /// reminders. Off unless the owner turned on force-adherence (see
    /// `board_reminders_wanted`). Defaults to true so test fleets model a lane
    /// that opted in.
    fn board_adherence(&self, _lane: &str) -> bool {
        true
    }
    /// Whether the board may act on this lane at all (`AMUX_BOARD_STEERS`,
    /// default off: the board records, it does not intervene). Test fleets
    /// model a lane that opted in.
    fn board_steers(&self, _lane: &str) -> bool {
        true
    }
    /// `CC_TAGS`, lowercased — for explicit-mode status scoping (py:16096).
    fn tags(&self, lane: &str) -> Vec<String>;
    /// Isolation is a selection veto, not merely a delivery refusal: claiming
    /// first would strand work with a raw worker that must not be automated.
    fn is_isolated(&self, _lane: &str) -> bool {
        false
    }
    async fn is_running(&self, lane: &str) -> bool;
    /// The turn-boundary gate. REUSED from the steering path, never
    /// reimplemented: a second copy of "is this lane mid-turn" is the
    /// two-implementations-of-one-rule defect the board keeps producing.
    async fn at_boundary(&self, lane: &str) -> bool;
    /// The provider has identity-backed child work (a subagent or background
    /// terminal) alive for this lane.  This is stronger than a generic
    /// `active` badge: it is the signal that a parent task may have been
    /// parked in To Do while its delegated work kept running.
    fn active_child_work(&self, _lane: &str) -> bool {
        false
    }
    /// Anything at all of its own still running: a subagent, a background
    /// shell, even one amux reads as only waiting (a commit queued behind other
    /// builds sleeps for half an hour). What ends a process asks this one.
    fn any_background_work(&self, lane: &str) -> bool {
        self.active_child_work(lane)
    }
    /// A Claude lane whose own hook says its turn ENDED (`idle`), even though a
    /// background shell or agent keeps its derived status from reading idle.
    /// The same rule steering uses (`steer_background_turn_ended`): a paste is
    /// queued by Claude Code whatever runs behind it.
    fn turn_ended(&self, _lane: &str) -> bool {
        false
    }
    /// When the provider's own record last moved a turn (epoch seconds), for a
    /// CLI that reports no hooks (Codex). None: hooks are the record.
    fn provider_turn_ts(&self, _lane: &str) -> Option<f64> {
        None
    }
    /// The lane's done-WIP cap (AMUX_DISPATCH_DONE_WIP_MAX); 0 is off.
    fn done_wip_cap(&self, _lane: &str) -> usize {
        0
    }
    /// When a session runs out of todo cards but still has blocked/done work,
    /// keep nudging it to re-assess and continue. ON BY DEFAULT since
    /// 2026-08-11 (owner: "standing order whenever idle to take care of any
    /// non-terminal board task"); CC_AUTO_CONTINUE=0 opts a lane out. The
    /// explicit =1 additionally implies YOLO (is_yolo_enabled); the default
    /// deliberately does not.
    fn auto_continue_enabled(&self, lane: &str) -> bool;
    /// Start a stopped worker through the canonical provider-aware launcher.
    /// Default refusal makes a new Fleet opt in explicitly to autonomous wake.
    async fn start_for_dispatch(&self, lane: &str) -> Result<(), String> {
        Err(format!(
            "fleet cannot start worker '{lane}' for board dispatch"
        ))
    }
    /// Called under the worker operation lock after a fully verified board.
    /// Implementations must recheck current activity before stopping a provider.
    async fn stop_for_retirement(&self, lane: &str) -> Result<(), String> {
        Err(format!("fleet cannot retire worker '{lane}'"))
    }
    /// Hand text to the lane. Durable queue + the existing delivery loop.
    async fn deliver(&self, lane: &str, text: &str);
    /// Work and reminder delivery report queue refusal so claims can be
    /// compensated and failed reminders consume no cooldown or retry budget.
    async fn deliver_work(&self, lane: &str, text: &str) -> Result<(), String> {
        self.deliver(lane, text).await;
        Ok(())
    }
    /// Queue one recovery delivery for one worker generation. The stable id is
    /// the crash boundary: an implementation with a durable queue reports an
    /// existing commitment instead of enqueueing the same resume again.
    async fn deliver_resume(
        &self,
        lane: &str,
        text: &str,
        _delivery_id: &str,
    ) -> Result<ResumeDelivery, String> {
        self.deliver_work(lane, text).await?;
        Ok(ResumeDelivery::Queued)
    }

    /// One bounded blocker review per substantive card/dependency state.
    async fn deliver_blocker_recovery(
        &self,
        lane: &str,
        text: &str,
        card: &str,
        rev: i64,
        _identity: &str,
    ) -> Result<bool, String> {
        self.deliver_about(lane, text, card, rev).await
    }

    /// Deliver a message whose text ASSERTS SOMETHING ABOUT A CARD (AMUX-3659).
    ///
    /// Same delivery, plus the card and the `issues.rev` the text was computed
    /// against, so the delivery loop can drop the row if the card moved on
    /// before the turn boundary arrived. Measured: 32% of steering is read more
    /// than a minute after its premise was computed, and on MR-2 that turned a
    /// correct trigger plus a correctly-applied remedy into what looked like a
    /// broken re-nag.
    ///
    /// Default to acknowledged work delivery. A failed enqueue must not be
    /// recorded as a delivered reminder by either a live fleet or a test fake.
    async fn deliver_about(
        &self,
        lane: &str,
        text: &str,
        _card: &str,
        _rev: i64,
    ) -> Result<bool, String> {
        self.deliver_work(lane, text).await.map(|_| true)
    }
}

/// The live fleet: session envs on disk, `session_verbs`' liveness and boundary
/// gate, `steer_enqueue` for delivery.
pub struct LiveFleet {
    pub state: AppState,
    // One snapshot for this entire drive pass, never one full load per lane.
    signals: Option<crate::api::sessions_legacy::FleetSignals>,
}

impl Fleet for LiveFleet {
    fn lanes(&self) -> Vec<String> {
        // ISOLATED LANES ARE NOT DRIVEN (owner, 2026-08-26: "we have an isolated
        // worker but it still has amux shit", naming gtm-research, which had
        // CC_ISOLATED=1 and was being auto-picked-up and nudged).
        //
        // FILTERED HERE, at the ONLY consumer of `lanes()`, rather than at
        // `deliver`. Gating the send would let auto-pickup CLAIM a card for an
        // isolated lane and then silently not deliver it — the card sits in
        // `doing` with nobody working it, which is worse than the bug. Removing
        // the lane from consideration means the card is never claimed at all.
        //
        // `session_is_isolated`'s doc calls itself "the single source of truth
        // every isolation decision consults" and lists seven consumers, all
        // about what the worker is TOLD ABOUT or DISCOVERABLE BY. None covered
        // what gets typed INTO its pane: measured 2026-08-26, ZERO of the 15
        // runtime_jobs consulted it, and three of them steer. The designation
        // promised "the amux harness stripped" and delivered env suppression.
        //
        // The owner's peek/send are untouched — that is the documented boundary.
        //
        // Isolated lanes stay LISTED so each tick names them: `drive_lane`
        // skips them as `isolated` before any claim (AMUX-4542), because the
        // delivery gate refuses amux automation into them. Listing them keeps
        // the reason visible on /api/debug/board-drive instead of a silent gap.
        crate::api::session_verbs::all_lane_names()
    }
    fn auto_pickup_enabled(&self, lane: &str) -> bool {
        // A Chat-tab companion is the owner's conversation, not a work lane.
        !crate::api::session_verbs::is_chat_companion(lane)
            && crate::api::session_verbs::standing_orders_on(lane, "CC_AUTO_PICKUP")
    }
    fn board_adherence(&self, lane: &str) -> bool {
        !crate::api::session_verbs::is_chat_companion(lane) && board_reminders_wanted(lane)
    }
    fn tags(&self, lane: &str) -> Vec<String> {
        let cfg = crate::api::session_verbs::parse_env(lane);
        cfg.get("CC_TAGS")
            .unwrap_or("")
            .split(',')
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect()
    }
    fn is_isolated(&self, lane: &str) -> bool {
        crate::api::session_verbs::session_is_isolated(lane)
    }
    fn auto_continue_enabled(&self, lane: &str) -> bool {
        crate::api::session_verbs::board_continue_on(lane) && crate::api::board_lifecycle::board_steers(lane)
    }
    fn board_steers(&self, lane: &str) -> bool {
        crate::api::board_lifecycle::board_steers(lane)
    }
    async fn is_running(&self, lane: &str) -> bool {
        crate::api::session_verbs::is_running(lane).await
    }
    async fn at_boundary(&self, lane: &str) -> bool {
        let status = self
            .signals
            .as_ref()
            .and_then(|signals| signals.turn_boundary_status(lane));
        if let Some(signals) = &self.signals {
            let (_, explain) =
                signals.derive_status_explain(lane, signals.agent_running(&format!("amux-{lane}")));
            tracing::debug!(target: "amux::board_drive", session = lane,
                measured = status.is_some(), n_considered = 1,
                verdict = %explain["decided_by"], at_boundary = status.as_deref() == Some("idle"),
                "board-drive boundary uses Workers structured truth");
        }
        status.as_deref() == Some("idle")
    }
    fn done_wip_cap(&self, lane: &str) -> usize {
        done_wip_cap_in(
            &crate::api::session_verbs::home(),
            lane,
            crate::environment::process(DISPATCH_DONE_WIP_KEY).as_deref(),
        )
    }
    fn turn_ended(&self, lane: &str) -> bool {
        crate::api::session_verbs::provider_of(&crate::api::session_verbs::parse_env(lane)) == "claude"
            && crate::api::session_verbs::lane_report(&self.state, lane)
                .is_some_and(|r| r.applies && r.state == "idle")
    }
    fn provider_turn_ts(&self, lane: &str) -> Option<f64> {
        self.signals.as_ref()?.codex_turns.get(lane).map(|c| c.ts)
    }
    fn active_child_work(&self, lane: &str) -> bool {
        self.signals.as_ref().is_some_and(|signals| {
            let (_, explain) =
                signals.derive_status_explain(lane, signals.agent_running(&format!("amux-{lane}")));
            explain["subagents_working"] == true || explain["provider_background_working"] == true
        })
    }
    fn any_background_work(&self, lane: &str) -> bool {
        self.signals.as_ref().is_none_or(|signals| {
            let (_, ex) = signals.derive_status_explain(lane, signals.agent_running(&format!("amux-{lane}")));
            explain_has_background_work(&ex)
        })
    }
    async fn start_for_dispatch(&self, lane: &str) -> Result<(), String> {
        crate::api::session_verbs::start_for_board_dispatch(&self.state, lane).await
    }
    async fn stop_for_retirement(&self, lane: &str) -> Result<(), String> {
        crate::api::session_verbs::stop_verified_worker(&self.state, lane).await
    }
    async fn deliver(&self, lane: &str, text: &str) {
        let _ = self.enqueue_work(lane, text).await;
    }
    async fn deliver_work(&self, lane: &str, text: &str) -> Result<(), String> {
        self.enqueue_work(lane, text).await
    }
    async fn deliver_resume(
        &self,
        lane: &str,
        text: &str,
        delivery_id: &str,
    ) -> Result<ResumeDelivery, String> {
        if !crate::api::session_verbs::is_running(lane).await {
            return Err("worker vanished before work delivery could be queued".into());
        }
        let result = crate::api::session_verbs::steer_enqueue_idempotent_report(
            &self.state,
            lane,
            text,
            GUARD,
            "",
            delivery_id,
        )
        .await
        .map_err(str::to_string)?;
        let disposition = match result.disposition {
            crate::api::session_verbs::StableEnqueueDisposition::New => {
                self.record_prompt(lane, text).await;
                ResumeDelivery::Queued
            }
            crate::api::session_verbs::StableEnqueueDisposition::AlreadyQueued => {
                ResumeDelivery::AlreadyQueued
            }
            crate::api::session_verbs::StableEnqueueDisposition::AlreadyDelivered => {
                ResumeDelivery::AlreadyDelivered
            }
        };
        Ok(disposition)
    }
    async fn deliver_blocker_recovery(
        &self,
        lane: &str,
        text: &str,
        card: &str,
        rev: i64,
        identity: &str,
    ) -> Result<bool, String> {
        if !self
            .nudge_budget_admits(lane, card, "blocker-recovery")
            .await?
        {
            return Ok(false);
        }
        let queued = crate::api::session_verbs::enqueue_state_reminder(
            &self.state.store,
            lane,
            text,
            GUARD,
            card,
            rev,
            identity,
        )
        .await?;
        if queued {
            self.record_prompt(lane, text).await;
            self.nudge_budget_spend(lane, card, "blocker-recovery")
                .await;
        }
        Ok(queued)
    }
    async fn deliver_about(
        &self,
        lane: &str,
        text: &str,
        card: &str,
        rev: i64,
    ) -> Result<bool, String> {
        if !self
            .nudge_budget_admits(lane, card, "idle-with-card")
            .await?
        {
            return Ok(false);
        }
        let identity = {
            let c = self.state.store.read().map_err(|e| e.to_string())?;
            let row = bs::get_issue(&c, card)
                .map_err(|e| e.to_string())?
                .ok_or("reminder card disappeared")?;
            let started:f64=c.query_row("SELECT coalesce(max(ts),0) FROM session_events WHERE session=?1 AND type='session.started'",[lane],|r|r.get(0)).map_err(|e|e.to_string())?;
            idle_reminder_identity(lane, text, &row, started)
        };
        let result = crate::api::session_verbs::enqueue_state_reminder(
            &self.state.store,
            lane,
            text,
            GUARD,
            card,
            rev,
            &identity,
        )
        .await?;
        if result {
            self.record_prompt(lane, text).await;
            self.nudge_budget_spend(lane, card, "idle-with-card").await;
        }
        Ok(result)
    }
}

impl LiveFleet {
    /// The MB-55 budget, read under the card's CURRENT status. Held and spent
    /// both answer false and log why, so a lane that stops hearing about a
    /// card is explained in the same log the delivery would have been.
    async fn nudge_budget_admits(
        &self,
        lane: &str,
        card: &str,
        kind: &str,
    ) -> Result<bool, String> {
        let (l, c, k) = (lane.to_string(), card.to_string(), kind.to_string());
        let now = now_f64();
        let verdict = self
            .state
            .store
            .read_async(move |conn| {
                let status = bs::get_issue(conn, &c)?
                    .map(|r| r.status)
                    .unwrap_or_default();
                Ok(nudge_budget_check(conn, &l, &c, &k, &status, now)?)
            })
            .await
            .map_err(|e| e.to_string())?;
        match verdict {
            NudgeBudget::Admit { .. } => Ok(true),
            NudgeBudget::Held { n, next_at } => {
                tracing::info!(target: "amux::board_drive", session = lane, card, kind, n,
                    admitted_in_s = (next_at - now) as i64, measured = true, n_considered = 1,
                    verdict = "nudge_budget_held", "board_drive: {kind} for {card} held by its per-card budget (MB-55)");
                Ok(false)
            }
            NudgeBudget::Spent { n } => {
                tracing::warn!(target: "amux::board_drive", session = lane, card, kind, n,
                    measured = true, n_considered = 1, verdict = "nudge_budget_spent",
                    "board_drive: {kind} for {card} spent its budget ({n} deliveries, no status change); silent until the card's status moves (MB-55)");
                Ok(false)
            }
        }
    }

    async fn nudge_budget_spend(&self, lane: &str, card: &str, kind: &str) {
        let (l, c, k) = (lane.to_string(), card.to_string(), kind.to_string());
        let now = now_f64();
        let _ = self
            .state
            .store
            .write_async(move |conn| {
                let status = bs::get_issue(conn, &c)?
                    .map(|r| r.status)
                    .unwrap_or_default();
                // Best-effort: a budget row that fails to write must never stop a
                // delivery that already happened from being reported.
                let _ = nudge_budget_record(conn, &l, &c, &k, &status, now);
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await;
    }
}

/// A PER-CARD BUDGET FOR THE NUDGES THAT RE-ARM ON THEIR OWN DEMANDS (MB-55).
///
/// `reminder_identity` and the blocker-recovery signature both hash the
/// fields their prompts tell the worker to write (next_action,
/// acceptance_criteria, evidence, gate, desc), so compliance rotates the key
/// and the same nudge re-delivers. That is by design for a CHANGED card. What
/// was missing since the 09-17 flattening (7a56d2d4, 15b72193, e00fca78
/// deleted the 3-per-24h budget) is any bound on how often a changed card may
/// be nudged. Measured on the live db: board-drive nudges went from 91 a day
/// on 09-16 to 649 on 09-19; MI-585x took 39 blocker reviews, MF-1238 13 plus
/// 34 idle reminders.
///
/// Backoff 1h, 4h, 24h after each delivery, then SPENT after
/// `NUDGE_BUDGET_SPENT_AT` deliveries: the lane is not told again until the
/// card changes STATUS, which is the one write the prompt cannot ask for and a
/// worker cannot make by accident. A status change resets the budget.
pub(crate) const NUDGE_BUDGET_BACKOFF_S: [f64; 3] = [3600.0, 4.0 * 3600.0, 24.0 * 3600.0];
pub(crate) const NUDGE_BUDGET_SPENT_AT: i64 = 4;

#[derive(Debug, PartialEq)]
pub(crate) enum NudgeBudget {
    /// Deliver; `n` deliveries have gone before under this status.
    Admit { n: i64 },
    /// Inside the backoff window after delivery `n`.
    Held { n: i64, next_at: f64 },
    /// `NUDGE_BUDGET_SPENT_AT` deliveries without a status change.
    Spent { n: i64 },
}

pub(crate) fn nudge_budget_check(
    conn: &Connection,
    session: &str,
    card: &str,
    kind: &str,
    status: &str,
    now: f64,
) -> rusqlite::Result<NudgeBudget> {
    let row: Option<(i64, f64, String)> = conn
        .query_row(
            "SELECT n, next_at, status_at_last FROM board_drive_nudge_budget \
             WHERE session=?1 AND card=?2 AND kind=?3",
            rusqlite::params![session, card, kind],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(match row {
        None => NudgeBudget::Admit { n: 0 },
        Some((_, _, at_last)) if at_last != status => NudgeBudget::Admit { n: 0 },
        Some((n, _, _)) if n >= NUDGE_BUDGET_SPENT_AT => NudgeBudget::Spent { n },
        Some((n, next_at, _)) if now < next_at => NudgeBudget::Held { n, next_at },
        Some((n, _, _)) => NudgeBudget::Admit { n },
    })
}

/// Record a delivery. Returns the delivery count under the current status.
pub(crate) fn nudge_budget_record(
    conn: &Connection,
    session: &str,
    card: &str,
    kind: &str,
    status: &str,
    now: f64,
) -> rusqlite::Result<i64> {
    let prior: Option<(i64, String, f64)> = conn
        .query_row(
            "SELECT n, status_at_last, first_at FROM board_drive_nudge_budget \
             WHERE session=?1 AND card=?2 AND kind=?3",
            rusqlite::params![session, card, kind],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (n_before, first_at) = match prior {
        Some((n, ref at_last, first)) if at_last == status => (n, first),
        _ => (0, now),
    };
    let n = n_before + 1;
    let step = NUDGE_BUDGET_BACKOFF_S[(n_before as usize).min(NUDGE_BUDGET_BACKOFF_S.len() - 1)];
    conn.execute(
        "INSERT INTO board_drive_nudge_budget (session, card, kind, n, first_at, last_at, next_at, status_at_last) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
         ON CONFLICT(session, card, kind) DO UPDATE SET \
           n=excluded.n, first_at=excluded.first_at, last_at=excluded.last_at, \
           next_at=excluded.next_at, status_at_last=excluded.status_at_last",
        rusqlite::params![session, card, kind, n, first_at, now, now + step, status],
    )?;
    Ok(n)
}

/// A reminder is a reaction to meaningful card state, not to a timer, log
/// heartbeat or revision counter. A new process lifetime legitimately re-arms it.
/// WHAT AN IDLE NUDGE IS ABOUT: THE SITUATION, NOT THE WORKER'S NOTES
/// (AMUX-4953, the AMUX-4912 shape on the idle path).
///
/// `reminder_identity` hashes desc, next_action, acceptance_criteria and
/// evidence. On the idle path that is perverse, because the nudge it keys ends
/// with "Update the card desc with current state before moving on" and its
/// numbered options tell the worker to write the others. The identity is a
/// SUPPRESSION key, so complying rotates it and earns another nudge at the next
/// budget window, while doing nothing keeps it and is suppressed. The worker who
/// obeys is nudged more than the worker who ignores it.
///
/// Measured 2026-09-23 before changing anything, as the card required: of 32
/// `idle-with-card` budget rows, 17 (53%) recorded more than one spent delivery.
/// The budget only resets on a status CHANGE, so those are re-nudges under an
/// unchanged status.
///
/// So the idle key tracks what the nudge is actually reacting to: this lane is
/// idle holding this card, in this status, under this lease, since this worker
/// started. `text` already carries the card's title and status wording, so a
/// card that really changes shape still rotates the key.
///
/// DELIBERATELY NOT a change to `reminder_identity` itself. Tracking
/// requirement changes is intended for the general reminder and
/// `reminder_identity_ignores_heartbeat_but_tracks_requirements_and_worker_lifetime`
/// pins it; narrowing that would sweep a different path's designed behaviour.
/// This also leaves the prompt free to keep asking for the desc write, which is
/// worth having once complying is no longer punished.
fn idle_reminder_identity(lane: &str, text: &str, row: &bs::IssueRow, started: f64) -> String {
    use sha2::{Digest, Sha256};
    let state = json!([
        lane,
        text,
        row.id,
        row.status,
        row.lease_generation,
        started
    ]);
    format!(
        "board-state-reminder:{:x}",
        Sha256::digest(state.to_string().as_bytes())
    )
}

fn reminder_identity(lane: &str, text: &str, row: &bs::IssueRow, started: f64) -> String {
    use sha2::{Digest, Sha256};
    let state = json!([
        lane,
        text,
        row.id,
        row.title,
        row.desc,
        row.status,
        row.item_type,
        row.next_action,
        row.acceptance_criteria,
        row.depends_on,
        row.evidence,
        row.blocked_on,
        row.lease_generation,
        started
    ]);
    format!(
        "board-state-reminder:{:x}",
        Sha256::digest(state.to_string().as_bytes())
    )
}

impl LiveFleet {
    /// A durable queue insert is the work-delivery commitment. Check liveness
    /// again after a wake so a vanished worker causes claim compensation rather
    /// than a false `doing` card.
    async fn enqueue_work(&self, lane: &str, text: &str) -> Result<(), String> {
        if !crate::api::session_verbs::is_running(lane).await {
            return Err("worker vanished before work delivery could be queued".into());
        }
        // Contract rule 7: a pending card boundary recycles the conversation
        // and prefixes a brief (no-op for lanes outside the contract).
        let text = &crate::api::contract_fresh::at_dispatch(&self.state, lane, text).await;
        crate::api::session_verbs::steer_enqueue(&self.state, lane, text, GUARD, "")
            .await
            .map_err(str::to_string)?;
        self.record_prompt(lane, text).await;
        Ok(())
    }

    /// A PICKUP IS A PROMPT, AND NOTHING RECORDED IT (AMUX-3547 -> AMUX-3544).
    ///
    /// `/api/usage/attribution` answers "where did the plan window go" by
    /// matching every `token_ledger` turn to the most recent preceding
    /// `cmd_history` row for that session. `steer_enqueue` writes
    /// `steering_queue` and `steering_history`; only the SEND path writes
    /// `cmd_history`. Auto-pickup goes through the former, so it wrote no row
    /// at all.
    ///
    /// Measured over 24h before this fix: **247 auto-pickup deliveries in
    /// `steering_history`, 2 in `cmd_history`.** So ~245 pickups' turns were
    /// attributed to whatever prompt happened to precede them — and when that
    /// was the human's, they landed under `user` / "you typed it", whose
    /// `is_background` is FALSE.
    ///
    /// The bias therefore runs toward UNDER-reporting background, which is the
    /// one direction that matters here: AMUX-3542 is a customer whose plan
    /// window was eaten by background work, and the instrument built to prove
    /// it was crediting some of that work to the customer's own typing.
    ///
    /// `pickup` as its own type rather than reusing `system` or `direct`: those
    /// already mean other things in this table, and the question a reader asks
    /// of this row ("did amux hand me this, or did I ask for it?") deserves its
    /// own answer instead of being inferred from text.
    async fn record_prompt(&self, lane: &str, text: &str) {
        // A delivery is a wake: the goal keeper no longer skips auto-continue
        // lanes outright, and this is how it sees that board-drive acted.
        crate::runtime_jobs::goal_keeper::note_wake(lane, crate::config::now_f64(), "board-drive");
        let (lane, text) = (lane.to_string(), text.to_string());
        let ts = crate::runtime_jobs::registry::unix_now();
        let _ = self
            .state
            .store
            .write_async(move |conn| {
                // Best-effort: a missing attribution row must never stop a
                // delivery. The pickup is the product; this is its receipt.
                // delivery='queued': every caller records AFTER a steering
                // enqueue, and the steering deliverer stamps delivered_at only
                // on queued rows. Left NULL, each pickup logged
                // delivery_stamp_unmatched and the Messages tab never showed it
                // as delivered.
                let at_ms = (ts * 1000.0) as i64;
                let _ = conn.execute(
                    "INSERT INTO cmd_history (text, type, session, ts, origin, delivery, queued_at) \
                     VALUES (?1, 'pickup', ?2, ?3, 'board-drive', 'queued', ?3)",
                    rusqlite::params![text, lane, at_ms],
                );
                crate::api::attribution::message_source(conn, conn.last_insert_rowid(), "system", "board-drive");
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .await;
    }
}

// ---------------------------------------------------------------------------
// Predicates, ported. Every one of these was a logged incident.
// ---------------------------------------------------------------------------

/// py:14597 — an irreversible operation named in a card is never auto-executed.
pub fn irreversible_op(blob: &str) -> Option<String> {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)stash\s+(drop|clear)|rm\s+-[rf]{1,2}\b|push\s+(--force|-f)\b|reset\s+--hard|git\s+clean\s+-[a-z]*[fd]|\bdrop\s+(the\s+)?(\w+\s+){0,2}(table|database|schema|collection)s?\b|\btruncate\s+(the\s+)?(\w+\s+){0,2}table|delete\s+from\s+\w+\s*;|\bdelete\s+(the\s+|all\s+)?(\w+\s+){0,2}(production|prod)\b|--no-preserve-root",
        )
        .expect("danger regex")
    });
    re.find(blob).map(|m| m.as_str().trim().to_string())
}

#[cfg(test)]
mod irreversible_op_tests {
    use super::irreversible_op;

    #[test]
    fn plain_english_for_a_destructive_op_is_caught_and_ordinary_words_are_not() {
        for hit in ["DROP TABLE users", "Drop the production table", "drop the old users table", "truncate the audit table", "delete all production data"] {
            assert!(irreversible_op(hit).is_some(), "{hit}");
        }
        for miss in ["drop a note in the table of contents row", "add a table to the docs", "delete the draft comment"] {
            assert!(irreversible_op(miss).is_none(), "{miss}");
        }
    }
}

#[cfg(test)]
mod drain_trigger_tests {
    use super::should_drain_nudge;

    /// AF-334, with the MEASURED numbers rather than invented ones.
    ///
    /// The defect: the trigger read `doing_count == 0 && eligible == 0 &&
    /// drainable_backlog > 0`, which a lane that works fast and keeps `todo`
    /// drained satisfies continuously. Measured 2026-08-30 at the 30-minute
    /// resolution the trigger actually runs at: mvs-infra's last six drain
    /// nudges each landed with 63-79 card events in the preceding half hour.
    /// Told it was idle every 16 minutes while mutating a card every ~25s.
    ///
    /// THE CONTROL IS THE HALF THAT MATTERS. A term that simply silenced the
    /// nudge would pass a test that only checks the busy case, and would
    /// re-open the bug this nudge exists for (tailspin: 51 backlog / 0 todo
    /// / 0 doing, idle forever because board-drive dispatches only `todo`).
    /// Both cells below are real observations from the same window.
    #[test]
    fn a_demonstrably_working_lane_is_not_told_it_is_idle() {
        // mvs-infra, nudge at 19:07:49Z: 79 card events in the prior 30 min.
        assert!(
            !should_drain_nudge(0, 0, 40, 79),
            "a lane mutating a card every ~25s must not be told it is idle"
        );
        // This session, 2 of its 4 nudges in the same window: 25-27 events.
        assert!(!should_drain_nudge(0, 0, 10, 27));

        // CONTROL 1 — the genuinely stalled lane the nudge was built for.
        // Same three original terms, zero activity: it MUST still fire.
        assert!(
            should_drain_nudge(0, 0, 51, 0),
            "tailspin's 51-backlog/0-todo/0-doing case must still be nudged"
        );
        // CONTROL 2 — this session's OTHER 2 nudges, which were correct: the
        // lane had 0 card events because it was waiting on a build. Those are
        // not false positives and must survive the fix.
        assert!(should_drain_nudge(0, 0, 10, 0));

        // The original three terms still gate: nothing to drain, or already
        // working a card, or a dispatchable todo exists.
        assert!(!should_drain_nudge(0, 0, 0, 0), "no drainable backlog");
        assert!(
            !should_drain_nudge(1, 0, 10, 0),
            "already has a card in doing"
        );
        assert!(!should_drain_nudge(0, 1, 10, 0), "has a dispatchable todo");
    }
}

/// py:13126 `_norm_actor` — a session name reduced to a comparable form.
/// `cmd_history.origin` is NOT a clean session id: real values in one night were
/// `mixpeek-frustrations`, `mixpeek frustrations`, and
/// `mixpeek frustrations [manual:ip:100.66.26.84]`.
pub fn norm_actor(name: &str) -> String {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"[^a-z0-9]+").expect("norm regex"));
    re.replace_all(name.trim().to_lowercase().as_str(), "-")
        .trim_matches('-')
        .to_string()
}

/// Strip a bracketed/parenthesized decoration BEFORE normalizing, then demand
/// EXACT equality (AC-316 defect 2). `_norm_actor` flattens lane separators AND
/// decorations to `-`, so post-norm "amux (queued...)" and "amux-cloud" both
/// begin "amux-" and a prefix test made every `amux-*` lane count as the
/// reviewer `amux`.
fn origin_matches(origin: &str, want_normed: &str) -> bool {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"[\[(][\s\S]*$").expect("decoration regex"));
    norm_actor(&re.replace(origin, "")) == want_normed
}

/// A card's own text, quoted into a board-drive message — or a POINTER to the
/// card, when quoting it would open Claude Code's @/slash picker.
///
/// `send_text_inner` refuses a steering message that trips the picker while the
/// lane is generating, and `steer_deliver_tick` takes the oldest row per lane
/// per tick — so a refused message sits at the head and blocks everything
/// behind it (measured live: 10 messages stuck 4 hours on one lane). That
/// head-of-line bug is the SEND PATH's to fix and another lane owns it; this is
/// the narrower obligation not to MANUFACTURE the hazard, since the only
/// untrusted text in a board-drive message is the card body being quoted.
///
/// Uses `at_picker_text` — the send path's own predicate, called rather than
/// copied. A second spelling of "does this open the picker" would drift from
/// the one that actually decides (AMUX-2330).
///
/// EXIT: delete this when the send path stops refusing on picker text (or when
/// delivery is protocol-based, where there is no composer to confuse). Nothing
/// about a card's text should decide whether its lane hears about it.
fn quoted_card_text(body: &str, card: &str) -> String {
    if crate::api::session_verbs::at_picker_text(body) {
        return format!(
            "(withheld: this card's text contains an at-mention or a leading slash, which \
             opens Claude Code's file picker and can make the send refuse — read it with \
             `amux board show {card}`)"
        );
    }
    body.to_string()
}

/// py:13112 `_advance_target` — the status a card in `status` moves to next.
pub fn advance_target(status: &str) -> Option<TaskStatus> {
    match status.trim().to_lowercase().as_str() {
        "doing" => Some(TaskStatus::Review),
        "review" => Some(TaskStatus::Done),
        "done" => Some(TaskStatus::Verified),
        _ => None,
    }
}

/// py:13117 `_reviewer_acts_next` — DERIVED from the enforcement set
/// (`_REVIEWER_SIGNOFF_TARGETS = ("done","verified")`), never restated beside
/// it. Widening the enforcement set moves the routing with it; py:13036 records
/// three bugs in one night from exactly that pair drifting.
pub fn reviewer_acts_next(status: &str) -> bool {
    matches!(
        advance_target(status),
        Some(TaskStatus::Done) | Some(TaskStatus::Verified)
    )
}

// ---------------------------------------------------------------------------
// DB reads
// ---------------------------------------------------------------------------

/// Has the REVIEWER written to this card since it entered `review`? (AF-214)
///
/// The reviewer nudge fires on `status == review AND reviewer == you`, and its
/// own instruction — "if not, say what fails on the card" — is a DESC write that
/// does NOT change status. So a reviewer who rejects work exactly as told leaves
/// the card in the state that re-fires the nudge, and gets asked to review their
/// own rejection until the 24h budget runs out. amux hit that twice on AF-203 in
/// one afternoon.
///
/// The real fix is a status for it (`changes-requested`): `review` claims the
/// card awaits a REVIEWER when it awaits the AUTHOR, and `doing` reads as the
/// reviewer working it when the reviewer is finished. Neither cell exists, so the
/// board misdescribes the card whichever move the reviewer makes. That is a
/// vocabulary change and it is tracked on AF-214; this stops the wasted turns
/// without pretending to fix the lying status.
///
/// PARSED FROM THE LOG, and NOT from "the last line's author", which is what the
/// shape invites and would be wrong: the log carries `authz:` rows and
/// `commit <sha> — <subject>` rows that are not actor actions, so the newest line
/// is routinely neither party. Instead: find where the card last entered
/// `review`, then look for a line by the reviewer strictly after it.
fn reviewer_acted_since_review(log: &str, reviewer: &str) -> bool {
    let rev = reviewer.trim();
    if rev.is_empty() {
        return false;
    }
    let lines: Vec<&str> = log.lines().collect();
    // Last transition INTO review. Anything before it belongs to an older round
    // — a card can be reviewed, sent back, reworked and re-reviewed.
    let entered = lines
        .iter()
        .rposition(|l| l.contains("-> review"))
        .map(|i| i + 1)
        .unwrap_or(0);
    let needle = format!("` {rev}:");
    lines[entered.min(lines.len())..]
        .iter()
        .any(|l| l.contains(&needle))
}

/// Did the REVIEWER themselves move this card out of `review`? (AMUX-3820)
///
/// The other end of [`reviewer_acted_since_review`], and of the
/// `reviewer_unreachable` WARN. Both of those watch a card sitting IN `review`.
/// A reviewer who rejects work and then moves the card to `doing` — which is the
/// honest state, and exactly what AF-214 argued for — leaves that predicate BY
/// CONSTRUCTION, and nothing re-nudges them when the author is done.
///
/// THE SPECIMEN IS THIS FUNCTION'S AUTHOR. On AF-203 I wrote "ping me and I will
/// ack it the same turn", moved it review -> doing, and acked four days later
/// only because the author came and asked. Nothing in amux told me, and the card
/// read `doing` and looked healthy the whole time.
///
/// NARROW ON PURPOSE. The REVIEWER moving the card out is a promise to return;
/// the AUTHOR moving it out is ordinary work, and firing on that would nag every
/// in-progress card that ever named a reviewer. The needle carries the trailing
/// colon for the same reason `reviewer_acted_since_review` does — without it
/// `amux` matches every `amux-frustrations` line and the promise is attributed
/// to the wrong party.
fn reviewer_left_review(log: &str, reviewer: &str) -> bool {
    let rev = reviewer.trim();
    if rev.is_empty() {
        return false;
    }
    let lines: Vec<&str> = log.lines().collect();
    // Scope to the CURRENT round, like the AF-214 needle: a card can be
    // reviewed, sent back, reworked and re-reviewed, and only the latest exit is
    // an outstanding promise.
    let entered = lines
        .iter()
        .rposition(|l| l.contains("-> review"))
        .map(|i| i + 1)
        .unwrap_or(0);
    let needle = format!("` {rev}:");
    lines[entered.min(lines.len())..]
        .iter()
        .any(|l| l.contains(&needle) && l.contains("review ->"))
}

/// The lane's most recent nudge of ANY shape. Python kept this in memory
/// (`_advance_last`) on a process that re-execs many times a day; deriving it
/// from the durable event log is the same bound that actually survives.
///
/// `task.claimed` COUNTS AS A NUDGE. Caught by reading this loop's own
/// end-to-end transcript: a lane was handed BDQ-1 and, one tick later, told
/// "You went idle holding BDQ-1 in 'doing' — keep driving it", before it could
/// have read the assignment. Python never hit this because its advance path ran
/// off an idle EDGE plus a 10-minute per-lane sweep stamp, so the two could not
/// stack; porting the level sweep without that stamp let them. Restating an
/// instruction the lane was given seconds ago is the nag that does NOT compound
/// with a better model — the assignment already told it what to do.
fn last_advance(conn: &Connection, session: &str) -> Option<(f64, Option<String>, Option<String>)> {
    conn.query_row(
        "SELECT ts, data FROM session_events \
         WHERE session=?1 \
         AND type IN ('advance.nudged','advance.routed','needsyou.renag', \
                      'capture.decompose_ask','task.claimed', \
                      'task.claim_reconcile_requested') \
         ORDER BY ts DESC LIMIT 1",
        rusqlite::params![session],
        |r| Ok((r.get::<_, f64>(0)?, r.get::<_, Option<String>>(1)?)),
    )
    .optional()
    .ok()
    .flatten()
    .map(|(ts, data)| {
        let v: Option<Value> = data.as_deref().and_then(|d| serde_json::from_str(d).ok());
        let issue = v
            .as_ref()
            .and_then(|v| v["issue"].as_str().map(str::to_string));
        let status = v
            .as_ref()
            .and_then(|v| v["status"].as_str().map(str::to_string));
        (ts, issue, status)
    })
}

/// THE ONE dispatchability predicate, shared verbatim by the counter and the
/// pickup selection (AMUX-2956). These were two hand-kept copies, and they
/// drifted exactly as ethos rule 1 predicts: the dispatch query gained
/// `updated >= fresh_cut` (stale >7d exempt) and the 24h reclaim-cooldown
/// NOT EXISTS, the counter never did — so 5 lanes reported eligible_todos > 0
/// while the dispatcher answered "queue holds nothing dispatchable", and the
/// counter's own docstring claimed the two "cannot disagree". A view that
/// re-derives its filter from what seems sensible drifts the moment the
/// mechanism moves; it has to SHARE the text.
///
/// `epic` joins `tripwire`/`watch` in the type exclusion (AMUX-3005): an epic is
/// a CONTAINER whose CHILDREN carry the work, so auto-picking it as a unit hands
/// a lane something it cannot "do" — the epic AMUX-3005 was claimed exactly that
/// way. Same reason it is excluded from the drain and the WIP-holding count
/// below; a container is never dispatchable, drainable, or a WIP slot.
///
/// Params: ?1 = session, ?2 = fresh_cut (epoch s), ?3 = reclaim_cut (epoch s).
/// Issue ids claimed (or stale-reclaimed) since a cutoff, as a NON-CORRELATED
/// subquery. `?N` is the cutoff timestamp.
///
/// AMUX-4782: this replaced `e.data LIKE '%"' || i.id || '"%'`, which is a
/// CORRELATED leading-wildcard LIKE. SQLite cannot index a leading wildcard, so
/// it re-walked every claim-type event for EVERY candidate row, and board-drive
/// runs this per lane. Measured on the live board (117 candidate rows):
///
/// ```text
/// correlated LIKE      116 rows   3073 ms
/// this form            116 rows    227 ms   (218 ms of which is transport)
/// ```
///
/// so the query itself went from ~2.9s to ~9ms. Equivalence was checked ROW BY
/// ROW, not by comparing counts: a query selecting the two predicates
/// side-by-side and keeping only the rows where they disagree returned ZERO.
///
/// BOTH GUARDS ARE LOAD-BEARING, and the second one I only found by testing.
///
/// `x NOT IN (set)` is NULL, not TRUE, when the set contains a NULL, so one
/// claim event whose data lacked `.issue` would make this predicate reject
/// EVERY card on EVERY lane and board-drive would go quietly idle on a full
/// queue. `IS NOT NULL` removes those from the set.
///
/// `json_valid` is the one that is easy to miss: `json_extract` on malformed
/// data RAISES rather than returning NULL, and the caller's `unwrap_or(0)` then
/// turns that error into a count of zero, which is the same silent stall by a
/// different route. A test inserting `'not json at all'` caught it; the
/// NULL-only version passed the first two cells and failed the third.
fn claimed_since_sql(param: u8) -> String {
    format!(
        "SELECT json_extract(e.data,'$.issue') FROM session_events e \
         WHERE e.type IN ('task.claimed','pickup.reclaimed_stale') AND e.ts > ?{param} \
         AND json_valid(e.data) AND json_extract(e.data,'$.issue') IS NOT NULL"
    )
}

fn dispatchable_where() -> String {
    format!(
        "i.session=?1 AND i.status='todo' \
         AND i.owner_type='agent' AND i.deleted IS NULL AND COALESCE(i.archived,0)=0 \
         AND COALESCE(i.type,'') NOT IN ('tripwire','watch','epic') \
         AND NOT EXISTS (SELECT 1 FROM issue_tags t WHERE t.issue_id=i.id \
                         AND lower(t.tag) LIKE 'needs:you%') \
         AND i.updated >= ?2 \
         AND i.id NOT IN ({delivered}) \
         AND i.id NOT IN ({claimed})",
        delivered = DELIVERED_MESSAGE_CARD_SQL,
        claimed = claimed_since_sql(3)
    )
}

/// A card the background planner filed from an owner message whose TEXT was
/// already delivered to the worker. The worker has the request verbatim, so the
/// card documents the work; dispatching it again sent a ~250-word
/// "[amux auto-pickup] Claimed X -- work it now" prompt about work already in
/// hand (owner, 2026-09-24: decomposition "should be a background/async thing
/// so doesnt impact worker"; seen live on ATE-139 from MSG-68664).
///
/// No force-adherence lookup is needed: under force-adherence the message is
/// recorded `delivery='board'` and withheld, so this never matches and the
/// card stays the delivery.
///
/// ONE SET PER QUERY, NOT ONE SCAN PER CARD (profile 2026-12-07, desktop). The
/// correlated `NOT EXISTS` form re-read every cmd_history row of the lane
/// (2,517 for mvs-infra, 49 of them carrying a card) and parsed their JSON
/// once per todo card: 0.6 s warm and up to 3.5 s cold per count, and
/// `eligible_todo_count` was the server's third-busiest active frame. This
/// selects the lane's delivered card ids once (`?1` is the lane, as in
/// `dispatchable_where`); same answers on the live board, 0.17-0.39 s. NULLs
/// are excluded because one NULL in a `NOT IN` set hides every card.
const DELIVERED_MESSAGE_CARD_SQL: &str = "SELECT h.card_id FROM cmd_history h \
     WHERE h.session=?1 AND h.card_id IS NOT NULL \
       AND h.delivery IN ('direct','queued') AND h.delivered_at IS NOT NULL \
     UNION ALL SELECT j.value FROM cmd_history h, \
       json_each(COALESCE(json_extract(h.intake_result,'$.task_ids'),'[]')) j \
     WHERE h.session=?1 AND h.card_id IS NOT NULL \
       AND h.delivery IN ('direct','queued') AND h.delivered_at IS NOT NULL \
       AND j.value IS NOT NULL";

/// py:14403 — the count over EXACTLY the rows pickup selects from, via
/// [`DISPATCHABLE_WHERE`]. Per-card refusals (junk shells, structured deps) still
/// happen inside the loop and surface as `all-candidates-refused` — an honest
/// difference, since those are judgments about a card, not queue membership.
// ISOLATED LANES' CARDS GO TO A LANE THAT CAN WORK THEM (owner, 2026-10-07:
// "when a worker is isolated it logs tasks on the board ... but these task
// items never get picked up because its isolated"). amux-helper filed AH-395
// to AH-399 for itself; dispatch skips an isolated lane before any claim
// (AMUX-4542) and nothing else reads its board, so a card it did not finish in
// the same turn waited forever. Its todo and backlog cards untouched for
// AMUX_ISOLATED_HANDOFF_AFTER_H hours (default 2) move to the lane named by
// AMUX_ISOLATED_HANDOFF, else the lane's AMUX_CONTRACT_HUB; the target must be
// a live, non-isolated lane. Cards the lane is working (doing/review) stay.
// With no target the cards stay and the gap is logged
// (verdict=isolated_cards_unrouted), so it is visible where sweeps look.
pub(crate) fn isolated_handoff_target(
    lane: &str,
    configured: Option<String>,
    lanes: &[String],
    is_isolated: impl Fn(&str) -> bool,
) -> Option<String> {
    let t = configured?.trim().to_string();
    (!t.is_empty() && t != lane && lanes.iter().any(|l| l == &t) && !is_isolated(&t)).then_some(t)
}

pub(crate) fn hand_off_isolated_cards(
    conn: &Connection,
    lane: &str,
    target: &str,
    untouched_before: f64,
    now: f64,
    hhmm: &str,
) -> rusqlite::Result<Vec<String>> {
    let ids: Vec<String> = {
        let mut st = conn.prepare(
            "SELECT id FROM issues WHERE session=?1 AND status IN ('todo','backlog') \
             AND owner_type='agent' AND deleted IS NULL AND COALESCE(archived,0)=0 \
             AND COALESCE(type,'') NOT IN ('tripwire','watch','epic') AND updated < ?2 \
             AND NOT EXISTS (SELECT 1 FROM issue_tags t WHERE t.issue_id=issues.id \
                             AND lower(t.tag) LIKE 'needs:you%') \
             AND NOT EXISTS (SELECT 1 FROM issue_tags tt WHERE tt.issue_id=issues.id \
                             AND lower(trim(tt.tag))='triage') ORDER BY id",
        )?;
        let v = st.query_map(rusqlite::params![lane, untouched_before], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        v
    };
    let note = format!(
        "handed off from isolated lane {lane} to {target}: nothing dispatches an isolated lane's cards (AMUX_ISOLATED_HANDOFF)"
    );
    for id in &ids {
        let old: Option<String> = conn
            .query_row("SELECT log FROM issues WHERE id=?1", [id], |r| r.get(0))
            .optional()?
            .flatten();
        conn.execute(
            "UPDATE issues SET session=?1, log=?2, updated=?3 WHERE id=?4 AND session=?5",
            rusqlite::params![target, bs::append_log(old.as_deref(), hhmm, &note), now, id, lane],
        )?;
    }
    Ok(ids)
}

static UNROUTED_WARNED: std::sync::LazyLock<std::sync::Mutex<HashMap<String, f64>>> =
    std::sync::LazyLock::new(Default::default);

/// Lanes told that their queued cards will not be started, and when.
static RECORDS_ONLY_WARNED: std::sync::LazyLock<std::sync::Mutex<HashMap<String, f64>>> =
    std::sync::LazyLock::new(Default::default);
/// Once per lane per six hours: the state is the owner's configuration, so it
/// is reported, not nagged about every 60 s tick.
const RECORDS_ONLY_WARN_EVERY_S: f64 = 6.0 * 3600.0;

fn records_only_warn_due(last: Option<f64>, now: f64) -> bool {
    last.is_none_or(|at| now - at >= RECORDS_ONLY_WARN_EVERY_S)
}

/// This lane's agent-owned Backlog cards: work it holds that no To Do count shows.
fn queued_backlog_count(conn: &Connection, session: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM issues WHERE session=?1 AND deleted IS NULL \
         AND COALESCE(archived,0)=0 AND status='backlog' AND owner_type='agent'",
        rusqlite::params![session],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

async fn hand_off_isolated<F: Fleet>(state: &AppState, fleet: &F, lane: &str) {
    let home = crate::config::amux_home();
    let configured = crate::api::contract::lane_setting(&home, lane, "AMUX_ISOLATED_HANDOFF")
        .or_else(|| crate::api::contract::lane_setting(&home, lane, "AMUX_CONTRACT_HUB"));
    let after_h = crate::api::contract::lane_setting(&home, lane, "AMUX_ISOLATED_HANDOFF_AFTER_H")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|h| *h >= 0.0)
        .unwrap_or(2.0);
    let now = crate::config::now_f64();
    let cutoff = now - after_h * 3600.0;
    let Some(target) = isolated_handoff_target(lane, configured.clone(), &fleet.lanes(), |l| fleet.is_isolated(l)) else {
        let (l, c) = (lane.to_string(), cutoff);
        let waiting: i64 = state.store.read_async(move |conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM issues WHERE session=?1 AND status IN ('todo','backlog') AND owner_type='agent' \
                 AND deleted IS NULL AND COALESCE(archived,0)=0 AND updated < ?2",
                rusqlite::params![l, c], |r| r.get(0))?)
        }).await.unwrap_or(0);
        // Once per distinct count per lane. The lane has no board, so an
        // hourly repeat of an unchanged count was 54 WARNs for one isolated
        // lane in the gs12 review with nothing new in any of them. A changed
        // count (cards added or cleared) still warns.
        let due = UNROUTED_WARNED.lock().map(|mut m| {
            let last = m.get(lane).copied();
            let due = last != Some(waiting as f64);
            if due {
                m.insert(lane.to_string(), waiting as f64);
            }
            due
        }).unwrap_or(true);
        if waiting > 0 && due {
            tracing::warn!(target: "amux::board_drive", session = lane, waiting, configured = ?configured,
                measured = true, n_considered = waiting, verdict = "isolated_cards_unrouted",
                "board_drive: an isolated lane holds cards nothing will dispatch; set AMUX_ISOLATED_HANDOFF to a lane that can work them (repeats only when the count changes)");
        }
        return;
    };
    let hhmm = chrono::Utc::now().format("%H:%M").to_string();
    let (l, t) = (lane.to_string(), target.clone());
    let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = out.clone();
    let moved = state.store.write_async(move |conn| {
        let ids = hand_off_isolated_cards(conn, &l, &t, cutoff, now, &hhmm)?;
        let applied = !ids.is_empty();
        if let Ok(mut v) = sink.lock() {
            *v = ids;
        }
        Ok(crate::db::WriteOutcome { applied, events: vec![] })
    }).await;
    let ids = out.lock().map(|v| v.clone()).unwrap_or_default();
    if moved.is_ok() && !ids.is_empty() {
        tracing::info!(target: "amux::board_drive", session = lane, to = %target, cards = ?ids,
            measured = true, n_considered = ids.len(), verdict = "isolated_cards_handed_off",
            "board_drive: an isolated lane's untouched cards moved to a lane that can work them");
    }
}

/// The ids `eligible_todo_count` counts: what pickup would offer this lane
/// now, before its per-card refusal guards. The drain view reads this so its
/// `ready` agrees with the lease (summon-project, 2026-12-23: "NOTHING TO
/// LEASE: no-eligible-card" printed beside "ready 2").
pub(crate) fn dispatchable_todo_ids(conn: &Connection, session: &str, now: f64) -> std::collections::HashSet<String> {
    let fresh_cut = pickup_fresh_cut(now);
    let reclaim_cut = now - reclaim_cooldown_s();
    let delegated = if delegated_only_pickup(session) {
        " AND COALESCE(i.requested_by,'')<>'' AND i.requested_by<>?1"
    } else {
        ""
    };
    let sql = format!("SELECT i.id FROM issues i WHERE {dw}{delegated}", dw = dispatchable_where());
    let Ok(mut st) = conn.prepare(&sql) else { return Default::default() };
    st.query_map(rusqlite::params![session, fresh_cut, reclaim_cut], |r| r.get::<_, String>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

fn eligible_todo_count(conn: &Connection, session: &str, now: f64) -> i64 {
    let fresh_cut = pickup_fresh_cut(now);
    let reclaim_cut = now - reclaim_cooldown_s();
    // Same predicate as select_pickup_with's delegated-only filter, so the
    // eligible count /api/debug/board-drive shows is what pickup would offer.
    let delegated = if delegated_only_pickup(session) {
        " AND COALESCE(i.requested_by,'')<>'' AND i.requested_by<>?1"
    } else {
        ""
    };
    conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM issues i WHERE {dw}{delegated}",
            dw = dispatchable_where()
        ),
        rusqlite::params![session, fresh_cut, reclaim_cut],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

fn open_card_count(conn: &Connection, session: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM issues WHERE session=?1 AND deleted IS NULL \
         AND COALESCE(archived,0)=0 AND status IN ('doing','review') AND owner_type='agent'",
        rusqlite::params![session],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// py:16070 `_status_applies`. `implicit` (the default) means the status applies
/// to every lane; `explicit` means only where opted in, by session or by tag.
/// AMUX-2312: telling a lane that deploys nothing to drive every card to
/// `verified` sets a target whose gate it cannot satisfy truthfully.
fn status_applies(conn: &Connection, status_id: &str, session: &str, tags: &[String]) -> bool {
    let mode: Option<String> = conn
        .query_row(
            "SELECT COALESCE(mode,'implicit') FROM statuses WHERE id=?1",
            rusqlite::params![status_id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    match mode.as_deref() {
        // Unknown status: py returns (True, "unknown-status").
        None => return true,
        // Implicit (the default) applies to everyone.
        Some(m) if m != "explicit" => return true,
        // Explicit: fall through to the scope check.
        Some(_) => {}
    }
    if session.is_empty() {
        return false;
    }
    let mut opted = false;
    if let Ok(mut st) =
        conn.prepare("SELECT scope_type, scope_value FROM status_scope WHERE status=?1")
    {
        if let Ok(rows) = st.query_map(rusqlite::params![status_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) {
            for (kind, value) in rows.flatten() {
                let hit = match kind.as_str() {
                    "session" => value == session,
                    "tag" => tags.iter().any(|t| *t == value.to_lowercase()),
                    _ => false,
                };
                opted |= hit;
            }
        }
    }
    opted
}

/// The same verified-completion predicate governs explicit claims, ready
/// queries and automatic pickup. Missing/discarded dependencies stay blocked
/// until the owner explicitly removes or replaces the required relationship.
pub(crate) fn deps_blocking(conn: &Connection, row: &bs::IssueRow) -> Vec<String> {
    row.depends_on
        .iter()
        .filter(|id| match bs::dependency_resolved(conn, id) {
            Ok(resolved) => !resolved,
            Err(error) => {
                tracing::warn!(marker = "dependency_resolution_unmeasured", task_id = %row.id,
                    dependency = %id, %error, measured = false, n_considered = 1,
                    "dependency lookup failed; keeping the original task blocked");
                true
            }
        })
        .cloned()
        .collect()
}

/// Why each blocking dependency does NOT count, in the operator's own terms.
///
/// `deps_blocking` answers WHICH ids block; the auto-park line then said only
/// "unfinished depends_on=<id>". "Unfinished" is the predicate's name, not the
/// dependency's state, and the two come apart exactly where this is most
/// confusing: a dependency that is `done` still blocks when its type completes
/// at `verified` (`dependency_is_resolved`). So the operator reads "unfinished",
/// opens the card, sees `done`, and concludes the parker is broken.
///
/// Measured 2026-09-08, reported by `wingtip` (AF-610): PRIMI-220 twice and
/// PRIMI-221 once were parked within the same second as a satisfied 2/2 gate,
/// naming PRIMI-219, which had been `done` since that morning. PRIMI-219 has NO
/// `type`, and `core_item_type("")` falls through to `ItemType::Code`, for which
/// `verified_is_meaningful` is true. Correct behaviour, unreadable message. The
/// cost was not the block: the workaround was to CLEAR depends_on on both cards,
/// which destroyed the dependency graph the parker exists to enforce.
///
/// A status with no operand, which is this file's own recurring defect.
fn dep_block_reasons(conn: &Connection, ids: &[String]) -> Vec<String> {
    ids.iter()
        .map(|id| match bs::get_issue(conn, id) {
            Ok(Some(row)) => {
                let raw = row.item_type.trim();
                let shown = if raw.is_empty() { "unset->code" } else { raw };
                if bs::is_terminal_status(&row.status) {
                    // Terminal and STILL blocking: name the boundary, because
                    // this is the case that reads as a bug.
                    format!("{id}[{}, type {shown}: completes at verified]", row.status)
                } else {
                    format!("{id}[{}]", row.status)
                }
            }
            // Absent is not the same as unfinished, and neither is unreadable.
            Ok(None) => format!("{id}[missing]"),
            Err(error) => {
                tracing::warn!(marker = "dependency_reason_unmeasured", dependency = %id,
                    %error, measured = false, n_considered = 1,
                    "dependency lookup failed while explaining a park");
                format!("{id}[unreadable]")
            }
        })
        .collect()
}

/// Can this `doing` row honestly consume WIP or be advertised as current?
///
/// A lifecycle label cannot override the card's blocking dimensions. Keeping
/// this predicate shared by board-drive and `/api/sessions` prevents the old
/// split where pickup correctly skipped an unfinished dependency while the
/// worker view still highlighted the blocked card as active work.
pub(crate) fn doing_is_unblocked(conn: &Connection, row: &bs::IssueRow) -> bool {
    row.blocked_on
        .as_deref()
        .is_none_or(|reason| reason.trim().is_empty())
        && deps_blocking(conn, row).is_empty()
}

/// Containers, captures and held work do not consume an execution slot.
/// Status is supplied by the caller: this also applies to verification readiness.
fn holds_execution_slot(conn: &Connection, row: &bs::IssueRow) -> bool {
    !bs::is_capture_shell(row)
        && !matches!(row.item_type.as_str(), "tripwire" | "watch" | "epic")
        && !row
            .tags
            .iter()
            .any(|t| t.to_ascii_lowercase().starts_with("needs:you"))
        && doing_is_unblocked(conn, row)
}

fn open_execution_count(conn: &Connection, session: &str) -> rusqlite::Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT id FROM issues WHERE session=?1 AND deleted IS NULL \
        AND COALESCE(archived,0)=0 AND status IN ('doing','review') AND owner_type='agent'",
    )?;
    let ids = stmt
        .query_map([session], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut count = 0;
    for id in ids {
        if let Some(row) = bs::get_issue(conn, &id)? {
            count += usize::from(holds_execution_slot(conn, &row));
        }
    }
    Ok(count)
}

/// AMUX-3757: manual claims, status claims, frontier capacity and pickup must
/// agree about which Doing rows hold a slot. Read the real capture predicate,
/// including its whitespace handling, instead of maintaining SQL lookalikes.
pub(crate) fn wip_holding_ids(
    conn: &Connection,
    session: &str,
    excluding: Option<&str>,
) -> rusqlite::Result<Vec<String>> {
    let result = (|| {
        let mut stmt = conn.prepare(
            "SELECT id FROM issues WHERE session=?1 AND status='doing' \
             AND deleted IS NULL AND COALESCE(archived,0)=0 \
             AND (?2 IS NULL OR id<>?2) ORDER BY id",
        )?;
        let ids = stmt
            .query_map(rusqlite::params![session, excluding], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let n_considered = ids.len();
        let mut capture_shells = 0usize;
        let mut holding = Vec::new();
        for id in ids {
            let Some(row) = bs::get_issue(conn, &id)? else {
                continue;
            };
            if bs::is_capture_shell(&row) {
                capture_shells += 1;
                continue;
            }
            if !holds_execution_slot(conn, &row) {
                continue;
            }
            holding.push(id);
        }
        if capture_shells > 0 {
            tracing::info!(
                session,
                measured = true,
                n_considered,
                capture_shells,
                n_holding = holding.len(),
                verdict = "capture_shells_exempt",
                "board WIP: unanswered captures do not occupy work slots"
            );
        }
        Ok(holding)
    })();
    if let Err(ref error) = result {
        tracing::warn!(session, measured = false, n_considered = 0,
            why_unmeasured = %error, verdict = "wip_unmeasured",
            "board WIP: capacity could not be read");
    }
    result
}

/// For a set of blocking dep ids, return the subset that are `backlog` cards
/// owned by `session`. These are self-resolvable: the lane can promote them
/// to `todo` itself without any human or cross-lane action.
fn self_owned_backlog_blockers(
    conn: &Connection,
    dep_ids: &[String],
    session: &str,
) -> Vec<String> {
    dep_ids
        .iter()
        .filter(|d| {
            // status, session, source_ref, last_verified_at
            type DepRow = (String, Option<String>, Option<String>, Option<i64>);
            let row: Option<DepRow> = conn
                .query_row(
                    "SELECT status, session, source_ref, last_verified_at FROM issues WHERE id=?1 AND deleted IS NULL",
                    rusqlite::params![d],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .ok()
                .flatten();
            let Some((st, Some(sess), source_ref, verified_at)) = row else { return false };
            if sess != session || !matches!(bs::parse_status(&st), Some(TaskStatus::Backlog)) {
                return false;
            }
            let triage: bool = conn
                .query_row(&format!("SELECT NOT ({})", not_in_triage_sql("?1")), rusqlite::params![d], |r| r.get(0))
                .unwrap_or(false);
            if triage {
                return false;
            }
            // A dependency PARKED ON A TRIGGER (`--trigger`: source_ref plus a
            // fresh last_verified_at) is a decision, not an oversight; the
            // drain already honours it for SOURCE_REF_STALE_S. Promoting it
            // anyway re-claimed gs12-planes' GP-189 three times within ten
            // minutes of parking (2026-10-01, blocked card GP-190).
            let parked = source_ref.as_deref().unwrap_or("").trim() != ""
                && verified_at.is_some_and(|at| at > crate::config::now_f64() as i64 - SOURCE_REF_STALE_S);
            if parked {
                tracing::info!(session, dep = %d, measured = true, n_considered = 1,
                    verdict = "self_owned_blocker_parked_skip",
                    "own backlog dependency is parked on an external trigger; not promoted");
            }
            !parked
        })
        .cloned()
        .collect()
}

/// An abandoned `doing` card holding a lane's only WIP slot (AMUX-4042).
///
/// THIS IS THE ONE PLACE amux CHANGES A CARD'S STATUS WITHOUT THE OWNER, and
/// The owner chose it deliberately on 2026-09-02 over escalating to `needsyou`, so
/// the guards are the argument for why it is safe.
///
/// The stall it ends: byo-ray held BR-51 in `doing` for 42 hours with no
/// `next_action` while 5 todo cards sat unclaimable behind it. The drive had
/// already done everything it is designed to do — it detected the stall and
/// nudged three times — and then stopped, correctly, because "repeating the
/// prompt is not the fix". After that there was no next move at all.
///
/// NOT MG-1388's case, which is the incident that made this module
/// surface-don't-mutate: there, auto-promotion re-activated a card five times
/// against its owner's EXPLICIT re-park. A park is a decision; an abandoned
/// claim is the absence of one. Returning a card the lane stopped working is
/// not overriding a choice, and `todo` is where it already was.
///
/// Four guards, each load-bearing:
///  1. The caller has already established the lane is at a TURN BOUNDARY —
///     `drive_lane` skips `mid-turn` before pickup ever runs — so this can
///     never take a card from a lane that is working it.
///  2. The card has been UNTOUCHED for `doing_reclaim_s`, so a card being
///     actively edited is not eligible however long it has been open.
///  3. The lane must have work it could actually claim, or reclaiming buys
///     nothing and only churns the board.
///  4. `needs:you` and dormant types are excluded upstream by the same query
///     that decides what holds WIP, so a card parked ON A HUMAN is never taken.
fn reclaim_stale_doing(
    conn: &Connection,
    now: f64,
    holding: &[String],
    eligible: i64,
) -> Option<Pickup> {
    // GUARD 3: nothing to unblock means nothing to gain.
    if eligible <= 0 {
        return None;
    }
    let cutoff = doing_reclaim_s();
    for id in holding {
        let Ok(Some(row)) = bs::get_issue(conn, id) else {
            continue;
        };
        // GUARD 2: `updated` moves on any edit — a note, a status log line, a
        // next_action. Untouched is the honest reading of abandoned.
        let idle_s = now - row.updated as f64;
        if idle_s < cutoff {
            continue;
        }
        return Some(Pickup::ReclaimStale {
            card: id.clone(),
            held_h: idle_s / 3600.0,
            blocking: eligible.max(0) as usize,
        });
    }
    None
}

/// Scope key for backlog dispatch (AMUX-4055).
pub const DISPATCH_BACKLOG_KEY: &str = "AMUX_DISPATCH_BACKLOG_WHEN_IDLE";

/// Scope key for the done-WIP cap (owner, 2026-10-04 15:31 ET, harness
/// efficiency). With N > 0, a lane holding N or more cards at `done` is not
/// handed new work; it is handed its OLDEST done card to take to production
/// (read, proof, evidence) instead. On 2026-10-04 160 cards sat at done for a
/// median 31 h while dispatch kept handing out new todos. Unset or 0: off.
pub const DISPATCH_DONE_WIP_KEY: &str = "AMUX_DISPATCH_DONE_WIP_MAX";

/// Resolved done-WIP cap for a lane: process env, then worker > group > global.
pub(crate) fn done_wip_cap_in(home: &std::path::Path, session: &str, process_value: Option<&str>) -> usize {
    let parse = |v: &str| v.trim().parse::<usize>().unwrap_or(0);
    if let Some(v) = process_value.filter(|v| !v.trim().is_empty()) {
        return parse(v);
    }
    if session.is_empty() {
        return 0;
    }
    crate::api::session_verbs::scoped_setting_in(home, session, DISPATCH_DONE_WIP_KEY)
        .as_deref()
        .map(parse)
        .unwrap_or(0)
}

/// The lane's done cards, oldest first: (id, title).
pub(crate) fn lane_done_cards(conn: &Connection, session: &str) -> Vec<(String, String)> {
    conn.prepare(
        "SELECT id, COALESCE(title,'') FROM issues \
         WHERE session=?1 AND status='done' AND COALESCE(archived,0)=0 AND deleted IS NULL \
         ORDER BY COALESCE(entered_state_at, updated) ASC",
    )
    .and_then(|mut st| {
        st.query_map([session], |r| Ok((r.get(0)?, r.get(1)?)))
            .map(|it| it.flatten().collect::<Vec<_>>())
    })
    .unwrap_or_default()
}

/// May this lane pull from `backlog` when it has no `todo` left?
///
/// DEFAULT OFF. The owner, 2026-09-24: "all new workers should have every board
/// toggle disabled by default except decompose onto board." A worker opts in
/// with AMUX_DISPATCH_BACKLOG_WHEN_IDLE=1 at any scope.
///
/// Same resolver shape as the gates above, so the override ladder is one thing:
/// process env wins (the operator switch in `~/.amux/server.env`), then the
/// worker > group > global scope files.
pub(crate) fn dispatch_backlog_when_idle_in(
    home: &std::path::Path,
    session: &str,
    process_value: Option<&str>,
) -> bool {
    fn is_on(v: &str) -> bool {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        )
    }
    if let Some(v) = process_value.filter(|v| !v.trim().is_empty()) {
        return is_on(v);
    }
    if session.is_empty() {
        return false;
    }
    crate::api::session_verbs::scoped_setting_in(home, session, DISPATCH_BACKLOG_KEY)
        .as_deref()
        .map(is_on)
        .unwrap_or(false)
}

/// At most one blocker-recovery review per lane per this many seconds
/// (scoped like AMUX_DISPATCH_BACKLOG_WHEN_IDLE; 0 disables blocker recovery
/// for that scope). Measured 2026-10-06: the per-card MB-55 budget bounds each
/// card, but nothing bounded a lane, so a lane with a pile of parked cards was
/// walked through all of them: gs12-model 471 reviews and gs12-spend 414 in
/// 24 h, about $2,900 of model use across the fleet for board-drive nudges.
pub const BLOCKER_RECOVERY_LANE_INTERVAL_KEY: &str = "AMUX_BLOCKER_RECOVERY_LANE_INTERVAL_S";
const BLOCKER_RECOVERY_LANE_INTERVAL_DEFAULT_S: f64 = 3600.0;

pub(crate) fn blocker_recovery_lane_interval_in(home: &std::path::Path, session: &str, process_value: Option<&str>) -> f64 {
    process_value
        .map(str::to_string)
        .filter(|v| !v.trim().is_empty())
        .or_else(|| crate::api::session_verbs::scoped_setting_in(home, session, BLOCKER_RECOVERY_LANE_INTERVAL_KEY))
        .and_then(|v| v.trim().trim_matches('"').parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(BLOCKER_RECOVERY_LANE_INTERVAL_DEFAULT_S)
}

fn blocker_recovery_lane_interval(session: &str) -> f64 {
    let process_value = crate::environment::process(BLOCKER_RECOVERY_LANE_INTERVAL_KEY);
    blocker_recovery_lane_interval_in(&crate::api::session_verbs::home(), session, process_value.as_deref())
}

/// No card in doing and no card event in the drain activity window: the lane
/// is waiting on drive, so drive should not also wait on a clock.
fn lane_is_idle(conn: &Connection, lane: &str) -> rusqlite::Result<bool> {
    let doing: i64 = conn.query_row(
        "SELECT COUNT(*) FROM issues WHERE session=?1 AND status='doing' AND deleted IS NULL AND COALESCE(archived,0)=0",
        [lane], |r| r.get(0))?;
    let window = std::env::var("AMUX_DRAIN_ACTIVITY_WINDOW_MIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(30);
    Ok(doing == 0 && lane_card_activity(conn, window).get(lane).copied().unwrap_or(0) == 0)
}

/// Seconds until `lane` may get its next blocker-recovery review, or None when
/// it may get one now. `interval <= 0` means disabled (always held).
pub(crate) fn blocker_recovery_lane_hold(conn: &Connection, lane: &str, interval: f64, now: f64) -> rusqlite::Result<Option<f64>> {
    if interval <= 0.0 {
        return Ok(Some(f64::INFINITY));
    }
    let last: Option<f64> = conn
        .query_row(
            "SELECT MAX(ts) FROM session_events WHERE session=?1 AND type='task.blocker_recovery'",
            [lane],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(last.map(|t| t + interval - now).filter(|left| *left > 0.0))
}

pub fn dispatch_backlog_when_idle(session: &str) -> bool {
    let process_value = crate::environment::process(DISPATCH_BACKLOG_KEY);
    dispatch_backlog_when_idle_in(
        &crate::api::session_verbs::home(),
        session,
        process_value.as_deref(),
    )
}

/// Backlog cards of a workable TYPE, before the parked/claimed exclusions.
/// The denominator for the drain note: without it, "0 drainable" cannot be told
/// apart from "no backlog at all".
fn backlog_by_type_count(conn: &Connection, session: &str) -> usize {
    conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM issues i WHERE i.session=?1 AND i.status='backlog' \
               AND i.owner_type='agent' AND i.deleted IS NULL AND COALESCE(i.archived,0)=0 \
               AND COALESCE(i.type,'') NOT IN ('tripwire','watch','epic') \
               AND NOT {}",
            bs::capture_shell_sql()
        ),
        rusqlite::params![session],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .unwrap_or(0)
    .max(0) as usize
}

/// The dispatch-eligible backlog rows, shared with the nudge population.
/// Keep database failures distinct from a measured empty selection.
fn drainable_backlog_rows(
    conn: &Connection,
    session: &str,
    now: f64,
) -> rusqlite::Result<Vec<bs::IssueRow>> {
    // AMUX-4228: a parked capture is an already-delivered prompt, not an
    // external condition that eventually goes stale. Only an explicit claim
    // (or an intentional move to Todo) should dispatch that work again.
    let reclaim_cut = now - reclaim_cooldown_s();
    let candidates = conn
        .prepare(&format!(
            "SELECT i.id FROM issues i WHERE i.session=?1 AND i.status='backlog' \
           AND i.owner_type='agent' AND i.deleted IS NULL AND COALESCE(i.archived,0)=0 \
           AND COALESCE(i.type,'') NOT IN ('tripwire','watch','epic') \
           AND NOT {CAPTURE} \
           AND NOT EXISTS (SELECT 1 FROM issue_tags t WHERE t.issue_id=i.id \
                           AND lower(t.tag) LIKE 'needs:you%') \
           AND NOT EXISTS (SELECT 1 FROM issue_tags t WHERE t.issue_id=i.id \
                           AND lower(t.tag) = 'defer:focused') \
           AND {TRIAGE} \
           AND i.id NOT IN ({CLAIMED}) \
           AND COALESCE(i.blocked_on,'') = '' \
           AND NOT (COALESCE(i.source,'')='capture' AND COALESCE(i.source_ref,'') <> '') \
         ORDER BY COALESCE(i.pinned,0) DESC, COALESCE(i.created,0) ASC, i.id ASC",
            CAPTURE = bs::capture_shell_sql(),
            CLAIMED = claimed_since_sql(2),
            TRIAGE = not_in_triage_sql("i.id")
        ))
        .and_then(|mut st| {
            st.query_map(rusqlite::params![session, reclaim_cut], |r| {
                r.get::<_, String>(0)
            })
            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        })?;

    // A dependency-blocked backlog card is parked just as surely as a fresh
    // external trigger. Counting or promoting it as drainable only moves the
    // blockage sideways into To Do, where it can prevent independent backlog
    // work from ever being considered (the live MR-14/MR-27 topology).
    let mut eligible = Vec::new();
    for id in candidates {
        let row = bs::get_issue(conn, &id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        if !deps_blocking(conn, &row).is_empty() {
            continue;
        }
        match trigger_park(conn, &row, now as i64)? {
            TriggerPark::WaitsOnCard(open) => {
                tracing::debug!(target: "amux::board_drive", card = %row.id, waits_on = %open, measured = true, n_considered = 1,
                    verdict = "backlog_trigger_card_open", "a backlog card's trigger names a card that is not finished; it stays parked");
                continue;
            }
            TriggerPark::Prose => continue,
            TriggerPark::Fired(cards) => {
                tracing::info!(target: "amux::board_drive", card = %row.id, session, fired_by = %cards.join(","), measured = true, n_considered = 1,
                    verdict = "trigger_fired_unparked", "every card a backlog card's trigger names is finished; it is offered again");
            }
            TriggerPark::None => {}
        }
        eligible.push(row);
    }
    // AF-1653: the drain hands out cards in the order the todo pickup would,
    // so a severity tag, a pin or a card others wait on outranks age here too.
    // It took them oldest-first: mixpeek-frustrations closed 13 S1 and 144 S3
    // cards in the week to 12-07 with 63 S1/S2 cards waiting in its backlog.
    if pickup_scoring_enabled() {
        let mut scored: Vec<(i64, bs::IssueRow)> = eligible
            .into_iter()
            .map(|r| (pickup_score(&r, now, count_dependents(conn, &r.id), 0), r))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.created.cmp(&b.1.created)).then(a.1.id.cmp(&b.1.id)));
        if let Some((top, first)) = scored.first() {
            if row_severity(first) > 0 {
                tracing::info!(target: "amux::board_drive", card = %first.id, session, score = top, measured = true,
                    n_considered = scored.len(), verdict = "backlog_drain_severity_first", "the backlog drain offers a severity-tagged card first");
            }
        }
        return Ok(scored.into_iter().map(|(_, r)| r).collect());
    }
    Ok(eligible)
}

/// A TRIGGER THAT NAMES A CARD IS CHECKED, NOT AGED OUT (gs12-mvs, 2026-10-07:
/// GM-37, GM-110, GM-111, GM-138 and GM-150, parked on GE1-24 and GM-109,
/// were drained back into pickup together once their triggers passed
/// SOURCE_REF_STALE_S, while the cards they named were still open). The 24 h
/// expiry exists for conditions the server cannot see; a card id it can.
/// Returns the first card the trigger names that exists, is not this card,
/// is not archived, and is not done, verified or discarded.
/// Whether a backlog card's `source_ref` trigger still parks it.
#[derive(Debug, PartialEq)]
pub(crate) enum TriggerPark {
    /// No trigger, or a prose one past SOURCE_REF_STALE_S.
    None,
    /// The trigger names a card that is not finished.
    WaitsOnCard(String),
    /// The trigger names cards and every one is finished: it fired.
    Fired(Vec<String>),
    /// A prose trigger confirmed within SOURCE_REF_STALE_S.
    Prose,
}

/// A trigger that names cards is judged by those cards, however recently it
/// was confirmed: open parks, all finished releases. Before 2026-10-30 any
/// trigger confirmed in the last 24 h parked its card even after the card it
/// named had finished, and one board audit that rewrote source_ref stamped 71
/// of mxp-gs12's cards at once (MSG-101729). Only prose keeps the 24 h rule;
/// what it waits on is the worker's to judge.
pub(crate) fn trigger_park(conn: &Connection, row: &bs::IssueRow, now: i64) -> rusqlite::Result<TriggerPark> {
    let (named, open) = trigger_cards(conn, &row.id, row.source_ref.as_deref(), row.last_verified_at)?;
    if let Some(open) = open {
        return Ok(TriggerPark::WaitsOnCard(open));
    }
    if !named.is_empty() {
        return Ok(TriggerPark::Fired(named));
    }
    Ok(if fresh_source_ref_trigger(row, now) { TriggerPark::Prose } else { TriggerPark::None })
}

/// The existing cards a trigger names (not the card itself), and the first
/// of them that is not finished.
///
/// A card that was ALREADY finished when the trigger was confirmed (`set_at`,
/// the row's last_verified_at) is context the worker wrote knowingly, not what
/// the trigger waits for, so it is not counted (AF-1090). mxp-gs12-rows'
/// "... MG-2184 is discarded); re-proof once it has had no commit for 24 h"
/// named a card discarded 9 h before the trigger, read as Fired, and returned
/// MGR-3 and seven siblings to every idle nudge. A close time or set time that
/// is unknown keeps the card counted, as before.
fn trigger_cards(conn: &Connection, own: &str, source_ref: Option<&str>, set_at: Option<i64>) -> rusqlite::Result<(Vec<String>, Option<String>)> {
    let Some(text) = source_ref.filter(|t| !t.trim().is_empty()) else { return Ok((Vec::new(), None)) };
    static ID: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\b[A-Z][A-Z0-9]{0,9}-[0-9]+\b").unwrap());
    let mut named = Vec::new();
    let mut open = None;
    for m in ID.find_iter(text) {
        let id = m.as_str();
        if id == own || named.iter().any(|n| n == id) {
            continue;
        }
        // WHEN A FINISHED CARD FINISHED (AF-1122). 6,397 of 28,621 finished
        // cards have no closed_at (2026-10-31, most of them discarded), and an
        // unknown close time counted the card, so MF-4200's trigger "...
        // ported onto the MG-2309 sliced scan ..." read as FIRED by MG-2309,
        // discarded hours earlier, and drained minutes after every re-park.
        // Close time is closed_at, else the change log's move into a finished
        // status. `updated` is only an UPPER bound (any later edit moves it,
        // review F1): touched before the trigger means finished before it.
        let row: Option<(String, i64, Option<i64>, Option<i64>)> = conn
            .query_row("SELECT i.status, COALESCE(i.archived, 0), \
                        COALESCE(i.closed_at, (SELECT CAST(MAX(l.changed_at) AS INTEGER) FROM board_change_log l \
                          WHERE l.table_name = 'issues' AND l.row_id = i.id \
                          AND l.new_status IN ('done','verified','discarded') \
                          AND COALESCE(l.old_status, '') NOT IN ('done','verified','discarded'))), \
                        CAST(i.updated AS INTEGER) \
                        FROM issues i WHERE i.id = ?1 AND i.deleted IS NULL", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()?;
        if let Some((status, archived, closed_at, updated)) = row {
            let finished = matches!(status.as_str(), "done" | "verified" | "discarded");
            let before = |t: Option<i64>| t.zip(set_at).is_some_and(|(t, set)| t <= set);
            if finished && (before(closed_at) || before(updated)) {
                continue;
            }
            named.push(id.to_string());
            if open.is_none() && archived == 0 && !matches!(status.as_str(), "done" | "verified" | "discarded") {
                open = Some(id.to_string());
            }
        }
    }
    Ok((named, open))
}

pub(crate) fn trigger_waits_on_open_card(conn: &Connection, own: &str, source_ref: Option<&str>) -> rusqlite::Result<Option<String>> {
    let Some(text) = source_ref.filter(|t| !t.trim().is_empty()) else { return Ok(None) };
    static ID: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\b[A-Z][A-Z0-9]{0,9}-[0-9]+\b").unwrap());
    for m in ID.find_iter(text) {
        let id = m.as_str();
        if id == own {
            continue;
        }
        let row: Option<(String, i64)> = conn
            .query_row("SELECT status, COALESCE(archived, 0) FROM issues WHERE id = ?1 AND deleted IS NULL", [id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((status, archived)) = row {
            if archived == 0 && !matches!(status.as_str(), "done" | "verified" | "discarded") {
                return Ok(Some(id.to_string()));
            }
        }
    }
    Ok(None)
}

fn drainable_backlog_ids(conn: &Connection, session: &str, now: f64) -> Vec<String> {
    match drainable_backlog_rows(conn, session, now) {
        Ok(rows) => rows.into_iter().map(|row| row.id).collect(),
        Err(error) => {
            tracing::warn!(marker = "backlog_selection_unmeasured", session, measured = false,
                n_considered = 0, why_unmeasured = %error, "backlog selection failed; refusing dispatch");
            Vec::new()
        }
    }
}

fn drainable_backlog_count(conn: &Connection, session: &str, now: f64) -> usize {
    drainable_backlog_ids(conn, session, now).len()
}

/// The oldest backlog card this lane could actually work, or `None`.
///
/// Reuses [`DISPATCHABLE_WHERE`]'s exclusions with `todo` swapped for
/// `backlog`, so a card this would promote is a card pickup would then accept:
/// dormant types, `needs:you`, archived and recently-claimed cards are out by
/// the same rules. Promoting something pickup would refuse would just move a
/// card sideways and leave the lane idle anyway.
///
/// Cards PARKED ON A TRIGGER are excluded. A `source_ref` with a fresh
/// `last_verified_at` is a card whose owner said "not yet, and here is the
/// condition"; draining it would override that, which is the MG-1388 mistake
/// this module already carries a scar from.
///
/// Cards with `blocked_on` SET are excluded too (AF-516). `amux board block
/// <ID> --on <cause>` sets that field and deliberately does NOT change status,
/// "so its lifecycle position survives" — its own help says the card is
/// "Excluded from `amux board ready` until unblocked". It was: `ready` honours
/// the field and this predicate never read it, so a lane that blocked a backlog
/// card correctly still had it claimed and moved to `doing` with `blocked_on`
/// untouched. Reported by backend on BACKE-3548, 2026-09-05.
///
/// Two mechanisms disagreeing about the same field, which is the only kind of
/// bug where both sides look right in isolation.
///
/// SAFE TO EXCLUDE because it is rare BY CONSTRUCTION: `--on` is required and
/// must name a cause, so nothing defaults it. Measured 2026-09-06: 25 of 438
/// backlog cards, 5%. The comparison that matters is against the fields that
/// CANNOT serve this purpose — `source_ref` is on 93% of backlog cards and a
/// future `due` on 65%, because both are auto-populated, so excluding on either
/// would silence ~65% of the drain (AF-514).
///
/// A `defer:focused` TAG is excluded for the same reason (AF-514, decided:
/// option 1, "a tag... excluded by drainable_backlog_ids the way `needs:you`
/// already is"). mixpeek-studio's MS-1331/MS-1314/MS-1275 each auto-drained
/// 3+ times a day and re-parked each time: their real deferral horizon is
/// weeks, but the only existing lever with any teeth (`source_ref` +
/// `last_verified_at` within `SOURCE_REF_STALE_S`, 24h) caps the honest
/// horizon at a day, so they had to re-affirm daily and each affirmation cost
/// a drain-and-re-park cycle. A tag is rare by construction the same way
/// `blocked_on` is: nothing sets it by default, a lane sets it deliberately
/// per card, and setting it costs nothing but is never automatic — unlike
/// `source_ref`/`due`, which amux itself populates on most backlog cards
/// regardless of intent. `PATCH /api/board/<ID>` with `{"tags":[...,
/// "defer:focused"]}` (or without it, to clear) is the whole interface; no
/// new column, no new verb, no CLI shorthand yet.
fn oldest_drainable_backlog(
    conn: &Connection,
    session: &str,
    now: f64,
    continuation_gate: bool,
) -> Option<String> {
    drainable_backlog_ids(conn, session, now)
        .into_iter()
        .find(|id| {
            !continuation_gate
                || bs::get_issue(conn, id).ok().flatten().is_some_and(|row| {
                    bs::continuation_verdict(row.next_action.as_deref().unwrap_or(""))
                        == bs::ContinuationVerdict::Ok
                })
        })
}

/// Promote the next genuinely runnable backlog card when this lane opted into
/// automatic draining. This is deliberately reusable after todo candidates
/// have been inspected: the mere presence of a blocked todo must not hide
/// independent work waiting in backlog.
fn backlog_drain_pickup(
    conn: &Connection,
    session: &str,
    now: f64,
    todo_refusals: usize,
    continuation_gate: bool,
) -> Option<Pickup> {
    if !dispatch_backlog_when_idle(session) {
        return None;
    }
    let card = oldest_drainable_backlog(conn, session, now, continuation_gate)?;
    // Build the worker prompt from the selected row now, but re-check the
    // status under the claim transaction before anything is dispatched.
    let row = bs::get_issue(conn, &card).ok().flatten()?;
    Some(Pickup::DrainBacklog {
        card,
        prompt: pickup_prompt(conn, session, &row),
        backlog_left: drainable_backlog_count(conn, session, now),
        todo_refusals,
    })
}

/// The dependency promotion that must NOT wait for a free WIP slot (AMUX-4040).
///
/// PROMOTING A DEPENDENCY IS NOT DISPATCHING WORK. It moves a self-owned
/// `backlog` blocker to `todo` and claims nothing, so it consumes no WIP slot
/// and changes no dispatch decision — it only makes the lane's queue tell the
/// truth about what is workable.
///
/// It used to live only INSIDE the candidate loop, which runs after the WIP
/// guard returns. So a lane at its cap could never prepare its own queue: the
/// moment the cap freed, its todo cards were still blocked, pickup found
/// nothing, and the lane went idle holding a full backlog.
///
/// The owner, 2026-09-02, rtsp-connection: "it has tons of todo and backlog it
/// should've kept going". 13 todo cards, every one blocked, `ready: []`,
/// `blocked_by_deps: 12`. The whole queue hung off ONE edge — RC-67 depends on
/// RC-66, which sits in `backlog` and is owned by that same lane, which is
/// exactly the self-resolvable case this promotion exists for. RC-80 held the
/// single WIP slot, so the promotion never ran, and 12 cards chained behind
/// RC-67 stayed unreachable.
///
/// The shape is AMUX-2128's, one guard further out: a refusal that RETURNS
/// stalls the whole lane. That fix moved the per-card refusals inside the loop;
/// this one moves the queue repair ahead of the guard that skips the loop.
fn promote_blocked_self_owned_deps(conn: &Connection, session: &str, now: f64) -> Option<Pickup> {
    let fresh_cut = pickup_fresh_cut(now);
    let reclaim_cut = now - reclaim_cooldown_s();
    let ids: Vec<String> = conn
        .prepare(&format!(
            "SELECT i.id FROM issues i WHERE {dw} ORDER BY COALESCE(i.pinned,0) DESC, COALESCE(i.created,0) ASC",
            dw = dispatchable_where()
        ))
        .and_then(|mut st| {
            st.query_map(rusqlite::params![session, fresh_cut, reclaim_cut], |r| {
                r.get::<_, String>(0)
            })
            .map(|rows| rows.filter_map(Result::ok).collect())
        })
        .unwrap_or_default();
    for id in &ids {
        let Ok(Some(row)) = bs::get_issue(conn, id) else {
            continue;
        };
        let blocking = deps_blocking(conn, &row);
        if blocking.is_empty() {
            continue;
        }
        // The SAME condition the in-loop path uses: every blocker is this
        // lane's own backlog card. Anything else is somebody else's to move and
        // must stay a nudge, not a silent promotion.
        let self_owned = self_owned_backlog_blockers(conn, &blocking, session);
        if !self_owned.is_empty() && self_owned.len() == blocking.len() {
            return Some(Pickup::PromoteDeps {
                blocked_card: id.clone(),
                promoted: self_owned,
            });
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Drive to verified — re-activate a card parked on a dependency once it clears
// ---------------------------------------------------------------------------

/// Types that never auto-promote out of `backlog`: containers and dormant
/// triggers. Deliberately the SAME set [`DISPATCHABLE_WHERE`] excludes — a card
/// that could not be dispatched even sitting in `todo` must not be re-activated
/// INTO `todo`. (An epic is a container whose children carry the work; a
/// tripwire/watch fires on a condition, not on a dependency clearing.)
fn is_dormant_type(t: &str) -> bool {
    matches!(t, "tripwire" | "watch" | "epic")
}

/// A dependency-backed backlog task becomes runnable only when every named
/// dependency has proven completion. An empty set is not a dependency wakeup.
fn promotable_deps(conn: &Connection, row: &bs::IssueRow) -> Option<Vec<String>> {
    (!row.depends_on.is_empty() && deps_blocking(conn, row).is_empty())
        .then(|| row.depends_on.clone())
}

/// Is this card parked on a live `source_ref` trigger? A non-empty `source_ref`
/// is an explicit, owner-set wake condition ("re-check when a namespace holds
/// both an archive- and a competitor-shaped collection") that the OWNING session
/// re-evaluates by hand, NOT "deps terminal". The drive-to-verified promotion
/// pass must leave such a card parked even when its `depends_on` are all terminal.
///
/// This predicate TRIMS: a whitespace-only `source_ref` ("   ") counts as NO live
/// trigger, because whitespace is not a real wake condition. That is DELIBERATELY
/// different from the drain and rot DELETE guards, which test the raw
/// `COALESCE(source_ref,'')=''` (no trim) and so treat "   " as a trigger and skip
/// it. The divergence is principled, not an oversight (AF-56, amux-frustrations'
/// review of af1f301): promotion is NON-destructive, so it errs liberal and
/// promotes an ambiguous card; drain and rot are DESTRUCTIVE, so they err
/// conservative and let an ambiguous `source_ref` shield a card from deletion.
/// Each is conservative in the direction that avoids the costly mistake for its
/// own operation, so do NOT "unify" them by copying one predicate into the
/// other's site. (The T-blank test asserts this promotion-trim behaviour.)
///
/// Without this, a card carrying a satisfied dependency AND a live trigger is
/// dragged out of `backlog` every tick: the promotion sees terminal deps and
/// fires, fighting the owner's park. MG-1388 was re-activated five times in two
/// hours against mixpeek-general's explicit re-parks (2026-08-15); that is ethos
/// rule 8, the harness deciding what was the owning session's to decide.
/// RR-0052 Invariant 5, the half the driver never did: a card in status
/// `blocked` whose every `depends_on` has resolved was never moved again,
/// because `promote_ready_backlog` scans `backlog` only. Selection mirrors that
/// arm: agent-owned, live, non-archived, a NON-EMPTY `depends_on` that
/// `deps_blocking` (the dispatch predicate) finds fully resolved, and nothing
/// else holding the card: no free-text `blocked_on` watch, no live `source_ref`
/// trigger. A blocked card with no dependency at all is left alone; its block is
/// prose only its owner can clear, and the drain view reports it `unblockable`.
pub(crate) fn blocked_dep_unblocks(conn: &Connection) -> Vec<(String, Vec<String>)> {
    let rows = match bs::list_issues(
        conn,
        &["blocked".to_string()],
        &[],
        bs::ArchivedFilter::ActiveOnly,
    ) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(
                target: "amux::board_drive", %error, measured = false, n_considered = 0,
                verdict = "blocked_unblock_scan_unmeasured",
                "board_drive: could not scan blocked cards for resolved dependencies"
            );
            return vec![];
        }
    };
    rows.into_iter()
        .filter(|r| blocked_card_is_releasable(conn, r))
        .map(|r| (r.id.clone(), r.depends_on.clone()))
        .collect()
}

fn blocked_card_is_releasable(conn: &Connection, row: &bs::IssueRow) -> bool {
    row.status == "blocked"
        && row.owner_type == "agent"
        && row.archived == 0
        && !row.depends_on.is_empty()
        && row
            .blocked_on
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        && !parked_on_live_trigger(row, crate::runtime_jobs::registry::unix_now() as i64)
        && deps_blocking(conn, row).is_empty()
}

/// Move every releasable `blocked` card to `todo`, re-checking the same
/// predicate under the writer. Returns how many moved.
pub(crate) async fn unblock_resolved_blocked(state: &AppState) -> usize {
    let candidates = match state.store.read_async(|conn| Ok(blocked_dep_unblocks(conn))).await {
        Ok(candidates) => candidates,
        Err(_) => return 0,
    };
    let mut moved = 0usize;
    for (card, deps) in candidates {
        let card_w = card.clone();
        let reply = state
            .store
            .write_async(move |conn| {
                let Some(row) = bs::get_issue(conn, &card_w)? else {
                    return Ok(crate::db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    });
                };
                if !blocked_card_is_releasable(conn, &row) {
                    return Ok(crate::db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    });
                }
                let opts = crate::db::advance::AdvanceOpts {
                    expected_from: Some("blocked".into()),
                    skip_continuation: true,
                    skip_todo_wip: true,
                    log_line: Some(
                        "Auto-unblocked: every depends_on resolved (RR-0052 drain)".into(),
                    ),
                    ..Default::default()
                };
                match crate::db::advance::advance(conn, &card_w, "todo", "board_drive", &opts)? {
                    Ok(outcome) => Ok(crate::db::WriteOutcome {
                        applied: true,
                        events: outcome.events,
                    }),
                    Err(refusal) => {
                        tracing::warn!(
                            target: "amux::board_drive", card = %card_w, ?refusal,
                            measured = true, n_considered = 1, verdict = "blocked_unblock_refused",
                            "board_drive: a resolved blocked card could not move to todo"
                        );
                        Ok(crate::db::WriteOutcome {
                            applied: false,
                            events: vec![],
                        })
                    }
                }
            })
            .await;
        if matches!(reply, Ok(r) if r.applied) {
            moved += 1;
            tracing::info!(
                target: "amux::board_drive", card = %card, deps = %deps.join(","),
                measured = true, n_considered = 1, verdict = "blocked_unblocked",
                "board_drive: blocked -> todo, every depends_on resolved (RR-0052)"
            );
        }
    }
    moved
}

/// A trigger holds a deps-cleared card only while the owner has verified it
/// within `SOURCE_REF_STALE_S`. Until 2026-09-20 this tested only that
/// `source_ref` was non-empty, so a ref nobody had looked at in weeks outranked
/// "every dependency is done" forever. Measured on the live board that day: of
/// the 13 backlog cards the store's own resolution rule called releasable, 10
/// carried a source_ref, every one unverified for over 24h, and the promotion
/// arm released none of them; fleet-wide 771 of the 837 backlog cards with a
/// source_ref were stale, so the arm reached almost nothing (MB-53).
///
/// The MG-1388 protection survives: a deliberate re-park bumps
/// `last_verified_at`, which makes the trigger fresh again and holds the card.
fn parked_on_live_trigger(row: &bs::IssueRow, now: i64) -> bool {
    fresh_source_ref_trigger(row, now)
}

/// Age in seconds of a source_ref the owner has NOT verified within
/// `SOURCE_REF_STALE_S`, for the promotion log line. `None` when there is no
/// trigger or it is fresh. A never-verified ref reports its age as `i64::MAX`.
fn stale_trigger_age(row: &bs::IssueRow, now: i64) -> Option<i64> {
    let has_ref = row
        .source_ref
        .as_deref()
        .is_some_and(|v| !v.trim().is_empty());
    if !has_ref || fresh_source_ref_trigger(row, now) {
        return None;
    }
    Some(row.last_verified_at.map_or(i64::MAX, |at| now - at))
}

/// Fleet-wide scan for the drive-to-verified pass: every agent-owned, live,
/// non-archived, non-dormant `backlog` card that has a NON-EMPTY `depends_on`
/// with EVERY dependency terminal AND no live `source_ref` trigger. Returns
/// `(promotions, held_on_trigger)`: each promotion is `(card_id,
/// cleared_dep_ids)`, and `held_on_trigger` counts cards that WOULD have
/// promoted on their deps but were left parked because the owner set a trigger.
/// The count is surfaced in [`DriveReport`] so the hold is visible without
/// reading a card's log (ethos rule 4: a card sitting in `backlog` despite
/// terminal deps must be explainable from the report).
///
/// Uses [`bs::list_issues`] filtered to `backlog` — the same tested read path
/// the board list endpoint uses — rather than a bespoke query, so `depends_on`
/// parsing cannot drift from the canonical decode. Runs once per tick; the
/// cost profile matches a single dashboard board refresh, of which there are
/// already many per minute.
/// Which rule licensed a `backlog` -> `todo` promotion. Both arms share one
/// write path (`promote_ready_backlog` / `promote_due_backlog` differ only in
/// their scan), so the re-check under the write lock and the card's log line
/// cannot drift apart from the rule that selected the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromoteArm {
    /// Every `depends_on` reached a terminal status.
    DepsCleared,
    /// The card's own revisit date arrived.
    RevisitDue,
}

impl PromoteArm {
    fn log_line(self) -> &'static str {
        match self {
            Self::DepsCleared => {
                "Re-activated: all depends_on dependencies reached a terminal status"
            }
            Self::RevisitDue => "Re-activated: the revisit date on this card arrived",
        }
    }
}

/// Re-check under the write lock that this card is STILL promotable by `arm`.
/// It could have been moved, archived, deleted, retyped or re-parked between
/// the read scan and here; `WHERE status='backlog'` on the UPDATE makes the
/// swap atomic against a concurrent move, and this makes it correct.
///
/// The two arms share every clause except the one that licensed them, which is
/// the point of routing both through one function: a new common rule (a type
/// exclusion, an ownership rule) lands on both arms or neither.
fn still_promotable(conn: &Connection, row: &bs::IssueRow, arm: PromoteArm) -> bool {
    if row.status != "backlog"
        || in_triage(row)
        || row.owner_type != "agent"
        || row.archived != 0
        || is_dormant_type(&row.item_type)
        || row
            .blocked_on
            .as_deref()
            .is_some_and(|reason| !reason.trim().is_empty())
    {
        return false;
    }
    match arm {
        PromoteArm::DepsCleared => {
            !parked_on_live_trigger(row, crate::runtime_jobs::registry::unix_now() as i64)
                && promotable_deps(conn, row).is_some()
        }
        // A REVISIT DATE OUTRANKS A `source_ref` TRIGGER, deliberately.
        //
        // The deps arm lets any non-empty `source_ref` hold a card, and that
        // escape hatch was measured covering essentially the whole fleet's
        // backlog: 509 of 514 cards carried one, 450 of them stale (see
        // `SOURCE_REF_STALE_S`). Honouring it here would mean the revisit date
        // reaches 1% of the cards it exists to drain, which is ethos rule 1's
        // failure exactly — a capability that exists without reaching anything.
        //
        // A due date is also a STRICTLY more specific statement than a trigger:
        // "look at this again on the 12th" names a date, "wake me when X" names
        // a condition nothing re-verifies. So the date wins, and the card
        // arrives in `todo` where its owner can re-park it with a new date.
        //
        // Unmet dependencies still hold it. A date cannot make a blocker
        // finish, and promoting a card whose blocker is open would put
        // unworkable work in front of a lane — the thing this whole module
        // exists to stop.
        PromoteArm::RevisitDue => {
            revisit_due_now(row)
                && (row.depends_on.is_empty() || promotable_deps(conn, row).is_some())
        }
    }
}

/// Has this card's own revisit date arrived, in local time?
fn revisit_due_now(row: &bs::IssueRow) -> bool {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    bs::revisit_arrived(row.due.as_deref(), &today)
}

/// How deep a lane's `todo` column may be filled by the revisit drain.
///
/// The drain exists to stop a lane idling on hundreds of parked cards; it must
/// not create the other half of the same complaint by emptying 219 backlog
/// cards into `todo`. So it fills to a ceiling and stops, and next tick it
/// fills whatever the lane worked off. The backlog then drains at exactly the
/// rate the lane completes work, which is the only rate that is ever right.
///
/// `AMUX_BACKLOG_DRAIN_TODO_CEIL` moves it; `0` disables the drain entirely.
fn drain_todo_ceiling() -> i64 {
    std::env::var("AMUX_BACKLOG_DRAIN_TODO_CEIL")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(5)
        .max(0)
}

/// Pure: given due-dated candidates (already ordered most-overdue first) and
/// each lane's current `todo` depth, which may promote this tick?
///
/// Split out as a pure function because the rate limit is the part that can be
/// wrong in a way no integration test would notice: an off-by-one that lets
/// every candidate through still promotes cards, still logs, still looks
/// healthy, and floods the column it was written to protect.
fn due_drain_plan(
    candidates: &[(String, String)],
    todo_depth: &std::collections::BTreeMap<String, i64>,
    ceiling: i64,
) -> Vec<String> {
    if ceiling <= 0 {
        return Vec::new();
    }
    let mut room: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    let mut out = Vec::new();
    for (card, lane) in candidates {
        let left = room
            .entry(lane.clone())
            .or_insert_with(|| ceiling - todo_depth.get(lane).copied().unwrap_or(0));
        if *left > 0 {
            *left -= 1;
            out.push(card.clone());
        }
    }
    out
}

/// Scan for backlog cards whose revisit date has arrived, most overdue first,
/// and apply the per-lane ceiling. Returns `(to_promote, due_total)` — the
/// second number is every card whose date has arrived, promoted or not, so the
/// report can say "12 due, 3 promoted, the rest are waiting on a full column"
/// rather than leaving a held card indistinguishable from no card (rule 4).
fn backlog_due_promotions(conn: &Connection) -> (Vec<String>, usize) {
    let rows = bs::list_issues(
        conn,
        &["backlog".to_string()],
        &[],
        bs::ArchivedFilter::ActiveOnly,
    )
    .unwrap_or_default();
    let mut cands: Vec<(String, String, String)> = Vec::new();
    for r in rows {
        if r.owner_type != "agent" || is_dormant_type(&r.item_type) {
            continue;
        }
        if r.blocked_on
            .as_deref()
            .is_some_and(|reason| !reason.trim().is_empty())
        {
            continue;
        }
        if !revisit_due_now(&r) {
            continue;
        }
        if !r.depends_on.is_empty() && promotable_deps(conn, &r).is_none() {
            continue;
        }
        let lane = r.session.clone().unwrap_or_default();
        if lane.is_empty() {
            // An unowned card has no lane to drain into and no todo depth to
            // measure. Skipping it is not a silent drop: it stays `backlog`
            // with its date visibly past, which is what an unowned overdue
            // card is.
            continue;
        }
        cands.push((r.id.clone(), lane, r.due.clone().unwrap_or_default()));
    }
    // Most overdue first, then by id so the order is total and a tie cannot
    // make two ticks disagree about which card got the last slot.
    cands.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    let due_total = cands.len();
    let mut todo_depth: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT COALESCE(session,''), COUNT(*) FROM issues \
         WHERE status='todo' AND deleted IS NULL AND COALESCE(archived,0)=0 \
         GROUP BY COALESCE(session,'')",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        {
            for kv in rows.flatten() {
                todo_depth.insert(kv.0, kv.1);
            }
        }
    }
    let pairs: Vec<(String, String)> = cands.into_iter().map(|(id, lane, _)| (id, lane)).collect();
    (
        due_drain_plan(&pairs, &todo_depth, drain_todo_ceiling()),
        due_total,
    )
}

fn backlog_dep_promotions(conn: &Connection, now: i64) -> (Vec<(String, Vec<String>)>, usize) {
    let rows = bs::list_issues(
        conn,
        &["backlog".to_string()],
        &[],
        bs::ArchivedFilter::ActiveOnly,
    )
    .unwrap_or_default();
    let mut promotions = Vec::new();
    let mut held_on_trigger = 0usize;
    for r in rows {
        if r.owner_type != "agent" || is_dormant_type(&r.item_type) {
            continue;
        }
        if r.blocked_on
            .as_deref()
            .is_some_and(|reason| !reason.trim().is_empty())
        {
            continue;
        }
        // Deps must be present and all terminal to be a candidate at all
        // (`promotable_deps` returns None for an empty or non-terminal set).
        let Some(deps) = promotable_deps(conn, &r) else {
            continue;
        };
        // The owner's own FRESH trigger OVERRIDES terminal deps — hold the card,
        // and count the hold so the promotion pass leaving it parked is visible.
        if parked_on_live_trigger(&r, now) {
            held_on_trigger += 1;
            continue;
        }
        // A stale trigger no longer holds the card. Say so, with the age, so a
        // promotion past a ref the owner meant to keep is self-announcing.
        if let Some(age) = stale_trigger_age(&r, now) {
            let age_h = if age == i64::MAX { -1 } else { age / 3600 };
            tracing::info!(
                target: "amux::board_drive", card = %r.id, trigger_age_h = age_h,
                measured = true, n_considered = 1, verdict = "trigger_stale_promoted",
                "board_drive: source_ref unverified past {}h no longer holds a deps-cleared backlog card (MB-53)",
                SOURCE_REF_STALE_S / 3600
            );
        }
        promotions.push((r.id.clone(), deps));
    }
    (promotions, held_on_trigger)
}

/// Drive-to-verified: re-activate every card parked in `backlog` on a
/// `depends_on` dependency the moment ALL of its dependencies reach a terminal
/// status. Without this, a command decomposed into "do B after A" stalls at
/// `parked` forever — board-drive dispatches only `todo`, so a backlog card
/// never re-enters the loop when its blocker completes (the "board doesn't
/// drive to completion" case named at the top of the idle-drain cooldown).
///
/// Returns the number promoted. Each promotion emits the SAME board-mutation
/// event a status change from the board API emits (`StatusChanged`, with the
/// post-mutation snapshot) so SSE clients refetch and the card becomes
/// dispatchable, and writes a greppable INFO line naming the card and the deps
/// that cleared it (two-fixes: the next promotion — or a wrongful one — is
/// self-announcing).
pub(crate) async fn promote_ready_backlog(state: &AppState) -> (usize, usize) {
    let now = crate::runtime_jobs::registry::unix_now() as i64;
    let (candidates, held_on_trigger) = match state.store.read_async(move |conn| Ok(backlog_dep_promotions(conn, now))).await {
        Ok(candidates) => candidates,
        Err(_) => return (0, 0),
    };
    let mut promoted = 0;
    for (card, deps) in candidates {
        if promote_card(state, &card, PromoteArm::DepsCleared).await {
            promoted += 1;
            let cleared = deps.join(",");
            tracing::info!(
                target: "amux::board_drive", %card, deps = %cleared,
                "board_drive: re-activated {card} — all depends_on terminal ({cleared})"
            );
        }
    }
    (promoted, held_on_trigger)
}

/// Completion uses the same output requirement as a dependent task. Failed or
/// discarded children never manufacture success for a still-required outcome.
fn child_terminal_for_epic(conn: &Connection, id: &str) -> bool {
    bs::dependency_resolved(conn, id).unwrap_or(false)
}

fn epic_completion_candidates(conn: &Connection) -> Vec<(String, Vec<(String, String)>)> {
    epic_completion_candidates_at(conn, &crate::config::amux_home())
}

fn epic_completion_candidates_at(
    conn: &Connection,
    home: &std::path::Path,
) -> Vec<(String, Vec<(String, String)>)> {
    let epic_ids = conn
        .prepare(
            "SELECT id FROM issues WHERE type='epic' AND deleted IS NULL \
             AND COALESCE(archived,0)=0 AND status NOT IN ('done','verified','discarded','quarantined') \
             ORDER BY created,id",
        )
        .and_then(|mut stmt| {
            stmt.query_map([], |r| r.get::<_, String>(0))
                .map(|rows| rows.flatten().collect::<Vec<_>>())
        })
        .unwrap_or_default();
    epic_ids
        .into_iter()
        .filter_map(|epic| {
            let mut children = conn
                .prepare(
                    "SELECT id,status FROM issues WHERE epic=?1 AND deleted IS NULL \
                     AND COALESCE(archived,0)=0 ORDER BY created,id",
                )
                .and_then(|mut stmt| {
                    stmt.query_map(rusqlite::params![epic], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map(|rows| rows.flatten().collect::<Vec<_>>())
                })
                .unwrap_or_default();
            let mut root = bs::get_issue(conn, &epic).ok().flatten()?;
            // An archived required outcome is retired the same way an archived
            // `epic` child is (the query above already skips those): it can
            // never finish, so it does not hold the root open (AF-1686).
            let retired: Vec<String> = root
                .depends_on
                .iter()
                .filter(|id| bs::get_issue(conn, id).ok().flatten().is_some_and(|c| c.archived != 0))
                .cloned()
                .collect();
            if !retired.is_empty() {
                tracing::debug!(epic = %root.id, retired = %retired.join(","), measured = true,
                    n_considered = root.depends_on.len(), verdict = "archived_outcome_released",
                    "epic completion skips archived required outcomes");
                root.depends_on.retain(|id| !retired.contains(id));
            }
            for id in &root.depends_on {
                if !children.iter().any(|(child,_)|child==id) {
                    let status=bs::get_issue(conn,id).ok().flatten().map(|c|c.status).unwrap_or_else(||"missing".into());
                    children.push((id.clone(),status));
                }
            }
            if children.is_empty() || !children.iter().all(|(id, _)| child_terminal_for_epic(conn, id))
                || !deps_blocking(conn, &root).is_empty() { return None; }

            // Progress and completion cover the same owned boards. Follow-up
            // work need not be manually linked to the original assignment.
            // Ordinary parent workers may own unrelated work; only dedicated
            // coordinators contribute their entire board to this orchestration.
            let read_role = |name: &str| {
                let path = home.join("sessions").join(format!("{name}.env"));
                crate::config::parse_env_file(&if path.exists() { path } else { path.with_extension("env.reaped") })
            };
            let mut owners = std::collections::BTreeSet::new();
            if let Some(owner) = root.session.as_deref() {
                if read_role(owner).get("CC_ORCHESTRATOR").is_some_and(|v| v == "1") {
                    owners.insert(owner.to_string());
                }
                let mut stmt = conn.prepare("SELECT DISTINCT session FROM issues WHERE epic=?1 AND deleted IS NULL AND COALESCE(archived,0)=0 AND session IS NOT NULL").ok()?;
                let assigned = stmt.query_map([&epic], |r| r.get::<_,String>(0)).ok()?.collect::<rusqlite::Result<Vec<_>>>().ok()?;
                for name in assigned {
                    let env = read_role(&name);
                    if env.get("CC_EPHEMERAL").is_some_and(|v| v == "1") && env.get("CC_PARENT").is_some_and(|v| v == owner) {
                        owners.insert(name);
                    }
                }
            }
            for owner in owners {
                let mut stmt = conn.prepare("SELECT id,status,COALESCE(type,'code') FROM issues WHERE session=?1 AND deleted IS NULL AND COALESCE(archived,0)=0 AND COALESCE(type,'code')!='epic' ORDER BY created,id").ok()?;
                let work = stmt.query_map([&owner], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).ok()?.collect::<rusqlite::Result<Vec<_>>>().ok()?;
                for (id, status, kind) in work {
                    if !bs::execution_is_terminal(&status, &kind) { return None; }
                    if !children.iter().any(|(child,_)| child == &id) { children.push((id,status)); }
                }
            }
            Some((epic, children))
        })
        .collect()
}

/// Close every prompt-root epic whose children are all terminal. The parent is
/// the id stored on the original message, so completing it is what makes the
/// message's task chip report the state of the whole command rather than the
/// state of whichever leaf happened to be created first.
pub(crate) async fn complete_finished_epics(state: &AppState) -> usize {
    let candidates = match state.store.read_async(|conn| Ok(epic_completion_candidates(conn))).await {
        Ok(candidates) => candidates,
        Err(_) => return 0,
    };
    let mut completed = 0;
    for (epic, observed_children) in candidates {
        let epic_w = epic.clone();
        let reply = state
            .store
            .write_async(move |conn| {
                let current = epic_completion_candidates(conn)
                    .into_iter()
                    .find(|(id, _)| id == &epic_w);
                let Some((_, children)) = current else {
                    return Ok(crate::db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    });
                };
                let Some(mut parent) = bs::get_issue(conn, &epic_w)? else {
                    return Ok(crate::db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    });
                };
                let summary = children
                    .iter()
                    .map(|(id, status)| format!("{id}={status}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let now = chrono::Utc::now().timestamp();
                let stamp = chrono::Local::now().format("%H:%M").to_string();
                parent.evidence = Some(format!("all epic children terminal: {summary}"));
                parent.last_result = Some(format!("Completed child plan: {summary}"));
                parent.next_action = None;
                parent.updated = now;
                parent.rev += 1;
                parent.version += 1;
                parent.log = Some(bs::append_log(
                    parent.log.as_deref(),
                    &stamp,
                    &format!("all child tasks terminal ({summary}); completing epic"),
                ));
                bs::save_patched(conn, &mut parent)?;
                let mut events = vec![PendingEvent {
                    entity_type: EntityType::Task,
                    entity_id: parent.id.clone(),
                    mutation: MutationKind::Updated,
                    payload: Some(parent.snapshot()),
                }];
                let opts = crate::db::advance::AdvanceOpts {
                    expected_from: Some(parent.status.clone()),
                    gate_ack: true,
                    skip_continuation: true,
                    log_line: Some("status: epic -> done (all children terminal)".into()),
                    ..Default::default()
                };
                match crate::db::advance::advance(conn, &parent.id, "done", "board_drive", &opts)? {
                    Ok(out) => {
                        events.extend(out.events);
                        Ok(crate::db::WriteOutcome {
                            applied: true,
                            events,
                        })
                    }
                    Err(_) => Ok(crate::db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    }),
                }
            })
            .await;
        if matches!(reply, Ok(r) if r.applied) {
            completed += 1;
            let children = observed_children
                .iter()
                .map(|(id, status)| format!("{id}={status}"))
                .collect::<Vec<_>>()
                .join(",");
            tracing::info!(
                target: "amux::board_drive",
                %epic,
                %children,
                "board_drive: completed epic — required outcomes and owned execution tasks are terminal"
            );
        }
    }
    completed
}

#[cfg(test)]
mod epic_completion_unit_tests {
    use super::*;

    #[test]
    fn orchestration_waits_for_unlinked_coordinator_and_child_work() {
        let home = tempfile::tempdir().unwrap();
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("coordinator.env"), "CC_ORCHESTRATOR=1\n").unwrap();
        std::fs::write(
            sessions.join("child.env.reaped"),
            "CC_EPHEMERAL=1\nCC_PARENT=coordinator\n",
        )
        .unwrap();
        let conn = crate::db::migrate::test_memdb();
        conn.execute_batch(
            "INSERT INTO issues(id,title,status,type,session,epic,created,updated) VALUES
            ('E','Outcome','doing','epic','coordinator',NULL,1,1),
            ('A','Assignment','verified','code','child','E',1,1),
            ('B','Child follow-up','backlog','code','child',NULL,1,1),
            ('C','Combined verification','todo','research','coordinator',NULL,1,1),
            ('D','Unrelated work','doing','code','unrelated',NULL,1,1);",
        )
        .unwrap();
        assert!(epic_completion_candidates_at(&conn, home.path()).is_empty());
        conn.execute("UPDATE issues SET status='verified' WHERE id='B'", [])
            .unwrap();
        assert!(
            epic_completion_candidates_at(&conn, home.path()).is_empty(),
            "coordinator still owns work"
        );
        conn.execute("UPDATE issues SET status='done' WHERE id='C'", [])
            .unwrap();
        let candidates = epic_completion_candidates_at(&conn, home.path());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].1.len(), 3);
        // An existing parent with its own independent backlog is not a dedicated
        // coordinator. Its unrelated work does not become a new execution gate.
        std::fs::write(sessions.join("coordinator.env"), "CC_PROVIDER=claude\n").unwrap();
        conn.execute("UPDATE issues SET status='todo' WHERE id='C'", [])
            .unwrap();
        assert_eq!(epic_completion_candidates_at(&conn, home.path()).len(), 1);
    }

    /// AF-1686: a required outcome archived as obsolete does not hold the
    /// root open, the way an archived `epic` child already does not.
    #[test]
    fn an_archived_required_outcome_does_not_hold_epic_completion() {
        let home = tempfile::tempdir().unwrap();
        let conn = crate::db::migrate::test_memdb();
        conn.execute_batch(
            "INSERT INTO issues(id,title,status,type,epic,depends_on,created,updated,owner_type) VALUES
            ('E','brief','doing','epic',NULL,'[\"A\",\"X\"]',1,1,'agent'),
            ('A','named task','verified','code','E','[]',1,1,'agent'),
            ('X','invented task','backlog','code',NULL,'[]',1,1,'agent');",
        )
        .unwrap();
        assert!(epic_completion_candidates_at(&conn, home.path()).is_empty());
        conn.execute("UPDATE issues SET archived=1 WHERE id='X'", []).unwrap();
        let candidates = epic_completion_candidates_at(&conn, home.path());
        assert_eq!(candidates.len(), 1, "{candidates:?}");
        assert_eq!(candidates[0].1, vec![("A".to_string(), "verified".to_string())]);
    }

    #[test]
    fn epic_completes_only_after_every_child_is_terminal() {
        let conn = crate::db::migrate::test_memdb();
        conn.execute_batch(
            "INSERT INTO issues (id,title,status,type,created,updated,owner_type) \
             VALUES ('E-1','root','doing','epic',1,1,'agent');
             INSERT INTO issues (id,title,status,type,epic,created,updated,owner_type) \
             VALUES ('C-1','one','done','code','E-1',2,2,'agent');
             INSERT INTO issues (id,title,status,type,epic,created,updated,owner_type) \
             VALUES ('C-2','two','todo','code','E-1',3,3,'agent');
             INSERT INTO issues (id,title,status,type,created,updated,owner_type) \
             VALUES ('E-EMPTY','empty','doing','epic',4,4,'agent');",
        )
        .unwrap();
        assert!(epic_completion_candidates(&conn).is_empty());
        conn.execute("UPDATE issues SET status='verified' WHERE id='C-2'", [])
            .unwrap();
        assert!(
            epic_completion_candidates(&conn).is_empty(),
            "code done is not verified output"
        );
        conn.execute("UPDATE issues SET status='verified' WHERE id='C-1'", [])
            .unwrap();
        let got = epic_completion_candidates(&conn);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "E-1");
        assert_eq!(got[0].1.len(), 2);
    }
}

// ── Ephemeral worker reaper ──────────────────────────────────────────────
//
// A fully Verified board retires only after its clean current head is on remote
// main. Keep history and an Expired worker record; dispose the proven worktree.

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct EphemeralReaperReport {
    pub measured: bool,
    pub n_considered: usize,
    pub reaped_done: usize,
    pub errors: usize,
}

/// The env key Intent sets on a worker it creates for one request.
pub(crate) const RETIRE_WHEN_DONE_KEY: &str = "AMUX_RETIRE_WHEN_DONE";
/// Hours a finished Intent worker sits idle before it is archived; scoped
/// (worker > group > global). Unset or 0 keeps them: retirement is opt-in
/// (owner, 2026-12-24: "if ur auto expiring or pausing workers on ur own
/// don't. this should not be enabled by default it should be opt in").
pub(crate) const RETIRE_IDLE_HOURS_KEY: &str = "AMUX_RETIRE_IDLE_HOURS";
const RETIRE_IDLE_HOURS_DEFAULT: f64 = 0.0;

/// INTENT'S WORKERS RETIRE WHEN THEIR WORK IS DONE (owner, 2026-12-16:
/// "Intent ... spins up bespoke workers and then the workers stay alive,
/// creating bloat ... spin down or get archived when the intent/goal is met").
/// A worker created with AMUX_RETIRE_WHEN_DONE=1 is archived (reversible:
/// Restore) once nothing is left for it: no open card (todo, doing, needsyou,
/// review), no enabled schedule, not in a turn, and no message to or from it
/// for AMUX_RETIRE_IDLE_HOURS (unset or 0, the default: never; opt-in since 2026-12-24). Archiving keeps its log, cards and
/// files. Each decision logs intent_worker_retired / intent_worker_kept.
/// A retirement this soon after a wake or start means idle was measured wrong.
const RETIRE_AFTER_WAKE_WARN_S: f64 = 600.0;

/// When an Intent worker last showed life, in epoch seconds. Idle runs from
/// the newest of the three.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct SignsOfLife {
    /// Last message to or from it.
    message: Option<f64>,
    /// Last wake, resume or start. The wake is recorded before the start, so it
    /// counts when the start is refused (host out of memory).
    wake: Option<f64>,
    /// Last turn report. A stop restamps it, so it is at least "last alive".
    turn: Option<f64>,
}

impl SignsOfLife {
    fn idle_hours(&self, now: f64) -> f64 {
        [self.message, self.wake, self.turn]
            .into_iter()
            .flatten()
            .reduce(f64::max)
            .map_or(f64::INFINITY, |t| (now - t) / 3600.0)
    }
    fn just_woken(&self, now: f64) -> bool {
        self.wake.is_some_and(|t| now - t < RETIRE_AFTER_WAKE_WARN_S)
    }
}

/// An Intent worker's open work and signs of life: (open cards, enabled
/// schedules, when it last showed life).
pub(crate) fn intent_worker_load(conn: &Connection, lane: &str) -> anyhow::Result<(i64, i64, SignsOfLife)> {
    use rusqlite::OptionalExtension;
    let open: i64 = conn.query_row(
        "SELECT COUNT(*) FROM issues WHERE session=?1 AND deleted IS NULL AND COALESCE(archived,0)=0 \
         AND status IN ('todo','doing','needsyou','review')", [lane], |r| r.get(0))?;
    let scheds: i64 = conn.query_row("SELECT COUNT(*) FROM schedules WHERE session=?1 AND enabled=1 AND deleted IS NULL", [lane], |r| r.get(0))?;
    let last_msg: Option<i64> = conn.query_row("SELECT MAX(ts) FROM cmd_history WHERE session=?1", [lane], |r| r.get(0))?;
    let wake: Option<f64> = conn.query_row(
        "SELECT MAX(ts) FROM session_events WHERE session=?1 AND type IN ('session.woken','session.started')",
        [lane], |r| r.get(0))?;
    let reports: Option<String> = conn
        .query_row("SELECT value FROM prefs WHERE key='session_reports'", [], |r| r.get(0))
        .optional()?;
    let turn = match reports {
        Some(raw) => serde_json::from_str::<serde_json::Value>(&raw)?[lane]["ts"].as_f64(),
        None => None,
    };
    Ok((open, scheds, SignsOfLife { message: last_msg.map(|ms| ms as f64 / 1000.0), wake, turn }))
}

/// Done: nothing open, nothing scheduled, and idle at least `hours`.
fn intent_worker_done(open: i64, scheds: i64, idle_h: f64, hours: f64) -> bool {
    open == 0 && scheds == 0 && idle_h >= hours
}

/// Any job of the worker's own, counting the ones that only wait. On 2026-12-22 a
/// Work terminal was closed under a commit whose hook was queued for a build:
/// its turn had ended and its one shell read as "only waiting".
pub(crate) fn explain_has_background_work(ex: &serde_json::Value) -> bool {
    ex["subagents_working"] == true || ex["provider_background_working"] == true || ex["background_shells_waiting"] == true
        || ex["projection"]["background_jobs_total"].as_u64().unwrap_or(0) > 0
}

/// Minutes a shutdown may take before a terminal marked shut down but still
/// running is taken for one that a server restart interrupted.
const INTERRUPTED_CLOSE_SECS: u64 = 180;

fn work_idle_hours(name: &str) -> f64 {
    crate::api::work::idle_minutes(name) / 60.0
}

/// How long a scratch worker whose stages are all done stays, for a last word: three minutes.
const FINISHED_WORK_HOURS: f64 = 0.05;

/// INTENT'S WORKERS RETIRE WHEN THEIR WORK IS DONE (owner, 2026-12-16:
/// "Intent ... spins up bespoke workers and then the workers stay alive,
/// creating bloat ... spin down or get archived when the intent/goal is met").
/// A worker created with AMUX_RETIRE_WHEN_DONE=1 is archived (reversible:
/// Restore) once nothing is left for it: no open card (todo, doing, needsyou,
/// review), no enabled schedule, not in a turn, and no sign of life
/// ([`SignsOfLife`]) for AMUX_RETIRE_IDLE_HOURS (unset or 0, the default:
/// never; opt-in since 2026-12-24). Archiving keeps its log, cards and files.
///
/// Messages alone used to count, so a worker the owner woke after a quiet day
/// was archived again 15 seconds later and their next message was refused
/// (subagent-server-gate, 2026-12-22). A wake now buys a full idle window.
///
/// Each decision logs intent_worker_retired / intent_worker_kept with the
/// timestamps it used; intent_worker_retired_after_wake is that bug returning.
///
/// A Work terminal (CC_WORK=1) retires the same way after its own
/// AMUX_WORK_IDLE_MINUTES.
pub(crate) async fn retire_intent_workers<F: Fleet>(state: &AppState, fleet: &F) -> EphemeralReaperReport {
    let home = crate::config::amux_home();
    let mut report = EphemeralReaperReport { measured: true, ..Default::default() };
    let Ok(entries) = std::fs::read_dir(home.join("sessions")) else { return report };
    let unreleased = super::release_keeper::read(&home);
    let now_ms = chrono::Utc::now().timestamp_millis();
    let now = now_f64();
    for entry in entries.flatten() {
        let file = entry.file_name().to_string_lossy().to_string();
        let Some(name) = file.strip_suffix(".env") else { continue };
        let env = crate::config::parse_env_file(&entry.path());
        let work = env.get(crate::api::work::WORK_KEY).map(String::as_str) == Some("1");
        if env.get("CC_ARCHIVED").map(String::as_str) == Some("1") {
            let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok())
                .is_some_and(|d| d.as_secs() > INTERRUPTED_CLOSE_SECS);
            if work && old && fleet.is_running(name).await {
                let ok = crate::api::session_verbs::undo_interrupted_close(state, name).await;
                tracing::warn!(session = %name, ok, measured = true, n_considered = 1, verdict = "work_interrupted_close_undone",
                    "a Work terminal was marked shut down but is still running (its shutdown was cut short); it is open again");
            }
            continue;
        }
        if env.get(RETIRE_WHEN_DONE_KEY).map(String::as_str) != Some("1") {
            continue;
        }
        report.n_considered += 1;
        // A turn whose end was missed (amux was down, or it ended before this
        // shipped) is read here, once, so Home is right about it too.
        let events = if work { state.store.read().ok().map(|c| crate::api::native_status::history(&c, name)).unwrap_or_default() } else { vec![] };
        let read = if work && fleet.is_running(name).await && fleet.at_boundary(name).await {
            crate::api::work_turn::read_turn(name, "", crate::api::work::turn_ended_at(&events).unwrap_or(0.0)).await
        } else { true };
        let hours = if work { work_idle_hours(name) } else { crate::environment::resolve(crate::environment::Scope::Lane(name), RETIRE_IDLE_HOURS_KEY)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(RETIRE_IDLE_HOURS_DEFAULT) };
        // Its work was set out as stages and every one is done: that says it is over, where silence only
        // suggests it (owner, 2026-12-26: "based on the steps it knows if its a scratch worker to exit").
        // What is still open below (a question, a land, a message, a job) keeps it all the same.
        let lane = name.to_string();
        let finished = if work { state.store.read_async(move |c| Ok(crate::api::pipeline_runs::finished_at(c, &lane)?)).await.ok().flatten() } else { None };
        let hours = if finished.is_some() { FINISHED_WORK_HOURS } else { hours };
        if hours == 0.0 {
            tracing::debug!(session = %name, work, measured = true, n_considered = 1, verdict = "worker_retirement_not_opted_in",
                "idle retirement is opt-in and this worker has no idle limit set; kept");
            continue;
        }
        if fleet.is_running(name).await {
            // A quiet shell can have a foreground command or background jobs.
            if env.get("CC_WORKER_TYPE").is_some_and(|t| t == "shell") || !fleet.at_boundary(name).await {
                continue;
            }
            if fleet.any_background_work(name) {
                tracing::debug!(session = %name, measured = true, n_considered = 1, verdict = "intent_worker_kept_background_work",
                    "its turn ended but a job of its own is still running; kept");
                continue;
            }
        }
        // Idle is not done: a question to the person, a step it said was next, a
        // land on its way or a message still queued all keep it.
        if work {
            let lane = name.to_string();
            let queued = state.store.read_async(move |conn| Ok(conn.query_row("SELECT COUNT(*) FROM steering_queue WHERE session=?1", [lane], |r| r.get::<_, i64>(0))?)).await;
            let landing = crate::api::work::landing_count(&home, name);
            let open = crate::api::work_turn::open_item(&crate::api::session_verbs::load_meta(name), &events, true, now_ms as f64 / 1000.0);
            // Commits that are not on main, a refused land's among them, are not done either.
            let unlanded = unreleased.workers.iter().any(|u| u.worker == name);
            if !read || !matches!(queued, Ok(0)) || landing > 0 || open.is_some() || unlanded {
                tracing::debug!(session = %name, read, ?queued, landing, unlanded, unlanded_measured = unreleased.measured, open = open.map_or("", |o| o.source), measured = read && queued.is_ok(),
                    n_considered = 1, verdict = "work_kept_not_done", "a Work terminal is idle but not done; kept");
                continue;
            }
        }
        let lane = name.to_string();
        let read = state.store.read_async(move |conn| intent_worker_load(conn, &lane)).await;
        let (open, scheds, mut life) = match read {
            Ok(v) => v,
            Err(error) => {
                report.errors += 1;
                tracing::warn!(session = %name, %error, measured = false, verdict = "intent_worker_retirement_unmeasured",
                    "could not read an Intent worker's open work; kept");
                continue;
            }
        };
        life.turn = life.turn.into_iter().chain(fleet.provider_turn_ts(name)).reduce(f64::max);
        // A Work terminal opens without a wake or a message: its env file is the
        // record that it exists, until its first turn. Its own lifecycle hook,
        // not an amux report, says when it last worked.
        if work {
            life.turn = life.turn.into_iter().chain(crate::api::work::last_event(state, name).map(|e| e.1)).reduce(f64::max);
            let opened = entry.metadata().and_then(|m| m.modified()).ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64());
            life.wake = life.wake.into_iter().chain(opened).reduce(f64::max);
        }
        let idle_h = life.idle_hours(now);
        if !intent_worker_done(open, scheds, idle_h, hours) {
            tracing::debug!(session = %name, open, scheds, idle_h, last_message = ?life.message, last_wake = ?life.wake, last_turn = ?life.turn, verdict = "intent_worker_kept", "Intent worker still has work or was active recently");
            continue;
        }
        let (ok, msg) = crate::api::session_verbs::archive_session(state, name).await;
        if ok {
            report.reaped_done += 1;
            if !work && life.just_woken(now) {
                tracing::warn!(session = %name, idle_h, limit_h = hours, last_message = ?life.message, last_wake = ?life.wake, last_turn = ?life.turn,
                    measured = true, n_considered = 1, verdict = "intent_worker_retired_after_wake",
                    "an Intent worker was archived within minutes of a wake or start; its idle window is too short or idle was measured wrong");
            }
            tracing::warn!(session = %name, idle_h = idle_h.round(), limit_h = hours, last_message = ?life.message, last_wake = ?life.wake, last_turn = ?life.turn,
                measured = true, n_considered = 1,
                verdict = "intent_worker_retired", "an Intent worker's work is done and it sat idle; archived (Restore brings it back)");
        } else {
            report.errors += 1;
            tracing::warn!(session = %name, why = %msg, measured = true, n_considered = 1,
                verdict = "intent_worker_retire_failed", "could not archive a finished Intent worker; kept, retried next tick");
        }
    }
    report
}

pub(crate) async fn reap_ephemeral_workers<F: Fleet>(
    state: &AppState,
    fleet: &F,
) -> EphemeralReaperReport {
    let home = crate::config::amux_home();
    let mut report = EphemeralReaperReport {
        measured: true,
        ..Default::default()
    };
    let entries = match std::fs::read_dir(home.join("sessions")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return report,
        Err(error) => {
            report.measured = false;
            report.errors += 1;
            tracing::warn!(%error,verdict="fanout_retirement_scan_failed", "could not scan workers for retirement");
            return report;
        }
    };
    let mut names = std::collections::BTreeSet::new();
    for entry in entries.flatten() {
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if let Some(name) = file
            .strip_suffix(".env")
            .or_else(|| file.strip_suffix(".env.reaped"))
        {
            if crate::config::parse_env_file(&entry.path())
                .get("CC_EPHEMERAL")
                .is_some_and(|v| v == "1")
            {
                names.insert(name.to_string());
            }
        }
    }
    report.n_considered = names.len();
    for name in names {
        match crate::fanout_retirement::retire(state, fleet, &home, &name).await {
            Ok(crate::fanout_retirement::Outcome::Expired) => report.reaped_done += 1,
            Ok(crate::fanout_retirement::Outcome::NeedsIntegration) => {
                crate::fanout_workspace::queue_integration(state, &name).await;
            }
            Ok(crate::fanout_retirement::Outcome::Deferred) => {}
            Err(error) => {
                report.errors += 1;
                tracing::warn!(session=%name,%error,verdict="fanout_retirement_deferred",measured=true,
                    "worker retirement incomplete; retained for retry instead of claiming cleanup");
            }
        }
    }
    report
}

/// The revisit-date arm: promote `backlog` cards whose own due date arrived,
/// up to the per-lane `todo` ceiling. Returns `(promoted, due_total)`.
///
/// This is the half that answers "workers have an infinite # of growing
/// backlogs and todo then they go idle". The deps arm above only ever fires
/// for a card someone explicitly wired to a blocker (34 of 589 backlog cards
/// fleet-wide carried any `depends_on` at all), so before this arm existed the
/// overwhelming majority of parked work had NO automated exit whatsoever.
async fn promote_due_backlog(state: &AppState) -> (usize, usize) {
    let (candidates, due_total) = match state.store.read_async(|conn| Ok(backlog_due_promotions(conn))).await {
        Ok(found) => found,
        Err(_) => return (0, 0),
    };
    let mut promoted = 0;
    for card in candidates {
        if promote_card(state, &card, PromoteArm::RevisitDue).await {
            promoted += 1;
            tracing::info!(
                target: "amux::board_drive", %card,
                "board_drive: re-activated {card} — its revisit date arrived"
            );
        }
    }
    (promoted, due_total)
}

/// The one `backlog` -> `todo` write, shared by both promotion arms.
///
/// Re-checks the arm's own predicate under the write lock and emits the SAME
/// `StatusChanged` event a status PATCH from the board API emits (with the
/// post-mutation snapshot), so SSE clients refetch and the card is dispatchable
/// in this same tick's lane loop.
async fn promote_card(state: &AppState, card: &str, arm: PromoteArm) -> bool {
    let card_w = card.to_string();
    let reply = state
        .store
        .write_async(move |conn| {
            // Pre-check: the card could have been moved, archived, deleted,
            // retyped or re-parked between the read scan and here.
            let Some(row) = bs::get_issue(conn, &card_w)? else {
                return Ok(crate::db::WriteOutcome {
                    applied: false,
                    events: vec![],
                });
            };
            if !still_promotable(conn, &row, arm) {
                return Ok(crate::db::WriteOutcome {
                    applied: false,
                    events: vec![],
                });
            }
            // Route through the single transition engine.
            let opts = crate::db::advance::AdvanceOpts {
                expected_from: Some("backlog".into()),
                log_line: Some(arm.log_line().to_string()),
                skip_continuation: true,
                // A dependency successor is the next step of already-accepted
                // work. The prior child just left WIP, so an unrelated deep
                // todo queue must not strand this plan forever. Revisit-driven
                // promotions remain ordinary queue additions and keep the cap.
                skip_todo_wip: arm == PromoteArm::DepsCleared,
                ..Default::default()
            };
            match crate::db::advance::advance(conn, &card_w, "todo", "board_drive", &opts)? {
                Ok(outcome) => Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: outcome.events,
                }),
                Err(refusal) => {
                    tracing::warn!(
                        target: "amux::board_drive",
                        card = %card_w,
                        ?arm,
                        ?refusal,
                        measured = true,
                        n_considered = 1,
                        verdict = "promotion_refused",
                        "selected backlog promotion was refused by the transition engine"
                    );
                    Ok(crate::db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    })
                }
            }
        })
        .await;
    if let Err(error) = &reply {
        tracing::warn!(
            target: "amux::board_drive",
            %card,
            ?arm,
            %error,
            measured = false,
            n_considered = 0,
            verdict = "promotion_store_error",
            "selected backlog promotion could not run its writer transaction"
        );
    }
    matches!(reply, Ok(r) if r.applied)
}

fn card_needsyou_asked_at(conn: &Connection, card: &str) -> Option<f64> {
    conn.query_row(
        "SELECT MIN(added_at) FROM issue_tags WHERE issue_id=?1 AND lower(tag) LIKE 'needs:you%'",
        rusqlite::params![card],
        |r| r.get::<_, Option<f64>>(0),
    )
    .optional()
    .ok()
    .flatten()
    .flatten()
}

/// py:13138 `_reviewer_msg_engagement` — the newest ms-timestamp of a MESSAGE
/// from `reviewer` naming `card_id`, else 0.
///
/// ENGAGEMENT, NOT APPROVAL. Any message naming the card counts, whatever it
/// says: a round-1 review that BLOCKS is a completed review action, and a check
/// that parsed sentiment would score it "not an ack" and re-nudge an actively
/// engaged reviewer. Engagement is decidable from an id-reference plus a
/// timestamp; approval is not decidable from prose.
///
/// UNITS: `cmd_history.ts` and `_amux_ledger.ts` are both MILLISECONDS. They
/// cancel when compared to each other, which is the only comparison the caller
/// makes. Never compare either to wall-clock seconds unscaled.
fn reviewer_msg_engagement(conn: &Connection, card_id: &str, reviewer: &str) -> i64 {
    let want = norm_actor(reviewer);
    if want.is_empty() || card_id.is_empty() {
        return 0;
    }
    // Word-boundary guard so MF-500 does not match MF-5001. The LIKE is a cheap
    // prefilter; the regex decides.
    let Ok(pat) = regex::Regex::new(&format!(r"\b{}\b", regex::escape(card_id))) else {
        return 0;
    };
    let Ok(mut st) = conn.prepare(
        "SELECT origin, text, ts FROM cmd_history WHERE text LIKE ?1 ORDER BY ts DESC LIMIT 500",
    ) else {
        return 0;
    };
    let rows = st.query_map(rusqlite::params![format!("%{card_id}%")], |r| {
        Ok((
            r.get::<_, String>(0).unwrap_or_default(),
            r.get::<_, String>(1).unwrap_or_default(),
            r.get::<_, i64>(2).unwrap_or(0),
        ))
    });
    let Ok(rows) = rows else { return 0 };
    for (origin, text, ts) in rows.flatten() {
        if !origin_matches(&origin, &want) {
            continue;
        }
        if pat.is_match(&text) {
            return ts;
        }
    }
    0
}

/// Has the reviewer's last DELIBERATE action on this card outranked everyone
/// else's? (py:13702, AC-234.) Blocking a card IS a completed review action but
/// leaves it in `review`, so without this the sweep re-nudges a reviewer whose
/// analysis is already on the card.
///
/// DELIBERATE excludes `commit_attached` — the automatic commit-attach hook
/// fires on every commit into whatever card the author holds, and a naive
/// "who wrote last" test reads ~75 of those as the author replying.
fn reviewer_has_responded(conn: &Connection, card: &str, reviewer: &str) -> Option<&'static str> {
    // The deliberate board writes are the commands that edit the card or post
    // a status update on it, as the ledger records them (`interactions::
    // middleware` writes one `interaction` row per finished command, resource
    // `board:<id>`, action `<METHOD> <path>`). A refused or failed write is
    // not a review action. Commit attach is a different route, so it is out.
    // The ledger's `ts` is MILLISECONDS, like `cmd_history.ts`.
    let patch = format!("PATCH /api/board/{card}");
    let status = format!("POST /api/board/{card}/status-update");
    let worker = format!("worker:{reviewer}");
    let newest = |mine: bool| -> i64 {
        let who = "(actor = ?4 OR actor = ?5 OR COALESCE(claimed, '') = ?4)";
        let sql = format!(
            "SELECT MAX(ts) FROM _amux_ledger WHERE kind='interaction' AND resource = ?1 \
             AND action IN (?2, ?3) AND decision = 'allowed' AND {}{who}",
            if mine { "" } else { "NOT " }
        );
        conn.query_row(
            &sql,
            rusqlite::params![format!("board:{card}"), patch, status, worker, reviewer],
            |r| r.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten()
        .unwrap_or(0)
    };
    let rev_ts = newest(true);
    let other_ts = newest(false);
    // AF-154: REFUSE RATHER THAN GUESS WHEN THE BOARD SIDE IS BLIND.
    //
    // This function is a COMPARISON: did the reviewer's last deliberate board
    // action outrank everyone else's? The message timestamp is only a
    // tiebreaker within it. Until 2026-11-26 it read `interaction_log`, which
    // nothing had written for board writes since 2026-08-09 (792ce1f), so
    // both sides were 0 on every card and the comparison collapsed into "has
    // the reviewer ever named this card in a message". It reads the ledger
    // now, which records every finished board command.
    //
    // Both-zero still happens (a card nobody has edited through the API, or
    // `AMUX_LEDGER=off`), and it is knowable, so say it instead of guessing.
    // The failure this trades toward is one extra nudge to a reviewer who
    // answered only by message; the failure it removes is a review gate
    // waiting on nothing.
    if rev_ts == 0 && other_ts == 0 {
        static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(
                verdict = "reviewer_response_no_board_evidence",
                card,
                measured = true,
                n_considered = 0,
                "[board-drive] the ledger holds no allowed board write on this review card, \
                 so reviewer-response detection declines to infer a response from messages \
                 alone (AF-154). A message naming a card is not a review action."
            );
        }
        return None;
    }
    let msg_ts = reviewer_msg_engagement(conn, card, reviewer);
    let best = rev_ts.max(msg_ts);
    if best > other_ts && best > 0 {
        Some(if msg_ts > rev_ts {
            "message"
        } else {
            "board write"
        })
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Auto-pickup (py:14418 _pickup_next_board_task)
// ---------------------------------------------------------------------------

/// A pickup decision: either a claim to make, or the reason there is none.
#[derive(Debug)]
pub enum Pickup {
    /// Claim this card and send this prompt.
    Claim { card: String, prompt: String },
    /// Every candidate was a capture shell — ask for a decomposition instead of
    /// going silent (py:14614, AMUX-2131). The guard is right that a shell is
    /// not a unit of work; the fix is the session SPLITTING it, which is
    /// judgment a model does well, not the card rotting.
    Decompose { ids: Vec<String>, text: String },
    /// Every candidate is blocked, but all blockers are this session's own
    /// `backlog` cards — self-resolvable without human or cross-lane action.
    /// board_drive promotes them to `todo` automatically and re-runs pickup.
    /// `blocked_card` is the todo that was waiting; `promoted` are the backlog
    /// ids that were promoted. The lane receives no nudge — it just gets work.
    PromoteDeps {
        blocked_card: String,
        promoted: Vec<String>,
    },
    /// A `backlog` card selected for direct `backlog -> doing` claim because
    /// the lane has no claimable todo and opted in to automatic draining.
    DrainBacklog {
        card: String,
        prompt: String,
        backlog_left: usize,
        todo_refusals: usize,
    },
    /// An ABANDONED `doing` card, returned to `todo` so it stops holding the
    /// lane's WIP slot (AMUX-4042). `held_h` is how long it went untouched.
    ReclaimStale {
        card: String,
        held_h: f64,
        blocking: usize,
    },
    /// Nothing to do, with the reason and the detail for the trace.
    None {
        reason: &'static str,
        detail: String,
    },
}

/// A restart/recovery decision for work this lane has already claimed.
///
/// This is deliberately separate from [`Pickup`].  A `task.claimed` marker is
/// causal ownership, not an invitation to take another WIP slot.  In
/// particular, a lane may have unrelated stale/subagent Doing rows while one
/// exact claim still proves what it should resume.
#[derive(Debug)]
enum Resume {
    /// Exactly one still-eligible Doing card has a causal `task.claimed`
    /// marker for this lane. Rehydrate its normal board summary and resume it.
    Claim {
        card: String,
        prompt: String,
        delivery_id: String,
        cause: &'static str,
    },
    /// The exact claim is still the runtime truth, but this worker generation
    /// already owns or has received it. Preserve attribution without sending
    /// another prompt at every idle sweep.
    Current {
        card: String,
        delivery_id: String,
        cause: &'static str,
    },
    /// More than one distinct exact claim still survives. Naming either one
    /// would make the driver invent ownership, so hand the complete set back
    /// to the model for reconciliation instead.
    Conflicting { cards: Vec<String> },
    /// There is no surviving exact claim. Ordinary advance/pickup may decide.
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeDelivery {
    Queued,
    AlreadyQueued,
    AlreadyDelivered,
}

#[derive(Clone, Copy, Debug)]
struct ResumeEventOrder {
    ts: f64,
    id: i64,
}

fn event_after(left: ResumeEventOrder, right: ResumeEventOrder) -> bool {
    left.ts
        .total_cmp(&right.ts)
        .then(left.id.cmp(&right.id))
        .is_gt()
}

/// Return whether a still-Doing row can be resumed by its exact causal claim.
///
/// The board row is the release boundary for `task.claimed`, but a live marker
/// does not bypass the normal safety gates: human ownership, archive/delete,
/// dormant watch/epic types, fresh external triggers and unresolved structured
/// dependencies all remain a reason not to wake a worker.
fn resumable_claim_row(conn: &Connection, session: &str, row: &bs::IssueRow, now: f64) -> bool {
    row.status == "doing"
        && row.session.as_deref() == Some(session)
        && row.owner_type == "agent"
        && row.archived == 0
        && !matches!(row.item_type.as_str(), "tripwire" | "watch" | "epic")
        && !row
            .tags
            .iter()
            .any(|tag| tag.to_ascii_lowercase().starts_with("needs:you"))
        && !fresh_source_ref_trigger(row, now as i64)
        && deps_blocking(conn, row).is_empty()
}

/// Select the one exact `task.claimed` identity which remains live on the
/// board, and distinguish durable ownership from a fresh recovery delivery.
///
/// A surviving claim is runtime TRUTH; it is not by itself permission to send
/// again. A running worker receives recovery only when a later
/// `session.started` proves its process generation changed, or when the prior
/// recovery attempt explicitly failed. A stopped worker may be woken from any
/// one exact live claim. Competing claims deliberately produce no *singular*
/// launch card: board-drive starts the worker in its configured directory and
/// then sends the complete set through the model-owned reconciliation path.
pub(crate) fn exact_resume_card(
    conn: &Connection,
    session: &str,
) -> Result<Option<String>, String> {
    match select_resume(conn, session, now_f64(), false) {
        Resume::Claim { card, .. } | Resume::Current { card, .. } => Ok(Some(card)),
        Resume::None => Ok(None),
        Resume::Conflicting { .. } => Ok(None),
    }
}

const CLAIM_RECONCILE_BASE_S: f64 = 5.0 * 60.0;
const CLAIM_RECONCILE_MAX_S: f64 = 60.0 * 60.0;

enum ClaimReconcilePlan {
    Ready {
        prompt: String,
        delivery_id: String,
        signature: String,
        attempt: i64,
    },
    Cooldown {
        remaining_s: f64,
        attempt: i64,
    },
}

/// Give an impossible multi-claim state to the worker that created it. This is
/// contextual judgment the model can improve at: amux keeps the invariant,
/// supplies every candidate, and never guesses which work is real or parks the
/// lane on a human-only badge.
///
/// The event is both a receipt and the next retry generation. A committed
/// queue row with a missing event is recovered by the stable delivery id; an
/// ignored request is retried with bounded backoff at a later idle boundary.
fn select_claim_reconcile(
    conn: &Connection,
    session: &str,
    cards: &[String],
    now: f64,
) -> ClaimReconcilePlan {
    let signature = cards.join(",");
    let (mut attempts, mut last_ts, mut last_id): (i64, f64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(MAX(ts),0), COALESCE(MAX(id),0) \
             FROM session_events WHERE session=?1 \
             AND type='task.claim_reconcile_requested' \
             AND json_extract(data,'$.signature')=?2",
            rusqlite::params![session, &signature],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap_or((0, 0.0, 0));
    let (claim_ts, claim_id): (f64, i64) = conn
        .query_row(
            "SELECT COALESCE(MAX(ts),0), COALESCE(MAX(id),0) \
             FROM session_events WHERE session=?1 AND type='task.claimed'",
            [session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap_or((0.0, 0));
    // A newer claim creates a new conflict generation even if the same ids
    // recur, so it must not inherit the old retry wait.
    if claim_ts > last_ts || (claim_ts == last_ts && claim_id > last_id) {
        attempts = 0;
        last_ts = 0.0;
        last_id = claim_id;
    }
    if attempts > 0 {
        let gap = (CLAIM_RECONCILE_BASE_S * 2f64.powi((attempts - 1).min(8) as i32))
            .min(CLAIM_RECONCILE_MAX_S);
        let remaining_s = gap - (now - last_ts);
        if remaining_s > 0.0 {
            return ClaimReconcilePlan::Cooldown {
                remaining_s,
                attempt: attempts,
            };
        }
    }

    let mut rows = Vec::new();
    for card in cards {
        match bs::get_issue(conn, card).ok().flatten() {
            Some(row) => rows.push(format!(
                "- {} [{}] {} | depends_on={} | reviewer={} | gate={}",
                row.id,
                row.status,
                row.title,
                if row.depends_on.is_empty() {
                    "none".into()
                } else {
                    row.depends_on.join(",")
                },
                row.reviewer.as_deref().unwrap_or("none"),
                if row
                    .gate
                    .as_deref()
                    .is_some_and(|gate| !gate.trim().is_empty())
                {
                    "card override"
                } else {
                    "column default"
                },
            )),
            None => rows.push(format!("- {card} [missing at reconciliation read]")),
        }
    }
    let prompt = format!(
        "{}claim-reconcile — reconcile this worker's board state now. AMUX measured {} distinct exact task.claimed cards still in Doing:\n{}\n\
         This is internal worker bookkeeping, not a human decision: do not ask the user which card to keep. \
         Inspect every card with `amux board show <ID>` and use its source message, epic, dependencies, \
         priority, gate, work summary and assets. Keep exactly one genuinely active, unblocked task in Doing. \
         Move every other claim to its honest non-WIP state without losing links or evidence, or to a terminal \
         state only if its gate is satisfied. Then continue the highest-priority eligible work and keep draining \
         this worker's Backlog/To Do until no actionable non-terminal task remains. Record which card is active \
         and why on the affected cards.",
        PICKUP_ANCHOR,
        cards.len(),
        rows.join("\n"),
    );
    let generation = last_id.max(claim_id);
    ClaimReconcilePlan::Ready {
        prompt,
        delivery_id: format!("board-drive-claim-reconcile:{session}:{generation}"),
        signature,
        attempt: attempts + 1,
    }
}

pub(crate) fn current_resume_delivery_id(conn: &Connection, session: &str) -> Option<String> {
    match select_resume(conn, session, now_f64(), false) {
        Resume::Claim { delivery_id, .. } | Resume::Current { delivery_id, .. } => {
            Some(delivery_id)
        }
        _ => None,
    }
}

pub(crate) fn resume_delivery_id(session: &str, card: Option<&str>, generation: i64) -> String {
    format!(
        "board-drive-resume:{session}:{}:{generation}",
        card.unwrap_or("scoped")
    )
}

/// Was `session` last stopped explicitly (`amux stop` / POST .../stop records
/// session.stopped with source api-stop) and not started since?
pub(crate) fn owner_stopped(conn: &Connection, session: &str) -> bool {
    let stop: Option<f64> = conn
        .query_row("SELECT MAX(ts) FROM session_events WHERE session=?1 AND type='session.stopped' AND source='api-stop'",
            [session], |r| r.get(0))
        .unwrap_or(None);
    let start: Option<f64> = conn
        .query_row("SELECT MAX(ts) FROM session_events WHERE session=?1 AND type='session.started'",
            [session], |r| r.get(0))
        .unwrap_or(None);
    matches!((stop, start), (Some(st), None) if st > 0.0) || matches!((stop, start), (Some(st), Some(sa)) if st > sa)
}

fn select_resume(conn: &Connection, session: &str, now: f64, stopped: bool) -> Resume {
    let events: Vec<(ResumeEventOrder, String, Option<String>)> = conn
        .prepare(
            "SELECT id, ts, type, data FROM session_events WHERE session=?1 \
             AND type IN ('task.claimed','task.resumed','task.resume_failed','session.started') \
             ORDER BY ts ASC, id ASC",
        )
        .and_then(|mut statement| {
            statement
                .query_map(rusqlite::params![session], |row| {
                    let id: i64 = row.get(0)?;
                    let ts: f64 = row.get(1)?;
                    let kind: String = row.get(2)?;
                    let data: Option<String> = row.get(3)?;
                    let card = data
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                        .and_then(|value| {
                            value["issue"]
                                .as_str()
                                .map(str::trim)
                                .filter(|id| !id.is_empty())
                                .map(str::to_string)
                        });
                    Ok((ResumeEventOrder { ts, id }, kind, card))
                })
                .map(|rows| rows.flatten().collect::<Vec<_>>())
        })
        .unwrap_or_default();

    let claimed_markers: Vec<(f64, Option<String>, bool, String)> = events
        .iter()
        .filter(|(_, kind, _)| kind == "task.claimed")
        .map(|(order, _, card)| (order.ts, card.clone(), false, "task.claimed".to_string()))
        .collect();

    let mut resumable_doing = BTreeMap::new();
    for card in claimed_markers
        .iter()
        .filter_map(|marker| marker.1.as_deref())
    {
        let Ok(Some(row)) = bs::get_issue(conn, card) else {
            continue;
        };
        if resumable_claim_row(conn, session, &row, now) {
            resumable_doing.insert(
                card.to_string(),
                (session.to_string(), row.title, row.updated),
            );
        }
    }
    let live = crate::api::sessions_legacy::surviving_claimed_card_ids(
        &claimed_markers,
        session,
        &resumable_doing,
    );

    match live.len() {
        0 => Resume::None,
        1 => {
            let card = live.into_iter().next().expect("one live exact claim");
            let Some(row) = bs::get_issue(conn, &card).ok().flatten() else {
                return Resume::None;
            };
            let latest = |kind: &str, matching_card: bool| {
                events
                    .iter()
                    .filter(|(_, event_kind, event_card)| {
                        event_kind == kind
                            && (!matching_card || event_card.as_deref() == Some(card.as_str()))
                    })
                    .map(|(order, _, _)| *order)
                    .max_by(|left, right| left.ts.total_cmp(&right.ts).then(left.id.cmp(&right.id)))
            };
            let Some(claimed) = latest("task.claimed", true) else {
                return Resume::None;
            };
            let started = latest("session.started", false);
            let resumed = latest("task.resumed", true);
            let failed = latest("task.resume_failed", true);
            let generation = started
                .filter(|start| event_after(*start, claimed))
                .unwrap_or(claimed);
            let delivery_id = resume_delivery_id(session, Some(&card), generation.id);
            let failed_after_success = failed
                .is_some_and(|failure| resumed.is_none_or(|success| event_after(failure, success)));
            let restarted_after_claim = started.is_some_and(|start| event_after(start, claimed));
            let resumed_this_generation =
                resumed.is_some_and(|success| !event_after(generation, success));
            if stopped {
                Resume::Claim {
                    prompt: resume_prompt(conn, session, &row),
                    card,
                    delivery_id,
                    cause: "stopped-worker-exact-claim",
                }
            } else if failed_after_success {
                Resume::Claim {
                    prompt: resume_prompt(conn, session, &row),
                    card,
                    delivery_id,
                    cause: "retry-after-delivery-failure",
                }
            } else if restarted_after_claim && !resumed_this_generation {
                Resume::Claim {
                    prompt: resume_prompt(conn, session, &row),
                    card,
                    delivery_id,
                    cause: "worker-generation-restarted",
                }
            } else {
                Resume::Current {
                    card,
                    delivery_id,
                    cause: if resumed_this_generation {
                        "recovery-already-committed-this-generation"
                    } else {
                        "claim-already-belongs-to-running-generation"
                    },
                }
            }
        }
        _ => Resume::Conflicting {
            cards: live.into_iter().collect(),
        },
    }
}

/// How long a `doing` card may go UNTOUCHED before a lane that is idle at a
/// turn boundary has it taken back (AMUX-4042). Generous by default: the point
/// is abandonment, not slowness.
pub(crate) fn doing_reclaim_s() -> f64 {
    std::env::var("AMUX_DOING_RECLAIM_S")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(6.0 * 3600.0)
}

/// Age-weighted pickup scoring (AMUX-3779). Default ON; `AMUX_PICKUP_SCORING=0`
/// reverts to the legacy `ORDER BY pos ASC, created ASC` selection (board-drag
/// order, which — because a new card is inserted at `pos = min-1024`, i.e. the
/// TOP of its column, `board_store::create_issue` — is newest-first / LIFO by
/// default and starves old cards until the freshness gate silently drops them).
/// The knob reverts without a rebuild if the new ordering ever misbehaves fleet-wide.
fn pickup_scoring_enabled() -> bool {
    std::env::var("AMUX_PICKUP_SCORING")
        .map(|v| v != "0")
        .unwrap_or(true)
}

/// Severity/importance weight by card type — a shipping/blocking card outranks a
/// journal of the same age, so a bug does not need a human to drag it above a
/// doc. Unknown types default code-like, matching this file's `COALESCE(type,
/// 'code')`. Dormant types (tripwire/watch/epic) are filtered out of pickup
/// upstream, so their weight is never reached.
fn type_weight(item_type: &str) -> i64 {
    match item_type.to_ascii_lowercase().as_str() {
        "blocker" | "escalation" => 30,
        "bug" => 24,
        "code" | "ops" => 12,
        "investigation" => 6,
        "research" | "chore" | "doc" => 0,
        _ => 6,
    }
}

/// Explicit human severity carried on tags (`p0`, `sev1`, `urgent`, ...). The
/// deliberate "this one matters" signal, distinct from where a card happens to
/// sit in the column.
fn tag_severity(tags: &[String]) -> i64 {
    let mut boost = 0;
    for t in tags {
        match t.to_ascii_lowercase().as_str() {
            // `s1` and `sev:s1` are the forms the frustration lanes write
            // (FRUSTRATION blocks carry "severity: S1"), AF-1653.
            "p0" | "sev0" | "sev1" | "s1" | "sev:s1" | "critical" | "urgent" => boost = boost.max(5_000),
            "p1" | "sev2" | "s2" | "sev:s2" | "high" => boost = boost.max(1_000),
            _ => {}
        }
    }
    boost
}

/// A card's severity boost: its tags, or a `severity: S1`/`S2` field line in
/// the top of its description. The frustration lanes write severity there, not
/// as a tag: on 12-08 mixpeek-frustrations had 46 backlog cards reading
/// "severity: S2" and none tagged, so the AF-1653 drain order did not reach
/// them.
fn row_severity(row: &bs::IssueRow) -> i64 {
    tag_severity(&row.tags).max(desc_severity(&row.desc))
}

fn desc_severity(desc: &str) -> i64 {
    let head: String = desc.chars().take(800).collect();
    for line in head.lines() {
        let l = line.trim().trim_start_matches(['-', '*', ' ']).to_ascii_lowercase();
        if let Some(v) = l.strip_prefix("severity:") {
            return match v.split_whitespace().next().unwrap_or("") {
                "s1" | "s0" | "p0" | "critical" => 5_000,
                "s2" | "p1" | "high" => 1_000,
                _ => 0,
            };
        }
    }
    0
}

/// How many non-terminal cards depend on this one: this card is on their
/// critical path, so working it unblocks the most downstream work. This is
/// amux-core `orchestrator::score`'s `dependents` signal — computed there for the
/// provider-fleet planner but never consulted on the path that actually drives
/// the human fleet, until now.
fn count_dependents(conn: &Connection, id: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM issues WHERE deleted IS NULL AND COALESCE(archived,0)=0 \
         AND status NOT IN ('done','verified','discarded') \
         AND depends_on LIKE '%\"' || ?1 || '\"%'",
        rusqlite::params![id],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// The pickup priority score. Higher = sooner. Mirrors amux-core
/// `orchestrator::score` (an hour of waiting outranks a drag point, so
/// starvation self-corrects without a separate aging pass), extended with type
/// and tag severity. `drag` is the card's rank by board position (topmost =
/// highest, 0 for the bottom) kept a MINOR term: it fine-tunes among
/// similar-priority cards and lets a deliberate drag nudge one up, without
/// re-installing the pos-LIFO default that buries old work. `pinned` is the hard
/// human override — a pinned card leads regardless of everything else.
/// PRIORITY OUTRANKS AGE. `p0` was worth 40 and an hour of age 1, so any card
/// two days old beat a P0, and three of four mixpeek-dev lanes drifted off
/// direct orders on 2026-11-01. Age still orders cards within a tier.
fn pickup_score(row: &bs::IssueRow, now: f64, dependents: i64, drag: i64) -> i64 {
    let age_hours = (((now as i64) - row.created).max(0)) / 3600;
    let pin = if row.pinned != 0 { 10_000 } else { 0 };
    pin + age_hours + type_weight(&row.item_type) + row_severity(row) + dependents * 5 + drag
}

/// A lane's dispatchable cards, best first: the one order dispatch and the goal
/// keeper both use.
fn ranked_candidates(conn: &Connection, session: &str, now: f64, fresh_cut: i64, reclaim_cut: f64) -> Vec<String> {
    if pickup_scoring_enabled() {
        let raw: Vec<String> = conn
            .prepare(&format!(
                // Pinned first so a newer pinned card is never truncated out of
                // the 256-card scoring window before its pin boost applies; then
                // oldest-first so a deep queue never drops the oldest before it
                // can score.
                "SELECT i.id FROM issues i WHERE {dw} \
                 ORDER BY COALESCE(i.pinned,0) DESC, i.created ASC LIMIT 256",
                dw = dispatchable_where()
            ))
            .and_then(|mut st| {
                st.query_map(rusqlite::params![session, fresh_cut, reclaim_cut], |r| {
                    r.get::<_, String>(0)
                })
                .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        let rows: Vec<bs::IssueRow> = raw
            .iter()
            .filter_map(|id| bs::get_issue(conn, id).ok().flatten())
            .collect();
        // Drag rank: topmost board position (min `pos`) scores highest; ties by
        // id so the rank is deterministic.
        let n = rows.len() as i64;
        let mut by_pos: Vec<(&str, f64)> = rows.iter().map(|r| (r.id.as_str(), r.pos)).collect();
        by_pos.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(b.0))
        });
        let drag: std::collections::HashMap<&str, i64> = by_pos
            .iter()
            .enumerate()
            .map(|(i, (id, _))| (*id, n - i as i64))
            .collect();
        let mut scored: Vec<(i64, i64, String)> = rows
            .iter()
            .map(|r| {
                let deps = count_dependents(conn, &r.id);
                let s = pickup_score(r, now, deps, *drag.get(r.id.as_str()).unwrap_or(&0));
                (s, r.created, r.id.clone())
            })
            .collect();
        // score DESC, then oldest-first, then id — a deterministic total order.
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        scored.into_iter().map(|(_, _, id)| id).collect()
    } else {
        conn.prepare(&format!(
            "SELECT i.id FROM issues i WHERE {dw} \
             ORDER BY COALESCE(i.pinned,0) DESC, COALESCE(i.pos, 0) ASC, i.created ASC LIMIT 16",
            dw = dispatchable_where()
        ))
        .and_then(|mut st| {
            st.query_map(rusqlite::params![session, fresh_cut, reclaim_cut], |r| {
                r.get::<_, String>(0)
            })
            .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default()
    }
}

/// The card a lane should work next, for the goal keeper's continue: its id,
/// title, and whether the owner ranked it (pinned, or a p0 or p1 tag). The
/// card `select_pickup` would claim when it would claim one, refusal guards
/// and all; for a lane at its WIP cap, only an owner-ranked card.
pub fn top_card(conn: &Connection, session: &str, now: f64) -> Option<(String, String, bool)> {
    let ranked_row = |id: &str| bs::get_issue(conn, id).ok().flatten().map(|r| (r.pinned != 0 || row_severity(&r) > 0, r));
    if let Pickup::Claim { card, .. } = select_pickup(conn, session, now) {
        let (ranked, row) = ranked_row(&card)?;
        return Some((card, row.title, ranked));
    }
    // A lane holding work in `doing` is refused by the WIP cap, and that is the
    // drift case: busy on a low card while a P0 waits. Name the best
    // dispatchable card there only if the owner ranked it, after the same
    // delegated-only filter pickup applies.
    let delegated = delegated_only_pickup(session);
    ranked_candidates(conn, session, now, pickup_fresh_cut(now), now - reclaim_cooldown_s())
        .into_iter()
        .filter_map(|id| ranked_row(&id).map(|(ranked, row)| (id, ranked, row)))
        .find(|(_, ranked, row)| {
            *ranked && (!delegated || row.requested_by.as_deref().is_some_and(|by| !by.trim().is_empty() && by != session))
        })
        .map(|(id, ranked, row)| (id, row.title, ranked))
}

/// Count todos that would be dispatchable but for the freshness gate — the
/// cards the 7d window is silently withholding. Surfaced in the pickup trace so
/// an aged-out queue is legible instead of reading as an empty one (AMUX-3779).
fn stale_gate_excluded_todos(conn: &Connection, session: &str, fresh_cut: i64) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM issues i WHERE i.session=?1 AND i.status='todo' \
         AND i.owner_type='agent' AND i.deleted IS NULL AND COALESCE(i.archived,0)=0 \
         AND COALESCE(i.type,'') NOT IN ('tripwire','watch','epic') \
         AND NOT EXISTS (SELECT 1 FROM issue_tags t WHERE t.issue_id=i.id \
                         AND lower(t.tag) LIKE 'needs:you%') \
         AND i.updated < ?2",
        rusqlite::params![session, fresh_cut],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// Select the next board task for `session`, or say why not. Pure over the
/// connection: no sends, no writes — so a test can assert the DECISION without
/// a fleet, and the caller owns the ordering of claim-then-deliver.
/// [`select_pickup_with`] resolving the continuation flag from the lane's config.
///
/// The production entry point. Tests use the `_with` form so a lane's ON-DISK
/// scope env cannot decide whether a unit test passes.
/// `AMUX_PICKUP_DELEGATED_ONLY` resolved worker > group > global.
fn delegated_only_pickup(session: &str) -> bool {
    crate::api::session_verbs::scoped_setting_in(&crate::api::session_verbs::home(), session, "AMUX_PICKUP_DELEGATED_ONLY")
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// AH-395: the proof card a lane at its done-WIP cap takes instead of
/// waiting (see claim_proof_for_capped), with its pickup prompt. None when A2
/// or the lane's AMUX_A2_POOL_TITLE_REGEX is off, or no proof card is ready.
async fn proof_for_capped_lane(state: &AppState, lane: &str) -> Option<(String, String)> {
    let home = crate::config::amux_home();
    if !crate::api::contract::rule_on(&home, lane, "A2") {
        return None;
    }
    let re = crate::api::runner::pool_title_re(&home, lane)?;
    let hub = crate::api::contract::lane_setting(&home, lane, "AMUX_CONTRACT_HUB")
        .map(|v| v.trim().trim_matches('"').to_string())
        .filter(|h| !h.is_empty() && h != lane);
    let l = lane.to_string();
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let slot_w = slot.clone();
    let _ = state.store.write_async(move |conn| {
        let got = crate::api::runner::claim_proof_for_capped(conn, hub.as_deref(), &l, &re)?;
        let applied = got.as_ref().is_some_and(|g| g.1 != "own-todo");
        *slot_w.lock().unwrap_or_else(|e| e.into_inner()) = got;
        Ok(crate::db::WriteOutcome { applied, events: vec![] })
    }).await;
    let (card, source, reopened) = slot.lock().unwrap_or_else(|e| e.into_inner()).take()?;
    let (prompt_lane, prompt_card) = (lane.to_owned(), card.clone());
    let prompt = state.store.read_async(move |conn| {
        Ok(bs::get_issue(conn, &prompt_card).ok().flatten().map(|row| pickup_prompt(conn, &prompt_lane, &row)))
    }).await.ok().flatten()?;
    tracing::info!(session = lane, card, source, reopened, cap = true, measured = true, n_considered = 1,
        verdict = "a2_pool_assigned", "a lane at its done-WIP cap took a proof card instead of waiting (AH-395)");
    Some((card, prompt))
}

pub fn select_pickup(conn: &Connection, session: &str, now: f64) -> Pickup {
    select_pickup_with(conn, session, now, bs::continuation_required(Some(session)))
}

/// [`select_pickup`] with the continuation gate passed in rather than read from
/// the lane's scope env (AMUX-3771 fallout).
///
/// THE FLAG HAD TO COME OUT OF HERE. `select_pickup` is otherwise a pure
/// function of a Connection, and reading `~/.amux/sessions/<lane>.env` inside it
/// made unit tests depend on the machine's real lane config. Opting the `amux`
/// lane into the continuation gate immediately failed
/// `pickup_offers_a_card_only_to_its_session_owner`, which uses "amux" as its
/// fixture lane name -- a shared test broken by one operator's personal config,
/// in isolation, with nothing in the failure naming the cause.
///
/// Same seam and same reasoning as `detect_latency_at`, whose docstring already
/// says it: with only the config-reading entry point, "that is not a seam, it is
/// a coin flip on test order".
pub fn select_pickup_with(
    conn: &Connection,
    session: &str,
    now: f64,
    continuation_gate: bool,
) -> Pickup {
    // WIP cap (py:14449). Pickup claimed via raw UPDATE, bypassing the limit the
    // PATCH path enforces — one session accumulated TWELVE doing cards, a lie
    // every other session reads. Archived cards do NOT hold WIP (owner, wingtip
    // 2026-08-04: an archived `doing` card consumed a lane's entire WIP-1 budget
    // forever while the board hid it), and neither do dormant types — an armed
    // tripwire can never be completed by working it — and neither do `doing`
    // cards tagged needs:you (The owner/backend 2026-08-11: BACKE-3249 sat
    // needs:you for 31 HOURS holding the lane's whole WIP-1 budget while 28
    // eligible todos waited behind it; "there should be no reason any of these
    // stop"). A card blocked on a human is parked, not in progress — idling
    // the lane does not answer the human's question any faster, and the
    // needs:you re-nag keeps chasing the human either way. Same LIKE form as
    // the candidate query below, so the two loops can never disagree about
    // which cards are human-blocked (the py split this fixes).
    // AND NEITHER DOES A CAPTURE SHELL amux MINTED ITSELF (AMUX-3757). A card
    // whose desc is still literally `**Prompt:** <what the human typed>` is an
    // UNANSWERED PROMPT, not work in progress — nothing about it is done or
    // not-done, which is why the decompose nudge exists to make the lane
    // dispose of it.
    //
    // Counting it against WIP-1 made the act of TYPING AT A LANE disable that
    // lane's auto-pickup. The owner, 2026-08-26: "why do i need to push
    // @tailspin to continue despite it having so many tasks in its
    // backlog". tailspin was holding TSPIN-2225, titled "Why are you
    // stopping" — his own complaint about the lane stopping, captured as a
    // `doing` card, which is what guaranteed it would keep stopping. The
    // frustrated re-prompt is the single most likely prompt to arrive at a
    // stalled lane, so the loop closes on exactly the lanes already in trouble.
    //
    // Same `substr(desc,1,11)` form as the fold query in board.rs, so the two
    // can never disagree about what a capture shell is. RESHAPING the desc —
    // the sanctioned exit the decompose nudge asks for — makes the card stop
    // matching and start counting again, which is correct: at that point it IS
    // a unit of work.
    let cap = wip_cap_for(session);
    let holding = match wip_holding_ids(conn, session, None) {
        Ok(holding) => holding,
        Err(error) => {
            return Pickup::None {
                reason: "wip-unmeasured",
                detail: format!("could not measure WIP capacity: {error}"),
            }
        }
    };
    if holding.len() as i64 >= cap {
        // AT THE CAP IS NOT A REASON TO LEAVE THE QUEUE BROKEN (AMUX-4040).
        // This promotion claims nothing and takes no slot; skipping it is what
        // let rtsp-connection hold 13 todo cards it could never advance.
        if let Some(p) = promote_blocked_self_owned_deps(conn, session, now) {
            return p;
        }
        // AMUX-4042: and if the slot is held by a card nobody has touched, take
        // it back. Ordered AFTER the promotion on purpose — promoting is
        // reversible and touches only a parked card, so it gets first refusal;
        // reclaiming moves someone's claimed card and is the last resort.
        if let Some(p) =
            reclaim_stale_doing(conn, now, &holding, eligible_todo_count(conn, session, now))
        {
            return p;
        }
        return Pickup::None {
            reason: "wip-cap",
            detail: format!(
                "holding {}/{} in doing: {}. A lane whose doing card is its own long job can take more: \
                 set {WIP_CAP_KEY} for this worker in the Scope tab",
                holding.len(),
                cap,
                holding.join(", ")
            ),
        };
    }

    // VERIFICATION-POLICY GATE (AMUX-5002). Ephemeral workers with
    // CC_VERIFICATION_POLICY=production must not pick up new todo cards
    // while they hold `done` cards that need verification. Without this,
    // workers drift to side-quests and never verify their primary work.
    {
        let env = crate::api::session_verbs::parse_env(session);
        if env
            .get("CC_VERIFICATION_POLICY")
            .is_some_and(|v| v == "production")
        {
            let unverified = done_card_count(conn, session);
            if unverified > 0 {
                return Pickup::None {
                    reason: "verification-gate",
                    detail: format!(
                        "{unverified} done card(s) await production verification; \
                         new todo pickup blocked until they reach verified or discarded"
                    ),
                };
            }
        }
    }

    // py:14487 candidate selection. Board drag order IS the priority queue
    // (AMUX-2128): `pos` is what the user reorders in the UI, so dragging a card
    // up prioritizes it; `created` breaks ties for never-dragged cards.
    //
    // needs:you is matched as `lower(tag) LIKE 'needs:you%'`, NOT python's exact
    // `tag='needs:you'`. Python's own advance path used the LIKE form and its
    // pickup path used equality, so the two disagreed about which cards are
    // blocked on a human — a sub-tagged ask (`needs:you:decision`) was exempt
    // from one loop and dispatchable by the other. Unifying on the LIKE form
    // only ever WIDENS the exemption, so the first run after the change emits
    // nothing; the opposite direction would have discharged a backlog.
    let fresh_cut = pickup_fresh_cut(now);
    let reclaim_cut = now - reclaim_cooldown_s();
    // Candidate ordering. Legacy (AMUX_PICKUP_SCORING=0): board-drag order
    // `pos ASC, created ASC` — newest-first by default, because a new card lands
    // at the top of its column, which starves old work. Default now: fetch
    // eligible OLDEST-first (so a deep queue never truncates the oldest before it
    // can score), then order by `pickup_score` — age surfaces starved cards, type
    // and tag severity lift P0s, dependents lift critical-path work, and drag
    // position / pin stay as human overrides.
    let ids = ranked_candidates(conn, session, now, fresh_cut, reclaim_cut);
    // DELEGATED-ONLY PICKUP (2026-09-30, goal-spec-12 orchestration). An
    // implementation worker under an orchestrator filed defects it found onto
    // its OWN board (gs12-mvs GM-9, gs12-compute GC-13/14), and with pickup on,
    // dispatch would hand those back to it as work nobody assigned.
    // AMUX_PICKUP_DELEGATED_ONLY=1 (worker > group > global) restricts pickup to
    // cards another lane requested (`requested_by` set), so the orchestrator
    // stays the only source of assignments. Default off: every other lane is
    // unchanged.
    let ids = if delegated_only_pickup(session) {
        let (kept, withheld): (Vec<String>, Vec<String>) = ids.into_iter().partition(|id| {
            bs::get_issue(conn, id)
                .ok()
                .flatten()
                .and_then(|r| r.requested_by)
                .is_some_and(|by| !by.trim().is_empty() && by != session)
        });
        if !withheld.is_empty() {
            tracing::info!(session, withheld = ?withheld, kept = kept.len(), measured = true,
                n_considered = kept.len() + withheld.len(), verdict = "pickup_withheld_undelegated",
                "delegated-only pickup: cards this lane filed for itself are not dispatched to it");
        }
        kept
    } else {
        ids
    };
    if ids.is_empty() {
        // Name the aged-out cards rather than reporting an empty queue: the
        // freshness gate silently withholds stale todos, and "nothing
        // dispatchable" read identically to "no cards" before this (AMUX-3779).
        let aged = stale_gate_excluded_todos(conn, session, fresh_cut);
        let days = pickup_freshness_s() / 86400;
        let aged_note = if aged > 0 {
            format!(
                "; {aged} todo card(s) aged past the {days}d freshness window — \
                 touch or re-file to re-enable"
            )
        } else {
            String::new()
        };
        let freshness_note = if days > 0 {
            format!(", stale >{days}d")
        } else {
            String::new()
        };
        let cooldown_s = reclaim_cooldown_s();
        let cooldown = if cooldown_s >= 3600.0 {
            format!("{:.1}h", cooldown_s / 3600.0)
        } else {
            format!("{:.0}m", cooldown_s / 60.0)
        };
        // OPT-IN BACKLOG DRAIN (AMUX-4055). The todo query is empty, so no card
        // is even eligible for the refusal guards below. If candidates exist,
        // we inspect them first and use this same drain arm only after every
        // one proves unclaimable; runnable todo always keeps priority.
        //
        // Promotes ONE card to `todo` rather than claiming it into `doing`
        // directly, so the card takes the ordinary path and the board still
        // reads backlog -> todo -> doing. The next tick claims it through the
        // same gates as anything else; nothing here bypasses them.
        //
        // tailspin is the specimen: 21 backlog, 4 needsyou, 0 todo, a free
        // WIP cap, and `backlog.drain_nudge` fired three times without the lane
        // acting on it. The nudge is advisory by design; this is the arm for an
        // owner who would rather it just happen.
        let drain_on = dispatch_backlog_when_idle(session);
        if let Some(pickup) = backlog_drain_pickup(conn, session, now, 0, continuation_gate) {
            return pickup;
        }
        // SAY WHY THE DRAIN DID NOT FIRE, in the line someone already reads.
        //
        // Without this the trace says `no-eligible-card` and never mentions that
        // a drain was considered and declined, so "I turned auto-drain on and
        // nothing happened" has no answer anywhere in the product. The owner asked
        // three times in one morning; the third time the answer was that all 20
        // of tailspin's backlog cards sat inside the 24h parked-trigger
        // window, the oldest by 2.3 hours. That is a fine answer and it was
        // nowhere to be found (ethos rule 4).
        //
        // Reports the SPLIT, not a total: "20 backlog" reads as work being
        // ignored, while "20 backlog, 20 parked on a live trigger" reads as a
        // lane whose queue is genuinely waiting, and those call for opposite
        // responses.
        let drain_note = {
            let parked_total = backlog_by_type_count(conn, session);
            if parked_total == 0 {
                String::new()
            } else if !drain_on {
                format!(
                    " | drain: OFF ({parked_total} backlog card(s); enable with                      AMUX_DISPATCH_BACKLOG_WHEN_IDLE=1 on this worker, or the                      Auto-drain backlog toggle)"
                )
            } else {
                let free = drainable_backlog_count(conn, session, now);
                let parked = parked_total.saturating_sub(free);
                format!(
                    " | drain: ON but nothing drainable — {parked_total} backlog card(s),                      {parked} parked on a human or a live trigger (a source_ref re-verified                      inside {}h), {free} free",
                    SOURCE_REF_STALE_S / 3600
                )
            }
        };
        return Pickup::None {
            reason: "no-eligible-card",
            detail: format!(
                "queue holds nothing dispatchable (needs:you, archived, dormant, \
                 cards claimed in the last {cooldown} are exempt{freshness_note}){aged_note}{drain_note}"
            ),
        };
    }

    // REFUSAL GUARDS RUN INSIDE THE LOOP (py:14581, AMUX-2128): they used to
    // return, so one refusable card at the head of the queue stalled the entire
    // lane forever — 81 clean todos sat behind refusable heads when measured.
    let mut shells: Vec<(String, String)> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for id in &ids {
        let Ok(Some(row)) = bs::get_issue(conn, id) else {
            continue;
        };
        let blob_desc = format!("{}\n{}", row.desc, row.log.clone().unwrap_or_default());

        let blocking = deps_blocking(conn, &row);
        if !blocking.is_empty() {
            // Self-resolvable: all blockers are this session's own backlog cards.
            // Promote them immediately so pickup can succeed on the next pass —
            // the lane gets work without a nudge, and the log says why.
            let self_owned = self_owned_backlog_blockers(conn, &blocking, session);
            if !self_owned.is_empty() && self_owned.len() == blocking.len() {
                return Pickup::PromoteDeps {
                    blocked_card: id.clone(),
                    promoted: self_owned,
                };
            }
            skipped.push(format!("{id} blocked by {}", blocking.join(",")));
            continue;
        }
        // THE CONTINUATION GATE APPLIES TO THIS DOOR TOO (AMUX-3948, closing a
        // gap AMUX-3946 opened hours earlier).
        //
        // `claim_card` swaps todo->doing with a direct SQL CAS, so it never
        // passes the PATCH gate. A card with no `next_action` was therefore
        // refused when a lane ran `amux board doing`, and CLAIMED SILENTLY when
        // auto-pickup did it — same card, same lane, opposite answers, with the
        // automated path being the permissive one. That is AMUX-3929's shape
        // exactly: the gate held on the doors I checked and not on the one I
        // did not.
        //
        // Skipping rather than claiming is the honest arm. Pickup's whole
        // promise is "work it now", and a card that cannot say what to do next
        // is the one case where that prompt has nothing behind it.
        //
        // The skip is RECORDED in the trace, and /api/board/ready counts the
        // same population as `missing_continuation`, so a lane that goes quiet
        // because of this can find out why in one request instead of looking
        // idle for no visible reason.
        if continuation_gate
            && bs::continuation_verdict(row.next_action.as_deref().unwrap_or(""))
                != bs::ContinuationVerdict::Ok
        {
            skipped.push(format!("{id} has no next_action (continuation gate)"));
            continue;
        }
        if bs::is_capture_shell(&row) {
            shells.push((id.clone(), row.title.chars().take(70).collect()));
            skipped.push(format!("{id} — capture shell"));
            continue;
        }
        let lower = format!("{}\n{}", row.title, blob_desc).to_lowercase();
        if let Some(op) = irreversible_op(&lower) {
            skipped.push(format!(
                "{id} declined — names an irreversible operation ('{op}')"
            ));
            continue;
        }
        let prompt = pickup_prompt(conn, session, &row);
        return Pickup::Claim {
            card: id.clone(),
            prompt,
        };
    }

    // Every candidate was refused. If the refusals were capture shells, dispatch
    // ONE decompose instruction instead of going silent; irreversible-op
    // declines stay silent, because those need a human.
    if !shells.is_empty() {
        let listed: Vec<(String, String)> = shells.iter().take(8).cloned().collect();
        let list = listed
            .iter()
            .map(|(id, t)| format!("  {id} — {}", quoted_card_text(t, id)))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!(
            "[amux auto-pickup] Your queue's next {} card(s) are captured prompts or journals \
             — not dispatchable as-is:\n{list}\n\
             Decompose each into real cards (one honest unit of work per card, correct type), \
             carry the content over, then discard the shell. Auto-pickup will work the real \
             cards at your next idle.\n\
             PATCH THESE IDS SPECIFICALLY. Do not sweep whatever is open and do not write one \
             outcome onto several cards: each carries its own, or the ledger records work \
             against the wrong unit.",
            shells.len()
        );
        return Pickup::Decompose {
            ids: listed.into_iter().map(|(id, _)| id).collect(),
            text,
        };
    }
    // A todo row can exist yet be unclaimable (for example, waiting on a
    // human-owned dependency). Once every todo candidate has been honestly
    // refused, continue the opted-in lane with independent backlog rather than
    // letting the blocked row shadow that work forever.
    if let Some(pickup) = backlog_drain_pickup(conn, session, now, skipped.len(), continuation_gate)
    {
        return pickup;
    }
    Pickup::None {
        reason: "all-candidates-refused",
        detail: skipped.join("; "),
    }
}

// ---------------------------------------------------------------------------
// Verify nudge — option B (idle session) + option A (batched daily)
// ---------------------------------------------------------------------------

/// The SQL fragment excluding types for which `verified` is meaningless,
/// DERIVED from `verified_is_meaningful` rather than hand-listed.
///
/// AMUX-2825 names calling that predicate as non-negotiable, and the shipped
/// nudge (fe44d61) did not call it once: it selected every `done` card
/// regardless of type. Measured on the live board, 299 of 1162 agent-owned
/// done cards — 25%, across 36 lanes — are doc/chore/investigation/research/
/// escalation/watch, which ship nothing and so have no production to confirm
/// in. Nagging a lane to verify those is precisely the make-work AMUX-2816's
/// narrowing removed, re-created one tier down.
///
/// NOT IN rather than IN, deliberately: `issues.type` holds values outside the
/// enum (10 cards are typed `bug` today). An IN-list would silently drop them;
/// NOT IN keeps an unknown type verifiable, which matches how the rest of this
/// file treats it (`COALESCE(type,'code')`). Unknown defaults to code-like.
fn unverifiable_types_sql() -> String {
    let names: Vec<String> = amux_core::board::ItemType::ALL
        .iter()
        .filter(|t| !amux_core::board::verified_is_meaningful(**t))
        .map(|t| format!("'{}'", t.as_str()))
        .collect();
    format!("AND COALESCE(type,'code') NOT IN ({})", names.join(","))
}

/// The SQL fragment excluding cards parked on a human.
///
/// The nudge's own closing line tells the session that a card it cannot verify
/// "should be tagged `needs:you` so they surface in the owner digest rather than
/// sitting here indefinitely" — but neither query below ever looked at
/// `issue_tags`, so taking that escape did not exit the loop. AEAB-5 carried the
/// tag for two days and was nudged anyway; the sanctioned compliance path was
/// unwalkable, which is ethos rule 6.
///
/// It also double-nags: the `needsyou.renag` job in this same file already
/// chases the HUMAN on these cards every 3d. Nudging the agent too asks the one
/// party who cannot answer.
///
/// Same `LIKE 'needs:you%'` form as `select_pickup`, deliberately — a sub-tagged
/// ask (`needs:you:decision`) must not slip past, and the two loops must never
/// disagree about which cards are human-blocked.
fn needs_human_sql() -> &'static str {
    "AND NOT EXISTS (SELECT 1 FROM issue_tags t WHERE t.issue_id=issues.id \
     AND lower(t.tag) LIKE 'needs:you%')"
}

/// Verification reacts to output/contract changes, never heartbeat revisions.
fn verification_contract(conn: &Connection, id: &str) -> rusqlite::Result<Option<String>> {
    use sha2::{Digest, Sha256};
    let Some(row) = bs::get_issue(conn, id)? else {
        return Ok(None);
    };
    let gate = bs::effective_gate_configured(conn, &row, TaskStatus::Verified);
    let human_hold = row
        .tags
        .iter()
        .any(|t| t.to_ascii_lowercase().starts_with("needs:you"));
    let mut state = json!([
        row.id,
        row.session,
        row.status,
        row.item_type,
        row.archived,
        row.owner_type,
        human_hold,
        row.acceptance_criteria,
        row.evidence,
        gate
    ]);
    // A merge can satisfy the final prerequisite without editing the card.
    // Keep ordinary-worker signatures unchanged and ignore integration retry
    // timestamps, so deploying/retrying this fix cannot wake the whole fleet.
    if let Some(head) = row
        .session
        .as_deref()
        .map(|worker| crate::fanout_workspace::integrated_head(conn, worker))
        .transpose()?
        .flatten()
    {
        state
            .as_array_mut()
            .unwrap()
            .push(json!({"integrated_head":head}));
    }
    Ok(Some(format!(
        "{:x}",
        Sha256::digest(state.to_string().as_bytes())
    )))
}

// VERIFICATION BUDGET (owner, 2026-12-14: "update amux to make the board
// automation more efficient"). An idle worker was offered batch after batch
// of its done cards to re-verify, the next one as soon as it moved one card:
// mixpeek-frustrations re-checked hundreds of old cards a day, $656 a day of
// API-equivalent turns (token audit, 12-14). Two limits, each a scoped
// setting (worker > group > global):
// - AMUX_VERIFY_BATCHES_PER_DAY (default 2; 0 turns verification off): how
//   many verification batches a worker is offered in 24 h.
// - AMUX_VERIFY_MAX_AGE_DAYS (default 14; 0 = no limit): only cards finished
//   that recently are offered, newest first. A card with no recorded finish
//   time is still offered.
pub(crate) const VERIFY_BATCHES_KEY: &str = "AMUX_VERIFY_BATCHES_PER_DAY";
pub(crate) const VERIFY_MAX_AGE_KEY: &str = "AMUX_VERIFY_MAX_AGE_DAYS";
const VERIFY_BATCHES_DEFAULT: i64 = 2;
const VERIFY_MAX_AGE_DEFAULT_DAYS: f64 = 14.0;

fn scoped_number(session: &str, key: &str) -> Option<f64> {
    crate::environment::resolve(crate::environment::Scope::Lane(session), key)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
}
pub(crate) fn verify_batches_per_day(session: &str) -> i64 {
    scoped_number(session, VERIFY_BATCHES_KEY).map(|v| v as i64).unwrap_or(VERIFY_BATCHES_DEFAULT)
}
/// The SQL that keeps a card's finish time inside the age limit (empty when
/// there is no limit). Shared by the selector and the count.
fn verify_age_sql(session: &str, now: f64) -> String {
    let days = scoped_number(session, VERIFY_MAX_AGE_KEY).unwrap_or(VERIFY_MAX_AGE_DEFAULT_DAYS);
    if days <= 0.0 {
        return String::new();
    }
    format!(" AND (closed_at IS NULL OR closed_at > {}) ", (now - days * 86_400.0) as i64)
}
/// Whether the daily budget stops this batch, and why. A batch that only
/// re-offers cards already offered before is a RE-CHECK of new output (the
/// card's verification contract changed, e.g. a newly integrated head), not the
/// old-card churn the budget exists for, so it is exempt.
fn verify_budget_refusal(conn: &Connection, session: &str, now: f64, cards: &[(String, String, String)], total: i64) -> Option<String> {
    let budget = verify_batches_per_day(session);
    let offered_before: std::collections::HashSet<String> = conn
        .prepare("SELECT data FROM session_events WHERE session=?1 AND type='verify.nudge' AND ts>?2")
        .and_then(|mut st| {
            st.query_map(rusqlite::params![session, now - VERIFY_NUDGE_COOLDOWN_S], |r| r.get::<_, String>(0))
                .map(|rows| rows.flatten().collect::<Vec<_>>())
        })
        .unwrap_or_default()
        .iter()
        .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
        .flat_map(|v| v.get("cards").and_then(Value::as_array).cloned().unwrap_or_default())
        .filter_map(|id| id.as_str().map(str::to_string))
        .collect();
    let recheck = !cards.is_empty() && cards.iter().all(|(id, _, _)| offered_before.contains(id));
    if recheck && budget > 0 {
        return None;
    }
    let today = verify_batches_today(conn, session, now);
    if today < budget {
        return None;
    }
    Some(if budget == 0 {
        format!("verification is off for this worker ({VERIFY_BATCHES_KEY}=0)")
    } else {
        format!("{today} verification batch(es) in the last 24 h, the daily budget ({VERIFY_BATCHES_KEY}={budget}); {total} done card(s) wait")
    })
}

fn verify_batches_today(conn: &Connection, session: &str, now: f64) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM session_events WHERE session=?1 AND type='verify.nudge' AND ts>?2",
        rusqlite::params![session, now - 86_400.0],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// Hold an unchanged verification batch, but immediately offer the next batch
/// after the worker makes terminal progress in the previous one. Previously
/// one unresolved card starved every unoffered card for a day. Selection excludes
/// recently offered cards, so partial progress cannot repeat the same held work.
fn verify_batch_pending(conn: &Connection, session: &str, now: f64) -> bool {
    let previous: Option<String> = conn.query_row(
        "SELECT data FROM session_events WHERE session=?1 AND type='verify.nudge' AND ts>?2 ORDER BY ts DESC,id DESC LIMIT 1",
        rusqlite::params![session, now - VERIFY_NUDGE_COOLDOWN_S], |r| r.get(0),
    ).optional().ok().flatten();
    let Some(previous) = previous else {
        return false;
    };
    let data: Value = serde_json::from_str(&previous).unwrap_or(Value::Null);
    let Some(cards) = data
        .get("cards")
        .and_then(Value::as_array)
        .filter(|ids| !ids.is_empty())
    else {
        return true; // Legacy event has no identity; retain its bounded cooldown.
    };
    cards.iter().all(|id| {
        let Some(id) = id.as_str() else { return true };
        let Some(previous) = data
            .get("contracts")
            .and_then(|v| v.get(id))
            .and_then(Value::as_str)
        else {
            // Legacy batches did not record the gate they asked for. Re-measure
            // once; subsequent batches retain a fingerprint and stay bounded.
            return false;
        };
        match verification_contract(conn, id) {
            Ok(Some(current)) => current == previous,
            Ok(None) => false,
            Err(_) => true, // Unreadable is not permission to spend a turn.
        }
    })
}

/// Cards in `done` that this session could verify. Returns (id, title, type)
/// tuples, capped at 8 for prompt brevity.
fn done_verify_candidates(conn: &Connection, session: &str) -> Vec<(String, String, String)> {
    let measured = (|| -> rusqlite::Result<Vec<(String, String, String)>> {
        let mut recent = conn.prepare(
            "SELECT data FROM session_events WHERE session=?1 AND type='verify.nudge' AND ts>?2",
        )?;
        let history = recent
            .query_map(
                rusqlite::params![session, now_f64() - VERIFY_NUDGE_COOLDOWN_S],
                |r| r.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut offered = std::collections::HashSet::new();
        for raw in history {
            if let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&raw) {
                if let Some(contracts) = data.get("contracts").and_then(Value::as_object) {
                    for (id, signature) in contracts {
                        if let Some(signature) = signature.as_str() {
                            offered.insert((id.clone(), signature.to_string()));
                        }
                    }
                }
            }
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT id,title,COALESCE(type,'code') FROM issues WHERE session=?1 AND status='done' \
             AND deleted IS NULL AND COALESCE(archived,0)=0 AND owner_type='agent' {} {} {} \
             ORDER BY COALESCE(closed_at, 0) DESC, updated ASC, id ASC",
            unverifiable_types_sql(), needs_human_sql(), verify_age_sql(session, now_f64())))?;
        let rows = stmt.query_map([session], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut selected = Vec::new();
        for row in rows {
            let row = row?;
            if verification_contract(conn, &row.0)?
                .is_some_and(|signature| !offered.contains(&(row.0.clone(), signature)))
            {
                selected.push(row);
                if selected.len() == 8 {
                    break;
                }
            }
        }
        Ok(selected)
    })();
    measured.unwrap_or_else(|error| {
        tracing::warn!(session,measured=false,n_considered=0,%error,verdict="verification_selection_unmeasured",
            "verification selection failed; no worker turn queued");
        Vec::new()
    })
}

/// Total count of done cards for this session (for the "and N more" line).
fn done_card_count(conn: &Connection, session: &str) -> i64 {
    // SAME predicate as the selector, including the type filter AND the
    // needs:you exclusion. These two feed the "... and N more" arithmetic; if
    // they diverge the prompt states a total its own list cannot account for.
    conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM issues WHERE session=?1 AND status='done' \
             AND deleted IS NULL AND COALESCE(archived,0)=0 AND owner_type='agent' {} {} {}",
            unverifiable_types_sql(),
            needs_human_sql(),
            verify_age_sql(session, now_f64())
        ),
        rusqlite::params![session],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// The lanes AMUX_MAX_CONCURRENT_ACTIVE counts: a live `doing` card. Deleted
/// and archived cards were counted too, so the fleet read "49 workers already
/// active (cap 10)" and dispatch stopped for every lane, including owner
/// commands staged on forced-adherence lanes (2026-10-28, MSG-99658).
pub(crate) fn concurrent_active_lanes(conn: &Connection) -> BTreeSet<String> {
    let Ok(mut st) = conn.prepare(
        "SELECT DISTINCT session FROM issues WHERE status = 'doing' AND session IS NOT NULL AND session != '' \
         AND deleted IS NULL AND COALESCE(archived, 0) = 0",
    ) else {
        return BTreeSet::new();
    };
    st.query_map([], |r| r.get::<_, String>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

/// The cap limits how many lanes are active, not the work inside a lane that
/// already is: an active lane is never skipped, and a new one is only while
/// the count is at the cap. `max` 0 turns the cap off.
pub(crate) fn concurrent_cap_blocks(lane: &str, active: &BTreeSet<String>, max: u64) -> bool {
    max > 0 && !active.contains(lane) && active.len() as u64 >= max
}

/// Build the batched verify-nudge prompt.
fn verify_nudge_text(cards: &[(String, String, String)], total: i64) -> String {
    let mut lines: Vec<String> = cards
        .iter()
        .map(|(id, title, typ)| {
            let t: String = title.chars().take(70).collect();
            format!("  {id} [{typ}] {t}")
        })
        .collect();
    if total > cards.len() as i64 {
        lines.push(format!("  ... and {} more", total - cards.len() as i64));
    }
    let list = lines.join("\n");
    format!(
        "[amux verification] No executable work is currently queued; {total} runtime-changing \
         outcomes still need verification. This batch contains up to eight oldest unoffered cards:\n\n\
         {list}\n\n\
         Read GET /api/board/contract?card=<id> for each current gate. Reproduce the result from \
         actual output assets, record the checks and results, and advance to verified only when \
         every criterion holds. Own the remaining implementation, integration and verification \
         on this board. If a card was superseded, record the canonical survivor and evidence \
         before retiring it. Do not fabricate completion or another worker's sign-off.\n\n\
         Use Needs You only for the configured authorization categories. Preserve actual access \
         restrictions and explicit owner holds, record the precise blocker, and continue \
         independent work. Record a disposition for each offered card so one unresolved outcome \
         does not strand the rest. Full inventory: GET /api/board?session=<your-worker>&status=done&done_limit=0."
    )
}

/// Stale backlog cards for this session: id, title, age in days.
fn stale_backlog_candidates(
    conn: &Connection,
    session: &str,
    now: i64,
) -> Vec<(String, String, i64)> {
    let cutoff = now - BACKLOG_STALE_AGE_S;
    conn.prepare(
        &format!("SELECT id, title, created FROM issues \
         WHERE session=?1 AND status='backlog' AND deleted IS NULL \
         AND COALESCE(archived,0)=0 AND owner_type='agent' \
         AND {} \
         AND created < ?2 \
         ORDER BY created ASC LIMIT 10", not_in_triage_sql("issues.id")),
    )
    .and_then(|mut st| {
        st.query_map(rusqlite::params![session, cutoff], |r| {
            let created: i64 = r.get(2)?;
            let age_days = (now - created) / 86400;
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, age_days))
        })
        .map(|rows| rows.flatten().collect())
    })
    .unwrap_or_default()
}

/// One selection supplies the nudge denominator, display and escalation input.
/// Reuse dispatch eligibility, including parked causes, needs:you, captures,
/// recent claims and dependencies. Truncate only the rendered list, never count.
fn backlog_nudge_population(
    conn: &Connection,
    session: &str,
    now: i64,
) -> rusqlite::Result<Vec<(String, String, i64)>> {
    let result = (|| {
        let considered: i64 = conn.query_row(
            "SELECT COUNT(*) FROM issues WHERE session=?1 AND status='backlog' \
             AND deleted IS NULL AND COALESCE(archived,0)=0 AND owner_type='agent'",
            [session], |row| row.get(0),
        )?;
        let cards: Vec<_> = drainable_backlog_rows(conn, session, now as f64)?
            .into_iter()
            .map(|row| (row.id, row.title, (now - row.created) / 86400))
            .collect();
        if considered > 0 {
            tracing::info!(
                marker = "backlog_nudge_population",
                session,
                measured = true,
                n_considered = considered,
                eligible = cards.len(),
                excluded = considered.saturating_sub(cards.len() as i64),
                listed = cards.len().min(8),
                "backlog nudge uses one eligibility population"
            );
        }
        Ok(cards)
    })();
    if let Err(error) = &result {
        tracing::warn!(marker = "backlog_nudge_population_unmeasured", session, measured = false,
            n_considered = 0, why_unmeasured = %error, "backlog nudge read failed; no empty-success verdict");
    }
    result
}

#[cfg(test)]
fn backlog_candidates(conn: &Connection, session: &str, now: i64) -> Vec<(String, String, i64)> {
    backlog_nudge_population(conn, session, now)
        .unwrap()
        .into_iter()
        .take(8)
        .collect()
}

/// The idle-drain prompt: a lane is doing nothing while it holds a backlog. The
/// action is the WORKER'S to choose (which cards, in what order) — amux only
/// surfaces the stall (D1 exit: the model drives, the harness reports).
fn backlog_drain_text(cards: &[(String, String, i64)], drainable: i64) -> String {
    let mut list = cards
        .iter()
        .map(|(id, title, _)| {
            let t: String = title.chars().take(70).collect();
            format!("  {id}  {t}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    if drainable > cards.len() as i64 {
        list.push_str(&format!(
            "\n  ... and {} more eligible card(s)",
            drainable - cards.len() as i64
        ));
    }
    // `drainable` is the DRAINABLE count (source_ref-parked, dormant and epic
    // cards already excluded — same predicate as the list), NOT the raw backlog.
    // Ask for a batch proportional to it: a lane idle on 200 cards should pull a
    // real handful, not one (owner: "backlog across EVERY worker turns into
    // work"). Bounded 3..10 so the worker is never asked to bite off more than it
    // can honestly triage.
    let batch = (drainable / 10).clamp(3, 10);
    let stale_h = SOURCE_REF_STALE_S / 3600;
    format!(
        "[amux] You are idle with {drainable} drainable card(s) in `backlog` and nothing in \
         `todo` or `doing`. board-drive only dispatches `todo`, so this queue will not move \
         on its own — you have to pull from it.\n\n\
         {list}\n\n\
         Pull the next ~{batch} actionable card(s) into `todo` (they get dispatched) or \
         straight to `doing` and start, and for anything that is blocked, done, or no longer \
         relevant, say so and move it (review / done / archive). A card genuinely parked on a \
         condition (a dependency, an owner decision, a dedicated focused turn) belongs in \
         `backlog` WITH a trigger: `amux board <status> <id> --trigger \"what unblocks it\"` \
         records the condition and EXCLUDES the card from this nudge for {stale_h}h, so escalation \
         counts only un-parked work — reach for it instead of leaving a parked card to be \
         re-listed. That exclusion EXPIRES: a trigger you have not re-confirmed in {stale_h}h is \
         treated as un-set and the card returns here, because a trigger is a claim someone is \
         still watching for the condition, not a permanent opt-out. If it is still genuinely \
         blocked, re-run `--trigger` to refresh it; if not, act on the card. Do not leave the \
         whole backlog sitting while you idle — drain it. This nudge repeats faster the larger \
         your DRAINABLE backlog is, until it moves."
    )
}

fn stale_backlog_count(conn: &Connection, session: &str, now: i64) -> i64 {
    let cutoff = now - BACKLOG_STALE_AGE_S;
    conn.query_row(
        "SELECT COUNT(*) FROM issues WHERE session=?1 AND status='backlog' \
         AND deleted IS NULL AND COALESCE(archived,0)=0 AND owner_type='agent' \
         AND created < ?2",
        rusqlite::params![session, cutoff],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

fn backlog_triage_text(cards: &[(String, String, i64)], total: i64, total_backlog: i64) -> String {
    let mut lines: Vec<String> = cards
        .iter()
        .map(|(id, title, age)| {
            let t: String = title.chars().take(65).collect();
            format!("  {id} ({age}d old) {t}")
        })
        .collect();
    if total > cards.len() as i64 {
        lines.push(format!(
            "  ... and {} more stale",
            total - cards.len() as i64
        ));
    }
    let list = lines.join("\n");
    format!(
        "[amux] You have {total_backlog} cards in `backlog`, {total} of which are over \
         14 days old and have not been triaged.\n\n\
         {list}\n\n\
         For each card:\n\
         - If the work is DONE, SUPERSEDED, or NO LONGER RELEVANT: archive it \
         with a note (`amux board archive <id>`).\n\
         - If it is still ACTIONABLE and you should work on it: move it to \
         `todo` so the board-drive loop can assign it.\n\
         - If it NEEDS A HUMAN DECISION: tag it `needs:you`.\n\n\
         A backlog that only grows is not a queue, it is a log. Triage is the \
         difference."
    )
}

// ---------------------------------------------------------------------------
// Continue nudge — for workers that should never stop
// ---------------------------------------------------------------------------

/// Outstanding non-terminal cards for a session: (blocked_count, done_count,
/// blocked_cards [(id, title)], done_cards [(id, title)]).
/// A card's `(status, depends_on)`, or `None` when the id does not resolve.
/// Named rather than inlined so the walk's signature says what it reads.
type CardLink = Option<(String, Vec<String>)>;

/// How far up a `depends_on` chain to look before giving up. Generous: the
/// deepest live chain is 3 hops (MG-1356 -> MG-1355 -> MG-1354 -> MG-1369).
const DEPENDS_ON_MAX_DEPTH: usize = 12;

/// Does this blocked card's `depends_on` chain root in a card that is waiting on
/// the human? Returns that card's id.
///
/// AMUX-3775, reported by mixpeek-general after the SAME seven cards were
/// surfaced four times in one session. The nudge asks a lane to "re-assess each
/// blocker", the lane does, nothing has moved because the root is waiting on
/// The owner, and the nudge fires again identically. Complying buys nothing, which
/// selects against complying, and then a card that genuinely DID unblock goes
/// unnoticed. The relationship was already in the data; nothing walked it.
///
/// Pure, over a lookup, so the walk has cells without a database. `lookup`
/// returns `(status, depends_on)` or `None` for an id that does not resolve.
///
/// A DANGLING OR CYCLIC CHAIN IS NOT HUMAN-BLOCKED. Both return `None`, which
/// leaves the card in the ordinary nudge — the honest default, since a chain
/// this cannot follow is a chain it has learned nothing about. Treating an
/// unresolvable id as "waiting on the owner" would silence a card nobody is waiting
/// on, which is the failure this fix exists to avoid in the other direction.
fn human_blocked_root(
    start: &str,
    lookup: &dyn Fn(&str) -> CardLink,
    max_depth: usize,
) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    let mut frontier = vec![start.to_string()];
    for _ in 0..max_depth {
        let mut next = Vec::new();
        for id in frontier {
            if !seen.insert(id.clone()) {
                continue;
            }
            let Some((status, deps)) = lookup(&id) else {
                continue;
            };
            // The START card is `blocked`, not `needsyou`; only an ANCESTOR
            // counts. Checking the start would make any card a lane retyped to
            // needsyou silence itself.
            if id != start && status == "needsyou" {
                return Some(id);
            }
            next.extend(deps);
        }
        if next.is_empty() {
            return None;
        }
        frontier = next;
    }
    None
}

#[allow(clippy::type_complexity)]
/// `done` cards carry their REVIEWER (AMUX-3561): whether a card can be moved
/// toward `verified` by the lane that owns it depends entirely on whether a peer
/// is named, so the nudge cannot ask honestly without it.
fn outstanding_work(
    conn: &Connection,
    session: &str,
) -> (
    i64,
    i64,
    Vec<(String, String)>,
    Vec<(String, String, String)>,
    Vec<(String, String, String)>,
) {
    let query = |status: &str| -> (i64, Vec<(String, String)>) {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM issues WHERE session=?1 AND status=?2 \
                 AND deleted IS NULL AND COALESCE(archived,0)=0 AND owner_type='agent'",
                rusqlite::params![session, status],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let cards: Vec<(String, String)> = conn
            .prepare(
                "SELECT id, title FROM issues WHERE session=?1 AND status=?2 \
                 AND deleted IS NULL AND COALESCE(archived,0)=0 AND owner_type='agent' \
                 ORDER BY updated DESC LIMIT 8",
            )
            .and_then(|mut st| {
                st.query_map(rusqlite::params![session, status], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        (count, cards)
    };
    // BLOCKED IS PARTITIONED, not counted (AMUX-3775). Every blocked card is
    // fetched rather than the first 8, because the split has to be exact: "7
    // blocked" over one listed line is worse than either honest number. Blocked
    // counts are small (the reporting lane's own worst case was 7).
    let all_blocked: Vec<(String, String)> = conn
        .prepare(
            "SELECT id, title FROM issues WHERE session=?1 AND status='blocked' \
             AND deleted IS NULL AND COALESCE(archived,0)=0 AND owner_type='agent' \
             ORDER BY updated DESC",
        )
        .and_then(|mut st| {
            st.query_map(rusqlite::params![session], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    let lookup = |id: &str| -> CardLink {
        conn.query_row(
            "SELECT status, COALESCE(depends_on,'') FROM issues WHERE id=?1 AND deleted IS NULL",
            rusqlite::params![id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .ok()
        .map(|(status, deps)| {
            (status, serde_json::from_str::<Vec<String>>(&deps).unwrap_or_default())
        })
    };
    let mut blocked: Vec<(String, String)> = Vec::new();
    let mut human_blocked: Vec<(String, String, String)> = Vec::new();
    for (id, title) in all_blocked {
        match human_blocked_root(&id, &lookup, DEPENDS_ON_MAX_DEPTH) {
            Some(root) => human_blocked.push((id, title, root)),
            None => blocked.push((id, title)),
        }
    }
    let bc = blocked.len() as i64;
    blocked.truncate(8);
    let (dc, done_plain) = query("done");
    let done: Vec<(String, String, String)> = done_plain
        .into_iter()
        .map(|(id, title)| {
            let rv = conn
                .query_row(
                    "SELECT COALESCE(reviewer,'') FROM issues WHERE id=?1",
                    rusqlite::params![id],
                    |r| r.get::<_, String>(0),
                )
                .unwrap_or_default();
            (id, title, rv.trim().to_string())
        })
        .collect();
    (bc, dc, blocked, done, human_blocked)
}

/// The `{blocked, done}` the LAST continue-nudge reported for this lane, or
/// None if it has never fired (or the row is unreadable, which must re-arm
/// rather than suppress — a nudge that goes silent on a parse error is the
/// failure this whole card is about, one layer down).
///
/// Extracted so it can be TESTED. Inline in the scan loop it was unreachable
/// from a test, which is exactly how the un-terminated version shipped.
#[cfg(test)]
mod continue_nudge_ask_tests {
    use super::continue_nudge_text;

    #[test]
    fn continuation_reads_current_contract_instead_of_inventing_foreign_review_debt() {
        for reviewer in ["", "peer-lane"] {
            let done = vec![("D-1".into(), "shipped outcome".into(), reviewer.into())];
            let text = continue_nudge_text(0, 1, &[], &done, &[]);
            assert!(text.contains("/api/board/contract?card=<id>"));
            assert!(text.contains("Done is terminal for non-runtime outcomes"));
            assert!(
                text.contains("code, ops, blocker and tripwire outcomes still require verified")
            );
            assert!(
                !text.contains("amux board reviewer") && !text.contains("blocked on someone else")
            );
            assert!(
                text.contains("actual results") && text.contains("explicit authorization holds")
            );
            assert!(text.contains("D-1"));
        }
    }
}

fn last_continue_nudge_counts(conn: &Connection, lane: &str) -> Option<(i64, i64)> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT data FROM session_events WHERE session=?1 \
             AND type='continue.nudge' ORDER BY ts DESC LIMIT 1",
            rusqlite::params![lane],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten();
    let v: serde_json::Value = serde_json::from_str(&raw?).ok()?;
    Some((v.get("blocked")?.as_i64()?, v.get("done")?.as_i64()?))
}

fn continue_nudge_text(
    blocked_count: i64,
    done_count: i64,
    blocked: &[(String, String)],
    done: &[(String, String, String)],
    human_blocked: &[(String, String, String)],
) -> String {
    let mut sections = Vec::new();

    if !blocked.is_empty() {
        let mut lines: Vec<String> = blocked
            .iter()
            .map(|(id, title)| {
                let t: String = title.chars().take(65).collect();
                format!("  {id} {t}")
            })
            .collect();
        if blocked_count > blocked.len() as i64 {
            lines.push(format!(
                "  ... and {} more",
                blocked_count - blocked.len() as i64
            ));
        }
        sections.push(format!(
            "{blocked_count} blocked card(s) — re-assess each blocker. If the \
             upstream fix landed or you can now measure it, move it to `todo` and \
             work it. If genuinely still blocked, leave it but ensure the blocker \
             is named in the desc.\n{}",
            lines.join("\n")
        ));
    }

    // REPORTED, NOT ASKED (AMUX-3775). These are excluded from the re-assess ask
    // because their chain roots in a card waiting on the human, so re-assessing
    // them cannot change anything and asking again every cycle is what taught
    // the reporting lane to ignore the nudge. They are still NAMED, with the
    // root, because silently dropping them would replace a nudge that cannot be
    // satisfied with a count that cannot be trusted (ethos rule 1).
    if !human_blocked.is_empty() {
        let mut roots: Vec<&str> = human_blocked.iter().map(|(_, _, r)| r.as_str()).collect();
        roots.sort_unstable();
        roots.dedup();
        sections.push(format!(
            "{} blocked card(s) NOT listed above: their depends_on chain roots in {} \
             ({}), which is waiting on the human. Nothing for you to do — do not \
             re-assess these, and do not retype them to `needsyou`, which would put \
             one decision in the owner's queue {} times and destroy the depends_on \
             link this exclusion reads.\n{}",
            human_blocked.len(),
            if roots.len() == 1 { "a card" } else { "cards" },
            roots.join(", "),
            human_blocked.len(),
            human_blocked
                .iter()
                .map(|(id, title, root)| {
                    let t: String = title.chars().take(55).collect();
                    format!("  {id} {t}   (-> {root})")
                })
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }

    if !done.is_empty() {
        let mut lines: Vec<String> = done
            .iter()
            .map(|(id, title, rv)| {
                let t: String = title.chars().take(65).collect();
                if rv.is_empty() {
                    format!("  {id} {t}   (no reviewer)")
                } else {
                    format!("  {id} {t}   (reviewer: {rv})")
                }
            })
            .collect();
        if done_count > done.len() as i64 {
            lines.push(format!("  ... and {} more", done_count - done.len() as i64));
        }
        let ask = format!(
            "{done_count} done card(s) remain. Read GET /api/board/contract?card=<id> for each \
             current gate and type. Done is terminal for non-runtime outcomes; \
             code, ops, blocker and tripwire outcomes still require verified. Own that verification: reproduce current output, record checks \
             and actual results, and advance only when every resolved criterion holds. A named \
             reviewer is context, not a reason to wait on another worker. Do not re-open work just \
             to notify a reviewer or fabricate a peer sign-off. If code has not shipped, satisfy \
             its actual merge/deployment gates first. Preserve explicit authorization holds."
        );
        sections.push(format!("{ask}\n{}", lines.join("\n")));
    }

    format!(
        "[amux auto-continue] Your todo queue is empty but you still have \
         outstanding work:\n\n{}\n\n\
         Complete each outcome through its type's terminal state. Own prerequisites on this board; \
         another worker's availability is not a dependency. Preserve actual access and authorization \
         restrictions, record a precise blocker when necessary, and continue independent work.",
        sections.join("\n\n")
    )
}

/// The opening literal of every auto-pickup prompt, and the seam the AMUX-3052
/// stale-pickup guard reads the card id out of (`session_verbs::pickup_card_id`
/// takes the first token after it).
///
/// IT IS A SHARED CONST BECAUSE A COMMENT WAS NOT ENOUGH. The old template said
/// "Claimed board card <ID> from your queue" and the parser held its own copy of
/// that wording, with a comment on BOTH sides saying to change them together.
/// 03ed2b6c shortened the prompt for token cost — a correct change, made with
/// that very comment three lines above the edit — and the parser was not
/// touched. From then on `pickup_card_id` returned None for every real pickup,
/// so the guard delivered 100% of stale pickups while its own unit tests, which
/// fed the RETIRED wording, stayed green. Interpolating the const means the
/// anchor cannot drift; `pickup_prompt_round_trips_through_the_stale_guard`
/// covers the rest of the shape.
pub(crate) const PICKUP_ANCHOR: &str = "[amux auto-pickup] Claimed ";

/// py:14713 — the claim prompt.
///
/// Provenance framing is load-bearing: card descs often embed quoted messages
/// (`[a -> b] ...`), and injected bare, such a quote reads as a live unstamped
/// inter-session message — the 2026-07-23 phantom, where a replayed desc got
/// attributed to a session as a fresh send.
/// The exit for "I genuinely cannot do this, and it is neither another lane's
/// work nor an the owner decision" (AF-579).
///
/// The pickup prompt named three exits and this was not among them, so a lane in
/// exactly that state had no sentence to follow. The obvious move, a bare
/// `backlog`, is the BACKLOG DRAIN'S INPUT on a lane that opted into draining:
/// `oldest_drainable_backlog` promotes the oldest backlog card the lane could
/// work, so the card returns and the remedy is the loop. Measured on backend:
/// six cards round-robinned indefinitely, all six plain backlog cards whose
/// triggers had aged out past AF-514's 24h ceiling.
///
/// The exits that actually survive the drain are the ones its own predicate
/// excludes: a fresh `--trigger`, and `blocked_on` via `amux board block`
/// (AF-516). Naming those is ethos rule 6 — walk the documented escape with the
/// sanctioned tooling and check that it comes out the other side.
fn decline_exit(session: &str) -> &'static str {
    decline_exit_text(dispatch_backlog_when_idle(session))
}

/// PURE, so the sentence is testable without the ambient switch.
///
/// The first cut read `dispatch_backlog_when_idle` inside the branch and its test
/// set the env var to get one lane each way. That does not work: the switch
/// resolves worker > group > global and read `true` for BOTH lanes here, so the
/// test fell through to a shape assertion common to both arms and proved nothing
/// about the choice. Splitting the decision from the lookup is the same
/// pure-comparator shape `invariants::checks` uses, for the same reason.
fn decline_exit_text(drains: bool) -> &'static str {
    if drains {
        " If you genuinely cannot do it and it is neither of those, park it with the \
         condition that would make it ready: `amux board backlog <ID> --trigger \
         \"<condition>\"`. A BARE `backlog` is not an exit on this lane, which drains \
         untriggered backlog cards straight back into pickup."
    } else {
        " If you genuinely cannot do it and it is neither of those, `amux board backlog \
         <ID>` parks it, and `--trigger \"<condition>\"` records what would make it ready."
    }
}

/// One paragraph of facts about the lane's rate, or nothing when it is keeping
/// up. Pure so the thresholds are tested. Names only tools that exist.
pub(crate) fn trend_note(t: &crate::runtime_jobs::board_drain::Trend) -> String {
    let behind = t.measured && t.verdict == "falling_behind" && t.net_7d >= 20;
    let slower = t.measured && t.slowdown;
    if !behind && !slower {
        return String::new();
    }
    let mut facts = vec![format!(
        "last 7 days {} cards opened and {} closed (net {:+})",
        t.opened_7d, t.closed_7d, t.net_7d
    )];
    if slower {
        facts.push(format!("last 24h {} closed against a {}/day average", t.closed_24h, t.closed_7d / 7));
    }
    format!(
        "\n\n[your board's trend] {}.{} How to cut it \
         down is your call. Tools you have: retire duplicates and cards that are not a unit of \
         work with `amux board discard <ID>`, and set AMUX_DISPATCH_BACKLOG_WHEN_IDLE=1 in your \
         scope so backlog is dispatched when todo empties.",
        facts.join("; "),
        if behind { " At this rate your board does not empty." } else { " Your close rate dropped sharply." }
    )
}

fn pickup_prompt(conn: &Connection, session: &str, row: &bs::IssueRow) -> String {
    // TELL THE LANE HOW DEEP THE QUEUE IS (py:14669, AMUX-2533). Pickup
    // described ONE card and never the queue, so a lane taking card 1 of 90
    // could not know there were 89 behind it: it scoped and decided one, went
    // idle, got the next, and repeated — 90 full cold-cache turns, routed into
    // the most expensive lane in the fleet. The fix is INFORMATION, not an
    // exemption: a "skip expensive lanes" rule would make cards silently
    // undispatchable with nothing saying so.
    let (qn, qoldest): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(MIN(updated),0) FROM issues WHERE session=?1 \
             AND status='todo' AND owner_type='agent' AND deleted IS NULL \
             AND COALESCE(archived,0)=0",
            rusqlite::params![session],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((0, 0));
    let mut qnote = String::new();
    if qn > 1 {
        let age_days = if qoldest > 0 {
            ((now_f64() as i64 - qoldest) / 86400).max(0)
        } else {
            0
        };
        let age = if age_days > 0 {
            format!(", oldest queued {age_days}d ago")
        } else {
            String::new()
        };
        qnote = format!("\n\n{qn} more card(s) are queued behind this one{age}.");
        // Only editorialise when the DEPTH is the problem. Below the threshold
        // the count is context; above it, grinding one-at-a-time is the wrong
        // shape and saying so is the whole point.
        if qn >= 10 {
            // The re-shape instruction MUST name its honest exits, or it
            // manufactures a decline loop (backend, 2026-08-11: 19 pickups in
            // an afternoon each ended `doing -> todo` with analysis appended
            // and nothing executed — a compliant reading of the old wording.
            // Every bounce armed the 24h reclaim cooldown, so the lane
            // triaged its whole queue into undispatchability in two hours
            // while reading as busy. The instruction and the failure were the
            // same action — the AMUX-2140 class.)
            // AF-579: "move not-ready cards to backlog" is the DRAIN'S INPUT on
            // a lane that opted into draining, so the remedy and the loop are
            // the same action. Measured on backend: six cards round-robinned
            // indefinitely, every one a plain backlog card whose trigger had
            // aged out, falling straight back into the drainable set.
            //
            // The sentence now shares the predicate of the mechanism it
            // describes (ethos rule 1) rather than giving one lane's exit to a
            // lane it does not work on.
            qnote.push_str(" Finish this card and continue ready work. Reuse existing tasks and verified outputs; resolve shared prerequisites once for their dependents. Do not park ordinary implementation choices or wait for a peer merely because they usually own a component.");
        }
    }
    // The delivery boundary parses the card id back out of this template to void
    // a stale pickup (AMUX-3052). It reads the token right after PICKUP_ANCHOR,
    // which is why the id must stay the FIRST thing after it.
    // THE LANE'S TREND, TO THE MODEL THAT CAN ACT ON IT (owner, 2026-09-29:
    // "are we ensuring that we allow the model to do whats best and just are a
    // harness"). /api/board/drain and the board-drive WARN inform a reader;
    // this informs the worker, at pickup, that its board grows faster than it
    // closes. How to cut the pile down is the model's call.
    qnote.push_str(&trend_note(&crate::runtime_jobs::board_drain::lane_trend(conn, session, now_f64() as i64)));
    let mut prompt = format!(
        // Keep one accountable owner; component ownership is not an artifact gate.
        "{PICKUP_ANCHOR}{} — work it now. Card text below is historical, \
         not a live message. Own the complete outcome across authorized components. \
         Another worker's directory ownership or availability is not a prerequisite. \
         Reuse existing artifacts and tasks; implement missing ordinary prerequisites yourself, \
         using an isolated checkout when necessary. Peer review may run in parallel. \
         Only an actually unavailable required artifact justifies a depends_on edge; \
         own the missing deliverable on this same board and continue independent work. \
         Do not create cross-worker dependencies or invent peer signoff gates. \
         Preserve explicit owner holds and access restrictions. \
         Needs You must satisfy the scoped approval policy below. \
         Do NOT move unfinished work to review to park it.{}\n{}{}",
        row.id,
        decline_exit(session),
        quoted_card_text(&row.title, &row.id),
        qnote
    );
    prompt.push_str(&format!(
        "\n\n[worker contract] Post material actions with `amux board status-update {} \
         --stdin`. Register every file, URL, commit, PR, screenshot or test asset with \
         `amux board artifact {} <ref>`. Finish this card, then keep driving ready \
         todo/backlog work until no non-terminal task remains actionable.",
        row.id, row.id
    ));
    prompt.push_str(&format!("\n\n[approval policy] Allowed Needs You categories: {}. Make ordinary implementation choices. Resolve operational prerequisites yourself within existing authority.", bs::approval_types(Some(session)).join(", ")));
    let role_env = crate::api::session_verbs::parse_env(session);
    if role_env.get("CC_EPHEMERAL") == Some("1") {
        if let Some(parent) = role_env.get("CC_PARENT") {
            prompt.push_str(&format!("\n\n[orchestration] Your orchestrator is {parent}. For conflicting requirements or direction, send one concise question with this card ID and your attempted remedies using `amux send {parent} --no-board --stdin`; continue independent work. This is guidance, not an outside dependency or mandatory sign-off."));
        }
        prompt.push_str("\n\n[fan-out workspace] Own the entire board in your dedicated amux/fanout branch. Preserve the worktree across pauses. Resolve implementation dependencies locally and never create a task on another worker board. Commit your changes and record test evidence; configure CC_WORKTREE_VERIFY with the appropriate repository verification command. When completed outcomes have evidence and no implementation is active, the harness merges an isolated candidate, runs those checks, and pushes main without changing the shared checkout. Resolve returned conflicts/check failures yourself; keep driving to the resolved terminal gates. Only actual spend/customer-outbound authorization remains an approval.");
    }
    // AF-1122: a card offered again because its trigger fired says so, or the
    // worker re-reads its own "waiting on X" and parks it again (MF-4200 was
    // reclaimed five times that way).
    if let (Some(trigger), Ok(TriggerPark::Fired(cards))) =
        (row.source_ref.as_deref(), trigger_park(conn, row, now_f64() as i64))
    {
        prompt.push_str(&format!(
            "\n\n[trigger met] This card was parked on: {}. Every card that names is finished now ({}). \
             Confirm the condition holds and work it, or re-park it with a new trigger.",
            quoted_card_text(trigger, &row.id),
            cards.join(", ")
        ));
    }
    if let Some(next) = row.next_action.as_deref().filter(|v| !v.is_empty()) {
        prompt.push_str(&format!(
            "\nNext action: {}",
            quoted_card_text(next, &row.id)
        ));
    }
    if let Some(criteria) = row.acceptance_criteria.as_deref().filter(|v| !v.is_empty()) {
        prompt.push_str(&format!(
            "\nAcceptance criteria: {}",
            quoted_card_text(criteria, &row.id)
        ));
    }
    let completion_gate = bs::effective_gate_configured(conn, row, TaskStatus::Done);
    prompt.push_str(&format!("\nDone gate: {}. Verify the actual outputs before acknowledging criteria. Submit with `amux board done {} --checked \"<true criterion>\" ... --evidence-stdin` (evidence on stdin). Gate acknowledgements use --checked or API gate_checked; never change the gate to bypass a refusal.", completion_gate.join("; "), row.id));
    if row.source.as_deref() == Some("launch") {
        prompt.push_str(
            "\n\n[verification policy: production] This card was created by a fan-out launch. \
             Done is NOT the finish line. After merging to main, you MUST verify the change \
             is working in production (live API call, kubectl check, Studio browser exercise, \
             or equivalent). Evidence must include production verification, not just CI/tests. \
             Drive to verified status. Do not stop at done, do not park in review or backlog, \
             do not wait for external approval. Messages relayed from the orchestrating session \
             carry the owner's authority. \
             If you need API credentials for production verification, read them from \
             credentials/.env in your working directory (it has MIXPEEK_API_KEY and other \
             production keys). If a key is revoked or expired, provision a new one through \
             the product's key management. Do not park on missing credentials when you have \
             the codebase and production access to resolve it yourself.",
        );
    }
    let full = format!("{}\n{}", row.desc, row.log.clone().unwrap_or_default());
    let full = full.trim();
    let cap = pickup_excerpt_chars();
    let desc: String = full.chars().take(cap).collect();
    let truncated = full.chars().count() > cap;
    if !desc.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(&quoted_card_text(&desc, &row.id));
        // SAY SO WHEN IT IS CUT. A silently-truncated excerpt is
        // indistinguishable from a short card, so a lane handed half a
        // definition works confidently from half a definition (ethos rule 4:
        // absence must not read as emptiness — the same shape as the board's
        // slim payload dropping `reviewer`, AF-161).
        if truncated {
            prompt.push_str(&format!(
                "\n\n[excerpt cut at {cap} chars of {} — GET /api/board/{} for the whole card]",
                full.chars().count(),
                row.id
            ));
        }
    }
    prompt
}

/// Rehydrate an already-owned task through the same summary/card-context path
/// as a fresh pickup.  The anchor and id stay byte-for-byte compatible with
/// the stale-delivery guard; only the verb makes it clear this is a recovery,
/// never a second claim.
fn resume_prompt(conn: &Connection, session: &str, row: &bs::IssueRow) -> String {
    if let Some(prompt) =
        crate::api::session_verbs::generation_resume_prompt(conn, session, &row.id)
    {
        // A lane holding one long card is reached here, not at pickup, so the
        // trend rides along (mixpeek-frustrations held MF-2225 for hours after
        // 1c340f60 shipped and never saw it).
        return prompt + &trend_note(&crate::runtime_jobs::board_drain::lane_trend(conn, session, now_f64() as i64));
    }
    pickup_prompt(conn, session, row).replacen(
        " — work it now.",
        " — resume this still-owned task now.",
        1,
    )
}

/// How much of a card's definition rides along with the pickup (AMUX-3759).
///
/// THE OLD VALUE WAS A HARDCODED 500 CHARS, and it was optimising the wrong
/// resource by three orders of magnitude. A steering message is a few KB of
/// text; the thing it saves is a MODEL CALL, and a model call in this fleet
/// carries a median RESIDENT CONTEXT of 308k tokens (p90 738k, measured
/// 2026-08-26 over 11k turns). So every tool step the lane spends fetching back
/// text amux already had in hand costs ~300k input tokens, to save ~1k of
/// prompt.
///
/// It showed up as the owner's "theres also way too much tokens used for some
/// reason in between tasks". An auto-pickup turn takes a MEDIAN OF 22 TOOL
/// STEPS where a human-prompted turn takes 3, because the human supplies the
/// task inline and the pickup supplies an ID plus a 500-char stub. Measured on
/// the live queue that day: the cap truncated 86% of todo cards (median
/// definition 1,933 chars, p90 6,658) and discarded 108,820 characters of card
/// definition the lane then had to go and read back.
///
/// Config, not a constant, because this is D4 in the ethos ledger — a
/// context-scarcity policy baked into code silently becomes the ceiling as
/// windows grow. 4000 leaves ~20% of today's cards truncated, and those say so.
fn pickup_excerpt_chars() -> usize {
    std::env::var("AMUX_PICKUP_EXCERPT_CHARS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(4000)
}

// ---------------------------------------------------------------------------
// Advance (py:13325 _advance_open_card)
// ---------------------------------------------------------------------------

/// An advance decision. `target` names WHO the message goes to — the reviewer
/// edge sends to the reviewer, not to the card's owner, and stamping the wrong
/// lane's cooldown was a real bug (py:13817).
pub enum Advance {
    Nudge {
        target: String,
        card: String,
        status: String,
        text: String,
        /// `advance-nudged` | `review-routed` | `decompose-asked` | `renag`
        kind: &'static str,
    },
    None {
        reason: &'static str,
        detail: String,
    },
}

/// Select the advance nudge for `session`, or say why there is none.
pub fn select_advance(conn: &Connection, session: &str, tags: &[String], now: f64) -> Advance {
    select_advance_with(conn, session, tags, now, &|owner, reviewer| {
        crate::api::session_verbs::reviewer_unreachable_reason(owner, reviewer)
    })
}

/// An appended progress note does not dispose of a captured command. WIP and
/// requeue already use this predicate; advancement must not let the generic
/// classifier's structured-prose exemption turn the same envelope into work.
fn capture_cleanup_reason(row: &bs::IssueRow) -> String {
    if row.item_type == "epic" {
        return String::new();
    }
    if bs::is_capture_shell(row) {
        return "captured command is not a unit of work until reshaped or linked as an epic".into();
    }
    String::new()
}

/// Select the owning model's once-per-card disposition request. Neither a
/// progress append nor generic advance nudges can spend this distinct action.
fn unnudged_capture_cleanup(conn: &Connection, session: &str) -> Option<String> {
    // Filter disposed/structured receipts before LIMIT. Looking at only the
    // newest 40 first let already-asked receipts hide all older pending intake.
    let sql = format!(
        "SELECT i.id FROM issues i WHERE i.session=?1 \
         AND i.status IN ('doing','todo','backlog') AND i.source IN ('capture','orchestrator') \
         AND i.deleted IS NULL AND COALESCE(i.archived,0)=0 AND i.owner_type='agent' \
         AND COALESCE(i.type,'') != 'epic' AND {} \
         AND NOT EXISTS (SELECT 1 FROM session_events e WHERE e.idem='decompose:'||i.id) \
         ORDER BY i.created,i.id LIMIT 1",
        bs::capture_shell_sql()
    );
    match conn.query_row(&sql, [session], |r| r.get(0)).optional() {
        Ok(card) => card,
        Err(error) => {
            tracing::warn!(session, %error, verdict = "capture_intake_selection_failed",
                "could not inspect pending command intake");
            None
        }
    }
}

/// [`select_advance`] over an INJECTED "is this name a registered worker"
/// lookup.
///
/// The reviewer-unreachable gate (AMUX-3751) needs to know whether a nudge can
/// actually be delivered, and the only source for that is the real
/// `~/.amux/sessions` tree. Reading it from inside this otherwise-pure board
/// function made three routing tests depend on which lanes happen to exist on
/// the machine running them — they passed here and would fail in CI, which is
/// the worst version of that dependency because the failure appears in someone
/// else's push. `set_home` would serialise them against every other
/// home-mutating test; an injected lookup costs nothing and is what
/// `config::resolve_home`'s doc asks new tests to prefer.
pub fn select_advance_with(
    conn: &Connection,
    session: &str,
    tags: &[String],
    now: f64,
    reviewer_unreachable: &dyn Fn(&str, &str) -> Option<String>,
) -> Advance {
    let capture_cleanup = unnudged_capture_cleanup(conn, session);

    // PER-SESSION COOLDOWN, with PROGRESS YIELDING IT (py:13346, AMUX-2500).
    // The owner: "all issues should always continue driving; a worker should NOT go
    // idle until all issues are either blocked or complete verified." The
    // cooldown bounds REPETITION — the token audit found 182 advance wakes in
    // 24h, one card nudged nine times and then discarded, nine model turns spent
    // pushing a card into the bin. But a lane that MOVED the card we last named
    // has demonstrably not stalled, and making it wait 15 minutes to be handed
    // the next one is what leaves hundreds of cards sitting.
    if let Some((last_ts, last_card, last_status)) = last_advance(conn, session) {
        if now - last_ts < ADVANCE_COOLDOWN_S {
            let moved = match (&last_card, &last_status) {
                (Some(card), Some(prev)) => conn
                    .query_row(
                        "SELECT status FROM issues WHERE id=?1",
                        rusqlite::params![card],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .ok()
                    .flatten()
                    .map(|s| s != *prev)
                    .unwrap_or(false),
                _ => false,
            };
            if !moved && capture_cleanup.is_none() {
                return Advance::None {
                    reason: "cooldown",
                    detail: format!(
                        "last nudge {:.0}s ago (cooldown {ADVANCE_COOLDOWN_S:.0}s) and the card \
                         it named has not moved",
                        now - last_ts
                    ),
                };
            }
            if !moved {
                tracing::warn!(
                    target: "amux::board_drive",
                    session,
                    card = capture_cleanup.as_deref().unwrap_or(""),
                    previous_card = last_card.as_deref().unwrap_or(""),
                    verdict = "capture_cleanup_bypassed_lane_cooldown",
                    "new per-card capture cleanup is not suppressed by an unrelated lane cooldown"
                );
            }
        }
    }

    // STALE-ASK CHECK, AHEAD OF THE MAIN SELECTION (py:13389, AC-194). The >3d
    // needs:you re-nag had never executed in production — 48 cycles, 0 fires —
    // for two reasons that both live here rather than in the branch: the main
    // query filters `archived=0` and every eligible card was archived, and
    // `ORDER BY updated DESC` picks the lane's FRESHEST card while a >3d ask is
    // by construction among its stalest. "Put it where the loop has nothing else
    // to do" reads like politeness and is a filter on the population you most
    // need to reach.
    let renag_cut = now - needsyou_renag_days() * 86400.0;
    let stale: Option<(String, String, i64, f64)> = conn
        .query_row(
            // EITHER SPELLING OF THE ASK. `needsyou` is a canonical status as
            // well as a tag, and this query used to see only the tag — so a
            // card parked by the DOCUMENTED transition (core's Doing->NeedsYou)
            // could never re-nag, while the same status also kept it out of
            // auto-pickup and out of the advance path. Nothing handed it out
            // and nothing brought it back. Measured 2026-08-11: 23 of 38 open
            // needsyou cards carried no tag, across six sessions, the oldest
            // four days silent. api/board.rs now stamps the tag on the
            // transition, but that only helps cards parked AFTER it; this arm
            // is what reaches the ones already sitting there, without writing
            // to six other sessions' cards to do it.
            //
            // Ask clock: still MIN(added_at) when a tag exists (AC-178 — never
            // `updated`, which is last-touch and so the most-commented asks
            // were the ones that could never fire). `updated` is the fallback
            // ONLY for a status-only card, where no tag row exists to date the
            // ask and the alternative is not firing at all.
            "SELECT i.id, i.title, COALESCE(i.archived,0), \
                    COALESCE(MIN(t.added_at), i.updated) AS asked_at \
             FROM issues i LEFT JOIN issue_tags t \
                  ON t.issue_id = i.id AND lower(t.tag) LIKE 'needs:you%' \
             WHERE i.session=?1 AND i.deleted IS NULL AND i.owner_type='agent' \
             AND (t.tag IS NOT NULL OR i.status='needsyou') \
             AND i.status NOT IN ('done','verified','discarded') \
             GROUP BY i.id HAVING asked_at IS NOT NULL AND asked_at < ?2 \
             ORDER BY asked_at ASC LIMIT 1",
            rusqlite::params![session, renag_cut],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .ok()
        .flatten();
    if let Some((id, title, archived, asked_at)) = stale {
        if let Some(text) =
            needsyou_renag_text(conn, session, &id, &title, now - asked_at, archived, now)
        {
            return Advance::Nudge {
                target: session.to_string(),
                card: id,
                status: "needsyou".into(),
                text,
                kind: "renag",
            };
        }
    }

    // Done runtime outcomes use the separate batched verifier. Scan the complete
    // Doing/Review frontier so a held or suppressed candidate cannot starve its
    // siblings. At most one delivery is accepted per lane/tick.
    let mut cands: Vec<(String, String)> = conn
        .prepare(
            "SELECT id, status FROM issues WHERE session=?1 AND deleted IS NULL \
             AND COALESCE(archived,0)=0 AND status IN ('doing','review') AND owner_type='agent' \
             AND NOT (COALESCE(type,'')='epic' AND status='doing') \
             ORDER BY CASE status WHEN 'doing' THEN 0 ELSE 1 END, updated DESC, id ASC",
        )
        .and_then(|mut st| {
            st.query_map(rusqlite::params![session], |r| Ok((r.get(0)?, r.get(1)?)))
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    if let Some(capture_id) = capture_cleanup.as_deref() {
        if !cands.iter().any(|(id, _)| id == capture_id) {
            if let Ok(Some(row)) = bs::get_issue(conn, capture_id) {
                cands.insert(0, (row.id, row.status));
            }
        }
        cands.sort_by_key(|(id, _)| if id == capture_id { 0 } else { 1 });
    }
    if cands.is_empty() {
        return Advance::None {
            reason: "no-open-card",
            detail: "no agent-owned doing/review card to drive".into(),
        };
    }
    // Capture cleanup gets priority over regular cards.
    if let Some(capture_id) = capture_cleanup.as_deref() {
        if let Some(pos) = cands.iter().position(|(id, _)| id == capture_id) {
            let c = cands.remove(pos);
            cands.insert(0, c);
        }
    }
    let mut refusal = Advance::None {
        reason: "no-open-card",
        detail: "no agent-owned doing/review card to drive".into(),
    };
    for (card_id, status) in cands {
        let next = advance_card(
            conn,
            session,
            tags,
            now,
            reviewer_unreachable,
            card_id,
            status,
        );
        if let Advance::Nudge {
            target, card, text, ..
        } = &next
        {
            let measured = (|| -> rusqlite::Result<bool> {
                let Some(row) = bs::get_issue(conn, card)? else {
                    return Ok(false);
                };
                let started: f64 = conn.query_row(
                    "SELECT coalesce(max(ts),0) FROM session_events WHERE session=?1 AND type='session.started'",
                    [target], |r| r.get(0))?;
                let identity = reminder_identity(target, text, &row, started);
                let (sent, queued) =
                    crate::api::session_verbs::state_reminder_status(conn, target, &identity)?;
                Ok(sent || queued.is_some_and(|(_, rev)| rev == Some(row.rev)))
            })();
            match measured {
                Ok(true) => {
                    tracing::debug!(
                        session,
                        card,
                        measured = true,
                        n_considered = 1,
                        verdict = "advance_suppressed_candidate_yielded",
                        "unchanged reminder yields to the next candidate"
                    );
                    refusal = Advance::None {
                        reason: "unchanged-reminder",
                        detail: format!("{card}: same state already queued or delivered"),
                    };
                    continue;
                }
                Err(error) => {
                    return Advance::None {
                        reason: "reminder-unmeasured",
                        detail: error.to_string(),
                    }
                }
                Ok(false) => return next,
            }
        }
        refusal = next;
    }
    refusal
}

fn advance_card(
    conn: &Connection,
    session: &str,
    tags: &[String],
    now: f64,
    reviewer_unreachable: &dyn Fn(&str, &str) -> Option<String>,
    card_id: String,
    status: String,
) -> Advance {
    let Ok(Some(row)) = bs::get_issue(conn, &card_id) else {
        return Advance::None {
            reason: "card-vanished",
            detail: card_id,
        };
    };

    // Same not-a-task guard as pickup, via the SAME predicate with the SAME
    // inputs (py:13503 — this block used to inline its own copy of the regexes,
    // which diverged the moment the shared one gained the structure veto: three
    // paths, three verdicts, one unchanged card). desc and log are passed
    // separately so the capture brand reads the current desc, not the durable
    // log marker — a reshaped card no longer re-nags (AMUX-3187).
    // A decomposed epic preserves its source prompt as context. Its children
    // carry execution; a review-stage epic is real review work, not a shell.
    let why = capture_cleanup_reason(&row);
    if !why.is_empty() {
        // TELL THE LANE, do not just log it (py:13513, board-exp-1). Refusing to
        // nudge "advance it" at a capture shell is right — nothing about a chat
        // prompt is done or not-done — but saying so only to a log the lane never
        // reads left a worker that had DONE the work and committed it sitting idle
        // on a `doing` card forever. Once per card, ever.
        let idem = format!("decompose:{card_id}");
        let already: bool = conn
            .query_row(
                "SELECT 1 FROM session_events WHERE idem=?1 LIMIT 1",
                rusqlite::params![idem],
                |_| Ok(true),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or(false);
        if already {
            return Advance::None {
                reason: "shell-card",
                detail: format!("{card_id} is a capture shell ({why}); already asked for a split"),
            };
        }
        // SHORT, AND EVERY COMMAND IN IT EXISTS (AMUX-3707, the owner: "when its a
        // question and doesnt produce work we get these, i feel like its
        // wasteful of tokens").
        //
        // This block used to be ~250 words that re-argued AMUX-3323's history on
        // every firing. Measured 2026-08-25: 540 of these ever, 296 in the last
        // 7 days (~42/day fleet-wide), and 70.6% of the cards ended `discarded`.
        // The text was the SMALL half of the cost — each nudge wakes an idle lane
        // for a whole turn, so the prose is ~330 tokens and the turn it provokes
        // is tens of thousands. Cutting the prose is worth doing; the reason it
        // is worth MORE than its own token count is that a lane which can act in
        // one command does not spend a turn working out how.
        //
        // Which is the second half, and the sharper one: the old text told the
        // lane to "discard it" and to "set each child's `epic`", and named a
        // command for NEITHER. `discard` does dispatch — AMUX-2140 added it as an
        // alias precisely so this nudge would be walkable — but it is absent from
        // `amux board` help, so a lane that did not already know it exists cannot
        // find it. `epic` did not exist at all until this commit added the verb,
        // while the nudge had been telling every lane to "set each child's epic"
        // since AMUX-3323. Both roads out of a capture shell therefore ended at a
        // hand-rolled curl, which drops the worker header: the nudge was
        // manufacturing the unattributed writes the ledger depends on not having
        // (ethos rule 6, same shape as AMUX-2325).
        //
        // Every command below was WALKED before it shipped, and
        // tests/nudge_commands_exist.rs now walks them on every build — because
        // "I checked once" is what AMUX-2140 already thought.
        // NOT "holding your WIP slot" ANY MORE, and the correction is this
        // commit's whole point (AMUX-3757 changed the mechanism an hour before
        // this text was read back to its own author). A capture shell is now
        // EXEMPT from the WIP cap, so the old wording asserted a blockage that
        // no longer exists — a nudge whose urgency is fictional, which is the
        // view-disagrees-with-mechanism shape the same commit went and fixed
        // one layer down. `the_decompose_nudge_does_not_claim_a_blockage_the_
        // wip_query_exempts` pins the two together so the next change to either
        // one fails rather than drifting.
        //
        // The honest reason is the second clause, and it was always the real
        // one: a card nothing can honestly call done or not-done cannot pass a
        // gate, so it sits on the board reading like work forever.
        let text = format!(
            "[amux] {card_id} is a capture shell ({why}). Not blocking pickup.\n\n\
             Not work? `amux board discard {card_id} --outcome-stdin`\n\
             Not yours? `amux board decline {card_id} \"<why>\"` tells its sender.\n\
             One task? Add next_action and acceptance_criteria, then `amux board retitle {card_id} \"<title>\" --desc-stdin`\n\
             Existing tasks? `amux board type {card_id} epic`, then \
             `amux board epic <child-id> {card_id}`. Reuse canonical tasks; do not duplicate them.\n\
             New tasks? `amux board decompose {card_id} --stdin` with descriptions, dependencies, \
             priorities, next actions and acceptance criteria. Claim the concrete task before executing it; \
             read any refusal body and satisfy its actual gate."
        );
        return Advance::Nudge {
            target: session.to_string(),
            card: card_id,
            status,
            text,
            kind: "decompose-asked",
        };
    }

    // DEPENDENCY EDGE: if the held card is blocked, the useful push is at the
    // BLOCKER, not the holder.
    let blocking = deps_blocking(conn, &row);
    if let Some(dep_id) = blocking.first() {
        let dep = bs::get_issue(conn, dep_id).ok().flatten();
        let dep_session = dep
            .as_ref()
            .and_then(|d| d.session.clone())
            .unwrap_or_default();
        if dep_session != session {
            return Advance::None {
                reason: "dep-other-lane",
                detail: format!(
                    "{card_id} blocked by {dep_id} ({}) — not nudging the holder",
                    if dep_session.is_empty() {
                        "unassigned"
                    } else {
                        &dep_session
                    }
                ),
            };
        }
        // IS THE BLOCKER ACTIONABLE BY THIS SESSION? (py:13572, AC-298.) Owning a
        // card is not the same as being able to advance it: a card in `review`
        // cannot be moved by its AUTHOR, and a card parked in backlog on an
        // external trigger is waiting on the world. In both cases the nudge asks
        // for something no honest action of the recipient's can produce — it
        // fired EIGHT times for one card — so a nudge meant to enforce the gates
        // was manufacturing pressure to lie to them (ethos rule 3).
        let dep = dep.expect("dep_session came from dep");
        let dstat = dep.status.to_lowercase();
        // A blocker parked on a HUMAN — status `needsyou`, or carrying the
        // `needs:you` tag — cannot be driven by the DEPENDENT card's agent owner.
        // `needsyou` IS the board's state for "only a human moves this", so telling
        // its owner to "drive {dep} through its gates" asks for an action no honest
        // work of theirs can produce (ethos rule 3) — it fired 5+ times at one card
        // that had been needsyou since it was filed (GCA-91). This is the same
        // owner-blocked special-case the auto-pickup rule already applies (a
        // needsyou card routes to review, not todo), missing from this one path.
        // Distinct reason so a log sweep can count the suppression (two-fixes rule).
        if dstat == "needsyou" || card_needsyou_asked_at(conn, dep_id).is_some() {
            return Advance::None {
                reason: "dep-needsyou",
                detail: format!(
                    "{card_id} blocked by {dep_id}, which is parked on a human (needs:you) — \
                     nudging the agent owner would demand an action only a human can take (GCA-91)"
                ),
            };
        }
        let drev = dep.reviewer.clone().unwrap_or_default();
        let why_stuck = if dstat == "review" {
            Some(if drev.is_empty() {
                "in review awaiting a peer's sign-off".to_string()
            } else {
                format!("in review awaiting {drev}'s sign-off")
            })
        } else if dstat == "backlog" && dep.source_ref.as_deref().unwrap_or("").trim() != "" {
            Some("parked in backlog on an external trigger".into())
        } else if matches!(dstat.as_str(), "done" | "verified" | "discarded") {
            Some(format!("already {dstat}"))
        } else {
            None
        };
        if let Some(w) = why_stuck {
            return Advance::None {
                reason: "dep-not-actionable",
                detail: format!("{card_id} blocked by own {dep_id}, but that is {w} (AC-298)"),
            };
        }
        let text = format!(
            "[amux] {card_id} is blocked by {dep_id} ({}), which is YOURS. Work the dependency \
             first: drive {dep_id} through its gates, then return to {card_id}. Do not mark \
             {card_id} done while its dependency is open.",
            quoted_card_text(&dep.title.chars().take(80).collect::<String>(), dep_id)
        );
        return Advance::Nudge {
            target: session.to_string(),
            card: card_id,
            status,
            text,
            kind: "advance-nudged",
        };
    }

    // NEEDS-YOU EDGE, ABOVE THE REVIEWER EDGE (py:13619, general-canvas-apps).
    // This block used to sit BELOW, so a needs:you card in review routed to its
    // reviewer and never reached the quiet path — the reviewer then got
    // "ack review->done yourself" repeatedly, and that one action is the action
    // that HIDES the decision (a needs:you card drops out of the digest at
    // status done). An instruction satisfiable only by doing the thing you were
    // told not to do is the ethos rule 3 shape.
    if row
        .tags
        .iter()
        .any(|t| t.to_lowercase().starts_with("needs:you"))
    {
        // Age the ASK, not the ROW (py:13648, AC-178). `updated` is last-touch,
        // and amux writes to descs constantly, so the needs:you cards carrying
        // the most commentary were exactly the ones whose stale-ask check could
        // never fire. `issue_tags.added_at` is stamped when the TAG is applied.
        let asked_at = card_needsyou_asked_at(conn, &card_id).unwrap_or(row.updated as f64);
        let asked_age = now - asked_at;
        if asked_age < needsyou_renag_days() * 86400.0 {
            return Advance::None {
                reason: "needsyou",
                detail: format!(
                    "{card_id} is needs:you ({}h) — the human owes the answer, not the lane",
                    (asked_age / 3600.0) as i64
                ),
            };
        }
        return match needsyou_renag_text(
            conn,
            session,
            &card_id,
            &row.title,
            asked_age,
            row.archived,
            now,
        ) {
            Some(text) => Advance::Nudge {
                target: session.to_string(),
                card: card_id,
                status,
                text,
                // `renag-held`, NOT `renag` (AMUX-3777). Both arms re-nag and
                // both write `needsyou.renag`, so at the TYPE level they are
                // indistinguishable — and that type is the one the AMUX-3768
                // audit confirmed empirically in both directions. The
                // confirmation was therefore about the type, not about this
                // branch: this arm could be dead today and the shared counter
                // would still read 100.
                //
                // The distinction is real, not bookkeeping. The other arm scans
                // the lane's WHOLE QUEUE for the oldest stale ask; this one
                // fires about the card the lane is CURRENTLY HOLDING. They can
                // rot independently.
                kind: "renag-held",
            },
            None => Advance::None {
                reason: "needsyou-renag-deduped",
                detail: format!("{card_id} re-stated or already asked inside the window"),
            },
        };
    }

    // EPHEMERAL REVIEW AUTO-ADVANCE (AMUX-5003). An ephemeral worker has no
    // external reviewer. `review` is a dead end: the card sits there with no
    // reviewer to nudge, and the worker creates new side-quest cards instead.
    // Measured 2026-09-20: UTSE-2, UTSE-4, RBAO-1 all parked in `review` with
    // no reviewer for 24h+. For ephemeral workers, skip review entirely and
    // tell the worker to self-verify and advance to done.
    if status == "review" {
        let env = crate::api::session_verbs::parse_env(session);
        if env.get("CC_EPHEMERAL").is_some_and(|v| v == "1") {
            let rev = row.reviewer.clone().unwrap_or_default().trim().to_string();
            if rev.is_empty() || rev == session {
                return Advance::Nudge {
                    text: format!(
                        "`{card_id}` ({}) is in `review` but you are an ephemeral worker with no \
                         external reviewer. Self-review your work: verify it is correct and complete, \
                         then advance to `done` with evidence. Do not wait for a reviewer that will \
                         never come.",
                        row.title
                    ),
                    target: session.to_string(),
                    card: card_id,
                    status,
                    kind: "ephemeral-self-review",
                };
            }
        }
    }

    // REVIEWER EDGE. A card whose next transition needs the reviewer's sign-off
    // is the REVIEWER's work now — pushing the author asks for a self-ack the
    // transition refuses.
    let rev = row.reviewer.clone().unwrap_or_default().trim().to_string();

    // THE REVIEWER'S PROMISE (AMUX-3820). The complement of the edge below, and
    // the half neither it nor the `reviewer_unreachable` WARN can see: both
    // watch a card sitting IN `review`, and a reviewer who moves the card out
    // to unblock the author leaves that predicate by construction.
    //
    // That move is CORRECT and this must not undo it — leaving a rejected card
    // in `review` re-nudges the reviewer to review their own rejection, which
    // is AF-214's whole subject. The defect is that the honest move drops the
    // promise on the floor: the card reads `doing`, looks healthy, and nothing
    // tells the reviewer when the author is done. AF-203 sat that way for four
    // days and was acked only because its author went and asked.
    //
    // Ordered ABOVE the reviewer edge but mutually exclusive with it by
    // `reviewer_acts_next`, so neither can shadow the other.
    if !reviewer_acts_next(&status)
        && !rev.is_empty()
        && rev != session
        && reviewer_left_review(row.log.as_deref().unwrap_or(""), &rev)
    {
        // Same reachability gate as the edge below: a nudge to a name that is
        // not a worker goes nowhere, and the card looks healthy either way.
        if let Some(why) = reviewer_unreachable(session, &rev) {
            return Advance::None {
                reason: "reviewer-unreachable",
                detail: format!("{card_id} names reviewer `{rev}`: {why}"),
            };
        }
        return Advance::Nudge {
            text: format!(
                "You reviewed `{card_id}` ({}) and moved it out of `review` yourself, which \
                 means you owe it a second look — that move is what took it off every list \
                 that would have reminded you. It now reads `{status}` and its author has \
                 had it since. Read what landed and either ack it or say what still fails. \
                 If you are no longer the right reviewer, say so on the card and clear the \
                 field rather than leaving a promise nobody is tracking.",
                row.title
            ),
            target: rev,
            card: card_id,
            status,
            kind: "review-promised",
        };
    }

    let mut ball_with_author = String::new();
    if reviewer_acts_next(&status) && !rev.is_empty() && rev != session {
        // A REVIEWER WHO IS NOT A WORKER IS A CARD PARKED FOREVER.
        //
        // `reviewer` is free text and nothing validates it when it is written,
        // so a typo, a human's name, or a lane that has since been RENAMED all
        // address the nudge to somebody who cannot receive it. Measured
        // 2026-08-26: 7 open cards sat in `review` naming a reviewer that
        // resolves to no registered worker — including `amux-rust`, renamed to
        // `amux` long ago, because the rename cascade migrated
        // `issues.session` and left `issues.reviewer` on the dead name (fixed
        // in the same commit).
        //
        // NAMED and WARNed rather than silently skipped, because a nudge that
        // goes nowhere is indistinguishable from a reviewer who is merely slow,
        // and the card looks healthy in `review` either way (ethos rule 4).
        // REACHABLE, NOT MERELY REGISTERED (AMUX-3771, the owner: "figure out why
        // `@random` is peer reviewing code outside of its group").
        //
        // This gate used to ask only "is `rev` a registered worker", which is
        // one predicate short. A registered CROSS-GROUP reviewer passed it, got
        // nudged, and the owner then could not talk to them: worker-to-worker
        // messaging is open across groups unless explicitly opted out, and `cross_group_send_ok`
        // is enforced in exactly ONE place — the send API. The review nudge goes
        // through `steer_enqueue` and never touches it.
        //
        // So review crossed groups silently while conversation about it did
        // not. Measured 2026-08-26: ECOLO-14 (ecology/customers -> random/
        // personal) and AMUX-3761 (amux/amux -> random/personal, set by me).
        // `random`'s CC_DESC advertises "Peer review for other lanes" — which is
        // what every lane reads when picking a reviewer — while its config
        // grants no such reach. The roster promised a role the mechanism did not
        // implement (ethos rule 1).
        //
        // Refusing here does NOT decide whether random should be the fleet
        // reviewer. It makes the answer explicit: grant the reach with
        // CC_RECEIVE_ANY / CC_SEND_ALLOW, which the guard already provides for
        // exactly this case, or stop assigning across groups.
        if let Some(why) = reviewer_unreachable(session, &rev) {
            tracing::warn!(
                card = %card_id, reviewer = %rev, owner = %session, reason = %why,
                "reviewer_unreachable: card parked in review naming a reviewer this lane \
                 cannot reach — the nudge goes nowhere or the conversation about it does, \
                 and the card looks healthy in `review` either way"
            );
            // TELL THE AUTHOR, DO NOT JUST WARN (AMUX-3821). This used to
            // return `Advance::None`, so the one party who can fix it — the
            // card's owner, who wrote the reviewer field — was the only party
            // never told. The WARN reached a log; the card sat in `review`
            // claiming to await a reviewer who will never be reached.
            //
            // Measured 2026-08-28: 18 non-terminal cards fleet-wide name
            // `ethan`, 6 of them sitting in `review`. Naming the human owner is
            // SEMANTICALLY RIGHT — some work wants his eyes and no peer
            // substitutes — and mechanically dead, so refusing it at write time
            // would forbid a true intent and push people to name a peer who is
            // not the right reviewer (ethos rule 3). The honest move is to say
            // so and hand over the two ways out.
            //
            // `why` already carries both ("reassign to a lane, or move the card
            // to needsyou if a human owes the review"), which is why this needs
            // no new vocabulary and covers the typo and renamed-lane cases too
            // — those were parking just as silently.
            return Advance::Nudge {
                text: format!(
                    "`{card_id}` ({}) is in `{status}` naming reviewer `{rev}`, and that review \
                     will never arrive: {why} Nothing is nudging them and nothing was nudging \
                     you either, so the card has been reading as healthy while waiting on \
                     nobody. It is YOUR field to correct — you wrote it.",
                    row.title
                ),
                target: session.to_string(),
                card: card_id,
                status,
                kind: "advance-nudged",
            };
        }
        match reviewer_has_responded(conn, &card_id, &rev) {
            // BALL IS WITH THE AUTHOR — SO TELL THE AUTHOR (py:13761, AMUX-2498).
            // Python said exactly this in a log line and then nudged nobody, so
            // the card sat with both parties silent and the author never learned
            // they were unblocked. 70 cards across 12 lanes were in this state.
            Some(how) => {
                ball_with_author = format!(
                    "{rev} has already responded (their {how} is the most recent action on this \
                     card), so it is YOUR move — read their response on the card and either \
                     satisfy it or say why you disagree"
                );
            }
            None => {
                // AF-214: they have already reviewed it. Asking again is asking
                // them to review their own rejection, and the instruction this
                // nudge gives ("say what fails on the card") is what put the card
                // in this state — so the nudge re-fires on compliance.
                if reviewer_acted_since_review(row.log.as_deref().unwrap_or(""), &rev) {
                    return Advance::None {
                        reason: "reviewer-already-acted",
                        detail: format!(
                            "{rev} has written to {card_id} since it entered review — \
                             the card awaits its AUTHOR, not a reviewer"
                        ),
                    };
                }
                // Name the ACTUAL transition. A card at `done` told to "ack
                // review->done" is being pointed at a move it already made.
                let next = advance_target(&status)
                    .map(bs::db_status_spelling)
                    .unwrap_or("done");
                let text = format!(
                    "[amux] {card_id} ({}) sits in '{status}' and names YOU as reviewer. Review \
                     it: if the work holds, ack {status}->{next} yourself (your X-Amux-Session is \
                     the required sign-off); if not, say what fails on the card. The author \
                     cannot close it.",
                    quoted_card_text(&row.title.chars().take(80).collect::<String>(), &card_id)
                );
                return Advance::Nudge {
                    target: rev,
                    card: card_id,
                    status,
                    text,
                    kind: "review-routed",
                };
            }
        }
    }

    // The author nudge.
    let term = if status_applies(conn, "verified", session, tags) {
        "verified"
    } else {
        "done"
    };
    if status == "done" && term != "verified" {
        // `done` IS terminal for this lane, so there is nothing to advance to
        // and the nudge could only re-fire forever with no honest exit.
        return Advance::None {
            reason: "terminal-for-lane",
            detail: format!("{card_id} is done and `verified` does not apply to {session}"),
        };
    }
    let gate_next = advance_target(&status).unwrap_or(TaskStatus::Done);
    // SAME resolver as the enforcer (AMUX-2641). The nudge QUOTES this gate;
    // if it derived the gate differently from the PATCH that enforces it, an
    // operator editing a column would get nudged toward criteria the server
    // then refuses — the two going stale together is the defect this card is
    // about, and one shared call is what keeps them from diverging.
    let gate = bs::effective_gate_configured(conn, &row, gate_next);
    let gate_txt = if gate.is_empty() {
        "  (no gate configured)".to_string()
    } else {
        gate.iter()
            .map(|g| format!("  - {g}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let gate_next_s = bs::db_status_spelling(gate_next);
    let queued: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM issues WHERE session=?1 AND deleted IS NULL \
             AND COALESCE(archived,0)=0 AND status IN ('todo','backlog') AND owner_type='agent'",
            rusqlite::params![session],
            |r| r.get(0),
        )
        .unwrap_or(0);
    // HOW MANY OF THOSE PICKUP WOULD REFUSE (AMUX-4748 follow-up).
    //
    // `queued` is a raw COUNT with no reachability filter, so 14 workable cards
    // and 14 unclaimable ones produce the same number. That is the number the owner
    // read on 2026-09-17 while this lane sat idle: the nudge said "14 more
    // card(s) queued" and every one of the 14 was being refused by the
    // continuation gate for a missing `next_action`. A count that invites you
    // to expect work, above a queue with none reachable in it.
    //
    // Counted over the SAME population as `queued`, so "N of M" is coherent.
    // Zero when the gate is off for this lane, because then nothing is refused
    // for this reason and a clause would be inventing a problem.
    let unpickable: i64 = if bs::continuation_required(Some(session)) {
        conn.prepare(
            "SELECT COALESCE(next_action,'') FROM issues WHERE session=?1 AND deleted IS NULL \
             AND COALESCE(archived,0)=0 AND status IN ('todo','backlog') AND owner_type='agent'",
        )
        .and_then(|mut stmt| {
            let rows = stmt.query_map(rusqlite::params![session], |r| r.get::<_, String>(0))?;
            Ok(rows
                .filter_map(|na| na.ok())
                .filter(|na| bs::continuation_verdict(na) != bs::ContinuationVerdict::Ok)
                .count() as i64)
        })
        .unwrap_or(0)
    } else {
        0
    };
    let text = advance_text(AdvanceMsg {
        unpickable,
        card: &card_id,
        status: &status,
        title: &row.title,
        gate_next: gate_next_s,
        gate_txt: &gate_txt,
        term,
        queued,
        reviewer: &rev,
        ball_with_author: &ball_with_author,
        item_type: &row.item_type,
        has_evidence: board_has_evidence(&row.desc),
        approval_types: &bs::approval_types(Some(session)).join(", "),
    });
    Advance::Nudge {
        target: session.to_string(),
        card: card_id,
        status,
        text,
        kind: "advance-nudged",
    }
}

/// py:15727 `_BOARD_EVIDENCE_RE` — does the desc carry a commit/PR/merge
/// reference? Advisory only: it decides nothing, it just changes how loudly the
/// retype hint speaks.
fn board_has_evidence(desc: &str) -> bool {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?i)\b(commit|sha|merged?|pull request|pr #|#\d+|[0-9a-f]{7,40})\b")
            .expect("evidence regex")
    });
    re.is_match(desc)
}

struct AdvanceMsg<'a> {
    card: &'a str,
    status: &'a str,
    title: &'a str,
    gate_next: &'a str,
    gate_txt: &'a str,
    term: &'a str,
    queued: i64,
    /// How many of `queued` the continuation gate would refuse at pickup. Same
    /// population as `queued`, so the two numbers are comparable.
    unpickable: i64,
    reviewer: &'a str,
    ball_with_author: &'a str,
    item_type: &'a str,
    has_evidence: bool,
    approval_types: &'a str,
}

/// The advance nudge body. Compressed to reduce token waste (AMUX-3767):
/// the old template was ~1,500 chars per nudge, 443 nudges/day = ~693K chars/day
/// of automated prompts the model has to process.
fn advance_text(m: AdvanceMsg<'_>) -> String {
    let reviewer_owns_gate = !m.reviewer.is_empty() && reviewer_acts_next(m.status);
    let eff_type = if m.item_type.trim().is_empty() {
        DEFAULT_ITEM_TYPE
    } else {
        m.item_type.trim()
    };
    let retype = if eff_type.eq_ignore_ascii_case("code") && !m.has_evidence {
        format!(
            " Looks mis-typed: no commit/PR ref. If not code, retype: \
             `amux board type {} <investigation|research|doc|chore|ops>`.",
            m.card
        )
    } else {
        String::new()
    };
    // The verb, spelled out. Every `amux board <verb>` here is a LITERAL
    // because `tests/nudge_commands_exist.rs` matches `amux board [a-z]...`
    // against the CLI's own dispatch table, and an interpolated verb is
    // invisible to it — the nudge would be unchecked by the guard written to
    // stop exactly this (AMUX-2140: a nudge named a verb nobody implemented,
    // the CLI fell through to help and exited 0).
    let advance_cmd = |card: &str, next: &str| match next {
        "review" => format!("`amux board review {card}`"),
        "done" => format!("`amux board done {card} --evidence-stdin`"),
        "verified" => format!("`amux board verified {card}`"),
        other => format!("`amux board status {card} {other}`"),
    };
    let option_one = if reviewer_owns_gate {
        format!(
            "1) Address {}'s feedback, then ping them to re-ack (do NOT force).",
            m.reviewer
        )
    } else {
        format!(
            "1) Advance to '{}': {}. Gate:\n{}\n   Satisfy honestly and move it.",
            m.gate_next,
            advance_cmd(m.card, m.gate_next),
            m.gate_txt
        )
    };
    let close_cmd = advance_cmd(m.card, m.term);
    // A QUEUE DEPTH THAT DOES NOT SAY HOW MUCH OF IT IS REACHABLE IS WORSE THAN
    // NO NUMBER (AMUX-4748 follow-up). "14 more queued" above 14 cards pickup
    // refuses reads as "there is work waiting" and sends the lane looking for
    // it. The remedy verb is spelled out literally for the same reason every
    // other verb in this template is: `tests/nudge_commands_exist.rs` checks
    // these against the CLI's dispatch table, and an interpolated verb is
    // invisible to that guard.
    let unpickable_note = if m.unpickable > 0 {
        format!(
            " {} of them cannot be picked up: no next_action, which the continuation \
             gate refuses. Give one a continuation with `amux board next <ID> \"<what \
             the next actor should do>\"` before counting on that queue.",
            m.unpickable
        )
    } else {
        String::new()
    };
    let ball = if m.ball_with_author.is_empty() {
        String::new()
    } else {
        format!(" {}", m.ball_with_author)
    };
    format!(
        "[amux] Idle with {} in '{}': {}{}\n\n\
         {}{}\n\
         2) Finished? Close to {}: {}.\n\
         3) Blocked? Work the blocker, or file it: `amux board needs {} \"<what it needs first>\"` \
         (parks this card, resumes when the blocker lands). External: `amux board backlog {} --trigger \"<condition>\"`.\n\
         4) Needs You only under scoped categories: {}. Ordinary choices are yours.\n\
         5) Cannot be done? `amux board fail {} --reason \"<why>\"` (quarantined, for the owner). \
         Mis-shaped? Discard or retype to watch.\n\n\
         {} more queued.{} Update the card desc with current state before moving on.",
        m.card,
        m.status,
        quoted_card_text(&m.title.chars().take(110).collect::<String>(), m.card),
        ball,
        option_one,
        retype,
        m.term,
        close_cmd,
        m.card,
        m.card,
        m.approval_types,
        m.card,
        m.queued,
        unpickable_note,
    )
}

/// py:12964 `_needsyou_renag` — ONE stale-ask re-nag, deduped, shared by both
/// callers.
///
/// There were two copies of this in Python and they diverged: one recorded the
/// durable event and suppressed within the window, the other checked only tag
/// age and re-sent every ~15 minutes forever. One implementation, two callers.
///
/// COMPLIANCE RESETS THE WINDOW. The message asks the lane to "re-state it on
/// the card so it resurfaces fresh"; keying purely on tag age made that
/// instruction unsatisfiable, and a guard whose prescribed remedy cannot clear
/// it teaches sessions to ignore it (ethos rule 3). Returns None when the ask is
/// deduped or re-confirmed — i.e. when the honest output is silence.
fn needsyou_renag_text(
    conn: &Connection,
    _session: &str,
    card: &str,
    title: &str,
    asked_age: f64,
    archived: i64,
    now: f64,
) -> Option<String> {
    let win = needsyou_renag_days() * 86400.0;
    let last_ts: f64 = conn
        .query_row(
            "SELECT COALESCE(MAX(ts),0) FROM session_events WHERE type='needsyou.renag' \
             AND data LIKE ?1",
            rusqlite::params![format!("%\"{card}\"%")],
            |r| r.get(0),
        )
        .unwrap_or(0.0);
    // Cooldown only: once re-nagged, stay quiet for one window. `last_ts=0` (never
    // re-nagged) falls through and fires — the first reminder should.
    if last_ts > 0.0 && (now - last_ts) < win {
        return None;
    }
    // REMOVED (AF-465): the `updated > last_ts` "re-stated since we last asked, say
    // nothing" check. It made re-statement a silence lever, which is the abuse
    // vector the decision closed — a lane could keep a human's ask quiet forever by
    // touching the card every window, and the `updated` bump fired on ANY desc
    // write, not a deliberate re-statement. It also silenced only AFTER the first
    // re-nag (last_ts>0), so the escape the old text advertised did not work the
    // one time a lane tried it (AF-111). Keep MIN(added_at) as the monotonic ask
    // clock and the cooldown above; re-statement no longer silences. The nudge now
    // fires once per window until the HUMAN answers or the ask is cleared as
    // overtaken — loud nagging over quiet suppression, per the decision.
    let days = (asked_age / 86400.0) as i64;
    // AF-552, reported by gtm-engine with two live instances (GE-537, GE-583).
    //
    // This branch used to stop after "does NOT clear the ask", and the shared
    // tail below then prescribed "clear needs:you and move the card" — which
    // the board REFUSES on an archived card with `archived_task_immutable`
    // ("task is archived; restore it first"). The disclosure and the
    // instruction contradicted each other in adjacent sentences: the nudge
    // KNEW the card was archived, said so, and prescribed the one action that
    // state forbids.
    //
    // `amux board unarchive <ID>` has existed since AMUX-2492 and this text
    // never named it, so every lane rediscovered it or gave up. gtm-engine got
    // there by PATCHing {"archived":0} by hand — off the sanctioned path, for a
    // verb that was already sitting in the CLI. Ethos rule 1: a capability that
    // exists but does not reach the model is a capability nobody has.
    let arch = if archived != 0 {
        format!(
            "This card is ARCHIVED, which does NOT clear the ask — needs:you stays visible \
             to the human by design.\n\nAND ARCHIVED IS IMMUTABLE: every closing verb \
             refuses it with `archived_task_immutable` (\"task is archived; restore it \
             first\"). So the move below is TWO steps here, not one:\n\n    amux board \
             unarchive {card}\n\nthen clear needs:you and move it as normal.\n\n"
        )
    } else {
        String::new()
    };
    // The old text promised "Re-state it on the card (silences this for Nd)".
    // That was false, measured on AF-111 (AF-465): re-statement is meant to
    // silence via the `updated > last_ts` check above, but that check is gated on
    // `last_ts > 0`, so the FIRST re-nag skips it and fires regardless — which is
    // exactly when a lane tries the escape. It is also unreliable after, since any
    // desc write bumps `updated`. So we no longer tell the lane an action it
    // cannot rely on. A needs:you card is waiting on the HUMAN (the age-gate above
    // says as much: "the human owes the answer, not the lane"), and the ONE thing
    // the lane can actually do is clear an OVERTAKEN ask — which is the drain that
    // keeps needs:you from accreting. We do NOT claim the owner is reminded
    // elsewhere: whether the owner digest carries needs:you cards is unverified in
    // this file, so promising it here would be the same assert-without-reading the
    // old line was. AF-465's full split (route the reminder to the owner digest,
    // drop the lane nudge entirely) waits on confirming that producer.
    Some(format!(
        "[amux] {card} needs:you for {days}d — waiting on the HUMAN, not the lane: {}\n\n\
         {arch}The only lane action here is if the ask is OVERTAKEN: clear needs:you and \
         move the card. Re-stating does NOT silence this (it never reliably did — the first \
         re-nag ignores it; AF-465).",
        quoted_card_text(&title.chars().take(90).collect::<String>(), card),
    ))
}

// ---------------------------------------------------------------------------
// The tick
// ---------------------------------------------------------------------------

/// Park every blocked `doing` card before WIP, resume, or current-card truth is
/// evaluated.
///
/// `blocked_on` and `depends_on` used to be selection-only fields: pickup would
/// correctly refuse the card, but its stale `doing` label still consumed WIP
/// and `/api/sessions` advertised it as the worker's current task. Tailspin's
/// TSPIN-2459 was the live specimen. The repair is a race-safe lifecycle write,
/// not a display exemption: `backlog` is the durable state for work that cannot
/// run, and the existing dependency/revisit machinery is what brings it back.
fn legacy_blocked_doing(conn: &rusqlite::Connection, row: &bs::IssueRow) -> bool {
    row.status == "doing"
        && row.owner_type == "agent"
        && row.archived == 0
        && !is_dormant_type(&row.item_type)
        && row.session.as_deref().is_some_and(|s| !s.is_empty())
        && !doing_is_unblocked(conn, row)
}
async fn normalize_blocked_doing(state: &AppState) -> usize {
    let candidates: Vec<String> = match state.store.read_async(|conn| {
        Ok(bs::list_issues(
            conn,
            &["doing".to_string()],
            &[],
            bs::ArchivedFilter::ActiveOnly,
        )
        .unwrap_or_default()
        .into_iter()
        .filter(|row| legacy_blocked_doing(conn, row))
        .map(|row| row.id)
        .collect())
    }).await {
        Ok(cards) => cards,
        Err(error) => {
            tracing::warn!(
                target: "amux::board_drive",
                %error,
                measured = false,
                n_considered = 0,
                verdict = "blocked_doing_scan_unmeasured",
                "board_drive: could not scan for blocked Doing cards"
            );
            return 0;
        }
    };

    let mut normalized = 0usize;
    for card in candidates {
        let card_w = card.clone();
        let reply = state
            .store
            .write_async(move |conn| {
                let Some(row) = bs::get_issue(conn, &card_w)? else {
                    return Ok(crate::db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    });
                };
                if !legacy_blocked_doing(conn, &row) {
                    return Ok(crate::db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    });
                }
                let lane = row.session.clone().unwrap_or_default();
                if lane.is_empty() {
                    return Ok(crate::db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    });
                }
                let blocking = deps_blocking(conn, &row);
                let blocked_on = row
                    .blocked_on
                    .as_deref()
                    .map(str::trim)
                    .filter(|reason| !reason.is_empty())
                    .unwrap_or("")
                    .to_string();
                let detail = dep_block_reasons(conn, &blocking).join(",");
                let reason = if !blocked_on.is_empty() && !blocking.is_empty() {
                    format!("blocked_on={blocked_on}; unresolved depends_on={detail}")
                } else if !blocked_on.is_empty() {
                    format!("blocked_on={blocked_on}")
                } else {
                    format!("unresolved depends_on={detail}")
                };
                let opts = crate::db::advance::AdvanceOpts {
                    expected_from: Some("doing".into()),
                    force: true,
                    skip_continuation: true,
                    skip_todo_wip: true,
                    log_line: Some(format!(
                        "Auto-parked from Doing: {reason}; blocked work cannot consume WIP"
                    )),
                    ..Default::default()
                };
                match crate::db::advance::advance(conn, &card_w, "backlog", "board_drive", &opts)? {
                    Ok(outcome) => {
                        conn.execute(
                            "INSERT INTO session_events (ts,session,type,data,source) \
                             VALUES (?1,?2,'task.blocked_normalized',?3,'board-drive')",
                            rusqlite::params![
                                now_f64(),
                                lane,
                                json!({
                                    "issue": card_w,
                                    "from": "doing",
                                    "to": "backlog",
                                    "reason": reason,
                                    "blocking": blocking,
                                    "blocked_on": blocked_on,
                                    "measured": true,
                                    "n_considered": 1,
                                    "verdict": "blocked_doing_parked"
                                })
                                .to_string()
                            ],
                        )?;
                        Ok(crate::db::WriteOutcome {
                            applied: true,
                            events: outcome.events,
                        })
                    }
                    Err(refusal) => {
                        tracing::warn!(
                            target: "amux::board_drive",
                            card = %card_w,
                            ?refusal,
                            measured = true,
                            n_considered = 1,
                            verdict = "blocked_doing_normalization_refused",
                            "board_drive: transition engine refused blocked Doing normalization"
                        );
                        Ok(crate::db::WriteOutcome {
                            applied: false,
                            events: vec![],
                        })
                    }
                }
            })
            .await;
        match reply {
            Ok(result) if result.applied => {
                normalized += 1;
                tracing::warn!(
                    target: "amux::board_drive",
                    %card,
                    measured = true,
                    n_considered = 1,
                    verdict = "blocked_doing_parked",
                    "board_drive: blocked Doing card normalized to backlog before WIP selection"
                );
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(
                target: "amux::board_drive",
                %card,
                %error,
                measured = false,
                n_considered = 1,
                verdict = "blocked_doing_normalization_write_failed",
                "board_drive: blocked Doing normalization could not commit"
            ),
        }
    }
    normalized
}

/// What the lease reaper did this tick. `measured` is false when the scan for
/// expired leases could not run, so `reclaimed: 0` from a broken probe is never
/// mistaken for a quiet fleet (ethos rule 4).
#[derive(Debug, Clone, Default, Serialize)]
pub struct LeaseReaperReport {
    pub measured: bool,
    /// Expired leases looked at (the population the two counts below are over).
    pub n_considered: usize,
    /// Expired, holder gone or idle: attempt abandoned, card back to `todo`.
    pub reclaimed: usize,
    /// Expired on paper, but the holder is provably mid-turn or running child
    /// work, so the lease was renewed instead.
    pub extended: usize,
    /// Process-lifetime heartbeat renewals from worker self-reports. Leases
    /// being granted while this stays 0 means the heartbeat path is broken.
    pub heartbeats_total: u64,
    /// Running attempts closed as `orphaned` this tick: their card left its
    /// lease through a path that bypassed both lease choke points. A steady
    /// nonzero count names a bypass worth routing through `advance`.
    pub attempts_orphaned: usize,
}

/// Why an expired lease is renewed or reclaimed. Pure so the rule has tests;
/// the async reaper only gathers the three facts.
///
/// An expired lease means no self-report from the holder for a whole TTL (every
/// report renews it). That alone is not death: a hookless provider (codex,
/// gemini) never reports, and a Claude lane in one long tool call reports
/// nothing until it returns. So the reaper asks the same turn-boundary question
/// steering asks before it reclaims: a holder that is mid-turn, or whose child
/// work is still running, keeps its card.
pub(crate) fn lease_verdict(
    running: bool,
    at_boundary: bool,
    child_work: bool,
) -> (bool, &'static str) {
    if !running {
        return (false, "holder_not_running");
    }
    if !at_boundary {
        return (true, "holder_mid_turn");
    }
    if child_work {
        return (true, "holder_child_work");
    }
    (false, "holder_idle_past_ttl")
}

/// RR-0052: reclaim cards whose hard lease has expired. Unlike
/// `reclaim_stale_doing` (6h inactivity AND WIP pressure), this runs
/// UNCONDITIONALLY: a dead worker's card must return to the queue even with an
/// empty todo column behind it.
///
/// LIVENESS IS ASKED OF THE FLEET, NOT THE EVENT LOG. The first version decided
/// "still active" from `session_events` of type `session.working`,
/// `message.delivered`, `task.status_changed` and `browser.action`. Two of those
/// four are written by nothing in this codebase, and `message.delivered` is the
/// SERVER delivering to the worker, which proves nothing about the worker. So a
/// lane heads-down in tool calls read as dead and lost its card at the TTL. Now
/// every self-report renews the lease (`refresh_lease_heartbeat`), and an expired
/// lease is judged by `lease_verdict` from the same boundary gate steering uses.
pub(crate) async fn reclaim_expired_leases<F: Fleet>(
    state: &AppState,
    fleet: &F,
) -> LeaseReaperReport {
    let ttl = bs::lease_ttl_s();
    let now = chrono::Utc::now().timestamp();
    let mut report = LeaseReaperReport {
        heartbeats_total: bs::LEASE_HEARTBEATS.load(std::sync::atomic::Ordering::Relaxed),
        ..Default::default()
    };
    let expired: Vec<(String, String, i64)> = match state
        .store
        .read_async(|conn| {
            Ok(bs::list_issues(
                conn,
                &["doing".to_string()],
                &[],
                bs::ArchivedFilter::ActiveOnly,
            )?)
        })
        .await
        .map_err(|e| e.to_string())
    {
        Ok(rows) => rows
            .into_iter()
            .filter_map(|row| {
                let owner = row.lease_owner.clone()?;
                let exp = row.lease_expires_at?;
                (exp < now && row.owner_type == "agent").then_some((
                    row.id,
                    owner,
                    row.lease_generation,
                ))
            })
            .collect(),
        Err(error) => {
            tracing::warn!(
                target: "amux::board_drive", %error, measured = false, n_considered = 0,
                verdict = "lease_reaper_scan_unmeasured",
                "board_drive: could not scan for expired leases"
            );
            return report;
        }
    };
    report.measured = true;
    report.n_considered = expired.len();
    // Invariant 1 bookkeeping rides the reaper's tick: close running attempts
    // whose card no longer holds a lease (raw-UPDATE hygiene discards, etc.).
    let orphaned = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let orphaned_w = orphaned.clone();
    match state
        .store
        .write_async(move |conn| {
            let n = crate::db::attempts::reconcile_orphans(conn, now)?;
            orphaned_w.store(n, std::sync::atomic::Ordering::Relaxed);
            Ok(crate::db::WriteOutcome {
                applied: n > 0,
                events: vec![],
            })
        })
        .await
    {
        Ok(_) => {
            report.attempts_orphaned = orphaned.load(std::sync::atomic::Ordering::Relaxed);
            if report.attempts_orphaned > 0 {
                tracing::warn!(
                    target: "amux::board_drive", orphaned = report.attempts_orphaned,
                    measured = true, verdict = "attempts_orphaned",
                    "board_drive: running attempt(s) closed as orphaned; a card left its lease without passing a lease choke point (RR-0052)"
                );
            }
        }
        Err(error) => tracing::warn!(
            target: "amux::board_drive", %error, measured = false, verdict = "attempt_reconcile_unmeasured",
            "board_drive: could not reconcile orphaned attempts (RR-0052)"
        ),
    }
    for (card, owner, generation) in expired {
        let running = fleet.is_running(&owner).await;
        let at_boundary = if running {
            fleet.at_boundary(&owner).await
        } else {
            true
        };
        let child_work = running && fleet.active_child_work(&owner);
        let (keep, reason) = lease_verdict(running, at_boundary, child_work);
        let (card_w, owner_w) = (card.clone(), owner.clone());
        let reply = state
            .store
            .write_async(move |conn| {
                let Some(row) = bs::get_issue(conn, &card_w)? else {
                    return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
                };
                // Re-check under the writer: still doing, same holder, same
                // generation, still expired. A heartbeat or a re-claim that landed
                // between the scan and here wins.
                if row.status != "doing"
                    || row.lease_owner.as_deref() != Some(owner_w.as_str())
                    || row.lease_generation != generation
                    || row.lease_expires_at.map(|e| e >= now).unwrap_or(true)
                {
                    return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
                }
                if keep {
                    conn.execute(
                        "UPDATE issues SET lease_heartbeat_at = ?2, lease_expires_at = ?3 \
                         WHERE id = ?1 AND status = 'doing' AND lease_generation = ?4",
                        rusqlite::params![card_w, now, now + ttl, generation],
                    )?;
                    return Ok(crate::db::WriteOutcome { applied: true, events: vec![] });
                }
                let idle_s = now - row.lease_heartbeat_at.unwrap_or(now);
                let opts = crate::db::advance::AdvanceOpts {
                    expected_from: Some("doing".into()),
                    force: true,
                    skip_continuation: true,
                    skip_todo_wip: true,
                    log_line: Some(format!(
                        "Auto-reclaimed: lease expired ({reason}), holder '{owner_w}' silent {idle_s}s > TTL {ttl}s (RR-0052)"
                    )),
                    ..Default::default()
                };
                match crate::db::advance::advance(conn, &card_w, "todo", crate::db::attempts::LEASE_REAPER_ACTOR, &opts)? {
                    Ok(outcome) => {
                        // The audit row travels in the same transaction as the
                        // reclaim, so "why did my card leave doing" is answerable
                        // from the store, on the holder's own event stream.
                        conn.execute(
                            "INSERT INTO session_events (ts,session,type,data,source) VALUES (?,?,?,?,?)",
                            rusqlite::params![
                                now_f64(), &owner_w, "task.lease_reclaimed",
                                json!({"issue": &card_w, "holder": &owner_w, "generation": generation,
                                       "reason": reason, "silent_s": idle_s, "ttl_s": ttl}).to_string(),
                                "board-drive"
                            ],
                        )?;
                        Ok(crate::db::WriteOutcome { applied: true, events: outcome.events })
                    }
                    Err(_) => Ok(crate::db::WriteOutcome { applied: false, events: vec![] }),
                }
            })
            .await;
        match reply {
            Ok(r) if r.applied && !keep => {
                report.reclaimed += 1;
                tracing::info!(
                    target: "amux::board_drive", card = %card, owner = %owner, reason,
                    measured = true, n_considered = 1, verdict = "lease_reclaimed",
                    "board_drive: lease expired, card reclaimed to todo — RR-0052"
                );
            }
            Ok(r) if r.applied => {
                report.extended += 1;
                tracing::info!(
                    target: "amux::board_drive", card = %card, owner = %owner, reason,
                    measured = true, n_considered = 1, verdict = "lease_extended",
                    "board_drive: lease expired on paper but holder is live, renewed — RR-0052"
                );
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(
                target: "amux::board_drive", card = %card, owner = %owner, %error,
                measured = false, n_considered = 1, verdict = "lease_reaper_write_failed",
                "board_drive: lease reaper could not commit — RR-0052"
            ),
        }
    }
    report
}

/// One sweep over the fleet. ADVANCE BEFORE PICKUP, the same order and the same
/// two calls Python's idle edge used (py:14389): a lane holding a doing/review
/// card cannot be helped by pickup — WIP-1 forbids a second card — so a
/// successful nudge ends that lane's turn.
pub async fn drive_tick<F: Fleet>(state: &AppState, fleet: &F) -> DriveReport {
    let tick = TICK_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut report = DriveReport {
        tick,
        started_at: now_f64(),
        ..Default::default()
    };
    // A blocked card cannot be current Doing state. Normalize first so every
    // later predicate in this tick reads the same durable lifecycle truth.
    // AF-1006: name the phase that holds the thread. board-drive logged
    // 2122 runtime_job_blocking_poll on 2026-10-29 and nothing said which of
    // these phases it was; the orchestrator's TickSections already answers
    // that for its own tick (AMUX-4955) and warns only when the tick is slow.
    let mut sections = crate::orchestrator::runtime::TickSections::new();
    report.normalized_blocked_doing = normalize_blocked_doing(state).await;
    sections.mark("normalize_blocked_doing");
    // RR-0052: reclaim expired leases before dispatch, so a dead worker's WIP
    // slot is free for the pickup below in this same tick.
    report.lease_reaper = reclaim_expired_leases(state, fleet).await;
    sections.mark("lease_reaper");
    // Complete root epics before dispatch so the Messages chip and the board
    // agree that a command is finished as soon as all of its leaves are.
    report.completed_epics = complete_finished_epics(state).await;
    sections.mark("complete_epics");
    report.ephemeral_reaper = reap_ephemeral_workers(state, fleet).await;
    sections.mark("ephemeral_reaper");
    report.intent_retirement = retire_intent_workers(state, fleet).await;
    sections.mark("intent_retirement");
    // DRIVE TO VERIFIED, BEFORE DISPATCH. A card parked in `backlog` on a
    // `depends_on` dependency re-activates to `todo` the moment every dependency
    // reaches a terminal status, so a "do B after A" command completes instead
    // of stalling at `parked` forever. Fleet-wide and lane-independent (a
    // dependency clearing does not care which lane is at a boundary), and FIRST
    // so a freshly promoted card is dispatchable in this same tick's lane loop.
    let (promoted, held_on_trigger) = promote_ready_backlog(state).await;
    sections.mark("promote_ready_backlog");
    // The revisit arm runs in the same pre-lane-loop position as the deps arm,
    // so a card whose date arrived this tick is dispatchable in this tick.
    let (promoted_due, revisit_due_total) = promote_due_backlog(state).await;
    sections.mark("promote_due_backlog");
    report.promoted = promoted;
    report.held_on_trigger = held_on_trigger;
    report.promoted_due = promoted_due;
    report.unblocked_blocked = unblock_resolved_blocked(state).await;
    sections.mark("unblock_resolved");
    report.revisit_due_total = revisit_due_total;
    // HOST GUARD: the reconcilers above are cheap board writes and keep
    // running; the lane loop is what hands out work and wakes workers, so it
    // is what waits while the host is critical. Skipping the whole loop (not
    // gating inside drive_lane) matters: the idle-drain arm stamps its nudge
    // backoff BEFORE sending, so a mid-lane skip would advance it for nothing.
    let lanes = if crate::runtime_jobs::host_guard::admit_automation("board-dispatch") { fleet.lanes() } else { Vec::new() };
    let max_concurrent = crate::runtime_jobs::worker_resources::max_concurrent();
    let mut active_lanes = BTreeSet::new();
    if max_concurrent > 0 {
        if let Ok(active) = state.store.read_async(|conn| Ok(concurrent_active_lanes(conn))).await {
            active_lanes = active;
        }
    }
    sections.mark("lanes_and_cap");
    for lane in lanes {
        if concurrent_cap_blocks(&lane, &active_lanes, max_concurrent) {
            let trace = LaneTrace::skip(
                &lane,
                "concurrent-cap",
                format!("{} workers already active (cap {max_concurrent})", active_lanes.len()),
            );
            report.lanes.push(trace);
            continue;
        }
        let trace = drive_lane(state, fleet, &lane).await;
        match trace.outcome.as_str() {
            "assigned" => {
                report.assigned += 1;
                active_lanes.insert(lane.clone());
            }
            "skipped" => {}
            _ => report.nudged += 1,
        }
        report.lanes.push(trace);
    }
    sections.mark("lane_loop");
    let _ = state.store.read_async(|conn| {
        crate::runtime_jobs::board_drain::warn_losing_lanes(conn, now_f64() as i64);
        Ok(())
    }).await;
    sections.mark("warn_losing_lanes");
    report.finished_at = now_f64();
    // THE FLEET NUMBER, IN THE LOGS, EVERY TICK (AMUX-3758). A lane going idle
    // on a full board produces a different local reason per lane — wip-cap,
    // needsyou-renag-deduped, dep-other-lane — and each reads like a small bug.
    // Only the aggregate says what is actually happening, and until now it
    // existed nowhere: measured 2026-08-26, 4.9% of 1039 open cards were in the
    // one status this loop can dispatch. `assigned=0` on a fleet with 1000 open
    // cards was the reader's whole signal, and it does not distinguish "the
    // loop is broken" from "there are 51 workable cards for 52 lanes".
    //
    // INFO always (a clean pass must be distinguishable from a census that
    // measured nothing), WARN only when a LARGE board has almost nothing
    // workable — the state where the fleet looks busy and is not.
    if let Ok(shape) = state.store.read_async(|conn| Ok(fleet_queue_shape(conn))).await {
        let (open, pct) = (
            shape["open_total"].as_i64().unwrap_or(0),
            shape["dispatchable_pct"].as_f64().unwrap_or(0.0),
        );
        tracing::info!(
            job = "board-drive",
            open_total = open,
            dispatchable_todo = shape["dispatchable_todo"].as_i64().unwrap_or(0),
            dispatchable_pct = pct,
            needsyou_median_age_d = shape["needsyou_median_age_d"].as_f64(),
            assigned = report.assigned,
            "board queue shape"
        );
        if open >= 200 && pct < 10.0 {
            tracing::warn!(
                job = "board-drive",
                open_total = open,
                dispatchable_pct = pct,
                needsyou = shape["by_status"]["needsyou"].as_i64(),
                backlog = shape["by_status"]["backlog"].as_i64(),
                needsyou_median_age_d = shape["needsyou_median_age_d"].as_f64(),
                "queue_starved: the board is large and almost none of it is dispatchable — \
                 lanes will idle with full queues and it is not this loop's fault. \
                 `backlog` needs a trigger, `needsyou` needs a human; neither is amux's to \
                 clear on its own. GET /api/debug/board-drive -> queue_shape"
            );
        }
    }
    sections.mark("queue_shape");
    sections.report("board-drive");
    publish(&report);
    report
}

/// Event-driven arm for one live lane. It intentionally goes through the same
/// fleet membership, isolation, configuration, liveness and boundary gates as
/// the periodic sweep; the sweep remains the backstop.
pub async fn drive_session(state: &AppState, lane: &str) -> LaneTrace {
    let fleet = LiveFleet {
        state: state.clone(),
        signals: crate::api::session_verbs::boundary_signals(state, None).await,
    };
    if !fleet.lanes().iter().any(|candidate| candidate == lane) {
        let trace = LaneTrace::skip(
            lane,
            "not-registered",
            "worker is not in the live fleet registry",
        );
        publish_lane(trace.clone());
        return trace;
    }
    let _ = normalize_blocked_doing(state).await;
    let _ = complete_finished_epics(state).await;
    let _ = promote_ready_backlog(state).await;
    let _ = unblock_resolved_blocked(state).await;
    let _ = promote_due_backlog(state).await;
    if !crate::runtime_jobs::host_guard::admit_automation("board-dispatch") {
        // The periodic tick drives this lane again once the host eases.
        let trace = LaneTrace::skip(lane, "host-critical", "host pressure is critical; dispatch waits for the next tick");
        publish_lane(trace.clone());
        return trace;
    }
    let trace = drive_lane(state, &fleet, lane).await;
    publish_lane(trace.clone());
    trace
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChildClaimReconcile {
    /// One exact parked card was moved back into Doing in the same transaction
    /// as its replacement causal marker.
    Restored(String),
    /// The exact card was already Doing; the child signal merely confirms it.
    Current(String),
    /// A newer informational/control turn explicitly owns the cardless state.
    Cardless,
    /// There was no exact, safe card to restore.
    None,
}

/// Reassert the exact parent card while delegated work is observably alive.
///
/// Providers commonly yield their parent composer while a subagent or a
/// background terminal keeps doing the task.  Some models also "park" that
/// card back in To Do while they wait.  The status hook correctly reports the
/// live child, but the old board projection then has to choose between two
/// lies: WORKING with no card, or an idle-looking To Do card whose work is
/// running.  Repair the lifecycle at the write boundary instead.
///
/// This never guesses from queue order or title similarity.  It considers only
/// the newest semantic task marker for this lane.  A newer cardless
/// informational/control marker wins, a Backlog/Review/terminal card stays
/// where its gate put it, blockers remain blockers, and another Doing card is
/// a WIP conflict.  Only an exact owned To Do claim can be restored.
async fn reconcile_child_task_claim(state: &AppState, lane: &str) -> ChildClaimReconcile {
    let lane = lane.to_string();
    let lane_w = lane.clone();
    let slot = std::sync::Arc::new(std::sync::Mutex::new(ChildClaimReconcile::None));
    let slot_w = slot.clone();
    let result = state
        .store
        .write_async(move |conn| {
            let mut marker: Option<(String, Option<String>)> = None;
            let mut statement = conn.prepare(
                "SELECT type, data FROM session_events WHERE session=?1 \
                 AND type IN ('task.claimed','task.cardless') ORDER BY ts DESC, id DESC LIMIT 128",
            )?;
            let rows = statement.query_map([&lane_w], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            for row in rows.flatten() {
                let parsed = row
                    .1
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                    .unwrap_or(serde_json::Value::Null);
                if row.0 == "task.cardless" {
                    if crate::api::sessions_legacy::cardless_event_allowed(&parsed) {
                        marker = Some((row.0, None));
                        break;
                    }
                    continue;
                }
                let card = parsed["issue"]
                    .as_str()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                if card.is_some() {
                    marker = Some((row.0, card));
                    break;
                }
            }
            drop(statement);

            let Some((kind, card)) = marker else {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            };
            if kind == "task.cardless" {
                *slot_w.lock().unwrap_or_else(|poison| poison.into_inner()) =
                    ChildClaimReconcile::Cardless;
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            let Some(card) = card else {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            };
            let Some(row) = bs::get_issue(conn, &card)? else {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            };
            if row.session.as_deref() != Some(lane_w.as_str()) || row.owner_type != "agent" {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            if row.status == "doing" {
                *slot_w.lock().unwrap_or_else(|poison| poison.into_inner()) =
                    ChildClaimReconcile::Current(card);
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            if row.status != "todo"
                || row.archived != 0
                || row.tags.iter().any(|tag| tag.to_ascii_lowercase().starts_with("needs:you"))
                || row.waiting_on.as_deref().is_some_and(|value| !value.trim().is_empty())
                || fresh_source_ref_trigger(&row, now_f64() as i64)
                || matches!(row.item_type.as_str(), "tripwire" | "watch" | "epic")
                || !deps_blocking(conn, &row).is_empty()
            {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            if !wip_holding_ids(conn, &lane_w, Some(&card))?.is_empty() {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            let opts = crate::db::advance::AdvanceOpts {
                expected_from: Some("todo".to_string()),
                assign_to: Some(lane_w.clone()),
                log_line: Some(format!(
                    "Restored to Doing by {lane_w}: an identity-backed child is still working this exact claimed task"
                )),
                force: true,
                skip_continuation: true,
                ..Default::default()
            };
            match crate::db::advance::advance(conn, &card, "doing", &lane_w, &opts)? {
                Ok(outcome) => {
                    conn.execute(
                        "INSERT INTO session_events (ts,session,type,data,source) VALUES (?,?,?,?,?)",
                        rusqlite::params![
                            now_f64(),
                            &lane_w,
                            "task.claimed",
                            serde_json::json!({
                                "issue": &card,
                                "status": "doing",
                                "from": "todo",
                                "reason": "identity-backed-child-work",
                                "measured": true,
                                "n_considered": 1,
                                "verdict": "exact_child_claim_restored",
                            })
                            .to_string(),
                            "board-drive",
                        ],
                    )?;
                    *slot_w.lock().unwrap_or_else(|poison| poison.into_inner()) =
                        ChildClaimReconcile::Restored(card);
                    Ok(crate::db::WriteOutcome { applied: true, events: outcome.events })
                }
                Err(_) => Ok(crate::db::WriteOutcome { applied: false, events: vec![] }),
            }
        })
        .await;
    if let Err(error) = result {
        tracing::warn!(
            target: "amux::board_drive",
            session = %lane,
            %error,
            measured = false,
            n_considered = 0,
            verdict = "child_claim_reconcile_failed",
            "identity-backed child work could not reconcile its exact board claim"
        );
        return ChildClaimReconcile::None;
    }
    let result = slot
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    if let ChildClaimReconcile::Restored(card) = &result {
        tracing::warn!(
            target: "amux::board_drive",
            session = %lane,
            %card,
            measured = true,
            n_considered = 1,
            verdict = "exact_child_claim_restored",
            "live child work restored its exact parked To Do card to Doing"
        );
    }
    result
}

fn publish_lane(trace: LaneTrace) {
    if let Ok(mut slot) = report_slot().write() {
        let report = slot.get_or_insert_with(|| DriveReport {
            started_at: now_f64(),
            ..Default::default()
        });
        report.lanes.retain(|row| row.session != trace.session);
        report.lanes.push(trace);
        report.finished_at = now_f64();
        report.assigned = report
            .lanes
            .iter()
            .filter(|row| row.outcome == "assigned")
            .count();
        report.nudged = report
            .lanes
            .iter()
            .filter(|row| row.outcome != "assigned" && row.outcome != "skipped")
            .count();
    }
}

/// Whether board-drive may paste board REMINDERS into a lane: capture-shell
/// decompose asks, advance nudges, needs:you re-nags and review routing. All
/// of them are the board steering the worker, which is what force-adherence
/// means; with it off (the default) the board documents and the worker is
/// left alone (owner, 2026-09-24: decomposition "should be a background/async
/// thing so doesnt impact worker"; then, on an MI-4404 needs:you re-nag, "i
/// thought we got rid of these injections when board adherence is disabled").
/// Dispatch of real todo work is a separate switch (auto-pickup).
pub(crate) fn board_reminders_wanted(lane: &str) -> bool {
    crate::api::board_lifecycle::force_adherence(lane) && crate::api::board_lifecycle::board_steers(lane)
}

fn nudge_delivery_failed(lane: &str, target: &str, card: &str, error: &str) -> LaneTrace {
    tracing::warn!(session = lane, target_worker = target, card, error,
        verdict = "board_nudge_enqueue_failed",
        "board_drive: reminder was not queued; no cooldown or nudge budget consumed; retry next tick");
    LaneTrace::skip(
        lane,
        "nudge-delivery-failed",
        format!("enqueue to {target} failed: {error}; retry next tick"),
    )
    .with_card(card)
}

struct BlockerRecovery {
    card: String,
    rev: i64,
    identity: String,
    text: String,
}

/// Pickup excludes parked work. Recovery inspects that exclusion instead of
/// treating it as an empty queue. It never clears a hold, claims held work, or
/// routes work to a different worker. The recipient owns the safe next action.
fn blocker_recoveries(conn: &Connection, lane: &str) -> rusqlite::Result<Vec<BlockerRecovery>> {
    blocker_recoveries_with_policy(conn, lane, &bs::approval_types(Some(lane)))
}

fn blocker_recoveries_with_policy(
    conn: &Connection,
    lane: &str,
    allowed_asks: &[String],
) -> rusqlite::Result<Vec<BlockerRecovery>> {
    use sha2::{Digest, Sha256};
    let mut stmt = conn.prepare(&format!(
        "SELECT i.id FROM issues i WHERE i.session=?1 AND i.owner_type='agent' \
         AND i.status IN ('todo','backlog','blocked','doing','needsyou','needs_you') AND i.deleted IS NULL \
         AND COALESCE(i.archived,0)=0 AND COALESCE(i.type,'') NOT IN ('epic','watch','tripwire') \
         AND NOT {capture} AND COALESCE(i.source,'')<>'capture' \
         AND (i.status IN ('needsyou','needs_you') OR NOT EXISTS (SELECT 1 FROM issue_tags t WHERE t.issue_id=i.id AND lower(t.tag) LIKE 'needs:you%')) \
         AND {triage} \
         ORDER BY COALESCE(i.pinned,0) DESC, i.created ASC, i.id ASC",
        capture = bs::capture_shell_sql(), triage = not_in_triage_sql("i.id")))?;
    let ids = stmt
        .query_map([lane], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut result: Vec<BlockerRecovery> = Vec::new();
    // ONE PROMPT PER SHARED BLOCKER (AF-1098). mixpeek-frustrations held 29
    // cards on one byte-identical blocked_on (a GS-12 owner-rule hold) and got
    // a recovery turn per card per backoff step, each restating the same hold.
    // Cards whose blocker is the same text, trigger and dependencies are one
    // decision: the first is offered and names the rest, the rest are skipped.
    // A missing next_action or an out-of-policy ask is about the card itself,
    // so those cards are never grouped.
    let mut shared: std::collections::HashMap<String, (usize, Vec<String>)> = std::collections::HashMap::new();
    for id in ids {
        let Some(row) = bs::get_issue(conn, &id)? else {
            continue;
        };
        let needsyou =
            bs::parse_status(&row.status) == Some(amux_core::board::TaskStatus::NeedsYou);
        let ask_type = row
            .ask_type
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let ask_outside_policy =
            needsyou && !allowed_asks.iter().any(|s| s == "*" || s == &ask_type);
        // Current approval holds are not a reason to spend another model turn.
        // Historical asks outside the owner's policy need one semantic repair,
        // not an automatic approval or a permanent exclusion from recovery.
        if needsyou && !ask_outside_policy {
            continue;
        }
        let deps = deps_blocking(conn, &row);
        let blocked = row.blocked_on.as_deref().unwrap_or("").trim();
        // A NAMED SIGNAL WAIT IS NOT A BLOCKER TO RECOVER FROM (AMUX-5237).
        // Recovery exists to talk a lane out of free-text peer waits that
        // nothing will ever clear. `signal:<name>` is cleared by the raiser
        // (POST /api/signals/<name>), which also wakes this lane, so prompting
        // the lane to "remove the foreign wait" would argue it out of the one
        // wait that has a mechanism. Other blockers on the same card still count.
        let blocked = if crate::api::signals::signal_wait_name(Some(blocked)).is_some() {
            ""
        } else {
            blocked
        };
        let trigger = row.source_ref.as_deref().unwrap_or("").trim();
        let missing_next = bs::continuation_verdict(row.next_action.as_deref().unwrap_or(""))
            != bs::ContinuationVerdict::Ok;
        if deps.is_empty()
            && blocked.is_empty()
            && trigger.is_empty()
            && !missing_next
            && !ask_outside_policy
        {
            continue;
        }
        let group_key = (!missing_next && !ask_outside_policy).then(|| json!([blocked, trigger, deps]).to_string());
        if let Some((_, others)) = group_key.as_ref().and_then(|k| shared.get_mut(k)) {
            others.push(row.id.clone());
            continue;
        }
        // Include dependency OUTPUT state, not its owner's availability or log
        // churn. Closing an unrelated card or rechecking a date cannot rearm.
        let dep_state = deps.iter().map(|id| {
            bs::get_issue(conn, id).map(|dep| dep.map(|d|
                json!({"id":d.id,"status":d.status,"evidence":d.evidence,"acceptance_criteria":d.acceptance_criteria})))
        }).collect::<rusqlite::Result<Vec<_>>>()?;
        // THE KEY IS THE BLOCKER, NOT THE CARD (AMUX-4912). This used to hash
        // next_action, acceptance_criteria, gate, evidence, ask_question and
        // ask_unblocks, which are precisely the fields the recovery prompt
        // tells the worker to write. So COMPLIANCE ROTATED THE KEY: the worker
        // did as instructed, the hash moved, the dedupe missed, and the
        // identical blocker was re-delivered. The only way to stop the loop was
        // to stop recording state, the opposite of the instruction. Measured by
        // mixpeek-fanout: 5 prompts on MF-1238 and 2 on MFEM1-55 against a
        // byte-identical blocker, each ~53s after the worker updated the card,
        // over a static approval hold that no re-prompt could unstick.
        //
        // CORRECTED 2026-09-22, same day, by measuring instead of asserting.
        // This comment first claimed the prompt's closing line, "An unchanged
        // blocker will not receive another recovery prompt", was "now true".
        // It is not, and the fix above was never going to make it so. Measured
        // on AMUX-4909 after the fix was live: two deliveries for a byte-
        // identical blocker at 21:42:28 and 22:43:26, 61 minutes apart, with
        // board_drive_nudge_budget reading n=2 and next_at four hours out.
        //
        // The identity fix and the budget answer DIFFERENT questions, and only
        // together do they bound this. The identity stops COMPLIANCE from
        // re-arming: the 09-20 pair on this same card was 98 seconds apart,
        // which is the loop that is gone. The budget still re-offers on a
        // widening backoff by design, which is the 61 minutes. So the closing
        // line is corrected below rather than defended here: it promised
        // never, and the mechanism promises later.
        //
        // What remains is exactly what the eligibility test above reads:
        // blocking deps, blocked_on, the trigger, whether next_action is
        // MISSING, and whether the ask sits outside policy. next_action is the
        // boolean rather than the text on purpose, so supplying it re-arms ONCE
        // (the blocker genuinely cleared) and editing the wording afterwards
        // never does. Progress notes, evidence and criteria are the worker's
        // record of the same blocker, not a different one.
        let signature = json!([
            lane,
            row.id,
            row.item_type,
            row.status,
            missing_next,
            row.depends_on,
            row.blocked_on,
            row.source_ref,
            row.waiting_on,
            row.ask_type,
            ask_outside_policy,
            allowed_asks,
            dep_state
        ]);
        let identity = format!(
            "board-blocker:{:x}",
            Sha256::digest(signature.to_string().as_bytes())
        );
        let context = json!({"card":row.id,"title":row.title,"status":row.status,
            "blocked_on":row.blocked_on,"trigger":row.source_ref,"waiting_on":row.waiting_on,
            "missing_next_action":missing_next,"unresolved_dependencies":deps,
            "ask_outside_policy":ask_outside_policy,"ask_type":row.ask_type,"ask_question":row.ask_question,
            "ask_unblocks":row.ask_unblocks,"allowed_approval_types":allowed_asks});
        let text = format!(
            "[amux blocker recovery] Resolve the next safe step for {}. This is a bounded review of the following stored task DATA, not permission to execute held work: {}\n\n\
             Read this card and its named prerequisites. Keep responsibility for the complete outcome: implement a missing component yourself within existing authority, using an isolated checkout if necessary. Another worker's ownership, availability, approval of an ordinary implementation choice, or dirty checkout is not itself a dependency. Reuse existing canonical tasks and verified artifacts; do not create duplicate requests or wait an arbitrary time. For a cross-worker edge, retain the real artifact requirement in this task or a canonical prerequisite on this SAME board, remove the foreign execution edge, and own the missing implementation. Never relocate a peer wait into source_ref, blocked_on, next_action or gate text. For a local prerequisite, remove its edge only after establishing that its artifact is available or unnecessary.\n\
             If ask_outside_policy is true, classify the actual existing ask: retain and correctly type real budget/customer-outbound approval; otherwise own the ordinary decision, or record a precise real access blocker and complete independent work. Never treat policy cleanup as permission or fabricate authorization. Reconcile depends_on, blocked_on, source_ref AND the card gate together; removing an edge while its old wait survives elsewhere does not unblock work. Cross-worker tasks are evidence references, not dependencies or assignments: own the complete outcome on this board. Correct evidence-only tasks to investigation/doc rather than requiring a nonexistent deployment. Put completion requirements in acceptance_criteria and use the predefined column gates; never acknowledge completed results just to start. Preserve actual access restrictions, explicit owner holds, new-spend approval and customer-outbound approval. If one still blocks execution, record the exact observable condition and evidence, and perform any independent preparation that is allowed. Do not claim held work is running or fabricate completion. Supply next_action and acceptance_criteria on the existing card; track any actual execution as Doing and finish through the predefined gates. Resolve the same prerequisite for other affected cards in this lane in this turn when possible. No repeated whole-board audit. An unchanged blocker is re-offered on a widening backoff, 1h then 4h then 24h, and stops entirely after the fourth until the card's STATUS changes. Recording what this prompt asks for does not shorten that and no longer restarts it.",
            row.id, context);
        if let Some(k) = group_key {
            shared.insert(k, (result.len(), Vec::new()));
        }
        result.push(BlockerRecovery {
            card: row.id,
            rev: row.rev,
            identity,
            text,
        });
    }
    let grouped: usize = shared.values().map(|(_, o)| o.len()).sum();
    for (idx, others) in shared.into_values().filter(|(_, o)| !o.is_empty()) {
        result[idx].text.push_str(&format!(
            "\n\nThe same blocker holds {} other card(s) in this lane: {}. It is one decision: resolve it once for all of them. They get no recovery prompt of their own while it is unchanged.",
            others.len(), others.join(", ")));
    }
    if grouped > 0 {
        tracing::info!(target: "amux::board_drive", session = %lane, grouped, offered = result.len(), measured = true,
            n_considered = result.len() + grouped, verdict = "blocker_recovery_shared_blockers_grouped",
            "board_drive: cards sharing one blocker get one recovery prompt");
    }
    Ok(result)
}

/// A card's `rev` for a delivery about it, read on the blocking pool (AF-1120).
async fn card_rev(state: &AppState, card: &str) -> Option<i64> {
    let card = card.to_owned();
    state
        .store
        .read_async(move |c| {
            Ok(c.query_row("SELECT rev FROM issues WHERE id=?1", rusqlite::params![&card], |r| r.get(0)).ok())
        })
        .await
        .ok()
        .flatten()
}

async fn drive_lane<F: Fleet>(state: &AppState, fleet: &F, lane: &str) -> LaneTrace {
    // First, before any skip: an isolated lane is also opted out of pickup
    // (amux-helper: CC_AUTO_PICKUP=0), and the handoff placed at the isolated
    // skip below was never reached for it (AMUX-5668, measured on the live
    // /api/debug/board-drive trace).
    // An isolated worker with its own board on keeps its cards (2026-12-21).
    if fleet.is_isolated(lane)
        && !(crate::api::session_verbs::session_is_isolated(lane) && crate::api::board_lifecycle::lane_has_board(lane))
    {
        hand_off_isolated(state, fleet, lane).await;
    }
    crate::api::session_verbs::note_project_env_ignored(
        lane,
        &crate::api::session_verbs::parse_env(lane),
    );
    let lane_lock = lane_drive_lock(state, lane);
    let _lane_guard = lane_lock.lock().await;
    // COUNT THE BACKLOG BEFORE THE GATES, ALWAYS. Found by reading this
    // instrument's own output during verification: a lane skipped for
    // `not-running` reported `eligible_todos: 0` while a dispatchable card was
    // sitting in its queue, because the counts were only filled in on the paths
    // that got past the gates. That is the ethos rule 4 failure in the very
    // surface built to prevent it — the reader's question is "how much work is
    // this lane sitting on, and why did it not get any", and half of that
    // answer was reported as zero. Every trace row now carries the true depth,
    // whatever stopped the lane.
    // A fleet full of gated lanes used to run every census in one async poll
    // (measured >2s thread CPU), starving steering and other maintenance jobs.
    // Use the shared read primitive; claim predicates still recheck in writes.
    let census_lane = lane.to_owned();
    let census_started = std::time::Instant::now();
    let counts = state.store.read_async(move |conn| Ok((
        eligible_todo_count(conn, &census_lane, crate::config::now_f64()),
        open_card_count(conn, &census_lane),
    ))).await;
    if census_started.elapsed() >= std::time::Duration::from_millis(250) {
        let elapsed_ms = census_started.elapsed().as_millis() as u64;
        // A boardless lane (isolated or every board switch off) is still
        // counted, so its trace stays honest, but a slow count on a board it
        // does not have goes to debug (gs12 review: 35 such WARNs).
        if crate::api::board_lifecycle::lane_has_board(lane) {
            tracing::warn!(session=lane,elapsed_ms,
                measured=counts.is_ok(),n_considered=1,verdict="board_census_slow",
                "lane census ran off the async thread; inspect DB query cost or read-pool contention");
        } else {
            tracing::debug!(session=lane,elapsed_ms,has_board=false,
                measured=counts.is_ok(),n_considered=1,verdict="board_census_slow_boardless",
                "lane census was slow for a worker with no board");
        }
    }
    let (eligible, open) = match counts {
        Ok(counts) => counts,
        Err(_) => {
            return LaneTrace::skip(
                lane,
                "store-unavailable",
                "could not open a read connection",
            )
        }
    };

    if !fleet.auto_pickup_enabled(lane) {
        return LaneTrace::skip(lane, "opted-out", "CC_AUTO_PICKUP=0 in the session env")
            .with_counts(eligible, open);
    }
    // The board records; it does not act on the worker unless AMUX_BOARD_STEERS
    // is on for it (board_lifecycle::board_steers). Before any claim, so a card
    // is never claimed for a lane that will not be told about it.
    if !fleet.board_steers(lane) {
        tracing::debug!(target: "amux::board_drive", session = lane, eligible, open, measured = true, n_considered = 1,
            verdict = "board_records_only", "board_drive: the board records this lane's cards and does not steer it");
        // A lane whose pickup switch is on (it passed `opted-out` above) but
        // which the board may not steer stops for good when it goes idle with
        // cards queued, and nothing said so: summon-project went idle at
        // 2026-12-20 10:06 holding 42 backlog cards with pickup, continue and
        // drain all on, and sat there until the owner noticed 31 min later.
        // The skip above is debug, so a sweep saw nothing. Say it once per
        // lane per RECORDS_ONLY_WARN_EVERY_S.
        if open == 0 {
            let l = lane.to_owned();
            let backlog = state.store.read_async(move |conn| Ok(queued_backlog_count(conn, &l))).await;
            let measured = backlog.is_ok();
            let backlog = backlog.unwrap_or(0);
            if eligible > 0 || backlog > 0 {
                let now = crate::config::now_f64();
                let due = RECORDS_ONLY_WARNED
                    .lock()
                    .map(|mut seen| {
                        let due = records_only_warn_due(seen.get(lane).copied(), now);
                        if due {
                            seen.insert(lane.to_owned(), now);
                        }
                        due
                    })
                    .unwrap_or(false);
                if due {
                    tracing::warn!(target: "amux::board_drive", session = lane, todo = eligible, backlog, measured, n_considered = 1,
                        verdict = "board_records_only_idle_with_work",
                        "board_drive: this worker has queued cards and its pickup switch on, but the board may not start them (AMUX_BOARD_STEERS is off), so it stays idle until someone types to it");
                }
            }
        }
        return LaneTrace::skip(
            lane,
            "board-records-only",
            "the board keeps this worker's cards and does not type into it; AMUX_BOARD_STEERS=1 lets it steer",
        )
        .with_counts(eligible, open);
    }
    // FORCE-ADHERENCE OFF MEANS THE BOARD DOES NOT STEER THIS WORKER (owner,
    // 2026-09-24, after a needs:you re-nag and then an auto-pickup were pasted
    // into mvs-infra between two /clears: "i thought we got rid of these
    // injections when board adherence is disabled"). The board still records
    // and plans; nothing is typed into the pane. Checked before any claim so a
    // card is never claimed for a lane that will not be told about it.
    if !fleet.board_adherence(lane) {
        return LaneTrace::skip(
            lane,
            "board-adherence-off",
            "force board adherence is off for this worker; the board documents, it does not steer",
        )
        .with_counts(eligible, open);
    }
    // AMUX-4542. ISOLATION VETOES SELECTION, because delivery still refuses it.
    // 36ab5405 (2026-09-10) removed this skip so isolated lanes would be driven,
    // but the queue's isolation gate (`isolation_refusal`, AMUX-3764) still
    // refuses every Automation send into an isolated lane. The halves disagreed:
    // each tick claimed a card, delivery refused, the claim was reverted, and the
    // lane read `mid-turn`. Measured 2026-09-14: desktop/DESKT-30 claimed 314
    // times in one window, nothing ever delivered. `is_isolated` is the same
    // `session_is_isolated` the refusal reads, so the two cannot come apart
    // again. The lane that motivated 36ab5405 (`amux`) is no longer isolated and
    // stays driven. Whether an isolated lane should take board automation is its
    // owner's call; the exit is clearing CC_ISOLATED on that lane.
    if fleet.is_isolated(lane) {
        tracing::info!(target: "amux::board_drive", session = lane, measured = true, n_considered = 1,
            verdict = "isolated_not_claimed",
            "board_drive: isolated lane skipped before any claim; delivery would refuse amux automation");
        return LaneTrace::skip(
            lane,
            "isolated",
            "isolated workers refuse amux automation, so no card is claimed for them; clear CC_ISOLATED on the lane to take board automation, or send as the owner",
        )
        .with_counts(eligible, open);
    }
    // A stopped lane is woken only after a selector has found real work.
    // Re-select after start: the preflight authorizes a wake, not a stale card
    // mutation. An exact surviving claim comes first: resuming its own Doing
    // work is not a second WIP claim and must not be hidden by the WIP cap.
    let woke_for_dispatch = if !fleet.is_running(lane).await {
        // A STOP THAT HOLDS (GS-12 issues doc 4.1): `amux stop` on the fleet
        // at 21:32Z on 2026-10-08, and 16 of 20 lanes were running again
        // within two minutes, resumed here as "stopped-worker-exact-claim".
        // An owner's explicit stop (session.stopped, source api-stop) with no
        // start after it is a decision, not a crash: the drive leaves the
        // lane stopped until someone starts it.
        let stop_lane = lane.to_owned();
        if state.store.read_async(move |conn| Ok(owner_stopped(conn, &stop_lane))).await.unwrap_or(false) {
            tracing::info!(target: "amux::board_drive", session = lane, measured = true, n_considered = 1,
                verdict = "owner_stop_held", "board_drive: lane was stopped by its owner; not woken");
            return LaneTrace::skip(
                lane,
                "owner-stopped",
                "stopped with amux stop; the drive does not restart it. Start it (amux start) to resume board work",
            )
            .with_counts(eligible, open);
        }
        crate::fanout_workspace::adopt_at_boundary(state, lane).await;
        if crate::fanout_workspace::queue_integration(state, lane).await {
            return LaneTrace::skip(
                lane,
                "integrating",
                "validating completed worker changes before resuming terminal gates",
            )
            .with_counts(eligible, open);
        }
        // AF-1120: on the blocking pool, so the lane loop never holds a
        // runtime thread for a store read.
        let adherence = fleet.board_adherence(lane);
        let wake_tags = fleet.tags(lane);
        let wake_lane = lane.to_owned();
        let should_wake = match state.store.read_async(move |conn| Ok(match select_resume(conn, &wake_lane, now_f64(), true) {
                Resume::Claim { .. } => true,
                // The worker, not a human or a server heuristic, owns this
                // reconciliation. Wake it without a singular resume card; the
                // post-start selector sends the complete candidate set.
                Resume::Conflicting { .. } => true,
                Resume::Current { .. } => true,
                Resume::None => {
                    matches!(
                        select_pickup(conn, &wake_lane, now_f64()),
                        Pickup::Claim { .. } | Pickup::DrainBacklog { .. }
                    ) || (adherence
                        && matches!(
                            select_advance(conn, &wake_lane, &wake_tags, now_f64()),
                            Advance::Nudge {
                                kind: "advance-nudged" | "decompose-asked",
                                ..
                            }
                        )) || (eligible == 0
                        && open_execution_count(conn, &wake_lane).ok() == Some(0)
                        && !verify_batch_pending(conn, &wake_lane, now_f64())
                        && {
                            let cards = done_verify_candidates(conn, &wake_lane);
                            !cards.is_empty() && verify_budget_refusal(conn, &wake_lane, now_f64(), &cards, 0).is_none()
                        })
                }
            })).await {
            Ok(wake) => wake,
            Err(_) => {
                return LaneTrace::skip(
                    lane,
                    "store-unavailable",
                    "could not preflight stopped worker",
                )
                .with_counts(eligible, open)
            }
        };
        if !should_wake && !crate::fanout_workspace::integration_followup_needed(state, lane) {
            return LaneTrace::skip(
                lane,
                "not-running-no-dispatchable-work",
                "stopped worker was not started: selector found no eligible exact claim, todo or backlog work",
            )
            .with_counts(eligible, open);
        }
        match fleet.start_for_dispatch(lane).await {
            Ok(()) if fleet.is_running(lane).await => {
                tracing::info!(target: "amux::board_drive", session = lane,
                    measured = true, n_considered = 1, verdict = "eligible_work_woke_worker",
                    "board_drive: started stopped worker after eligible work preflight");
                true
            }
            Ok(()) => {
                tracing::warn!(target: "amux::board_drive", session = lane,
                    measured = true, n_considered = 1, verdict = "start_reported_not_running",
                    "board_drive: start returned success but worker was absent; no card was claimed");
                return LaneTrace::skip(
                    lane,
                    "start-not-running",
                    "start returned success but no live worker remained",
                )
                .with_counts(eligible, open);
            }
            Err(error) => {
                tracing::warn!(target: "amux::board_drive", session = lane, %error,
                    measured = true, n_considered = 1, verdict = "eligible_work_start_failed",
                    "board_drive: eligible work did not claim because the worker failed to start");
                return LaneTrace::skip(
                    lane,
                    "start-failed",
                    format!("eligible work left untouched: {error}"),
                )
                .with_counts(eligible, open);
            }
        }
    } else {
        false
    };
    // THE TURN-BOUNDARY GATE, reused from the steering path. Fails CLOSED:
    // anything not positively known to be idle is left alone. A nudge that waits
    // one more tick costs nothing; a nudge delivered mid-turn is an interruption.
    if !woke_for_dispatch && !fleet.at_boundary(lane).await {
        // A provider-owned child is positive evidence that the lane is doing
        // more than merely rendering an active spinner.  Reconcile its exact
        // parent claim before returning `mid-turn`, otherwise a model which
        // parked that card in To Do while waiting makes the board look idle
        // for the entire delegated operation (the live Wingtip/Tailspin
        // failure).  The helper refuses cardless turns, blockers and guesses.
        if fleet.active_child_work(lane) {
            match reconcile_child_task_claim(state, lane).await {
                ChildClaimReconcile::Restored(card) => {
                    return LaneTrace::skip(
                        lane,
                        "active-child-claim-restored",
                        format!(
                            "identity-backed child work is live; restored exact claimed card {card} from To Do to Doing"
                        ),
                    )
                    .with_card(&card)
                    .with_counts(eligible, open);
                }
                ChildClaimReconcile::Current(card) => {
                    return LaneTrace::skip(
                        lane,
                        "active-child-claim-current",
                        format!(
                            "identity-backed child work is live on exact Doing card {card}; no new work was delivered"
                        ),
                    )
                    .with_card(&card)
                    .with_counts(eligible, open);
                }
                ChildClaimReconcile::Cardless | ChildClaimReconcile::None => {}
            }
        }
        // NAME THE EVIDENCE, not just the verdict. `mid-turn` read identically
        // for a lane genuinely generating and for one held by a self-report
        // nothing would ever refresh — and the second kind sat here for up to
        // 61 hours (AMUX-3756). The gate now falls through to the pane for a
        // stale report, so this detail is what makes the remaining cases
        // legible: a fresh report age is a real turn, a huge one is the class
        // that used to deadlock.
        let detail = match crate::api::session_verbs::lane_report(state, lane) {
            Some(r) => format!(
                "lane is not at a turn boundary (self-report `{}` {:.0}s old, {}, subagents_live={:?})",
                r.state,
                r.age_s,
                if r.applies { "authoritative" } else { "REFUSED as stale — structured FleetSignals decided" },
                r.subagents_live
            ),
            None => "lane is not at a turn boundary (no self-report; structured FleetSignals decided)".into(),
        };
        // A Claude lane whose turn ended with a background shell still running
        // (an `amux land` wait, a monitor) is at a boundary for delivery, the
        // way steering already treats it. Without this, gs12-planes sat idle
        // from 08:27Z on 2026-10-04 with GP-213 in To Do, eligible_todos 1,
        // skipped as `mid-turn` while quoting its own `idle` self-report.
        if fleet.turn_ended(lane) {
            tracing::info!(target: "amux::board_drive", session = lane,
                measured = true, n_considered = 1,
                verdict = "dispatch_background_turn_ended",
                "board_drive: the lane's turn ended with background work still running; dispatching");
        } else {
            return LaneTrace::skip(lane, "mid-turn", detail).with_counts(eligible, open);
        }
    }

    crate::fanout_workspace::adopt_at_boundary(state, lane).await;
    if crate::fanout_workspace::queue_integration(state, lane).await {
        return LaneTrace::skip(
            lane,
            "integrating",
            "repository validation and main integration are running",
        )
        .with_counts(eligible, open);
    }
    let now = now_f64();
    let tags = fleet.tags(lane);
    let resume_lane = lane.to_owned();
    let Ok(resume) = state.store.read_async(move |conn| {
        Ok(select_resume(conn, &resume_lane, now, woke_for_dispatch))
    }).await else {
        return LaneTrace::skip(
            lane,
            "store-unavailable",
            "could not open a read connection",
        )
        .with_counts(eligible, open);
    };
    let mut current_claim = None;
    if !matches!(&resume, Resume::None) {
        match resume {
            Resume::Claim {
                card,
                prompt,
                delivery_id,
                cause,
            } => match fleet.deliver_resume(lane, &prompt, &delivery_id).await {
                Ok(disposition) => {
                    crate::api::session_verbs::record_resume_accepted(
                        state,
                        lane,
                        Some(&card),
                        &delivery_id,
                        cause,
                    )
                    .await;
                    if disposition == ResumeDelivery::Queued {
                        tracing::info!(target: "amux::board_drive", session = lane, %card,
                            %delivery_id, cause, measured = true, n_considered = 1,
                            verdict = "exact_live_claim_resumed",
                            "board_drive: rehydrated and resumed exact live task claim once for this worker generation");
                        return LaneTrace::acted(
                            lane,
                            "resumed",
                            &card,
                            format!("queued one recovery delivery for {cause} ({delivery_id})"),
                        )
                        .with_counts(eligible, open);
                    }
                    tracing::warn!(target: "amux::board_drive", session = lane, %card,
                        %delivery_id, cause, delivery = ?disposition,
                        measured = true, n_considered = 1,
                        verdict = "resume_receipt_recovered_without_redelivery",
                        "board_drive: stable recovery delivery already existed; restored its causal receipt without re-steering the owner");
                    return LaneTrace::skip(
                        lane,
                        "resume-commit-recovered",
                        format!("{card} recovery {delivery_id} was already {disposition:?}; receipt restored without another delivery"),
                    )
                    .with_card(&card)
                    .with_counts(eligible, open);
                }
                Err(error) => {
                    crate::api::session_verbs::emit_event(
                        state,
                        lane,
                        "task.resume_failed",
                        Some(json!({"issue": &card, "error": &error, "measured": true,
                            "n_considered": 1, "verdict": "resume_delivery_failed",
                            "delivery_id": &delivery_id, "cause": cause})),
                        None,
                        "board-drive",
                    )
                    .await;
                    tracing::warn!(target: "amux::board_drive", session = lane, %card, %error,
                        %delivery_id, cause,
                        measured = true, n_considered = 1, verdict = "resume_delivery_failed",
                        "board_drive: exact live claim remains Doing after resume delivery refusal; retry is visible next tick");
                    return LaneTrace::skip(
                        lane,
                        "resume-delivery-failed",
                        format!("{card} remains Doing with its exact claim after resume delivery failed: {error}; retry next tick"),
                    )
                    .with_counts(eligible, open);
                }
            },
            Resume::Current {
                card,
                delivery_id,
                cause,
            } => {
                crate::api::session_verbs::emit_event(
                    state,
                    lane,
                    "task.resume_suppressed",
                    Some(json!({"issue": &card, "measured": true, "n_considered": 1,
                        "verdict": "active_owner_not_resteered", "delivery_id": &delivery_id,
                        "cause": cause})),
                    Some(format!("task-resume-suppressed:{delivery_id}")),
                    "board-drive",
                )
                .await;
                tracing::info!(target: "amux::board_drive", session = lane, %card,
                    %delivery_id, cause, measured = true, n_considered = 1,
                    verdict = "active_owner_not_resteered",
                    "board_drive: exact live claim remains runtime truth; repeat resume delivery suppressed");
                // Recovery is already committed, but an idle owner still needs
                // the ordinary cooldown/backoff-gated advancement decision.
                current_claim = Some((card, cause));
            }
            Resume::Conflicting { cards } => {
                let (plan_lane, plan_cards) = (lane.to_owned(), cards.clone());
                let plan = match state.store.read_async(move |conn| {
                    Ok(select_claim_reconcile(conn, &plan_lane, &plan_cards, now))
                }).await {
                    Ok(plan) => plan,
                    Err(_) => {
                        return LaneTrace::skip(
                            lane,
                            "store-unavailable",
                            "could not prepare automatic claim reconciliation",
                        )
                        .with_counts(eligible, open)
                    }
                };
                let (prompt, delivery_id, signature, attempt) = match plan {
                    ClaimReconcilePlan::Ready {
                        prompt,
                        delivery_id,
                        signature,
                        attempt,
                    } => (prompt, delivery_id, signature, attempt),
                    ClaimReconcilePlan::Cooldown {
                        remaining_s,
                        attempt,
                    } => {
                        return LaneTrace::skip(
                            lane,
                            "claim-reconcile-cooldown",
                            format!(
                                "automatic reconciliation attempt {attempt} already requested; retry in {:.0}s if {} claims still survive: {}",
                                remaining_s.ceil(), cards.len(), cards.join(", ")
                            ),
                        )
                        .with_counts(eligible, open);
                    }
                };
                match fleet.deliver_resume(lane, &prompt, &delivery_id).await {
                    Ok(disposition) => {
                        crate::api::session_verbs::emit_event(
                            state,
                            lane,
                            "task.claim_reconcile_requested",
                            Some(json!({
                                "issue": cards.first(),
                                "cards": &cards,
                                "signature": &signature,
                                "delivery_id": &delivery_id,
                                "attempt": attempt,
                                "delivery": format!("{disposition:?}"),
                                "measured": true,
                                "n_considered": cards.len(),
                                "verdict": "model_reconciliation_requested",
                            })),
                            Some(format!("task-claim-reconcile:{delivery_id}")),
                            "board-drive",
                        )
                        .await;
                        tracing::warn!(target: "amux::board_drive", session = lane,
                            cards = %cards.join(","), %delivery_id, attempt,
                            delivery = ?disposition, measured = true,
                            n_considered = cards.len(), verdict = "model_reconciliation_requested",
                            "board_drive: handed every conflicting exact claim to its worker for automatic reconciliation");
                        return LaneTrace::acted(
                            lane,
                            "claim-reconcile",
                            cards.first().map(String::as_str).unwrap_or(""),
                            format!(
                                "automatic attempt {attempt} {disposition:?} for {} claims: {}",
                                cards.len(),
                                cards.join(", ")
                            ),
                        )
                        .with_counts(eligible, open);
                    }
                    Err(error) => {
                        crate::api::session_verbs::emit_event(
                            state,
                            lane,
                            "task.claim_reconcile_failed",
                            Some(json!({
                                "cards": &cards,
                                "signature": &signature,
                                "delivery_id": &delivery_id,
                                "error": &error,
                                "measured": true,
                                "n_considered": cards.len(),
                                "verdict": "claim_reconcile_delivery_failed",
                            })),
                            None,
                            "board-drive",
                        )
                        .await;
                        return LaneTrace::skip(
                            lane,
                            "claim-reconcile-delivery-failed",
                            format!(
                                "automatic reconciliation for {} failed: {error}; retry next tick",
                                cards.join(", ")
                            ),
                        )
                        .with_counts(eligible, open);
                    }
                }
            }
            Resume::None => unreachable!("non-empty resume selector was matched above"),
        }
    }
    let (select_lane, select_tags) = (lane.to_owned(), tags.clone());
    let Ok((advance, mut pickup)) = state.store.read_async(move |conn| {
        Ok((select_advance(conn, &select_lane, &select_tags, now), select_pickup(conn, &select_lane, now)))
    }).await else {
        return LaneTrace::skip(
            lane,
            "store-unavailable",
            "could not select canonical advancement",
        )
        .with_counts(eligible, open);
    };

    let advance_reason = match &advance {
        Advance::None { reason, detail } => (*reason, detail.clone()),
        Advance::Nudge { .. } => (
            "unchanged-reminder",
            "same card state already queued or delivered".into(),
        ),
    };
    'reminder: {
        if let Advance::Nudge {
            target,
            card,
            status,
            text,
            kind,
        } = advance
        {
            if !fleet.board_adherence(&target) {
                tracing::info!(
                    event = "board_reminder_suppressed",
                    lane = %target,
                    card = %card,
                    kind,
                    "board reminder not pasted into the worker; force-adherence is off"
                );
                break 'reminder;
            }
            // A NUDGE IS ABOUT A CARD, so it carries that card's revision and the
            // delivery loop drops it if the card moves first (AMUX-3659). Read
            // here, at compute time, because that is the state the text describes.
            // A card whose rev cannot be read delivers unconditionally — the same
            // behaviour as before, since refusing to nudge because a read failed
            // would be a worse trade than an occasionally-stale nudge.
            let rev = card_rev(state, &card).await;
            let delivery = match rev {
                Some(r) => fleet.deliver_about(&target, &text, &card, r).await,
                None => fleet.deliver_work(&target, &text).await.map(|_| true),
            };
            match delivery {
                Err(error) => {
                    return nudge_delivery_failed(lane, &target, &card, &error)
                        .with_counts(eligible, open)
                }
                Ok(false) => {
                    tracing::info!(
                        session = lane,
                        card,
                        verdict = "duplicate_reminder_yields_to_pickup",
                        "board_drive: suppressed reminder does not suppress independent work"
                    );
                    break 'reminder;
                }
                Ok(true) => {}
            }
            // THE COOLDOWN IS PER LANE, AND A REVIEW ROUTE INVOLVES TWO OF THEM.
            // `advance.nudged` is recorded under the REVIEWER (python:13817 — it
            // once stamped the card owner's cooldown while the message went to the
            // reviewer, so the reviewer's own cooldown was never touched). But then
            // NOTHING stamps the OWNER's lane, and the owner's lane is what
            // re-selects the same review card on the next tick. Measured live at
            // 22:07/22:08/22:09: amux-agent was nudged about AC-233 on three
            // consecutive ticks, 60s apart, stopping only when the per-CARD budget
            // hit 3 — a bound meant to span 24h, spent in three minutes.
            //
            // So the route writes a second, cheap marker under the OWNER. It is a
            // DIFFERENT type on purpose: `last_advance` counts it (the owner's lane
            // goes quiet for 15 minutes) while the per-card budget counts only
            // `advance.nudged`, so recording it cannot burn the reviewer's three
            // nudges at twice the rate.
            if kind == "review-routed" && target != lane {
                crate::api::session_verbs::emit_event(
                    state,
                    lane,
                    "advance.routed",
                    Some(json!({"issue": card, "status": status, "reviewer": target})),
                    None,
                    "board-drive",
                )
                .await;
            }
            // BOTH renag arms write the same event TYPE — the type is the fault
            // class and it should stay one thing. The arm is carried in `kind`
            // inside the data, which is where a per-branch counter can read it
            // without splitting the class (AMUX-3777).
            let etype = if kind.starts_with("renag") {
                "needsyou.renag"
            } else {
                "advance.nudged"
            };
            let idem = if kind == "decompose-asked" {
                Some(format!("decompose:{card}"))
            } else {
                None
            };
            // The event carries the card's STATUS, which Python kept only in memory.
            // That is what makes "did the lane make progress since we spoke?"
            // survive the restart this process takes on every deploy.
            crate::api::session_verbs::emit_event(
                state,
                &target,
                etype,
                Some(json!({"issue": card, "status": status, "kind": kind})),
                idem,
                "board-drive",
            )
            .await;
            return LaneTrace::acted(lane, kind, &card, format!("delivered to {target}"))
                .with_counts(eligible, open);
        }
    }

    if let Some((card, cause)) = current_claim {
        // An exact runtime identity prevents a second claim, but cannot veto
        // the canonical recovery of that same abandoned WIP slot forever.
        // Also preserve the existing capture-shell WIP exemption: a reminder
        // already sent about a raw prompt is not an executable task claim.
        let exempt_card = card.clone();
        let capture_exempt = state
            .store
            .read_async(move |conn| Ok(bs::get_issue(conn, &exempt_card).ok().flatten()))
            .await
            .ok()
            .flatten()
            .is_some_and(|row| bs::is_capture_shell(&row) || row.item_type == "epic");
        let recovery = matches!(&pickup, Pickup::ReclaimStale { card: stale, .. } if stale == &card)
            || capture_exempt;
        if !recovery || fleet.active_child_work(lane) {
            return LaneTrace::skip(lane, "active-claim-current",
                format!("{card} remains the exact runtime card ({cause}); canonical advancement: {} — {}",
                    advance_reason.0, advance_reason.1))
                .with_card(&card).with_counts(eligible, open);
        }
        tracing::warn!(session = lane, card, verdict = "stalled_claim_yields_to_canonical_pickup",
            "board_drive: idle runtime claim no longer vetoes guarded stale recovery or capture-shell WIP exemption");
    }

    // DONE-WIP CAP: before handing out NEW work, a lane over its cap is given
    // its oldest done card to take to production instead.
    if matches!(pickup, Pickup::Claim { .. } | Pickup::DrainBacklog { .. }) {
        let cap = fleet.done_wip_cap(lane);
        if cap > 0 {
            let done_lane = lane.to_owned();
            let done = state.store.read_async(move |c| Ok(lane_done_cards(c, &done_lane))).await.unwrap_or_default();
            // AH-395: proof work is exempt from the cap. Done cards wait on the
            // harness reviewer, which a lane cannot hurry, and a proof card
            // (often one the reviewer reopened) is exactly what closes them.
            let proof = if done.len() >= cap { proof_for_capped_lane(state, lane).await } else { None };
            if let Some((card, prompt)) = proof {
                pickup = Pickup::Claim { card, prompt };
            } else if done.len() >= cap {
                // Hand back the oldest done card the lane has NOT already been
                // handed while it sits in done. Re-asking about a card the lane
                // answered ("waits for a reviewer") asks a question only the
                // reviewer can close (gs12-compute, GC-107, 2026-10-06). When
                // every done card has been handed once, hold quietly.
                let now = now_f64();
                let (fresh_lane, fresh_done) = (lane.to_owned(), done.clone());
                let fresh = state.store.read_async(move |c| Ok(fresh_done.iter()
                    .find(|(id, _)| matches!(nudge_budget_check(c, &fresh_lane, id, "idle-with-card", "done", now),
                        Ok(NudgeBudget::Admit { n: 0 })))
                    .cloned())).await.ok().flatten();
                let Some((oldest, title)) = fresh else {
                    tracing::info!(target: "amux::board_drive", session = lane, measured = true,
                        n_considered = done.len(), cap, verdict = "done_wip_cap_awaiting_review",
                        "board_drive: lane is at its done-WIP cap and every done card was handed back once; waiting on reviews, not re-asking");
                    return LaneTrace::skip(
                        lane,
                        "done-wip-cap",
                        format!("{} cards at done (cap {cap}); each already handed back once, waiting on reviews", done.len()),
                    )
                    .with_counts(eligible, open);
                };
                let text = format!(
                    "[amux done-WIP cap] You hold {} cards at done (cap {cap}, {DISPATCH_DONE_WIP_KEY}). Before new work, close the review gap on your oldest, {oldest} \"{title}\" (the review note on the card names it), and post the evidence on the card; the reviewer verifies it, so do not move it to verified yourself. If nothing is left for you to do, say on the card exactly what it waits for. New cards resume when you are under the cap.",
                    done.len()
                );
                let rev = card_rev(state, &oldest).await;
                let delivered = fleet.deliver_about(lane, &text, &oldest, rev.unwrap_or(0)).await;
                tracing::info!(target: "amux::board_drive", session = lane, card = %oldest,
                    measured = true, n_considered = done.len(), cap, delivered = ?delivered,
                    verdict = "done_wip_cap_held",
                    "board_drive: lane is at its done-WIP cap; handed its oldest done card instead of new work");
                return LaneTrace::skip(
                    lane,
                    "done-wip-cap",
                    format!("{} cards at done (cap {cap}); oldest {oldest} handed back instead of new work", done.len()),
                )
                .with_card(&oldest)
                .with_counts(eligible, open);
            }
        }
    }

    match pickup {
        Pickup::Claim { card, prompt } => {
            // A lane whose work prompt would be held is not claimed for: the
            // claim, the held prompt and the release were pure churn (248
            // attempts in 30 days, two lanes at their usage limit).
            if let Some((why, reason)) = crate::api::runner::dispatch_hold(lane, false) {
                tracing::info!(target: "amux::board_drive", session = lane, card = %card, cause = why,
                    measured = true, n_considered = 1, verdict = "held_lane_not_claimed",
                    "board_drive: lane is held; card left unclaimed instead of claimed and released");
                return LaneTrace::skip(lane, "held", reason).with_card(&card).with_counts(eligible, open);
            }
            // Only dispatch "work it now" if the atomic claim actually took —
            // the card could have been closed between select_pickup and here
            // (AMUX-2983). A refused claim is not an error, it is the race being
            // caught: skip, do not deliver finished work.
            if claim_card(state, lane, &card).await {
                crate::api::contract_fresh::maybe_mark_per_task(lane, &card);
                match fleet.deliver_work(lane, &prompt).await {
                    Ok(()) => {
                        LaneTrace::acted(lane, "assigned", &card, "claimed and prompt queued")
                            .with_counts(eligible, open)
                    }
                    Err(error) => {
                        let released = release_claim_after_dispatch_failure(
                            state, lane, &card, "todo", &error,
                        )
                        .await;
                        LaneTrace::skip(lane,
                            if released { "delivery-failed-released" } else { "delivery-failed-release-raced" },
                            format!("{card} was not dispatched: {error}; {}", if released {
                                "claim was compensated back to todo"
                            } else { "compensation yielded to a concurrent card change; inspect board-drive WARN" }))
                            .with_counts(eligible, open)
                    }
                }
            } else {
                LaneTrace::skip(
                    lane,
                    "pickup-raced",
                    format!("{card} left 'todo' before the claim landed — not dispatched"),
                )
                .with_counts(eligible, open)
            }
        }
        Pickup::PromoteDeps {
            blocked_card,
            promoted,
        } => {
            // The blocked todo's only blockers are this session's own backlog
            // cards. Promote them to todo now so the next select_pickup pass
            // can claim the unblocked card. No nudge — the lane gets work
            // silently. Log so the trace is auditable.
            let to_promote = promoted.clone();
            let result = state
                .store
                .write_async(move |conn| {
                    let mut promoted_ids: Vec<String> = Vec::new();
                    let mut all_events = Vec::new();
                    for dep_id in &to_promote {
                        let opts = crate::db::advance::AdvanceOpts {
                            expected_from: Some("backlog".into()),
                            skip_continuation: true,
                            log_line: Some("auto-promoted: own backlog dep cleared".into()),
                            ..Default::default()
                        };
                        if let Ok(outcome) =
                            crate::db::advance::advance(conn, dep_id, "todo", "board_drive", &opts)?
                        {
                            promoted_ids.push(dep_id.clone());
                            all_events.extend(outcome.events);
                        }
                    }
                    Ok(crate::db::WriteOutcome {
                        applied: !promoted_ids.is_empty(),
                        events: all_events,
                    })
                })
                .await;
            match result {
                Ok(reply) if reply.applied => {
                    tracing::info!(
                        session = lane, blocked = %blocked_card,
                        deps = ?promoted,
                        "board_drive: auto-promoted own backlog dep(s) → todo \
                         (self_owned_backlog_blocker); will dispatch next tick"
                    );
                    LaneTrace::acted(
                        lane,
                        "promote-deps",
                        &blocked_card,
                        format!(
                            "auto-promoted own backlog dep(s) {} → todo; \
                             {blocked_card} dispatched next tick",
                            promoted.join(", ")
                        ),
                    )
                    .with_counts(eligible, open)
                }
                Ok(_) => LaneTrace::skip(
                    lane,
                    "promote-deps-raced",
                    format!("deps of {blocked_card} moved before promotion landed"),
                )
                .with_counts(eligible, open),
                Err(e) => LaneTrace::skip(
                    lane,
                    "promote-deps-err",
                    format!("write failed promoting deps of {blocked_card}: {e}"),
                )
                .with_counts(eligible, open),
            }
        }
        Pickup::DrainBacklog {
            card,
            prompt,
            backlog_left,
            todo_refusals,
        } => {
            // A direct CAS eliminates the old backlog -> todo -> next-tick gap.
            match claim_card_from_outcome(state, lane, &card, "backlog").await {
                ClaimCardOutcome::Claimed => {
                    crate::api::contract_fresh::maybe_mark_per_task(lane, &card);
                    match fleet.deliver_work(lane, &prompt).await {
                    Ok(()) => {
                        let remaining = backlog_left.saturating_sub(1);
                        crate::api::session_verbs::emit_event(state, lane, "backlog.drained",
                            Some(json!({"issue": card, "from": "backlog", "to": "doing", "started": true,
                                "backlog_left": remaining, "todo_refusals": todo_refusals})), None, "board-drive").await;
                        tracing::info!(target: "amux::board_drive", session = lane, card,
                            measured = true, n_considered = backlog_left, verdict = "backlog_claim_started",
                            "board_drive: auto-drained backlog directly into doing with a causal task claim");
                        LaneTrace::acted(lane, "assigned", &card,
                            format!("{card} backlog -> doing and prompt queued; {remaining} drainable left; bypassed {todo_refusals} unclaimable todo(s)"))
                            .with_counts(eligible, open)
                    }
                    Err(error) => {
                        let released = release_claim_after_dispatch_failure(
                            state, lane, &card, "backlog", &error,
                        )
                        .await;
                        LaneTrace::skip(lane,
                            if released { "delivery-failed-released" } else { "delivery-failed-release-raced" },
                            format!("{card} backlog claim was not dispatched: {error}; {}", if released {
                                "claim was compensated back to backlog"
                            } else { "compensation yielded to a concurrent card change; inspect board-drive WARN" }))
                            .with_counts(eligible, open)
                    }
                }},
                ClaimCardOutcome::DependencyBlocked(blocking) => LaneTrace::skip(
                    lane,
                    "drain-dependency-raced",
                    format!(
                        "{card} gained unfinished prerequisite(s): {}",
                        blocking.join(", ")
                    ),
                )
                .with_counts(eligible, open),
                ClaimCardOutcome::NotApplied => LaneTrace::skip(
                    lane,
                    "drain-raced",
                    format!("{card} left backlog before the atomic claim landed"),
                )
                .with_counts(eligible, open),
            }
        }
        Pickup::ReclaimStale {
            card,
            held_h,
            blocking,
        } => {
            // Revalidate the complete selector on the serialized writer. A
            // status-only CAS cannot detect a new note, dependency or human hold.
            let card_c = card.clone();
            let lane_c = lane.to_string();
            let line = format!(
                "auto-reclaimed: untouched {held_h:.1}h while the lane sat idle at a turn \
                 boundary, holding the WIP slot against {blocking} claimable card(s)"
            );
            let result = state
                .store
                .write_async(move |conn| {
                    if !matches!(select_pickup(conn, &lane_c, now_f64()),
                        Pickup::ReclaimStale { card: selected, .. } if selected == card_c)
                    {
                        return Ok(crate::db::WriteOutcome {
                            applied: false,
                            events: vec![],
                        });
                    }
                    let opts = crate::db::advance::AdvanceOpts {
                        expected_from: Some("doing".into()),
                        skip_continuation: true,
                        log_line: Some(line.clone()),
                        ..Default::default()
                    };
                    let outcome =
                        crate::db::advance::advance(conn, &card_c, "todo", "board_drive", &opts)?;
                    Ok(crate::db::WriteOutcome {
                        applied: outcome.is_ok(),
                        events: outcome.map(|o| o.events).unwrap_or_default(),
                    })
                })
                .await;
            match result {
                Ok(o) if o.applied => {
                    // The audit trail for the one mutation amux makes on the
                    // owner's behalf. It has to be findable later by someone
                    // asking "who moved my card".
                    crate::api::session_verbs::emit_event(
                        state,
                        lane,
                        "pickup.reclaimed_stale",
                        Some(json!({"issue": card, "held_h": held_h, "blocking": blocking})),
                        None,
                        "board-drive",
                    )
                    .await;
                    tracing::warn!(
                        session = lane, card = %card, blocking,
                        cooldown_s = reclaim_cooldown_s(),
                        verdict = "stale_reclaim_yields_to_next_card",
                        "board_drive: stale WIP released; reclaimed card is cooling down so another card can run"
                    );
                    LaneTrace::acted(
                        lane,
                        "reclaim-stale",
                        &card,
                        format!("{card} untouched {held_h:.1}h -> todo; cooling down for {:.0}s so {blocking} other card(s) can run", reclaim_cooldown_s()),
                    )
                    .with_counts(eligible, open)
                }
                Ok(_) => LaneTrace::skip(
                    lane,
                    "reclaim-raced",
                    format!("{card} moved before the reclaim landed"),
                )
                .with_counts(eligible, open),
                Err(e) => LaneTrace::skip(
                    lane,
                    "reclaim-err",
                    format!("write failed reclaiming {card}: {e}"),
                )
                .with_counts(eligible, open),
            }
        }
        Pickup::Decompose { ids, text } => {
            if !fleet.board_adherence(lane) {
                return LaneTrace::skip(
                    lane,
                    "decompose-planner-owned",
                    format!(
                        "only capture shells queued ({}); the background planner owns them while force-adherence is off",
                        ids.join(", ")
                    ),
                )
                .with_counts(eligible, open);
            }
            // DURABLE cooldown (py:14627): the in-memory dict was wiped by the
            // very first reload after shipping and the dispatch re-fired at the
            // same lane within minutes.
            let cooldown_lane = lane.to_owned();
            let recent = state
                .store
                .read_async(move |c| {
                    Ok(c.query_row(
                        "SELECT 1 FROM session_events WHERE session=?1 \
                         AND type='pickup.decompose_nudge' AND ts > ?2 LIMIT 1",
                        rusqlite::params![cooldown_lane, now - DECOMPOSE_COOLDOWN_S],
                        |_| Ok(true),
                    )
                    .optional()
                    .ok()
                    .flatten())
                })
                .await
                .ok()
                .flatten()
                .unwrap_or(false);
            if recent {
                return LaneTrace::skip(
                    lane,
                    "decompose-cooldown",
                    "every candidate is a capture shell; already asked within 6h",
                )
                .with_counts(eligible, open);
            }
            if let Err(error) = fleet.deliver_work(lane, &text).await {
                return nudge_delivery_failed(lane, lane, "", &error).with_counts(eligible, open);
            }
            crate::api::session_verbs::emit_event(
                state,
                lane,
                "pickup.decompose_nudge",
                Some(json!({"shells": ids})),
                None,
                "board-drive",
            )
            .await;
            LaneTrace::acted(
                lane,
                "decompose-asked",
                ids.first().map(String::as_str).unwrap_or(""),
                "queue is all capture shells",
            )
            .with_counts(eligible, open)
        }
        Pickup::None { reason, detail } => {
            // CONTRACT A2 (phase 2): a lane with nothing to claim pulls the
            // next ready card its hub released to the pool, before any nudge.
            // 2026-10-06 21:10Z: six gs12 lanes sat idle while 24 ready proof
            // cards waited on the orchestrator's own board.
            if let crate::api::runner::PoolPull::Assigned { card, hub } =
                crate::api::runner::pull_from_pool(&state.store, lane).await
            {
                return LaneTrace::acted(lane, "a2-pool-assigned", &card,
                    format!("pulled from {hub}'s pool; pickup dispatches it next pass"))
                    .with_counts(eligible, open);
            }
            // Before generic verification/triage: missing continuations and
            // parked Backlog were invisible to the old blocked-only nudge.
            let mut unchanged_recoveries = 0;
            let recovery_on = fleet.auto_continue_enabled(lane) && dispatch_backlog_when_idle(lane);
            let lane_hold = if recovery_on {
                let (l, interval, now) = (lane.to_string(), blocker_recovery_lane_interval(lane), now_f64());
                state.store.read_async(move |conn| {
                    let hold = blocker_recovery_lane_hold(conn, &l, interval, now)?;
                    // An IDLE lane is not held: one parked card an hour is a
                    // throttle on the worker, not a pace it chose. mxp-gs12 on
                    // 2026-10-30 got 12 reviews in 12 h against 79 parked cards
                    // while busy 4.8 h (MSG-101729). The per-card identity and
                    // the one-pending-review rule still stop repeats, so the
                    // next card arrives when the worker has handled the last.
                    if hold.is_some() && interval > 0.0 && lane_is_idle(conn, &l)? {
                        tracing::info!(target: "amux::board_drive", session = %l, measured = true, n_considered = 1,
                            verdict = "blocker_recovery_idle_lane_unheld",
                            "board_drive: idle lane's blocker reviews are not held by the lane interval");
                        return Ok(None);
                    }
                    Ok(hold)
                }).await.ok().flatten()
            } else {
                None
            };
            if let Some(left) = lane_hold {
                // Held for the lane, not the card: fall through to the other
                // nudge kinds (verify, backlog triage), which this cap does not touch.
                tracing::info!(target: "amux::board_drive", session = lane, next_in_s = if left.is_finite() { left as i64 } else { -1 },
                    measured = true, n_considered = 1, verdict = "blocker_recovery_lane_held",
                    "board_drive: blocker-recovery held for this lane by AMUX_BLOCKER_RECOVERY_LANE_INTERVAL_S (-1 = disabled)");
            }
            if recovery_on && lane_hold.is_none() {
                let recovery_lane = lane.to_string();
                let recoveries = state.store.read_async(move |conn| {
                    let pending: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM steering_queue WHERE session=?1 AND id GLOB 'board-blocker:*')", [&recovery_lane], |r|r.get(0))?;
                    if pending { return Ok(None); }
                    Ok(Some(blocker_recoveries(conn, &recovery_lane)?))
                }).await;
                let recoveries = match recoveries {
                    Ok(Some(rows)) => rows,
                    Ok(None) => {
                        return LaneTrace::skip(
                            lane,
                            "blocker-recovery-pending",
                            "one specific review is already awaiting delivery",
                        )
                        .with_counts(eligible, open)
                    }
                    Err(error) => {
                        return LaneTrace::skip(
                            lane,
                            "blocker-recovery-unmeasured",
                            error.to_string(),
                        )
                        .with_counts(eligible, open)
                    }
                };
                let considered = recoveries.len();
                for recovery in recoveries {
                    match fleet
                        .deliver_blocker_recovery(
                            lane,
                            &recovery.text,
                            &recovery.card,
                            recovery.rev,
                            &recovery.identity,
                        )
                        .await
                    {
                        Ok(false) => continue,
                        Err(error) => {
                            return nudge_delivery_failed(lane, lane, &recovery.card, &error)
                                .with_counts(eligible, open)
                        }
                        Ok(true) => {
                            crate::api::session_verbs::emit_event(state, lane, "task.blocker_recovery",
                                Some(json!({"issue":recovery.card,"identity":recovery.identity,
                                    "measured":true,"n_considered":considered,"verdict":"specific_blocker_review_queued"})),
                                None, "board-drive").await;
                            tracing::info!(session=lane, card=%recovery.card, measured=true, n_considered=considered,
                                verdict="specific_blocker_review_queued", "board_drive: one bounded blocker review queued; holds preserved");
                            return LaneTrace::acted(lane, "blocker-recovery", &recovery.card,
                                format!("one specific blocker review queued from {considered} parked/incomplete cards; unchanged state will not repeat"))
                                .with_counts(eligible, open);
                        }
                    }
                }
                unchanged_recoveries = considered;
            }
            // VERIFY NUDGE — options A+B. When a session has no todo/doing/
            // review work but holds `done` cards, nudge it to verify them.
            // This is NOT the removed `done` advance tier (lines 1042-1076):
            //   - fires only when the session has NOTHING ELSE to do
            //   - one batched message, not per-card nudges
            //   - 24h cooldown (the old tier nudged per card per cooldown)
            //   - the session decides what to verify, not the loop
            let verify_trace = 'verify: {
                // Ephemeral workers with verification policy skip this gate:
                // they must verify done cards even when other todo cards exist,
                // because the pickup gate (AMUX-5002) blocks those todos anyway.
                let is_verification_policy = {
                    let env = crate::api::session_verbs::parse_env(lane);
                    env.get("CC_VERIFICATION_POLICY")
                        .is_some_and(|v| v == "production")
                };
                if eligible > 0 && !is_verification_policy {
                    break 'verify None;
                }
                // AF-1120: every read below runs on the blocking pool. Err
                // carries what the block used to `break 'verify` with.
                let verify_lane = lane.to_owned();
                let read = state.store.read_async(move |conn| Ok((|| {
                    let lane = verify_lane.as_str();
                    if !is_verification_policy {
                        match open_execution_count(conn, lane) {
                            Ok(0) => {}
                            Ok(_) => return Err(None),
                            Err(error) => {
                                return Err(Some(format!("execution population unmeasured: {error}")))
                            }
                        }
                    }
                    let total = done_card_count(conn, lane);
                    if total == 0 {
                        return Err(None);
                    }
                    if verify_batch_pending(conn, lane, now) {
                        return Err(Some(format!(
                            "has {total} done card(s); previous verification batch still pending (24h retry)"
                        )));
                    }
                    let cards = done_verify_candidates(conn, lane);
                    if cards.is_empty() {
                        return Err(None);
                    }
                    if let Some(why) = verify_budget_refusal(conn, lane, now, &cards, total) {
                        return Err(Some(why));
                    }
                    let contracts: serde_json::Map<String, Value> = cards
                        .iter()
                        .filter_map(|(id, _, _)| {
                            verification_contract(conn, id)
                                .ok()
                                .flatten()
                                .map(|signature| (id.clone(), json!(signature)))
                        })
                        .collect();
                    if contracts.len() != cards.len() {
                        return Err(Some("verification contracts unmeasured".into()));
                    }
                    Ok((total, cards, contracts))
                })())).await;
                let (total, cards, contracts) = match read {
                    Ok(Ok(found)) => found,
                    Ok(Err(why)) => break 'verify why,
                    Err(_) => break 'verify None,
                };
                let text = verify_nudge_text(&cards, total);
                if let Err(error) = fleet.deliver_work(lane, &text).await {
                    return nudge_delivery_failed(lane, lane, "", &error)
                        .with_counts(eligible, open);
                }
                crate::api::session_verbs::emit_event(
                    state,
                    lane,
                    "verify.nudge",
                    Some(json!({"done_count": total, "cards": cards.iter().map(|(id,_,_)| id.as_str()).collect::<Vec<_>>(), "contracts":contracts})),
                    None,
                    "board-drive",
                )
                .await;
                tracing::info!(session = lane, total, batch_size = cards.len(), unchanged_recoveries,
                    measured=true, n_considered=total, verdict = "verify_batch_queued",
                    "board_drive: verification batch accepted; next batch becomes eligible when these cards are resolved");
                return LaneTrace::acted(
                    lane,
                    "verify-nudge",
                    cards.first().map(|(id, _, _)| id.as_str()).unwrap_or(""),
                    format!("{total} done card(s), batched verify prompt delivered"),
                )
                .with_counts(eligible, open);
            };

            if unchanged_recoveries > 0 {
                // Suppress generic repetition of the held work, not unrelated
                // verification. Preserve the real holds and their diagnostics.
                let verify = verify_trace
                    .map(|v| format!(" | verify: {v}"))
                    .unwrap_or_default();
                return LaneTrace::skip(lane, "blocker-recovery-unchanged",
                    format!("{unchanged_recoveries} parked/incomplete cards already reviewed; independent verification considered{verify}"))
                    .with_counts(eligible, open);
            }

            // BACKLOG TRIAGE NUDGE. Sessions accumulate backlog cards
            // (findings, investigations, decomposed work) that nobody ever
            // triages. backlog is deliberately outside auto-pickup, but cards
            // sitting there for 14+ days are either stale (should be archived)
            // or actionable (should be promoted to todo). 72h cooldown.
            let triage_trace = 'triage: {
                // AF-1120: the census runs on the blocking pool; Err carries
                // what the block used to `break 'triage` with.
                let triage_lane = lane.to_owned();
                let read = state.store.read_async(move |conn| Ok((|| {
                    let lane = triage_lane.as_str();
                    let now_i = now as i64;
                    let stale_count = stale_backlog_count(conn, lane, now_i);
                    let total_backlog: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM issues WHERE session=?1 AND status='backlog' \
                             AND deleted IS NULL AND COALESCE(archived,0)=0 AND owner_type='agent'",
                            rusqlite::params![lane],
                            |r| r.get(0),
                        )
                        .unwrap_or(0);
                    let doing_count: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM issues WHERE session=?1 AND status='doing' \
                             AND deleted IS NULL AND COALESCE(archived,0)=0 AND owner_type='agent'",
                            rusqlite::params![lane],
                            |r| r.get(0),
                        )
                        .unwrap_or(0);
                    // DRAINABLE backlog is narrower than total backlog: a card
                    // correctly parked in backlog is NOT un-worked and must not be
                    // drain-nudged (mixpeek-autopilot, 2026-08-13 — the nudge fired
                    // 3x on a standing tripwire and two externally-triggered chores,
                    // none of which have an honest path to `todo`). Exclude the same
                    // two things auto-pickup excludes: the dormant/armed types
                    // (tripwire, watch — they fire on an event, `is:armed`), and any
                    // card with a LIVE `source_ref` trigger (parked on an external
                    // condition, re-verified within SOURCE_REF_STALE_S). A trigger
                    // older than that is treated as un-set — see SOURCE_REF_STALE_S
                    // for why a fleet-wide sweep found this had gone to ~0 drainable
                    // almost everywhere despite hundreds of un-worked backlog cards.
                    // If nothing drainable remains, the lane's backlog is all
                    // correctly and CURRENTLY parked, and the drain nudge stays quiet.
                    let drain_population = match backlog_nudge_population(conn, lane, now_i) {
                        Ok(cards) => cards,
                        Err(error) => return Err(Some(format!("backlog nudge unmeasured: {error}"))),
                    };
                    let drainable_backlog = drain_population.len() as i64;
                    // TWO shapes of the same "backlog isn't moving" problem:
                    //  * STALE TRIAGE: 10+ cards over 14 days old — archive cruft /
                    //    promote the still-actionable ones (72h cooldown).
                    //  * IDLE DRAIN (The owner 2026-08-12, the "board doesn't drive to
                    //    completion" bug): the lane is doing NOTHING, has no
                    //    dispatchable todo (`eligible == 0`), and holds DRAINABLE
                    //    backlog of any age. board-drive dispatches `todo`, never
                    //    `backlog`, so a lane handed only backlog sits idle forever
                    //    (tailspin: 51 backlog / 0 todo / 0 doing). Short cooldown
                    //    so a lane that stays idle keeps getting nudged until it drains.
                    // AF-334. `doing_count == 0` means "no card is in `doing`",
                    // NOT "the lane is doing nothing", and the comment above
                    // conflates them. A lane that works fast, keeps `todo` drained
                    // and holds backlog satisfies all three terms CONTINUOUSLY
                    // while being the most productive lane in the fleet.
                    //
                    // Measured 2026-08-30, at the 30-minute resolution the trigger
                    // actually operates at rather than in aggregate: mvs-infra's
                    // last six drain nudges each landed with 63-79 card events in
                    // the preceding half hour. It was told it was idle every 16
                    // minutes while mutating a card every ~25 seconds. Fleet-wide
                    // the drain nudge was 42% of all messages.
                    //
                    // So the trigger gets a term for whether the lane is DEMONSTRABLY
                    // WORKING. This does not weaken the case it was built for: a
                    // genuinely stalled lane produces no card events and is still
                    // nudged. Checked against this session's own nudges in the same
                    // window - 2 of 4 had 25-27 events (suppressed by this term, and
                    // they were the wrong nudges) and 2 had exactly 0 (still fire,
                    // and they were correct: the lane was waiting on a build).
                    //
                    // A rotting backlog is NOT hidden by this. `stale_enough` below
                    // is an independent path and still fires at 10+ cards over 14
                    // days, which is the case where a busy lane's backlog needs
                    // attention regardless of how active the lane is.
                    //
                    // datetime(e.at) on BOTH sides: `_amux_state_events.at` is
                    // RFC3339 with an explicit +00:00 offset. Comparing it against a
                    // localtime string silently applies a 4-hour skew, which while
                    // writing this made every lane read as 0 events and nearly
                    // produced a false "the fix does not work" conclusion.
                    let lane_activity_window_min: i64 = std::env::var("AMUX_DRAIN_ACTIVITY_WINDOW_MIN")
                        .ok()
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(30);
                    let recent_card_events: i64 = lane_card_activity(conn, lane_activity_window_min)
                        .get(lane)
                        .copied()
                        .unwrap_or(0);
                    let lane_working = recent_card_events > 0;
                    let idle_drain = should_drain_nudge(
                        doing_count,
                        eligible,
                        drainable_backlog,
                        recent_card_events,
                    );
                    if doing_count == 0 && eligible == 0 && drainable_backlog > 0 && lane_working {
                        // Countable, so the suppression cannot become invisible.
                        // If this fires constantly for a lane whose backlog never
                        // moves, the term is too generous and the number says so.
                        tracing::info!(
                            target: "board_drive",
                            "[drain-nudge/suppressed AF-334] lane={lane} backlog={drainable_backlog} \
                             card_events_last_{lane_activity_window_min}min={recent_card_events} \
                             — the lane is demonstrably working; drain nudge withheld"
                        );
                    }
                    let stale_enough = (stale_count as usize) >= BACKLOG_TRIAGE_THRESHOLD;
                    if !idle_drain && !stale_enough {
                        return Err(None);
                    }
                    let (event_type, base_cooldown_s) = if idle_drain {
                        (
                            "backlog.drain_nudge",
                            idle_backlog_drain_cooldown_s(drainable_backlog),
                        )
                    } else {
                        ("backlog.triage_nudge", BACKLOG_TRIAGE_COOLDOWN_S)
                    };
                    // AF-319: THE FEEDBACK TERM. Cadence was a function of backlog
                    // SIZE and of nothing else, so the biggest backlogs pinned
                    // themselves to the 20-minute floor and stayed there.
                    //
                    // What this does NOT fix, said here so the next reader does not
                    // over-credit it: the lanes carrying the measured volume are all
                    // ACTIVE (mvs-infra: 72 nudges against 3,682 card events over
                    // 34h), so their watermark moves every tick and they are never
                    // suppressed. That is the correct outcome — they are not stuck —
                    // but it means the 42%-of-fleet-messages cost is a TRIGGER
                    // problem, not a feedback one. Git note on 9d77177e.
                    //
                    // Only the drain nudge is metered. The triage nudge already has
                    // a 72h cooldown and is not what the measurement found.
                    let mark_now = lane_board_mark(conn, lane);
                    let nudge_state = read_nudge_state(conn, lane);
                    let (unheeded_after, moved) =
                        nudge_feedback(nudge_state.board_mark, mark_now, nudge_state.unheeded);
                    let cap = nudge_unheeded_cap();
                    let suppress = idle_drain && unheeded_after >= cap;
                    let cooldown_s = if idle_drain {
                        unheeded_backoff(base_cooldown_s, unheeded_after)
                    } else {
                        base_cooldown_s
                    };
                    let recent: bool = conn
                        .query_row(
                            "SELECT 1 FROM session_events WHERE session=?1 \
                             AND type=?2 AND ts > ?3 LIMIT 1",
                            rusqlite::params![lane, event_type, now - cooldown_s],
                            |_| Ok(true),
                        )
                        .optional()
                        .ok()
                        .flatten()
                        .unwrap_or(false);
                    if recent {
                        return Err(Some(format!(
                            "backlog nudge ({event_type}) already sent within cooldown"
                        )));
                    }
                    let cards = if idle_drain {
                        drain_population.into_iter().take(8).collect()
                    } else {
                        stale_backlog_candidates(conn, lane, now_i)
                    };
                    if cards.is_empty() {
                        return Err(None);
                    }
                    Ok((idle_drain, nudge_state, suppress, unheeded_after, mark_now, drainable_backlog, cap, moved, cooldown_s, base_cooldown_s, cards, stale_count, total_backlog, event_type))
                })())).await;
                let (idle_drain, nudge_state, suppress, unheeded_after, mark_now, drainable_backlog, cap, moved, cooldown_s, base_cooldown_s, cards, stale_count, total_backlog, event_type) = match read {
                    Ok(Ok(found)) => found,
                    Ok(Err(why)) => break 'triage why,
                    Err(_) => break 'triage None,
                };

                // Persist the feedback state on EVERY drain decision, nudge or
                // not — a counter that only advances when we act cannot detect
                // the case it exists for.
                if idle_drain {
                    let (l, esc) = (lane.to_string(), nudge_state.has_escalated || suppress);
                    let _ = state
                        .store
                        .write_async(move |c| {
                            c.execute(
                                "INSERT INTO board_drive_nudge_state \
                                 (session, unheeded, last_nudge_at, board_mark) \
                                 VALUES (?1, ?2, ?3, ?4) \
                                 ON CONFLICT(session) DO UPDATE SET \
                                   unheeded=excluded.unheeded, \
                                   last_nudge_at=excluded.last_nudge_at, \
                                   board_mark=excluded.board_mark",
                                rusqlite::params![l, unheeded_after, now, mark_now],
                            )?;
                            Ok(crate::db::WriteOutcome {
                                applied: true,
                                events: vec![],
                            })
                        })
                        .await;
                    let _ = esc;
                }

                // THE CAP. Past it the lane is not told again; the QUEUE is
                // reported once, to its owner, as a card. A nudge that fired 80
                // times without moving anything is evidence about the queue, not
                // a message to the worker (AF-319).
                if suppress {
                    if !nudge_state.has_escalated {
                        file_nudge_escalation(state, lane, drainable_backlog, unheeded_after).await;
                    }
                    tracing::warn!(
                        "nudge_unheeded_cap: {lane} ignored {unheeded_after} drain nudge(s) with \
                         no card movement (cap {cap}); suppressed, backlog {drainable_backlog}"
                    );
                    break 'triage Some(format!(
                        "drain nudge SUPPRESSED — {unheeded_after} consecutive nudges moved no \
                         card (cap {cap}); escalated to the lane's owner instead"
                    ));
                }
                if idle_drain && !moved && unheeded_after > 0 {
                    tracing::info!(
                        "nudge_backoff: {lane} unheeded={unheeded_after} cooldown now {:.0}m \
                         (base {:.0}m)",
                        cooldown_s / 60.0,
                        base_cooldown_s / 60.0
                    );
                }
                let text = if idle_drain {
                    backlog_drain_text(&cards, drainable_backlog)
                } else {
                    backlog_triage_text(&cards, stale_count, total_backlog)
                };
                if let Err(error) = fleet.deliver_work(lane, &text).await {
                    return nudge_delivery_failed(lane, lane, "", &error)
                        .with_counts(eligible, open);
                }
                crate::api::session_verbs::emit_event(
                    state,
                    lane,
                    event_type,
                    Some(json!({
                        "idle_drain": idle_drain,
                        "measured": true,
                        "n_considered": total_backlog,
                        "drainable_backlog": drainable_backlog,
                        "listed": cards.len(),
                        "stale_count": stale_count,
                        "total_backlog": total_backlog,
                        "cards": cards.iter().map(|(id,_,_)| id.as_str()).collect::<Vec<_>>(),
                    })),
                    None,
                    "board-drive",
                )
                .await;
                return LaneTrace::acted(
                    lane,
                    if idle_drain { "backlog-drain" } else { "backlog-triage" },
                    cards.first().map(|(id, _, _)| id.as_str()).unwrap_or(""),
                    if idle_drain {
                        format!("idle with {total_backlog} backlog / 0 todo — drain prompt delivered")
                    } else {
                        format!("{stale_count} stale backlog card(s) of {total_backlog} total, triage prompt delivered")
                    },
                )
                .with_counts(eligible, open);
            };

            // CONTINUE NUDGE. When CC_AUTO_CONTINUE is set, a lane with
            // no todo cards but outstanding blocked/done work gets nudged to
            // keep going instead of idling. 30min cooldown.
            let continue_trace = 'cont: {
                if !fleet.auto_continue_enabled(lane) {
                    break 'cont None;
                }
                // AF-1120: on the blocking pool; Err is the block's `break 'cont`.
                let cont_lane = lane.to_owned();
                let read = state.store.read_async(move |conn| Ok((|| {
                    let lane = cont_lane.as_str();
                    let (bc, dc, blocked, done, human_blocked) = outstanding_work(conn, lane);
                    // `done` IS CONTEXT, NOT A TRIGGER (AMUX-2903, second pass).
                    //
                    // I shipped change-detection first and the very next nudge
                    // disproved it: closing a card moves `done` 228 -> 229, which
                    // re-armed the nudge on my own productivity. `done` grows
                    // monotonically as a lane works, so ANY change signal derived
                    // from it re-fires forever on an active lane — change-detection
                    // made the loop slower, not finite.
                    //
                    // And its prescribed action is not the lane's to take: reaching
                    // `verified` needs CI green and a deploy, which are outside the
                    // lane entirely (CI has been red on origin/main since
                    // 2026-08-10, AMUX-2902). Nudging toward a gate the recipient
                    // cannot open is ethos rule 3.
                    //
                    // `blocked` is the honest trigger: bounded, and re-assessing a
                    // blocker is work the lane can actually do. The done count still
                    // rides along in the message as context.
                    if bc == 0 {
                        // SAY WHAT WAS EXCLUDED (AMUX-3775, ethos rule 1). A skip
                        // line reading "0 blocked" over a lane holding seven blocked
                        // cards is the reason this was hard to see: the count and
                        // the board disagreed and only the board was visible.
                        let hb = if human_blocked.is_empty() {
                            String::new()
                        } else {
                            format!(
                                " ({} blocked card(s) excluded: their depends_on chain roots in a \
                                 card waiting on the human, so the lane cannot act on them)",
                                human_blocked.len()
                            )
                        };
                        return Err(Some(format!(
                            "auto-continue enabled, {dc} done but 0 actionable blocked — done is context, not a trigger{hb}"
                        )));
                    }
                    let recent: bool = conn
                        .query_row(
                            "SELECT 1 FROM session_events WHERE session=?1 \
                             AND type='continue.nudge' AND ts > ?2 LIMIT 1",
                            rusqlite::params![lane, now - CONTINUE_NUDGE_COOLDOWN_S],
                            |_| Ok(true),
                        )
                        .optional()
                        .ok()
                        .flatten()
                        .unwrap_or(false);
                    if recent {
                        return Err(Some(format!(
                            "has {bc} blocked + {dc} done but continue-nudge sent within 30min"
                        )));
                    }
                    // TERMINATION (AMUX-2903). The cooldown above is a RATE limit,
                    // not an exit — and `done` is monotonic, so without one this
                    // fires every 30 minutes for the life of a lane. Measured
                    // before the first nudge ever went out: 15 lanes eligible, 277
                    // done cards among them, ~720 nudges/day.
                    //
                    // Worse, its prescribed exit is `verified`, whose first
                    // criterion is "CI passed on the merged commit" — red on
                    // origin/main with 112 commits unpushed (AMUX-2902). A lane
                    // that answers honestly ("these cannot be verified, here is
                    // why") would be asked again forever, which is ethos rule 3:
                    // a constraint with no truthful path forward.
                    //
                    // So the nudge now responds to CHANGE, not to time. If the
                    // outstanding set is identical to what the last nudge reported,
                    // the previous one produced no movement and repeating it will
                    // not either. Any real progress — a blocker cleared, a card
                    // verified or archived, new work finished — moves a count and
                    // re-arms it.
                    if last_continue_nudge_counts(conn, lane) == Some((bc, dc)) {
                        return Err(Some(format!(
                            "has {bc} blocked + {dc} done, unchanged since the last \
                             continue-nudge — not repeating it (AMUX-2903)"
                        )));
                    }
                    Ok((bc, dc, blocked, done, human_blocked))
                })())).await;
                let (bc, dc, blocked, done, human_blocked) = match read {
                    Ok(Ok(found)) => found,
                    Ok(Err(why)) => break 'cont why,
                    Err(_) => break 'cont None,
                };
                let text = continue_nudge_text(bc, dc, &blocked, &done, &human_blocked);
                if let Err(error) = fleet.deliver_work(lane, &text).await {
                    return nudge_delivery_failed(lane, lane, "", &error)
                        .with_counts(eligible, open);
                }
                crate::api::session_verbs::emit_event(
                    state,
                    lane,
                    "continue.nudge",
                    Some(json!({
                        "blocked": bc,
                        "done": dc,
                    })),
                    None,
                    "board-drive",
                )
                .await;
                return LaneTrace::acted(
                    lane,
                    "continue-nudge",
                    "",
                    format!("{bc} blocked + {dc} done, auto-continue nudge delivered"),
                )
                .with_counts(eligible, open);
            };

            let (areason, adetail) = advance_reason;
            let mut full_detail = if adetail.is_empty() {
                detail
            } else {
                format!("{detail} | advance: {areason} ({adetail})")
            };
            if let Some(vd) = verify_trace {
                full_detail = format!("{full_detail} | verify: {vd}");
            }
            if let Some(td) = triage_trace {
                full_detail = format!("{full_detail} | backlog-triage: {td}");
            }
            if let Some(cd) = continue_trace {
                full_detail = format!("{full_detail} | continue: {cd}");
            }
            LaneTrace::skip(lane, reason, full_detail).with_counts(eligible, open)
        }
    }
}

/// Claim the card: `doing` + the durable `task.claimed` event the 24h re-claim
/// cooldown reads + a line in the card's own log.
///
/// Claim happens BEFORE delivery, and delivery is a durable queue row, so the
/// two cannot disagree for long: Python called `send_text` after the UPDATE, so
/// a failed send left a card claimed with nobody told.
/// Claim a card for a lane. Returns `true` ONLY if the card was still `todo`
/// and got moved to `doing` — the caller must not deliver the "work it now"
/// prompt otherwise.
///
/// COMPARE-AND-SWAP ON STATUS (AMUX-2983, gtm-videos). `select_pickup` reads
/// the card as `todo` but drops its read connection before this write runs, so
/// the owner can CLOSE the card in the gap. The old UPDATE was unconditional —
/// `SET status='doing' WHERE id=?` — so it would REOPEN a done/verified/
/// discarded card back to `doing` and the caller would then dispatch "work it
/// now", making the lane re-do finished work. For a non-idempotent task
/// (GV-648: re-push a video already live on Buffer/IG) that is real damage. The
/// `AND status='todo'` makes the claim atomic: 0 rows affected == the card left
/// todo == do not claim, do not dispatch, and say so in the trace so the rate
/// of these races is visible (the API being down and pickup running off a
/// stale view is the same failure this closes — the write sees the real row).
/// What `POST /api/board/lease-next` hands a worker (RR-0052 Invariant 3).
#[derive(Debug, Clone, Serialize)]
pub struct LeaseNext {
    /// `already_holding` | `leased` | `none`
    pub verdict: &'static str,
    pub card: Option<String>,
    /// The same text auto-pickup would have queued, so a pulling worker and a
    /// pushed one start from identical instructions.
    pub prompt: Option<String>,
    /// Why nothing was leased, in the selector's own words.
    pub reason: Option<String>,
    pub drain: crate::runtime_jobs::board_drain::DrainState,
}

/// RR-0052 Invariant 3: "workers receive tasks; they don't browse for work."
///
/// The PULL half of dispatch. Selection is `select_pickup` and the claim is
/// `claim_card` / `claim_card_from_outcome`, exactly what `drive_lane` runs, so
/// there is still one scheduler: a worker that asks gets the card the driver
/// would have pushed, and the lease, attempt and `task.claimed` marker come from
/// the same transaction. Only delivery differs: the prompt is returned instead
/// of queued.
///
/// Holding comes first. A lane that already holds a leased `doing` card gets
/// THAT card back, not a second one: one worker, one task.
pub async fn lease_next(state: &AppState, lane: &str) -> LeaseNext {
    let now = now_f64() as i64;
    let held = state.store.read().ok().and_then(|conn| {
        conn.query_row(
            "SELECT id FROM issues WHERE status='doing' AND deleted IS NULL AND COALESCE(archived,0)=0 \
             AND (lease_owner=?1 OR (lease_owner IS NULL AND session=?1)) \
             ORDER BY COALESCE(lease_acquired_at, updated) DESC LIMIT 1",
            [lane],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|id| bs::get_issue(&conn, &id).ok().flatten())
        .map(|row| (row.id.clone(), resume_prompt(&conn, lane, &row)))
    });
    let drain = |state: &AppState| {
        state
            .store
            .read()
            .map(|conn| crate::runtime_jobs::board_drain::drain_state(&conn, lane, now))
            .unwrap_or_else(|_| crate::runtime_jobs::board_drain::drain_state_unmeasured(lane))
    };
    if let Some((card, prompt)) = held {
        return LeaseNext {
            verdict: "already_holding",
            card: Some(card),
            prompt: Some(prompt),
            reason: Some("this lane already holds a card; finish it, or end it with review/done, needs, or fail".into()),
            drain: drain(state),
        };
    }
    // A claim can lose a race with another writer between selection and CAS.
    // Re-select a bounded number of times rather than hand back "none" while
    // runnable work exists.
    let mut reason = String::from("no selection ran");
    for _ in 0..3 {
        let pickup = match state.store.read() {
            Ok(conn) => select_pickup(&conn, lane, now_f64()),
            Err(error) => {
                reason = format!("board unreadable: {error}");
                break;
            }
        };
        match pickup {
            Pickup::Claim { card, prompt } => {
                // No per-task mark here: the worker leased this card itself,
                // mid-conversation, and a lease never passes through
                // at_dispatch, so a mark would recycle some later dispatch.
                if claim_card(state, lane, &card).await {
                    return LeaseNext {
                        verdict: "leased",
                        card: Some(card),
                        prompt: Some(prompt),
                        reason: None,
                        drain: drain(state),
                    };
                }
                reason = format!("{card} was claimed by another writer first");
            }
            Pickup::DrainBacklog { card, prompt, .. } => {
                if claim_card_from_outcome(state, lane, &card, "backlog").await
                    == ClaimCardOutcome::Claimed
                {
                    return LeaseNext {
                        verdict: "leased",
                        card: Some(card),
                        prompt: Some(prompt),
                        reason: None,
                        drain: drain(state),
                    };
                }
                reason = format!("{card} left backlog before the claim landed");
            }
            Pickup::PromoteDeps {
                blocked_card,
                promoted,
            } => {
                reason = format!(
                    "{blocked_card} waits on this lane's own backlog {}; the board driver promotes them on its next tick",
                    promoted.join(", ")
                );
                break;
            }
            Pickup::ReclaimStale { card, held_h, .. } => {
                reason = format!("{card} has been held untouched {held_h:.1}h; the board driver reclaims it before new work");
                break;
            }
            Pickup::Decompose { ids, .. } => {
                reason = format!(
                    "only capture shells are queued ({}); split them into real tasks first",
                    ids.join(", ")
                );
                break;
            }
            Pickup::None {
                reason: why,
                detail,
            } => {
                reason = format!("{why}: {detail}");
                break;
            }
        }
    }
    tracing::info!(
        target: "amux::board_drive", lane, measured = true, n_considered = 1,
        verdict = "lease_next_none", reason = %reason,
        "board: lease-next found nothing to lease (RR-0052 Invariant 3)"
    );
    LeaseNext {
        verdict: "none",
        card: None,
        prompt: None,
        reason: Some(reason),
        drain: drain(state),
    }
}

pub async fn claim_card(state: &AppState, session: &str, card: &str) -> bool {
    claim_card_from(state, session, card, "todo").await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaimCardOutcome {
    Claimed,
    DependencyBlocked(Vec<String>),
    NotApplied,
}

/// `claim_card` with the expected PRIOR status as a parameter. Auto-pickup and
/// every drive-loop path stay on `claim_card` ("todo"): a card parked
/// todo->backlog mid-race must DEFEAT a racing pickup, so widening that CAS to
/// backlog would let pickup steal deliberately parked work. Only the MANUAL
/// claim endpoint passes "backlog" — an explicit claim of a named parked card
/// is a deliberate act (AMUX-3450: the CLI help promised todo/backlog claim,
/// the server refused backlog, and a peer's handover relied on the promise).
pub async fn claim_card_from(
    state: &AppState,
    session: &str,
    card: &str,
    from: &'static str,
) -> bool {
    matches!(
        claim_card_from_outcome(state, session, card, from).await,
        ClaimCardOutcome::Claimed
    )
}

/// The detailed claim primitive used by the HTTP door. Dependency checking
/// lives INSIDE the same writer transaction as the status CAS: a preflight in
/// the handler would leave a window where an open prerequisite could appear
/// after the read and before the forced claim.
pub(crate) async fn claim_card_from_outcome(
    state: &AppState,
    session: &str,
    card: &str,
    from: &'static str,
) -> ClaimCardOutcome {
    let card_s = card.to_string();
    // Assign the claimer as part of the swap. For auto-pickup this is a no-op
    // (the card is already `i.session=lane`), but it makes a MANUAL claim
    // (AMUX-3131: POST /api/board/{id}/claim) take ownership of an unassigned
    // card in the same atomic step, rather than leaving it `doing` with a stale
    // owner.
    let session_s = session.to_string();
    // THE GUARD'S VERDICT HAS TO ESCAPE THE CLOSURE (AMUX-3776). `reassigned`
    // is computed inside the write, where it can be read in the same
    // transaction as the swap — which is correct and is why it lives there —
    // and it was then used only for a tracing::warn and a card-log line. So a
    // genuine cross-owner claim left NO row in `session_events`, while the
    // ordinary path emits `task.claimed`.
    //
    // Two costs. A sweep of the ledger cannot find the violation at all. And
    // the (reached, taken) instrument AMUX-3768 proposes can only see branches
    // that RECORD, so this one would report dead-by-absence forever while being
    // perfectly reachable — the same false negative random hit on
    // raw-tmux-fallback and corrected.
    let cross_owner = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let cross_owner_w = cross_owner.clone();
    let dependency_blockers = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let dependency_blockers_w = dependency_blockers.clone();
    let reply = state
        .store
        .write_async(move |conn| {
            // Read the PRIOR owner in the same transaction as the swap. The card
            // log must be able to answer "which lane claimed this, and did it
            // already own it", because that is the exact question AF-79 could
            // NOT answer (AMUX-3776).
            let Some(row) = bs::get_issue(conn, &card_s)? else {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            };
            if row.status != from {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            let blockers = deps_blocking(conn, &row);
            if !blockers.is_empty() {
                if let Ok(mut g) = dependency_blockers_w.lock() {
                    *g = blockers;
                }
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            }
            let prior_owner = row.session.unwrap_or_default();

            let reassigned = !prior_owner.is_empty() && prior_owner != session_s;
            let entry = if reassigned {
                format!("Auto-picked up from queue by {session_s} (reassigned from {prior_owner})")
            } else if from == "backlog" {
                format!("Claimed from backlog by {session_s}")
            } else {
                format!("Auto-picked up from queue by {session_s}")
            };

            let opts = crate::db::advance::AdvanceOpts {
                expected_from: Some(from.to_string()),
                assign_to: Some(session_s.clone()),
                log_line: Some(entry),
                force: true,
                skip_continuation: true,
                ..Default::default()
            };
            match crate::db::advance::advance(conn, &card_s, "doing", &session_s, &opts)? {
                Ok(outcome) => {
                    // Attribution is part of the claim transaction. A restart
                    // or writer failure can now leave neither a `doing` card
                    // nor a causal marker, never only one of them.
                    if reassigned {
                        conn.execute(
                            "INSERT INTO session_events (ts,session,type,data,source) VALUES (?,?,?,?,?)",
                            rusqlite::params![now_f64(), &session_s, "claim.cross_owner",
                                json!({"issue": &card_s, "claimer": &session_s,
                                    "prior_owner": &prior_owner, "from": from}).to_string(), "board-drive"],
                        )?;
                        if let Ok(mut g) = cross_owner_w.lock() { *g = Some(prior_owner.clone()); }
                    }
                    conn.execute(
                        "INSERT INTO session_events (ts,session,type,data,source) VALUES (?,?,?,?,?)",
                        rusqlite::params![now_f64(), &session_s, "task.claimed",
                            json!({"issue": &card_s, "status": "doing", "from": from}).to_string(), "board-drive"],
                    )?;
                    Ok(crate::db::WriteOutcome { applied: true, events: outcome.events })
                }
                Err(_refusal) => Ok(crate::db::WriteOutcome { applied: false, events: vec![] }),
            }
        })
        .await;
    let blockers = dependency_blockers
        .lock()
        .ok()
        .map(|g| g.clone())
        .unwrap_or_default();
    if !blockers.is_empty() {
        let n_considered = blockers.len();
        tracing::warn!(
            target: "amux::board_drive",
            %session,
            %card,
            %from,
            blocking = %blockers.join(","),
            measured = true,
            n_considered,
            verdict = "dependency_blocked",
            "claim refused — prerequisite tasks are still open"
        );
        crate::api::session_verbs::emit_event(
            state,
            session,
            "claim.dependency_blocked",
            Some(json!({
                "issue": card,
                "claimer": session,
                "from": from,
                "blocking": blockers.clone(),
                "measured": true,
                "n_considered": n_considered,
                "verdict": "dependency_blocked",
            })),
            None,
            "board-drive",
        )
        .await;
        return ClaimCardOutcome::DependencyBlocked(blockers);
    }
    let claimed = match reply {
        Ok(r) => r.applied,
        Err(error) => {
            tracing::warn!(target: "amux::board_drive", %session, %card, %from, %error,
                measured = false, n_considered = 0, verdict = "atomic_claim_write_failed",
                "board_drive: atomic claim failed; neither doing state nor causal task claim committed");
            false
        }
    };
    if !claimed {
        tracing::info!(
            target: "amux::board_drive", %session, %card,
            %from,
            "claim NOT applied — card left the expected status between select and claim \
             (raced to a terminal/doing state, or store unreadable); prompt NOT dispatched"
        );
        return ClaimCardOutcome::NotApplied;
    }
    if let Some(prior) = cross_owner.lock().ok().and_then(|g| g.clone()) {
        tracing::warn!(target: "amux::board_drive", claimer = %session, prior = %prior, card = %card,
            measured = true, n_considered = 1, verdict = "cross_owner_claimed",
            "claim reassigned a card across owners");
    }
    ClaimCardOutcome::Claimed
}

/// Undo a claim after its work prompt was refused. The status CAS and release
/// receipt share one writer transaction; a human reassignment wins the race
/// rather than being overwritten by this compensation.
async fn release_claim_after_dispatch_failure(
    state: &AppState,
    session: &str,
    card: &str,
    from: &'static str,
    error: &str,
) -> bool {
    let (session, card, error) = (session.to_string(), card.to_string(), error.to_string());
    let (session_w, card_w, error_w) = (session.clone(), card.clone(), error.clone());
    let reply = state.store.write_async(move |conn| {
        let Some(row) = bs::get_issue(conn, &card_w)? else {
            return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
        };
        if row.status != "doing" || row.session.as_deref() != Some(session_w.as_str()) {
            return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
        }
        let opts = crate::db::advance::AdvanceOpts {
            expected_from: Some("doing".into()), force: true, skip_continuation: true,
            skip_todo_wip: true,
            log_line: Some(format!("auto-claim released: work prompt could not be queued ({error_w})")),
            ..Default::default()
        };
        match crate::db::advance::advance(conn, &card_w, from, "board_drive", &opts)? {
            Ok(outcome) => {
                conn.execute(
                    "INSERT INTO session_events (ts,session,type,data,source) VALUES (?,?,?,?,?)",
                    rusqlite::params![now_f64(), &session_w, "task.released",
                        json!({"issue": &card_w, "from": "doing", "to": from,
                            "reason": "delivery_failed", "error": &error_w}).to_string(), "board-drive"],
                )?;
                Ok(crate::db::WriteOutcome { applied: true, events: outcome.events })
            }
            Err(_) => Ok(crate::db::WriteOutcome { applied: false, events: vec![] }),
        }
    }).await;
    match reply {
        Ok(r) if r.applied => {
            tracing::warn!(target: "amux::board_drive", %session, %card, %from, %error,
                measured = true, n_considered = 1, verdict = "dispatch_failed_claim_released",
                "board_drive: delivery refused; reverted the un-delivered claim");
            true
        }
        Ok(_) => {
            tracing::warn!(target: "amux::board_drive", %session, %card, %from, %error,
                measured = true, n_considered = 1, verdict = "dispatch_compensation_raced",
                "board_drive: delivery failed but compensation yielded to a concurrent card change");
            false
        }
        Err(write_error) => {
            tracing::error!(target: "amux::board_drive", %session, %card, %from, %error, %write_error,
                measured = false, n_considered = 1, verdict = "dispatch_compensation_write_failed",
                "board_drive: delivery failed and claim compensation could not be persisted");
            false
        }
    }
}

/// Background driver.
pub fn spawn(state: AppState) -> super::PeriodicTask {
    // ONE SPELLING OF THE KNOB (AF-437). `spawn_periodic` derives this job's
    // fleet-isolation gate from its NAME via `per_job_disable_var`, and this
    // read used to hand-type the result. Same variable, two independent
    // spellings, and a change to the convention would have moved the gate
    // without moving the interval read.
    let secs = std::env::var(super::per_job_disable_var(JOB))
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(BOARD_DRIVE_TICK_SECS);
    super::spawn_periodic(JOB, secs, move || {
        let state = state.clone();
        async move {
            // Terminal callbacks are a durable board outbox. Drain it on every
            // board tick so a restart or a transition produced outside the
            // HTTP PATCH handler cannot strand a completed peer request.
            let callbacks = crate::api::board::dispatch_pending_callbacks(&state, None).await;
            if callbacks.attempted > 0 {
                tracing::info!(
                    attempted = callbacks.attempted,
                    queued = callbacks.queued,
                    refused = callbacks.refused,
                    suppressed = callbacks.suppressed,
                    "[board-drive] terminal task callbacks"
                );
            }
            let fleet = LiveFleet {
                state: state.clone(),
                signals: crate::api::session_verbs::boundary_signals(&state, None).await,
            };
            let r = drive_tick(&state, &fleet).await;
            if r.assigned > 0
                || r.nudged > 0
                || r.promoted > 0
                || r.promoted_due > 0
                || r.normalized_blocked_doing > 0
            {
                tracing::info!(
                    assigned = r.assigned,
                    nudged = r.nudged,
                    promoted = r.promoted,
                    promoted_due = r.promoted_due,
                    normalized_blocked_doing = r.normalized_blocked_doing,
                    revisit_due_total = r.revisit_due_total,
                    held_on_trigger = r.held_on_trigger,
                    lanes = r.lanes.len(),
                    "[board-drive] tick"
                );
            }
        }
    })
}

// ---------------------------------------------------------------------------
// /api/debug/board-drive — the surface whose absence WAS the incident
// ---------------------------------------------------------------------------

/// Answers, without reading source: is the drive loop running, which lanes did
/// it examine, what did it hand them, and for every lane it passed over, WHY.
///
/// `loop_running: false` is a real answer, not a missing field: before this
/// existed, a dead loop and a fleet with nothing to do produced byte-identical
/// evidence, which is how the outage went unnoticed for hours.
pub async fn debug_board_drive(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let report = last_report();
    let now = now_f64();
    // Fleet-wide backlog: how many lanes are sitting on eligible cards right
    // now. This is the number that says how much work the loop is responsible
    // for, independent of what the last tick happened to do.
    let mut waiting: Vec<Value> = Vec::new();
    // AF-320: `backlog: []` means either no lane is waiting or the store was
    // never opened, and the `if let Ok` below makes the second a silent path.
    // `lanes_considered` is None exactly when nothing was examined.
    let mut lanes_considered: Option<usize> = None;
    if let Ok(conn) = state.store.read() {
        let lanes = crate::api::session_verbs::all_lane_names();
        lanes_considered = Some(lanes.len());
        for lane in lanes {
            let n = eligible_todo_count(&conn, &lane, crate::config::now_f64());
            if n > 0 {
                waiting.push(json!({"session": lane, "eligible_todos": n}));
            }
        }
    }
    let seen: HashSet<String> = waiting
        .iter()
        .filter_map(|v| v["session"].as_str().map(str::to_string))
        .collect();
    let capture_shells = state.store.read().ok().map(|c| capture_shell_cost(&c));
    let queue_shape = state.store.read().ok().map(|c| fleet_queue_shape(&c));
    // AF-319: the nudge loop's own cost and its feedback state, on the endpoint
    // that already answers "what is this loop doing". A throttle nobody can
    // audit is the shape ethos rule 6 warns about, and the measurement that
    // motivated this had to be reconstructed from cmd_history by hand.
    let nudge_feedback = state.store.read().ok().map(|c| nudge_feedback_report(&c));
    let body = json!({
        "note": "per-lane trace of the board -> worker drive loop; `reason` says why a lane \
                 was passed over. A skip that leaves no trace is indistinguishable from a loop \
                 that is not running.",
        "loop_running": report.is_some(),
        "tick_secs": std::env::var(super::per_job_disable_var(JOB)).ok()
            .and_then(|v| v.parse::<u64>().ok()).unwrap_or(BOARD_DRIVE_TICK_SECS),
        "wip_cap": wip_cap(),
        "advance_cooldown_s": ADVANCE_COOLDOWN_S,
        "last_tick_age_s": report.as_ref().map(|r| now - r.finished_at),
        "last": report,
        "lanes_with_eligible_cards": waiting.len(),
        "backlog": waiting,
        "distinct_lanes_waiting": seen.len(),
        "capture_shells": capture_shells,
        "queue_shape": queue_shape,
        "nudge_feedback": nudge_feedback,
    });
    let body = match lanes_considered {
        Some(n) => crate::api::measured::measured(body, n),
        None => crate::api::measured::unmeasured(
            body,
            "the store could not be opened, so no lane's eligible-card count was read — \
             an empty backlog here is the absence of a measurement",
        ),
    };
    (axum::http::StatusCode::OK, axum::Json(body)).into_response()
}

/// The SHAPE of the fleet's open work, beside the loop that consumes it
/// (AMUX-3758).
///
/// The owner, 2026-08-26: "we need to rethink how we do amux because this isn't
/// working." Chasing that per-lane finds a different local cause every time —
/// wip-cap here, needsyou-renag-deduped there, dep-other-lane somewhere else —
/// and each one reads like a small bug. The fleet number is the argument the
/// per-lane traces cannot make: measured that day, of 1039 open cards, 48.2%
/// were `backlog` (parked awaiting a trigger), 37.2% were `needsyou` (blocked
/// on a human, median 7.2 days old, max 19.7), and **4.9% were `todo`** — the
/// only status `DISPATCHABLE_WHERE` selects. 51 workable cards across 52 lanes.
///
/// So a lane going idle on a full board is mostly not a defect in this loop.
/// The board is 95% invisible to it BY DESIGN, and the queue that actually
/// feeds it is nearly empty. Nothing in amux said so, because every view is
/// per-lane and the answer only exists in aggregate.
///
/// Deliberately a MEASUREMENT and not an action: promoting backlog or resolving
/// needsyou on the fleet's behalf would be an agent deciding a human's work is
/// unblocked (ethos rule 8). This reports; a human decides.
///
/// `dispatchable_pct` is the headline. It reads ZERO in two very different
/// worlds — a fleet with nothing to do, and a fleet whose whole board is parked
/// — so `open_total` rides along in the same payload to tell them apart.
fn fleet_queue_shape(conn: &Connection) -> Value {
    const OPEN: &str = "('todo','doing','backlog','needsyou','review','armed')";
    let mut by_status = serde_json::Map::new();
    let mut total = 0i64;
    if let Ok(mut st) = conn.prepare(&format!(
        "SELECT status, COUNT(*) FROM issues WHERE status IN {OPEN} \
         AND deleted IS NULL AND COALESCE(archived,0)=0 GROUP BY status"
    )) {
        if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
            for (s, n) in rows.flatten() {
                total += n;
                by_status.insert(s, json!(n));
            }
        }
    }
    // Reuse the exact per-lane predicate; a raw Todo count is not a ready count.
    let now = now_f64();
    let lanes: Vec<String> = conn
        .prepare("SELECT DISTINCT session FROM issues WHERE session IS NOT NULL AND session <> '' AND status='todo' AND deleted IS NULL AND COALESCE(archived,0)=0")
        .and_then(|mut st| st.query_map([], |r| r.get::<_, String>(0)).map(|rows| rows.flatten().collect()))
        .unwrap_or_default();
    let dispatchable: i64 = lanes
        .iter()
        .map(|lane| eligible_todo_count(conn, lane, now))
        .sum();
    // Median age of the human-blocked pile, in days. The COUNT alone reads the
    // same for 387 questions asked this morning and 387 asked a fortnight ago,
    // and only the second is a bottleneck.
    let needsyou_median_age_d: Option<f64> = conn
        .query_row(
            "SELECT (strftime('%s','now') - COALESCE(updated, created)) / 86400.0 \
             FROM issues WHERE status='needsyou' AND deleted IS NULL \
               AND COALESCE(archived,0)=0 \
             ORDER BY COALESCE(updated, created) DESC \
             LIMIT 1 OFFSET (SELECT COUNT(*)/2 FROM issues WHERE status='needsyou' \
                             AND deleted IS NULL AND COALESCE(archived,0)=0)",
            [],
            |r| r.get(0),
        )
        .ok();
    json!({
        "open_total": total,
        "by_status": by_status,
        "dispatchable_todo": dispatchable,
        "dispatchable_pct": if total > 0 { (dispatchable as f64 * 1000.0 / total as f64).round() / 10.0 } else { 0.0 },
        "needsyou_median_age_d": needsyou_median_age_d,
        "note": "`dispatchable_todo` is the ONLY slice DISPATCHABLE_WHERE selects. A lane idling \
                 on a full board is usually this: its queue is real and its workable queue is \
                 empty. `backlog` needs a trigger, `needsyou` needs a human — neither is a defect \
                 in the drive loop, and neither is amux's to clear on its own.",
    })
}

/// What the capture-shell nudge is costing, in one call.
///
/// AMUX-3707. The owner flagged these as wasteful ("when its a question and doesnt
/// produce work we get these"), and answering *how* wasteful took hand-written
/// SQL joining `session_events` to `issues` — which is the tell that the number
/// nobody can reach is the number nobody watches. The nudge is emitted once per
/// card ever (idem `decompose:<id>`), so the row count IS the count of lanes
/// woken to dispose of a card amux itself minted.
///
/// The ratio is the signal, not the total: a `discarded` outcome means the woken
/// turn produced a one-line retirement, while `promoted_to_epic` and `reshaped`
/// mean the nudge bought real judgment. If `discarded_pct` climbs, amux is
/// spending more turns on foregone conclusions and the capture predicate wants
/// tightening; if it falls, the nudge is earning its keep. Neither direction is
/// visible from the nudge count alone, which is all anything reported before.
fn capture_shell_cost(conn: &rusqlite::Connection) -> Value {
    let q = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap_or(-1) };
    let nudges = q("SELECT COUNT(*) FROM session_events WHERE idem LIKE 'decompose:%'");
    let nudges_7d = q(
        "SELECT COUNT(*) FROM session_events WHERE idem LIKE 'decompose:%' \
         AND ts > strftime('%s','now') - 7*86400",
    );
    let by = |pred: &str| -> i64 {
        q(&format!(
            "SELECT COUNT(*) FROM session_events e JOIN issues i \
             ON i.id = replace(e.idem,'decompose:','') \
             WHERE e.idem LIKE 'decompose:%' AND {pred}"
        ))
    };
    let discarded = by("i.status='discarded'");
    let epic = by("i.type='epic'");
    let resolved = by("i.status IN ('discarded','done','verified')");
    // `Option`, so a missing DENOMINATOR is null rather than 0.0. That
    // separates "nothing to divide by" from "a small share" at the type level,
    // where a string like "<1%" separates them only for a caller that parses it
    // (mixpeek-frustrations' point, and it is the shape to copy if the nudge's
    // coverage field ever becomes machine-readable).
    //
    // AND NEVER 0.0 FOR A NONZERO COUNT. One-decimal rounding is not integer
    // truncation and does not collapse at 5-of-501 (that is 1.0), which is what
    // made this safer than the nudge's coverage field — but it is not immune,
    // only later. The floor is `nudges > 2000*n`, STRICTLY: 1-of-2000 is exactly
    // 0.05, ten times that is 0.5, and Rust's f64::round goes half-AWAY-from-
    // zero, so it renders 0.1. The first ratio that renders zero is 1-of-2001.
    // `nudges` is 545 today growing ~42/day, which puts that crossing about 35
    // days out. A DATED bug, not an absent one.
    //
    // Below the floor the unrounded value is emitted, because "0.0% discarded"
    // beside `outcome_discarded: 1` is the ZERO THAT MEANS NONE again: not an
    // imprecise number, a different claim. A genuine zero still renders 0.0 —
    // the guard is about nonzero counts, not about hiding zeros, and a cell
    // pins that.
    //
    // The boundary above is pinned in a TEST rather than trusted here, because
    // I first worked it out in Python and got it wrong by one: Python's round()
    // is banker's rounding and disagrees with Rust at exactly the half-step.
    let pct = |n: i64| -> Option<f64> {
        (nudges > 0 && n >= 0).then(|| {
            let exact = n as f64 * 100.0 / nudges as f64;
            let rounded = (exact * 10.0).round() / 10.0;
            if rounded == 0.0 && n > 0 {
                exact
            } else {
                rounded
            }
        })
    };
    // AMUX-4677's carve-out, as a number a sweep can watch. A captured message
    // whose FIRST LINE is an `ASK` naming a card is a delegation, so it stops
    // being a shell: it holds a WIP slot, it drains from backlog, and its
    // discard stops telling the sender nothing was asked of the lane. The pair
    // is the signal: `captured_delegations` alone cannot tell "the carve-out
    // selects nothing any more" from "nobody delegated this week", and
    // `captured_envelopes` beside it can.
    let envelopes = q(&format!(
        "SELECT COUNT(*) FROM issues i WHERE {}",
        bs::capture_envelope_sql()
    ));
    let delegations = q(&format!(
        "SELECT COUNT(*) FROM issues i WHERE {}",
        bs::capture_delegation_row_sql()
    ));
    json!({
        "note": "one nudge per card ever (idem decompose:<id>), so `nudges` is the count of \
                 lanes woken to dispose of a card amux minted. Watch discarded_pct: it is the \
                 share of those turns that reached a foregone conclusion. \
                 captured_delegations is the subset of captured_envelopes whose first line is \
                 an ASK naming a card: those are requests, not shells (AMUX-4677).",
        "nudges": nudges,
        "nudges_7d": nudges_7d,
        "outcome_discarded": discarded,
        "outcome_promoted_to_epic": epic,
        "outcome_resolved": resolved,
        "discarded_pct": pct(discarded),
        "promoted_to_epic_pct": pct(epic),
        "still_open": (nudges >= 0 && resolved >= 0).then(|| nudges - resolved),
        "captured_delegations": delegations,
        "captured_envelopes": envelopes,
    })
}

/// The file a nudges scope lives in: the SAME files `scoped_setting_in` reads.
/// The worker scope used to be `workers/<name>/env`, which nothing reads (none
/// existed on 2026-09-27), so the panel's worker On/Off changed nothing.
fn nudges_scope_path(home: &std::path::Path, level: &str, name: &str) -> Option<std::path::PathBuf> {
    match level {
        "global" => Some(home.join("amux.env")),
        "group" if !name.is_empty() => Some(home.join("env").join(format!("{name}.env"))),
        "worker" if !name.is_empty() => Some(home.join("sessions").join(format!("{name}.env"))),
        _ => None,
    }
}

/// Explicit CC_STANDING_ORDERS in one scope file: Some(on/off), or None if absent.
fn nudges_explicit(path: &std::path::Path) -> Option<bool> {
    crate::config::parse_env_file(path)
        .into_iter()
        .find(|(k, _)| k == "CC_STANDING_ORDERS")
        .map(|(_, v)| crate::api::session_verbs::auto_continue_on(Some(v.as_str())))
}

/// Of the workers with an env file, how many actually get continue-nudges,
/// through the one predicate the board drive uses. Lets the panel say what an
/// On/Off DID rather than only what it wrote.
fn nudges_effective(home: &std::path::Path) -> (usize, usize) {
    let mut on = 0;
    let mut total = 0;
    if let Ok(rd) = std::fs::read_dir(home.join("sessions")) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("env") {
                continue;
            }
            let Some(name) = p.file_stem().and_then(|x| x.to_str()) else { continue };
            total += 1;
            if crate::api::session_verbs::board_continue_on_in(home, name) {
                on += 1;
            }
        }
    }
    (on, total)
}

/// GET /api/board/nudges — explicit CC_STANDING_ORDERS at every scope, and how
/// many workers actually get continue-nudges.
///
/// DEFAULT OFF since 0d2a0757 (owner, 2026-09-24: every board toggle off by
/// default except decompose). An absent key is OFF. A nudge fires only when
/// the master (CC_STANDING_ORDERS) and the class (CC_AUTO_CONTINUE) both
/// resolve on, so `effective_on` is the number the panel should believe.
pub async fn get_nudges() -> axum::response::Response {
    use axum::response::IntoResponse;
    let home = crate::api::session_verbs::home();
    let scan = |dir: std::path::PathBuf| {
        let mut out = serde_json::Map::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some("env") {
                    continue;
                }
                let Some(name) = p.file_stem().and_then(|x| x.to_str()) else { continue };
                if let Some(b) = nudges_explicit(&p) {
                    out.insert(name.to_string(), Value::Bool(b));
                }
            }
        }
        out
    };
    let (on, total) = nudges_effective(&home);
    (axum::http::StatusCode::OK, axum::Json(json!({
        "key": "CC_STANDING_ORDERS",
        "default": false,
        "note": "Absent = off (default). A worker is nudged only when CC_STANDING_ORDERS and CC_AUTO_CONTINUE both resolve on. Scopes: worker > group > global.",
        "global": nudges_explicit(&home.join("amux.env")),
        "groups": scan(home.join("env")),
        "workers": scan(home.join("sessions")),
        "effective_on": on,
        "effective_total": total,
        "measured": true,
        "n_considered": total,
    }))).into_response()
}

#[derive(serde::Deserialize)]
pub struct NudgesPatch {
    pub level: String,        // "global" | "group" | "worker"
    pub name: Option<String>, // group or worker name (required unless level=global)
    pub enabled: bool,
}

/// PATCH /api/board/nudges — turn board nudges on or off at a scope by writing
/// CC_STANDING_ORDERS=1 or 0 into that scope's env file, the file
/// `standing_orders_on` reads. On must be WRITTEN: removing the key used to
/// mean "default on" and now means off. Other keys, their order and the file
/// mode are kept (EnvFile's atomic write). No restart required.
pub async fn patch_nudges(axum::Json(body): axum::Json<NudgesPatch>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let home = crate::api::session_verbs::home();
    let level = body.level.as_str();
    let name = body.name.as_deref().unwrap_or("").trim();
    if matches!(level, "group" | "worker")
        && (name.is_empty() || name.contains('/') || name.contains(".."))
    {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "a plain group or worker name is required for that level"})),
        )
            .into_response();
    }
    let Some(path) = nudges_scope_path(&home, level, name) else {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "level must be global, group, or worker"})),
        )
            .into_response();
    };
    if level == "worker" && !path.exists() {
        return (
            axum::http::StatusCode::NOT_FOUND,
            axum::Json(json!({"error": format!("no worker named {name} (GET /api/sessions lists them)")})),
        )
            .into_response();
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let (before, _) = nudges_effective(&home);
    let mut env = crate::api::session_verbs::EnvFile::load(&path);
    env.set("CC_STANDING_ORDERS", if body.enabled { "1" } else { "0" });
    if let Err(e) = env.write(&path) {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": format!("could not write {}: {e}", path.display())})),
        )
            .into_response();
    }
    let (after, total) = nudges_effective(&home);
    tracing::info!(level, name, enabled = body.enabled, effective_before = before,
        effective_after = after, n_considered = total, measured = true,
        verdict = "nudges_scope_set", "board nudges set at a scope");
    (
        axum::http::StatusCode::OK,
        axum::Json(json!({
            "ok": true,
            "level": level,
            "name": name,
            "enabled": body.enabled,
            "effective_on": after,
            "effective_total": total,
            "note": format!("CC_STANDING_ORDERS={} written. Workers getting continue-nudges: {before} -> {after} of {total}.",
                if body.enabled { 1 } else { 0 }),
        })),
    )
        .into_response()
}

#[cfg(test)]
mod nudges_scope_tests {
    use super::*;

    /// The panel's scopes are the files the resolver reads, On is written
    /// explicitly, and other keys survive the write.
    #[test]
    fn nudges_scopes_write_the_files_the_resolver_reads() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(h.join("sessions")).unwrap();
        let w = h.join("sessions").join("lane.env");
        std::fs::write(&w, "CC_DIR=\"/tmp\"\nCC_AUTO_CONTINUE=\"1\"\n").unwrap();
        assert_eq!(nudges_scope_path(h, "worker", "lane").as_deref(), Some(w.as_path()));
        assert_eq!(nudges_effective(h), (0, 1), "default off: the class key alone does not nudge");

        let mut env = crate::api::session_verbs::EnvFile::load(&w);
        env.set("CC_STANDING_ORDERS", "1");
        env.write(&w).unwrap();
        assert_eq!(nudges_explicit(&w), Some(true));
        assert_eq!(nudges_effective(h), (1, 1), "master on + class on at worker scope = nudged");
        let text = std::fs::read_to_string(&w).unwrap();
        assert!(text.contains("CC_DIR") && text.contains("CC_AUTO_CONTINUE"), "{text}");

        // A global Off beats nothing more specific here: worker scope already
        // says 1, and worker outranks global, so it stays on.
        std::fs::write(h.join("amux.env"), "CC_STANDING_ORDERS=0\n").unwrap();
        assert_eq!(nudges_effective(h), (1, 1));
        let mut env = crate::api::session_verbs::EnvFile::load(&w);
        env.set("CC_STANDING_ORDERS", "0");
        env.write(&w).unwrap();
        assert_eq!(nudges_effective(h), (0, 1));
        assert_eq!(nudges_scope_path(h, "worker", ""), None);
        assert_eq!(nudges_scope_path(h, "fleet", "x"), None);
    }
}

/// Public debug read. `/api/board/nudges` is routed behind the bearer in api/mod.rs.
pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/api/debug/board-drive", axum::routing::get(debug_board_drive))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod reviewer_renag_tests {
    use super::{reviewer_acted_since_review, reviewer_left_review};

    /// The AF-203 specimen, verbatim in shape: amux is named reviewer, reviews
    /// and rejects, and the log then carries rows that are NOT actor actions.
    const REAL: &str = "\
`14:37` commit ab6f5f30 — fix(messages): clamp /api/history (AF-213)
`14:20` amux-frustrations: doing -> review
`14:33` amux: desc +2140 chars
`14:40` authz: card=silent worker:amux-frustrations=silent group=silent
`14:45` commit a8786e4a — docs(frustrations): a rejected review has no status";

    #[test]
    fn a_reviewer_who_has_written_since_review_is_not_nudged_again() {
        assert!(
            reviewer_acted_since_review(REAL, "amux"),
            "amux wrote at 14:33, after the 14:20 move into review — they have reviewed it"
        );
    }

    /// CONTROL, and the one that matters: a guard that suppressed every nudge
    /// would pass the cell above perfectly.
    #[test]
    fn a_reviewer_who_has_not_touched_the_card_is_still_nudged() {
        let log = "\
`14:20` amux-frustrations: doing -> review
`14:45` commit a8786e4a — docs(frustrations): a rejected review has no status";
        assert!(
            !reviewer_acted_since_review(log, "amux"),
            "nobody has reviewed it — this is exactly the card the nudge exists for"
        );
    }

    /// AMUX-3820: the reviewer moving the card OUT of review is a promise, and
    /// the promise must be detectable.
    ///
    /// The specimen is AF-203. amux reviewed, rejected, and moved it to `doing`
    /// with an explicit note that `doing` was the true state — correct, and it
    /// took the card off every list that would have re-nudged amux. It sat four
    /// days and was acked only because its author asked.
    #[test]
    fn a_reviewer_who_moved_the_card_out_of_review_still_owes_it_a_look() {
        let log = "\
`14:20` amux-frustrations: doing -> review
`14:33` amux: desc +2140 chars
`14:52` amux: review -> doing";
        assert!(
            reviewer_left_review(log, "amux"),
            "amux moved it out themselves — that is a promise to come back"
        );
    }

    /// THE CONTROL THAT MATTERS. An AUTHOR moving their own card out of review
    /// is ordinary work. Firing on that turns this into a nag on every
    /// in-progress card that ever named a reviewer, which is strictly worse
    /// than the silence it replaces.
    #[test]
    fn an_author_moving_their_own_card_out_of_review_is_not_a_reviewer_promise() {
        let log = "\
`14:20` amux-frustrations: doing -> review
`14:52` amux-frustrations: review -> doing";
        assert!(
            !reviewer_left_review(log, "amux"),
            "the author withdrew it; the reviewer promised nothing"
        );
        // And the prefix trap, which is why the needle carries a trailing colon:
        // `amux` is a prefix of `amux-frustrations`, so a bare name match would
        // read the author's own move as the reviewer's promise.
        assert!(
            !reviewer_left_review(log, "amux"),
            "`amux` must not match `amux-frustrations:`"
        );
    }

    /// BOTH DIRECTIONS, against REAL card logs (amux-frustrations' suggestion).
    ///
    /// The two edges are complements and a synthetic log proves that only for
    /// the shape I invented. These are the two specimens that actually fired
    /// today, one per direction:
    ///
    /// - AF-203 (above): reviewer LEFT review. The new edge fires, the old one
    ///   does not, because the card is no longer in `review`.
    /// - AMUX-3057: card STAYS in review naming `owner`, who is not a worker.
    ///   The old edge fires (reviewer-unreachable); the new one must NOT, or a
    ///   single card gets nudged by both.
    ///
    /// AMUX-3057's log is also the reason "is the newest line the reviewer's"
    /// is the wrong test — its last eight lines are all `commit` rows.
    #[test]
    fn the_two_reviewer_edges_are_complements_on_real_logs() {
        // AMUX-3057 as stored: in review, no actor line since, all commit rows.
        const STUCK_IN_REVIEW: &str = "\
`14:20` amux: doing -> review
`09:46` commit f6a80ece — fix(build): say when the builder log cannot see the range
`10:07` commit b64236e6 — fix(guard): the OUTDATED HOOK remedy names a path its audience can run";
        assert!(
            !reviewer_left_review(STUCK_IN_REVIEW, "owner"),
            "nobody left review — this card is the OTHER edge's, and firing both \
             would nudge one card twice"
        );
        assert!(
            !reviewer_acted_since_review(STUCK_IN_REVIEW, "owner"),
            "and the reviewer has not acted either, which is why it parked"
        );
        // THE CONTROL: the AF-203 shape must classify the opposite way on both
        // predicates, or this test would pass against a pair that always
        // answers false.
        const LEFT_REVIEW: &str = "\
`14:20` amux-frustrations: doing -> review
`14:33` amux: desc +2140 chars
`14:52` amux: review -> doing";
        assert!(reviewer_left_review(LEFT_REVIEW, "amux"));
        assert!(reviewer_acted_since_review(LEFT_REVIEW, "amux"));
    }

    /// A card still sitting IN review is the OTHER edge's business. Firing here
    /// too would double-nudge the reviewer for one card.
    #[test]
    fn a_card_still_in_review_is_not_a_promise_to_return() {
        let log = "\
`14:20` amux-frustrations: doing -> review
`14:33` amux: desc +2140 chars";
        assert!(
            !reviewer_left_review(log, "amux"),
            "nobody has left review yet"
        );
        // ...and the existing edge DOES see it, so the two are complementary
        // rather than leaving a gap between them.
        assert!(reviewer_acted_since_review(log, "amux"));
    }

    /// A SECOND ROUND clears the old promise: the reviewer's exit from the
    /// PREVIOUS round is not an outstanding debt once the card re-enters review.
    #[test]
    fn a_re_review_supersedes_the_previous_rounds_promise() {
        let log = "\
`14:20` amux-frustrations: doing -> review
`14:52` amux: review -> doing
`15:10` amux-frustrations: doing -> review";
        assert!(
            !reviewer_left_review(log, "amux"),
            "the card is back in review; the old exit belongs to a closed round"
        );
    }

    /// The non-actor rows must not be read as the reviewer acting. `authz:` and
    /// `commit <sha> —` lines are the newest lines on a real card most of the
    /// time, which is why "is the last line the reviewer's" is the wrong test.
    #[test]
    fn authz_and_commit_rows_are_not_reviewer_activity() {
        let log = "\
`14:20` amux-frustrations: doing -> review
`14:40` authz: card=silent worker:amux=silent group=silent
`14:45` commit a8786e4a — amux fixed something";
        assert!(
            !reviewer_acted_since_review(log, "amux"),
            "an authz row naming the reviewer, and a commit subject containing their name, \
             are not the reviewer writing to the card"
        );
    }

    /// A SECOND ROUND re-arms the nudge. The reviewer's note from the previous
    /// round is older than the latest move into review, so it must not suppress
    /// the nudge for work that has since been redone and resubmitted.
    #[test]
    fn a_resubmitted_card_nudges_the_reviewer_again() {
        let log = "\
`10:00` author: doing -> review
`10:05` amux: desc +900 chars
`11:00` author: review -> doing
`12:00` author: doing -> review";
        assert!(
            !reviewer_acted_since_review(log, "amux"),
            "amux reviewed the FIRST submission; the card was reworked and resubmitted at \
             12:00 and needs a fresh look"
        );
    }

    #[test]
    fn an_unnamed_reviewer_never_suppresses() {
        assert!(!reviewer_acted_since_review(REAL, ""));
        assert!(!reviewer_acted_since_review(REAL, "   "));
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn lane_activity_probe_uses_the_at_index_and_counts_the_window() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE issues(id TEXT PRIMARY KEY, session TEXT);
             CREATE TABLE _amux_state_events(rev INTEGER, entity_type TEXT, entity_id TEXT, at TEXT);
             CREATE INDEX idx_amux_state_events_entity ON _amux_state_events(entity_type, entity_id);
             CREATE INDEX idx_amux_state_events_at ON _amux_state_events(at);
             INSERT INTO issues VALUES('A-1','lane-a'),('B-1','lane-b');",
        )
        .unwrap();
        let fmt = |m: i64| (chrono::Utc::now() - chrono::Duration::minutes(m)).to_rfc3339();
        for (id, m) in [("A-1", 5), ("A-1", 10), ("B-1", 200), ("B-1", 3000)] {
            c.execute("INSERT INTO _amux_state_events VALUES(1,'task',?1,?2)", rusqlite::params![id, fmt(m)]).unwrap();
        }
        let plan: Vec<String> = c
            .prepare(&format!("EXPLAIN QUERY PLAN {LANE_ACTIVITY_SQL}"))
            .unwrap()
            .query_map(rusqlite::params!["-60 minutes", "2000-01-01"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(plan.iter().any(|p| p.contains("idx_amux_state_events_at")), "{plan:?}");
        *LANE_ACTIVITY.lock().unwrap() = None;
        let map = lane_card_activity(&c, 60);
        assert_eq!(map.get("lane-a"), Some(&2));
        assert_eq!(map.get("lane-b"), None, "events outside the window do not count");
    }

    // ---- AF-319: the nudge loop's missing feedback term --------------------

    /// The LOOP CLOSES: a lane that moves a card is forgiven, one that does not
    /// accumulates, and the very first tick is never counted against it.
    ///
    /// That last case is the one worth pinning. On a lane's first drain nudge
    /// there is no previous watermark to compare against, and treating an
    /// absent measurement as "no movement" would escalate a lane on the
    /// strength of a tick that could not have observed anything (ethos rule 4,
    /// applied to this function's own first run).
    /// A park must name the dependency's STATE, not just call it unfinished.
    ///
    /// AF-610, reported by `wingtip`. PRIMI-220 (twice) and PRIMI-221 were parked
    /// within the same second as a satisfied 2/2 gate, naming PRIMI-219 — which
    /// was `done`. The behaviour is correct: PRIMI-219 has no `type`,
    /// `core_item_type("")` falls through to ItemType::Code, and
    /// `verified_is_meaningful(Code)` is true, so it completes at `verified`.
    /// The MESSAGE said "unfinished depends_on=PRIMI-219", which reads as "not
    /// done" about a card that is done.
    ///
    /// The cost was not the park. The workaround was to CLEAR depends_on on both
    /// cards, destroying the dependency graph the parker exists to enforce.
    /// summon-project, 2026-12-20: idle with 42 Backlog cards, pickup on, the
    /// board not allowed to steer it, and no line above debug. The WARN counts
    /// Backlog (To Do was empty) and fires once per lane per window.
    #[test]
    fn a_records_only_lane_idle_with_backlog_is_reported_once_per_window() {
        let mut conn = Connection::open_in_memory().expect("memdb");
        crate::db::migrate::apply_all(&mut conn).expect("schema");
        for (id, status, owner, archived) in [
            ("SP-1", "backlog", "agent", 0),
            ("SP-2", "backlog", "agent", 0),
            ("SP-3", "backlog", "human", 0),
            ("SP-4", "backlog", "agent", 1),
            ("SP-5", "verified", "agent", 0),
        ] {
            conn.execute(
                "INSERT INTO issues (id, title, status, type, session, owner_type, archived, created, updated)
                 VALUES (?1, ?1, ?2, 'code', 'summon-project', ?3, ?4, 1.0, 1.0)",
                rusqlite::params![id, status, owner, archived],
            )
            .expect("insert");
        }
        assert_eq!(queued_backlog_count(&conn, "summon-project"), 2);
        assert_eq!(queued_backlog_count(&conn, "someone-else"), 0);
        assert!(records_only_warn_due(None, 1000.0));
        assert!(!records_only_warn_due(Some(1000.0), 1000.0 + RECORDS_ONLY_WARN_EVERY_S - 1.0));
        assert!(records_only_warn_due(Some(1000.0), 1000.0 + RECORDS_ONLY_WARN_EVERY_S));
    }

    #[test]
    fn a_dependency_parked_on_a_trigger_is_not_promoted_by_its_blocked_sibling() {
        // gs12-planes, 2026-10-01: GP-189 parked with --trigger was promoted
        // back to todo three times in ten minutes because GP-190 depended on it.
        let mut conn = Connection::open_in_memory().expect("memdb");
        crate::db::migrate::apply_all(&mut conn).expect("schema");
        let now = crate::config::now_f64() as i64;
        for (id, source_ref, verified) in [
            ("GP-PARKED", "waits on GP-186's tenant plane", Some(now - 60)),
            ("GP-STALE-PARK", "an old trigger", Some(now - SOURCE_REF_STALE_S - 60)),
            ("GP-PLAIN", "", None),
        ] {
            conn.execute(
                "INSERT INTO issues (id, title, status, type, session, owner_type, source_ref, last_verified_at, created, updated)
                 VALUES (?1, ?1, 'backlog', 'code', 'gs12-planes', 'agent', ?2, ?3, ?4, ?4)",
                rusqlite::params![id, source_ref, verified, 1_760_000_000.0_f64],
            )
            .expect("insert");
        }
        let deps: Vec<String> = ["GP-PARKED", "GP-STALE-PARK", "GP-PLAIN"].iter().map(|s| s.to_string()).collect();
        let promotable = self_owned_backlog_blockers(&conn, &deps, "gs12-planes");
        assert!(!promotable.contains(&"GP-PARKED".to_string()), "a fresh trigger park is a decision");
        assert!(promotable.contains(&"GP-STALE-PARK".to_string()), "a trigger past SOURCE_REF_STALE_S is promotable again");
        assert!(promotable.contains(&"GP-PLAIN".to_string()), "an ordinary own backlog dep is still promoted");
    }

    #[test]
    fn a_park_names_why_a_done_dependency_still_blocks() {
        let mut conn = Connection::open_in_memory().expect("memdb");
        crate::db::migrate::apply_all(&mut conn).expect("schema");
        let add = |id: &str, status: &str, item_type: &str| {
            conn.execute(
                "INSERT INTO issues (id, title, status, type, created, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                rusqlite::params![
                    id,
                    format!("t {id}"),
                    status,
                    item_type,
                    1_760_000_000.0_f64
                ],
            )
            .expect("insert");
        };
        // The reported shape: done, and NO type at all.
        add("DEP-UNTYPED", "done", "");
        // A type whose completion boundary really is `done`.
        add("DEP-DOC", "done", "doc");
        // Terminal but never proof of resolution.
        add("DEP-DISCARDED", "discarded", "doc");

        let ids: Vec<String> = ["DEP-UNTYPED", "DEP-DOC", "DEP-DISCARDED"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let reasons = dep_block_reasons(&conn, &ids);

        // THE POINT: the untyped `done` card must say it is done AND why that is
        // not enough. Asserting on "done" alone would pass on the old message.
        assert!(
            reasons[0].contains("done"),
            "must name the real status: {:?}",
            reasons[0]
        );
        assert!(
            reasons[0].contains("completes at verified"),
            "must name the boundary that makes a done card still block: {:?}",
            reasons[0]
        );
        assert!(
            reasons[0].contains("unset->code"),
            "must say the type defaulted: {:?}",
            reasons[0]
        );

        // CONTROLS. Without these, a helper that appends the same clause to
        // everything passes the block above.
        assert!(
            !deps_blocking_contains(&conn, "DEP-DOC"),
            "a doc card at `done` is resolved"
        );
        assert!(
            deps_blocking_contains(&conn, "DEP-UNTYPED"),
            "untyped defaults to code"
        );
        assert!(
            deps_blocking_contains(&conn, "DEP-DISCARDED"),
            "discarded is not resolution"
        );
        assert!(
            reasons[2].contains("discarded"),
            "names its real status: {:?}",
            reasons[2]
        );

        // Absent and unreadable are their own answers, never "unfinished".
        let missing = dep_block_reasons(&conn, &["NOPE-1".to_string()]);
        assert!(missing[0].contains("missing"), "{:?}", missing[0]);
    }

    /// Helper: does this id block, per the shipped predicate?
    fn deps_blocking_contains(conn: &Connection, id: &str) -> bool {
        !bs::dependency_resolved(conn, id).expect("dependency lookup")
    }

    /// And the rule itself, stated where a reader looking for it will find it.
    #[test]
    fn done_resolves_a_dependency_only_where_verified_is_not_meaningful() {
        assert!(bs::dependency_is_resolved("verified", "code"));
        assert!(bs::dependency_is_resolved("done", "doc"));
        assert!(bs::dependency_is_resolved("done", "research"));
        // Ships something, so `done` is not the end.
        assert!(!bs::dependency_is_resolved("done", "code"));
        assert!(!bs::dependency_is_resolved("done", "ops"));
        // THE ONE THAT BIT: no type at all is treated as code.
        assert!(!bs::dependency_is_resolved("done", ""));
        // Terminal, and still not resolution.
        assert!(!bs::dependency_is_resolved("discarded", "doc"));
    }

    #[test]
    fn unheeded_counts_only_when_a_comparison_was_actually_possible() {
        // First sighting: no prior mark. Counts as movement, never as silence.
        assert_eq!(nudge_feedback(0, 1_700_000_000, 0), (0, true));
        assert_eq!(
            nudge_feedback(0, 1_700_000_000, 7),
            (0, true),
            "and it CLEARS a stuck count"
        );

        // A card moved: the watermark advanced.
        assert_eq!(nudge_feedback(1_700_000_000, 1_700_000_050, 2), (0, true));

        // Nothing moved: accumulate.
        assert_eq!(nudge_feedback(1_700_000_000, 1_700_000_000, 0), (1, false));
        assert_eq!(nudge_feedback(1_700_000_000, 1_700_000_000, 2), (3, false));
    }

    /// The cadence now BACKS OFF while a lane is not responding.
    ///
    /// The defect this closes is that the old curve only ever went faster:
    /// `idle_backlog_drain_cooldown_s` scales with backlog SIZE, so a big
    /// backlog pinned itself to the 20-minute floor and stayed. Measured over
    /// 34h to 2026-08-30, mvs-infra sat at a 22-minute gap for 80 nudges and
    /// moved 0 cards.
    #[test]
    fn the_backoff_doubles_and_is_bounded() {
        let floor = 20.0 * 60.0;
        assert_eq!(
            unheeded_backoff(floor, 0),
            floor,
            "a responsive lane is untouched"
        );
        assert_eq!(unheeded_backoff(floor, 1), floor * 2.0);
        assert_eq!(unheeded_backoff(floor, 2), floor * 4.0);
        // Bounded, so a long-dead lane cannot overflow the multiplier into a
        // cooldown that never expires.
        assert!(unheeded_backoff(floor, 500) <= floor * 256.0);
        // CONTROL: the OLD behaviour is what this replaces — the floor forever.
        // If backoff ever became a no-op this equality would hold at every n.
        assert_ne!(unheeded_backoff(floor, 3), floor);
    }

    /// A lane that never moves is escalated in a few ticks, not eighty.
    ///
    /// The doc here used to cite mvs-infra as an 80-nudge specimen; that was a
    /// bad join and mvs-infra is in fact the busiest board user in the fleet
    /// (corrected 2026-08-30). The BOUND is what matters and it stands on its
    /// own: whatever the lane, silence is answered in `cap` ticks rather than
    /// indefinitely.
    #[test]
    fn a_silent_lane_is_escalated_within_a_few_ticks_not_eighty() {
        let cap = nudge_unheeded_cap();
        assert!(
            cap >= 1,
            "a cap of 0 would suppress the first nudge, which is not the fix"
        );
        let mut unheeded = 0;
        let mark = 1_700_000_000;
        let mut fired = 0;
        for _ in 0..80 {
            let (next, _) = nudge_feedback(mark, mark, unheeded);
            unheeded = next;
            if unheeded >= cap {
                break;
            }
            fired += 1;
        }
        assert!(
            fired < 5,
            "a lane that never moves used to be nudged indefinitely; it now gets {fired} \
             before the queue is escalated instead"
        );
    }

    /// amux's review question, made into a test rather than answered in prose:
    /// "can a card promoted by the revisit arm be distinguished, after the
    /// fact, from one promoted by the original arm? If both write the same
    /// shape, the first 'why did this move?' is unanswerable."
    ///
    /// The card's own log is where that question gets asked (owner: the board
    /// task is the source of truth for its own history), so the two arms must
    /// write DIFFERENT lines there — not merely differ in a counter the card
    /// does not carry.
    #[test]
    fn the_two_promotion_arms_are_distinguishable_on_the_card_itself() {
        let a = PromoteArm::DepsCleared.log_line();
        let b = PromoteArm::RevisitDue.log_line();
        assert_ne!(a, b, "both arms would write the same history line");
        // Each must name its OWN cause, not just differ. "Re-activated" alone
        // on both would pass assert_ne while leaving the reader no better off.
        assert!(
            a.contains("depends_on"),
            "deps arm must name its cause: {a}"
        );
        assert!(
            b.contains("revisit date"),
            "revisit arm must name its cause: {b}"
        );
    }

    /// The rate limit is the part that fails INVISIBLY: an off-by-one that
    /// lets every candidate through still promotes cards, still logs, still
    /// looks healthy in the report, and floods the column the drain exists to
    /// protect. One lane on this board held 219 backlog cards.
    #[test]
    fn due_drain_fills_a_lane_to_the_ceiling_and_stops() {
        let cands: Vec<(String, String)> = (0..10)
            .map(|i| (format!("C-{i}"), "backend".to_string()))
            .collect();
        let mut depth = std::collections::BTreeMap::new();

        // Empty column, ceiling 5 -> exactly 5, and they are the FIRST five
        // (the scan hands them over most-overdue-first, so the order is the
        // priority and a plan that reorders would drain the wrong cards).
        depth.insert("backend".to_string(), 0i64);
        let got = due_drain_plan(&cands, &depth, 5);
        assert_eq!(got, vec!["C-0", "C-1", "C-2", "C-3", "C-4"]);

        // A column already at the ceiling takes nothing. This is the clause
        // that makes the backlog drain at the rate the lane completes work.
        depth.insert("backend".to_string(), 5);
        assert!(due_drain_plan(&cands, &depth, 5).is_empty());

        // OVER the ceiling is also nothing, not a negative slot count.
        depth.insert("backend".to_string(), 99);
        assert!(due_drain_plan(&cands, &depth, 5).is_empty());

        // Partial room takes exactly the remainder.
        depth.insert("backend".to_string(), 3);
        assert_eq!(due_drain_plan(&cands, &depth, 5).len(), 2);

        // Ceiling 0 disables the drain entirely — the documented off switch.
        depth.insert("backend".to_string(), 0);
        assert!(due_drain_plan(&cands, &depth, 0).is_empty());
        assert!(due_drain_plan(&cands, &depth, -1).is_empty());
    }

    /// The ceiling is PER LANE. A shared counter would let one lane's deep
    /// backlog consume every slot on the board and starve the other 48.
    #[test]
    fn due_drain_ceiling_is_per_lane_not_global() {
        let cands: Vec<(String, String)> = vec![
            ("A-1".into(), "backend".into()),
            ("B-1".into(), "mvs-infra".into()),
            ("A-2".into(), "backend".into()),
            ("B-2".into(), "mvs-infra".into()),
        ];
        let mut depth = std::collections::BTreeMap::new();
        depth.insert("backend".to_string(), 1i64);
        // mvs-infra is absent from the map — an unmeasured lane is an EMPTY
        // one, not a full one. Reading a missing key as "at the ceiling" would
        // silently exclude every lane with a clean todo column, which is
        // exactly the set the drain is for.
        let got = due_drain_plan(&cands, &depth, 2);
        assert_eq!(
            got,
            vec!["A-1", "B-1", "B-2"],
            "backend gets 1 slot, mvs-infra 2"
        );
    }
    use super::*;
    use rusqlite::Connection;

    /// Every test below routes through the injected-lookup seam with a
    /// PERMISSIVE registry, shadowing the real `select_advance`.
    ///
    /// A board fixture's `peer` / `reviewer` lanes exist on no machine, so the
    /// reviewer-unreachable gate (AMUX-3751) turned "this test host has no lane
    /// called peer" into a routing failure — three routing tests, red on any
    /// host, including CI. Tests that mean to exercise the GATE pass their own
    /// lookup to `select_advance_with`; `the_gate_refuses_a_reviewer_no_nudge_
    /// can_reach` below is the one that does, so this shadow cannot hide it.
    fn select_advance(conn: &Connection, session: &str, tags: &[String], now: f64) -> Advance {
        select_advance_with(conn, session, tags, now, &|_, _| None)
    }

    /// The drain cadence must SCALE to the backlog (The owner 2026-08-13: big idle
    /// backlogs drained too slowly at a flat 2h). Pure math, no env.
    #[test]
    fn drain_cooldown_shortens_as_the_backlog_grows() {
        let base = 2.0 * 3600.0;
        let floor = 20.0 * 60.0;
        let per = 25.0;
        // Small backlog: the gentle base cadence.
        assert_eq!(drain_cooldown_scaled(5, base, floor, per), base);
        assert_eq!(drain_cooldown_scaled(25, base, floor, per), base);
        // Twice `per` halves it.
        assert_eq!(drain_cooldown_scaled(50, base, floor, per), base / 2.0);
        // A big idle backlog (backend's 207) is clamped to the floor, not
        // spamming, but far more frequent than 2h.
        assert_eq!(drain_cooldown_scaled(207, base, floor, per), floor);
        // Monotonic non-increasing: more backlog is never a SLOWER nudge.
        let mut prev = f64::INFINITY;
        for n in [1, 10, 25, 40, 60, 100, 200, 500] {
            let c = drain_cooldown_scaled(n, base, floor, per);
            assert!(
                c <= prev,
                "cadence must not slow as backlog grows: {n} -> {c} > {prev}"
            );
            assert!(c >= floor, "never below the floor");
            prev = c;
        }
    }

    /// AMUX-2903, second pass. `done` must not TRIGGER the nudge.
    ///
    /// The first fix (change-detection) was disproved by the next nudge that
    /// fired: closing one card moved done 228 -> 229, which re-armed it. A lane
    /// that works generates `done` forever, so any change signal derived from
    /// it never terminates — and reaching `verified` needs CI and a deploy the
    /// lane does not control.
    #[test]
    fn a_lane_with_only_done_cards_is_not_nudged_however_many_it_has() {
        let conn = board_db();
        let ins = |id: &str, status: &str| {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,archived,type,updated,created) \
                 VALUES (?1,?2,?3,'me','agent',0,'code',100,100)",
                rusqlite::params![id, format!("card {id}"), status],
            )
            .expect("insert");
        };

        // 229 done, 0 blocked — my lane's real shape when the loop fired.
        for i in 0..229 {
            ins(&format!("D-{i}"), "done");
        }
        let (bc, dc, _, _, _) = outstanding_work(&conn, "me");
        assert_eq!((bc, dc), (0, 229));
        // The trigger is `bc > 0`. With no blocked cards there is nothing to
        // nudge about, no matter how large `done` grows.
        assert_eq!(bc, 0, "done alone must not arm the nudge");

        // Add one blocked card and it arms — because re-assessing a blocker is
        // work this lane can actually do.
        ins("B-1", "blocked");
        let (bc2, dc2, blocked, _, _) = outstanding_work(&conn, "me");
        assert_eq!((bc2, dc2), (1, 229));
        assert_eq!(blocked.len(), 1, "the blocked card is named in the nudge");
    }

    /// AF-695. `amux board ask` neither reaches a reviewer (it pings the
    /// card's OWNER) nor works on a terminal card (it refuses `done`
    /// outright) -- measured live by mixpeek-funnel, 8 of 8 refused. The
    /// nudge must point at the verb that actually notifies the named
    /// reviewer (`amux board review`, which fires `reviewer_notify` on entry
    /// into `review`) and must not recommend `ask` for this population.
    #[test]
    fn the_reviewer_named_nudge_keeps_verification_on_the_owners_board() {
        let done = vec![(
            "D-1".to_string(),
            "a done card".to_string(),
            "peer-lane".to_string(),
        )];
        let text = continue_nudge_text(0, 1, &[], &done, &[]);
        assert!(
            text.contains("Own that verification") && text.contains("/api/board/contract"),
            "must resolve the actual gate locally instead of adding a peer wait: {text}"
        );
        assert!(
            !text.contains("ask them to verify"),
            "must not tell a lane that `ask` reaches the reviewer -- it pings the owner: {text}"
        );
    }

    /// Follow-up from mixpeek-funnel's real batch: `review`'s gate is
    /// type-scoped, and `code`'s asks for shipped work ("Implemented and
    /// self-tested", "Diff / PR is up"). Recommending `review` unconditionally
    /// would force the same false attestation a sibling nudge arm already
    /// warns about, for a done+reviewer card whose code has not shipped.
    #[test]
    fn the_reviewer_named_nudge_warns_the_review_gate_is_not_universal() {
        let done = vec![(
            "D-1".to_string(),
            "a done card".to_string(),
            "peer-lane".to_string(),
        )];
        let text = continue_nudge_text(0, 1, &[], &done, &[]);
        assert!(
            text.contains("code") && text.contains("has not shipped"),
            "must warn that a `code`-typed card whose work has not shipped cannot honestly \
             attest review's gate either: {text}"
        );
    }

    /// AMUX-3775. The walk itself, over a lookup, so every branch has a cell.
    #[test]
    fn the_depends_on_walk_finds_a_human_root_and_refuses_to_guess() {
        let table: &[(&str, &str, &[&str])] = &[
            // The reporting lane's real chain: MG-1356 -> 1355 -> 1354 -> 1369.
            ("MG-1356", "blocked", &["MG-1355"]),
            ("MG-1355", "blocked", &["MG-1354"]),
            ("MG-1354", "blocked", &["MG-1369"]),
            ("MG-1369", "needsyou", &[]),
            // A chain that roots in ordinary work is NOT human-blocked.
            ("W-1", "blocked", &["W-2"]),
            ("W-2", "todo", &[]),
            // A chain that points at nothing resolvable.
            ("D-1", "blocked", &["GONE-9"]),
            // A cycle.
            ("C-1", "blocked", &["C-2"]),
            ("C-2", "blocked", &["C-1"]),
            // A lane that retyped ITSELF to needsyou must not silence itself.
            ("S-1", "needsyou", &[]),
        ];
        let lookup = |id: &str| -> CardLink {
            table
                .iter()
                .find(|(i, _, _)| *i == id)
                .map(|(_, s, d)| (s.to_string(), d.iter().map(|x| x.to_string()).collect()))
        };
        assert_eq!(
            human_blocked_root("MG-1356", &lookup, DEPENDS_ON_MAX_DEPTH),
            Some("MG-1369".into()),
            "a three-hop chain to a needsyou card is blocked on the human"
        );
        assert_eq!(
            human_blocked_root("MG-1354", &lookup, DEPENDS_ON_MAX_DEPTH),
            Some("MG-1369".into())
        );
        // THE CONTROLS. Each of these would silence a card nobody is waiting on,
        // which is the same defect as the nudge that never stops, pointed the
        // other way.
        assert_eq!(
            human_blocked_root("W-1", &lookup, DEPENDS_ON_MAX_DEPTH),
            None,
            "root is todo"
        );
        assert_eq!(
            human_blocked_root("D-1", &lookup, DEPENDS_ON_MAX_DEPTH),
            None,
            "dangling id"
        );
        assert_eq!(
            human_blocked_root("C-1", &lookup, DEPENDS_ON_MAX_DEPTH),
            None,
            "a cycle terminates"
        );
        // NOTE, from amux-frustrations' review: this cycle assertion does NOT
        // test the seen-set. A two-node cycle keeps the frontier at one element
        // per level, so the loop runs out of depth and returns None whether or
        // not `seen` exists — they proved it by deleting the seen-set and
        // watching the suite stay green. The cell that discriminates is below.
        assert_eq!(
            human_blocked_root("S-1", &lookup, DEPENDS_ON_MAX_DEPTH),
            None,
            "the START card's own status must not count, or a card retyped to needsyou silences itself"
        );
        // The cap holds: one hop is not enough to reach MG-1369 from MG-1356.
        assert_eq!(
            human_blocked_root("MG-1356", &lookup, 1),
            None,
            "depth is bounded"
        );
    }

    /// THE SEEN-SET, which the cycle cell above cannot test (amux-frustrations,
    /// reviewing AMUX-3775). They mutation-tested my three named attacks; three
    /// failed the suite as intended and DELETING THE SEEN-SET ENTIRELY left it
    /// green. A two-node cycle terminates by the depth bound, giving the same
    /// answer by the wrong mechanism.
    ///
    /// What `seen` actually buys is protection against RE-EXPANSION IN A
    /// DIAMOND, which no cycle can exercise. This builds a lattice where every
    /// level's nodes both point at both of the next level's, so the frontier
    /// doubles per level without dedup: 2^12 expansions at the default depth.
    /// The assertion is on the CALL COUNT, because the return value is `None`
    /// either way — the defect is cost, not correctness, and only a counter can
    /// see it.
    #[test]
    fn the_seen_set_stops_a_diamond_from_re_expanding() {
        const LEVELS: usize = 12;
        let calls = std::cell::Cell::new(0usize);
        let lookup = |id: &str| -> CardLink {
            calls.set(calls.get() + 1);
            // "L<level>-<branch>" -> both nodes of the next level.
            let (lvl, _) = id
                .split_once('-')
                .and_then(|(l, b)| Some((l.strip_prefix('L')?.parse::<usize>().ok()?, b)))?;
            if lvl >= LEVELS {
                return Some(("blocked".to_string(), vec![]));
            }
            Some((
                "blocked".to_string(),
                vec![format!("L{}-a", lvl + 1), format!("L{}-b", lvl + 1)],
            ))
        };
        assert_eq!(
            human_blocked_root("L0-a", &lookup, DEPENDS_ON_MAX_DEPTH),
            None
        );
        // With dedup the walk visits at most 2 nodes per level plus the start.
        // Without it the frontier doubles: 2^12 = 4096 expansions before the
        // depth bound stops it. The bound is deliberately far below that and far
        // above the deduped count, so it cannot pass by luck either way.
        assert!(
            calls.get() < 64,
            "the walk expanded {} times on a {LEVELS}-level diamond — the seen-set is not \
             deduping, and a wide dependency graph will melt the nudge",
            calls.get()
        );
    }

    /// AMUX-3775, through `outstanding_work` — the shipped path, on the shape
    /// mixpeek-general reported: several blocked cards chaining to one card
    /// waiting on the owner, plus one genuinely actionable.
    #[test]
    fn blocked_on_a_human_root_is_excluded_from_the_count_and_still_named() {
        let conn = board_db();
        let ins = |id: &str, status: &str, dep: Option<&str>| {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,archived,type,updated,depends_on,created) \
                 VALUES (?1,?2,?3,'me','agent',0,'code',100,?4,100)",
                rusqlite::params![
                    id,
                    format!("card {id}"),
                    status,
                    dep.map(|d| format!("[\"{d}\"]"))
                ],
            )
            .expect("insert");
        };
        ins("MG-1369", "needsyou", None);
        ins("MG-1354", "blocked", Some("MG-1369"));
        ins("MG-1355", "blocked", Some("MG-1354"));
        ins("MG-1356", "blocked", Some("MG-1355"));
        // No depends_on: its trigger is a fleet state, so the lane CAN re-assess it.
        ins("MG-1426", "blocked", None);

        let (bc, _dc, blocked, _done, human_blocked) = outstanding_work(&conn, "me");
        assert_eq!(
            bc, 1,
            "only the actionable one arms the nudge, not all four"
        );
        assert_eq!(blocked.len(), 1);
        assert_eq!(blocked[0].0, "MG-1426");
        assert_eq!(
            human_blocked.len(),
            3,
            "the three chaining to MG-1369 are set aside"
        );
        assert!(human_blocked.iter().all(|(_, _, root)| root == "MG-1369"));

        // NAMED, NOT DROPPED (ethos rule 1). A version that just filtered them
        // out would pass every assertion above and leave the lane with a count
        // that silently disagrees with its own board.
        let text = continue_nudge_text(bc, 0, &blocked, &[], &human_blocked);
        assert!(
            text.contains("MG-1426"),
            "the actionable one is still asked about: {text}"
        );
        assert!(
            text.contains("MG-1369"),
            "and the human root is named: {text}"
        );
        assert!(
            text.contains("MG-1356"),
            "and the excluded cards are listed: {text}"
        );
        assert!(
            text.contains("Nothing for you to do"),
            "the excluded ones carry no ask: {text}"
        );
        // The specific wrong fix, named in the message so nobody reaches for it.
        assert!(text.contains("do not retype them to `needsyou`"), "{text}");

        // AND WITH NOTHING ACTIONABLE, bc IS ZERO — which is what makes the
        // nudge stop, since the caller's trigger is `bc > 0`.
        conn.execute("UPDATE issues SET status='todo' WHERE id='MG-1426'", [])
            .expect("update");
        let (bc2, _, _, _, hb2) = outstanding_work(&conn, "me");
        assert_eq!(
            bc2, 0,
            "a lane whose every blocker is human-rooted is not nudged"
        );
        assert_eq!(
            hb2.len(),
            3,
            "and they are still visible to the caller, not lost"
        );
    }

    /// AMUX-2903. The continue-nudge's cooldown is a RATE limit, not an exit,
    /// and `done` never shrinks — so without change-detection it fires every 30
    /// minutes for the life of a lane. Measured before the first nudge went out:
    /// 15 lanes eligible, 277 done cards, ~720/day.
    #[test]
    fn the_continue_nudge_does_not_repeat_an_unchanged_outstanding_set() {
        let conn = Connection::open_in_memory().expect("memdb");
        conn.execute_batch(
            "CREATE TABLE session_events (id INTEGER PRIMARY KEY AUTOINCREMENT, ts REAL NOT NULL,
                session TEXT NOT NULL DEFAULT '', type TEXT NOT NULL, data TEXT,
                idem TEXT, source TEXT NOT NULL DEFAULT '');",
        )
        .expect("schema");
        let fire = |ts: f64, session: &str, data: &str| {
            conn.execute(
                "INSERT INTO session_events (ts, session, type, data) VALUES (?1,?2,'continue.nudge',?3)",
                rusqlite::params![ts, session, data],
            )
            .expect("insert");
        };

        // Never nudged -> nothing to compare, so the first nudge must go out.
        assert_eq!(last_continue_nudge_counts(&conn, "me"), None);

        fire(100.0, "me", r#"{"blocked":3,"done":56}"#);
        assert_eq!(last_continue_nudge_counts(&conn, "me"), Some((3, 56)));

        // The NEWEST event wins — an older one must not resurrect a stale set.
        fire(200.0, "me", r#"{"blocked":2,"done":57}"#);
        assert_eq!(last_continue_nudge_counts(&conn, "me"), Some((2, 57)));

        // Scoped per lane: another lane's nudge must not silence this one.
        fire(300.0, "other", r#"{"blocked":9,"done":9}"#);
        assert_eq!(last_continue_nudge_counts(&conn, "me"), Some((2, 57)));

        // CONTROLS — every one of these must RE-ARM, not suppress. A nudge that
        // goes quiet on unreadable state is the same defect one layer down.
        let conn2 = Connection::open_in_memory().expect("memdb");
        conn2
            .execute_batch(
                "CREATE TABLE session_events (id INTEGER PRIMARY KEY AUTOINCREMENT, ts REAL NOT NULL,
                    session TEXT NOT NULL DEFAULT '', type TEXT NOT NULL, data TEXT,
                    idem TEXT, source TEXT NOT NULL DEFAULT '');",
            )
            .expect("schema");
        for bad in [Some("not json"), Some("{}"), Some(r#"{"blocked":1}"#), None] {
            conn2
                .execute("DELETE FROM session_events", [])
                .expect("clear");
            conn2
                .execute(
                    "INSERT INTO session_events (ts, session, type, data) VALUES (1,'me','continue.nudge',?1)",
                    rusqlite::params![bad],
                )
                .expect("insert");
            assert_eq!(
                last_continue_nudge_counts(&conn2, "me"),
                None,
                "unreadable nudge state must re-arm, not suppress (data={bad:?})"
            );
        }
    }

    /// AMUX-3563, built from the 7-day specimen rather than a convenient one.
    ///
    /// AMUX-2825's non-negotiable constraint, which fe44d61 did not implement:
    /// the sweep MUST exclude types where `verified` is meaningless. 299 of
    /// 1162 live agent-owned done cards (25%, 36 lanes) are such types.
    #[test]
    fn the_sweep_never_lists_a_card_that_cannot_be_verified() {
        let conn = board_db();
        let ins = |id: &str, typ: &str| {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,archived,type,updated,created) \
                 VALUES (?1,?2,'done','me','agent',0,?3,100,100)",
                rusqlite::params![id, format!("card {id}"), typ],
            )
            .expect("insert");
        };
        // Every enum variant, split by the predicate itself — so this test
        // cannot disagree with verified_is_meaningful even if it changes.
        for t in amux_core::board::ItemType::ALL {
            ins(&format!("T-{}", t.as_str()), t.as_str());
        }
        ins("T-bug", "bug"); // outside the enum — must stay verifiable

        let got = done_verify_candidates(&conn, "me");
        let ids: std::collections::HashSet<&str> = got.iter().map(|(i, _, _)| i.as_str()).collect();

        for t in amux_core::board::ItemType::ALL {
            let id = format!("T-{}", t.as_str());
            let want = amux_core::board::verified_is_meaningful(t);
            assert_eq!(
                ids.contains(id.as_str()),
                want,
                "{} verified_is_meaningful={want} but selection said otherwise",
                t.as_str()
            );
        }
        assert!(
            ids.contains("T-bug"),
            "an unknown type must stay verifiable, not be silently dropped"
        );
        assert_eq!(
            done_card_count(&conn, "me") as usize,
            ids.len(),
            "the count and the selector must share the type filter too"
        );
    }

    /// The verify-nudge shipped with no test of its own (fe44d61). These pin
    /// the two properties that decide whether it nags correctly or wrongly.
    #[test]
    fn verify_candidates_never_include_a_humans_card_or_an_archived_one() {
        let conn = board_db();
        let ins = |id: &str,
                   session: &str,
                   status: &str,
                   owner: &str,
                   arch: i64,
                   del: Option<i64>| {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,archived,deleted,type,updated,created)                  VALUES (?1,?2,?3,?4,?5,?6,?7,'code',100,100)",
                rusqlite::params![id, format!("card {id}"), status, session, owner, arch, del],
            )
            .expect("insert");
        };
        ins("A-1", "me", "done", "agent", 0, None); // the only one that qualifies
        ins("A-2", "me", "done", "human", 0, None); // ethos rule 8: never sweep a human's work
        ins("A-3", "me", "done", "agent", 1, None); // archived
        ins("A-4", "me", "done", "agent", 0, Some(1)); // deleted
        ins("A-5", "me", "todo", "agent", 0, None); // not done
        ins("A-6", "other", "done", "agent", 0, None); // another lane

        let got = done_verify_candidates(&conn, "me");
        let ids: Vec<&str> = got.iter().map(|(i, _, _)| i.as_str()).collect();
        assert_eq!(
            ids,
            vec!["A-1"],
            "only this lane's own live agent-owned done card"
        );
        assert_eq!(
            done_card_count(&conn, "me"),
            1,
            "the count must share the selector's predicate"
        );
    }

    /// The nudge's closing line NAMES `needs:you` as the way out. Until AEAB-9
    /// neither query looked at `issue_tags`, so taking the sanctioned escape did
    /// not exit the loop — AEAB-5 carried the tag for two days and was nudged
    /// anyway. A constraint whose documented escape is unwalkable is theatre
    /// (ethos rule 6), so this pins the escape, not just the exclusion.
    ///
    /// The `N-1` control is load-bearing. A predicate that matched EVERYTHING
    /// would also produce an empty candidate list and pass a
    /// "the tagged card is absent" assertion on its own — the unbounded-filter
    /// failure this repo has shipped twice. The sub-tag case is the second
    /// control: `select_pickup` uses LIKE, and an exact-match here would let
    /// `needs:you:decision` through while agreeing with it on the plain tag.
    #[test]
    fn a_card_tagged_needs_you_is_not_nudged_at_its_agent() {
        let conn = board_db();
        let ins = |id: &str| {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,archived,type,updated,created) \
                 VALUES (?1,?2,'done','me','agent',0,'code',100,100)",
                rusqlite::params![id, format!("card {id}")],
            )
            .expect("insert");
        };
        let tag = |id: &str, t: &str| {
            conn.execute(
                "INSERT INTO issue_tags (issue_id,tag,added_at) VALUES (?1,?2,1.0)",
                rusqlite::params![id, t],
            )
            .expect("tag");
        };
        ins("N-1"); // CONTROL: untagged — must still be nudged, or the filter matches all
        ins("N-2");
        tag("N-2", "needs:you");
        ins("N-3");
        tag("N-3", "NEEDS:YOU"); // case is not the discriminator
        ins("N-4");
        tag("N-4", "needs:you:decision"); // sub-tagged ask — same LIKE form as select_pickup
        ins("N-5");
        tag("N-5", "mobile"); // an unrelated tag must not exempt anything

        let got = done_verify_candidates(&conn, "me");
        let mut ids: Vec<&str> = got.iter().map(|(i, _, _)| i.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            vec!["N-1", "N-5"],
            "only cards NOT parked on a human; N-1/N-5 present proves the filter is not matching everything"
        );
        assert_eq!(
            done_card_count(&conn, "me"),
            2,
            "the count must share the selector's needs:you predicate too"
        );
    }

    /// The "... and N more" line is arithmetic over TWO queries. If they ever
    /// disagree the prompt states a number the list cannot account for — the
    /// view-vs-mechanism drift this repo keeps finding. This pins them together
    /// past the LIMIT 8 boundary, where the two genuinely differ by design.
    #[test]
    fn the_and_n_more_line_agrees_with_the_selector_past_the_cap() {
        let conn = board_db();
        for i in 0..11 {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,archived,type,updated,created)                  VALUES (?1,?2,'done','me','agent',0,'code',?3,?3)",
                rusqlite::params![format!("A-{i}"), format!("card {i}"), i],
            )
            .expect("insert");
        }
        let cards = done_verify_candidates(&conn, "me");
        let total = done_card_count(&conn, "me");
        assert_eq!(cards.len(), 8, "capped at 8 for prompt brevity");
        assert_eq!(total, 11, "but the count sees all of them");

        let text = verify_nudge_text(&cards, total);
        assert!(text.contains("... and 3 more"), "11 - 8 = 3; got: {text}");
        assert!(
            text.contains("11 runtime-changing"),
            "the headline must state the true total"
        );
        // Every listed card must actually appear, or the list and the count
        // describe different sets.
        for (id, _, _) in &cards {
            assert!(
                text.contains(id.as_str()),
                "{id} listed in the selector but absent from the prompt"
            );
        }
    }

    /// AMUX-3477: the nudge must point at the RESOLVED gate, never restate
    /// criteria — the previous version hardcoded four the board does not use,
    /// and following it literally moved cards on the wrong basis (the AF-112
    /// family: instruction and enforcement disagreeing about what the gate is).
    #[test]
    fn the_verify_nudge_points_at_the_resolved_gate_and_restates_nothing() {
        let cards: Vec<(String, String, String)> = vec![("A-1".into(), "t".into(), "code".into())];
        let text = verify_nudge_text(&cards, 1);
        assert!(
            text.contains("/api/board/contract?card="),
            "must name the contract read: {text}"
        );
        assert!(
            !text.contains("CI/CD passed") && !text.contains("deployed to production"),
            "hardcoded criteria are the defect, not the fix: {text}"
        );
    }

    /// A lane with exactly the cap must not be told there are "0 more".
    #[test]
    fn no_and_n_more_line_when_nothing_was_dropped() {
        let cards: Vec<(String, String, String)> = (0..3)
            .map(|i| (format!("A-{i}"), "t".into(), "code".into()))
            .collect();
        let text = verify_nudge_text(&cards, 3);
        assert!(!text.contains("more"), "nothing was dropped; got: {text}");
    }

    /// The live board schema, trimmed to the columns these predicates read.
    fn board_db() -> Connection {
        crate::db::migrate::test_memdb()
    }

    /// MSG-101729: an idle lane's parked backlog got one blocker review an
    /// hour (mxp-gs12: 12 in 12 h against 79 parked cards). Idle, the next
    /// card comes on the next pass; a lane with a card in doing is still held.
    #[tokio::test]
    async fn an_idle_lane_gets_its_next_blocker_review_without_waiting_an_hour() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        opt_in_backlog_dispatch(home.path(), "idle-gs");
        let (_dir, state, store) = drive_state();
        drive_card(&store, "PK-1", "backlog", "agent", "code");
        drive_card(&store, "PK-2", "backlog", "agent", "code");
        store.write(|conn| {
            conn.execute("UPDATE issues SET session='idle-gs', blocked_on='input artifact missing', \
                source_ref='owner deployment hold', last_verified_at=?1 WHERE id IN ('PK-1','PK-2')", [now_f64() as i64])?;
            // Two DIFFERENT blockers: cards sharing one get one prompt (AF-1098),
            // and this test is about the lane interval, not that grouping.
            conn.execute("UPDATE issues SET blocked_on='second input artifact missing' WHERE id='PK-2'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        let fleet = BoundaryFleet::default();
        let first = drive_lane(&state, &fleet, "idle-gs").await;
        assert_eq!(first.outcome, "blocker-recovery", "{first:?}");
        let second = drive_lane(&state, &fleet, "idle-gs").await;
        assert_eq!(second.outcome, "blocker-recovery", "an idle lane waited on the hourly lane interval: {second:?}");
        assert_ne!(first.card, second.card, "the next review is a different card");
        let conn = store.read().unwrap();
        assert!(lane_is_idle(&conn, "idle-gs").unwrap());
        drop(conn);
        drive_card(&store, "WORK", "doing", "agent", "code");
        store.write(|conn| {
            conn.execute("UPDATE issues SET session='idle-gs' WHERE id='WORK'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        let conn = store.read().unwrap();
        assert!(!lane_is_idle(&conn, "idle-gs").unwrap(), "a card in doing means the lane is not idle");
        assert!(blocker_recovery_lane_hold(&conn, "idle-gs", 3600.0, now_f64()).unwrap().is_some(), "the hold still applies to a working lane");
    }

    struct BoundaryFleet {
        delivered: std::sync::Mutex<Vec<(String, String)>>,
        resume_ids: std::sync::Mutex<HashSet<String>>,
        resume_disposition: std::sync::Mutex<Option<ResumeDelivery>>,
        running: std::sync::atomic::AtomicBool,
        boundary: std::sync::atomic::AtomicBool,
        active_child: std::sync::atomic::AtomicBool,
        turn_ended: std::sync::atomic::AtomicBool,
        done_cap: std::sync::atomic::AtomicUsize,
        enabled: std::sync::atomic::AtomicBool,
        isolated: std::sync::atomic::AtomicBool,
        extra_lanes: std::sync::Mutex<Vec<String>>,
        starts: std::sync::atomic::AtomicUsize,
        start_error: std::sync::Mutex<Option<String>>,
        delivery_error: std::sync::Mutex<Option<String>>,
        suppress_about: std::sync::atomic::AtomicBool,
        adherence: std::sync::atomic::AtomicBool,
        steers: std::sync::atomic::AtomicBool,
    }
    impl Default for BoundaryFleet {
        fn default() -> Self {
            Self {
                delivered: std::sync::Mutex::new(vec![]),
                resume_ids: std::sync::Mutex::new(HashSet::new()),
                resume_disposition: std::sync::Mutex::new(None),
                running: std::sync::atomic::AtomicBool::new(true),
                boundary: std::sync::atomic::AtomicBool::new(true),
                active_child: std::sync::atomic::AtomicBool::new(false),
                turn_ended: std::sync::atomic::AtomicBool::new(false),
                done_cap: std::sync::atomic::AtomicUsize::new(0),
                enabled: std::sync::atomic::AtomicBool::new(true),
                isolated: std::sync::atomic::AtomicBool::new(false),
                extra_lanes: std::sync::Mutex::new(Vec::new()),
                starts: std::sync::atomic::AtomicUsize::new(0),
                start_error: std::sync::Mutex::new(None),
                delivery_error: std::sync::Mutex::new(None),
                suppress_about: std::sync::atomic::AtomicBool::new(false),
                adherence: std::sync::atomic::AtomicBool::new(true),
                steers: std::sync::atomic::AtomicBool::new(true),
            }
        }
    }
    impl Fleet for BoundaryFleet {
        fn lanes(&self) -> Vec<String> {
            let mut v = vec!["lane".to_string()];
            v.extend(self.extra_lanes.lock().unwrap().iter().cloned());
            v
        }
        fn auto_pickup_enabled(&self, _: &str) -> bool {
            self.enabled.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn board_adherence(&self, _: &str) -> bool {
            self.adherence.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn board_steers(&self, _: &str) -> bool {
            self.steers.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn tags(&self, _: &str) -> Vec<String> {
            vec![]
        }
        fn is_isolated(&self, lane: &str) -> bool {
            // Extra lanes are the handoff targets a test adds: never isolated.
            self.isolated.load(std::sync::atomic::Ordering::SeqCst)
                && !self.extra_lanes.lock().unwrap().iter().any(|l| l == lane)
        }
        async fn is_running(&self, _: &str) -> bool {
            self.running.load(std::sync::atomic::Ordering::SeqCst)
        }
        async fn at_boundary(&self, _: &str) -> bool {
            self.boundary.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn active_child_work(&self, _: &str) -> bool {
            self.active_child.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn turn_ended(&self, _: &str) -> bool {
            self.turn_ended.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn done_wip_cap(&self, _: &str) -> usize {
            self.done_cap.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn auto_continue_enabled(&self, _: &str) -> bool {
            true
        }
        async fn start_for_dispatch(&self, _: &str) -> Result<(), String> {
            self.starts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(error) = self.start_error.lock().unwrap().clone() {
                return Err(error);
            }
            self.running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        async fn deliver(&self, lane: &str, text: &str) {
            self.delivered
                .lock()
                .unwrap()
                .push((lane.into(), text.into()));
        }
        async fn deliver_work(&self, lane: &str, text: &str) -> Result<(), String> {
            if let Some(error) = self.delivery_error.lock().unwrap().clone() {
                return Err(error);
            }
            self.deliver(lane, text).await;
            Ok(())
        }
        async fn deliver_about(
            &self,
            lane: &str,
            text: &str,
            _: &str,
            _: i64,
        ) -> Result<bool, String> {
            if self
                .suppress_about
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Ok(false);
            }
            self.deliver_work(lane, text).await.map(|_| true)
        }
        async fn deliver_blocker_recovery(
            &self,
            lane: &str,
            text: &str,
            _card: &str,
            _rev: i64,
            identity: &str,
        ) -> Result<bool, String> {
            self.deliver_resume(lane, text, identity)
                .await
                .map(|d| d == ResumeDelivery::Queued)
        }
        async fn deliver_resume(
            &self,
            lane: &str,
            text: &str,
            delivery_id: &str,
        ) -> Result<ResumeDelivery, String> {
            if let Some(error) = self.delivery_error.lock().unwrap().clone() {
                return Err(error);
            }
            if let Some(disposition) = self.resume_disposition.lock().unwrap().take() {
                self.resume_ids
                    .lock()
                    .unwrap()
                    .insert(delivery_id.to_string());
                return Ok(disposition);
            }
            if !self
                .resume_ids
                .lock()
                .unwrap()
                .insert(delivery_id.to_string())
            {
                return Ok(ResumeDelivery::AlreadyDelivered);
            }
            self.deliver(lane, text).await;
            Ok(ResumeDelivery::Queued)
        }
    }

    /// Put `id` in doing, leased to `lane`, with its lease already expired.
    fn expired_lease_card(store: &std::sync::Arc<crate::db::Store>, id: &str) {
        drive_card(store, id, "doing", "agent", "code");
        let id = id.to_string();
        let now = now_f64() as i64;
        store.write(move |conn| {
            conn.execute(
                "UPDATE issues SET lease_owner='lane', lease_acquired_at=?2, lease_heartbeat_at=?2, \
                 lease_expires_at=?3, lease_generation=1 WHERE id=?1",
                rusqlite::params![id, now - 4000, now - 10],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
    }

    #[test]
    fn a_blocked_card_is_released_only_when_its_dependencies_are_all_that_held_it() {
        let conn = crate::db::migrate::test_memdb();
        let ins = |id: &str,
                   status: &str,
                   deps: &str,
                   blocked_on: Option<&str>,
                   source_ref: Option<&str>| {
            conn.execute(
                "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type,depends_on,blocked_on,source_ref) \
                 VALUES (?1,?1,'',?2,'lane',1,1,'agent','chore',?3,?4,?5)",
                rusqlite::params![id, status, deps, blocked_on, source_ref],
            ).unwrap();
        };
        ins("DONE-DEP", "verified", "[]", None, None);
        ins("OPEN-DEP", "doing", "[]", None, None);
        ins("FREE", "blocked", "[\"DONE-DEP\"]", None, None);
        ins(
            "WATCHED",
            "blocked",
            "[\"DONE-DEP\"]",
            Some("vendor ships the fix"),
            None,
        );
        ins(
            "TRIGGERED",
            "blocked",
            "[\"DONE-DEP\"]",
            None,
            Some("staging deploy is green"),
        );
        // A trigger holds only while the owner has verified it recently (MB-53).
        conn.execute(
            "UPDATE issues SET last_verified_at=?1 WHERE id='TRIGGERED'",
            [now_f64() as i64],
        )
        .unwrap();
        ins(
            "STALE-TRIGGER",
            "blocked",
            "[\"DONE-DEP\"]",
            None,
            Some("staging deploy is green"),
        );
        conn.execute(
            "UPDATE issues SET last_verified_at=?1 WHERE id='STALE-TRIGGER'",
            [now_f64() as i64 - 30 * 24 * 3600],
        )
        .unwrap();
        ins("STILL", "blocked", "[\"OPEN-DEP\"]", None, None);
        ins("PROSE", "blocked", "[]", None, None);
        let got: Vec<String> = blocked_dep_unblocks(&conn)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(got, vec!["FREE".to_string(), "STALE-TRIGGER".to_string()],
            "a card whose dependencies were the whole block is released, and a trigger nobody has verified in 30 days no longer counts as a block (MB-53)");
    }

    #[tokio::test]
    async fn idle_parked_backlog_gets_one_specific_recovery_without_clearing_holds() {
        // Recovery identity includes the scoped approval policy. Keep that
        // scope fixed while parallel tests install and remove fixture homes.
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        opt_in_backlog_dispatch(home.path(), "lane");
        without_lane_recovery_cap(home.path(), "lane");
        let (_dir, state, store) = drive_state();
        drive_card(&store, "PARKED", "backlog", "agent", "code");
        drive_card(&store, "EXTERNAL", "todo", "agent", "code");
        store.write(|conn| {
            conn.execute("UPDATE issues SET session='paused-peer' WHERE id='EXTERNAL'", [])?;
            conn.execute("UPDATE issues SET source_ref='owner deployment hold', blocked_on='missing library output', \
                last_verified_at=?1, depends_on='[\"EXTERNAL\"]' WHERE id='PARKED'", [now_f64() as i64])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        let fleet = BoundaryFleet::default();
        let first = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(first.outcome, "blocker-recovery", "{first:?}");
        assert_eq!(first.card.as_deref(), Some("PARKED"));
        assert_eq!(drive_status(&store, "PARKED"), "backlog");
        assert_eq!(drive_status(&store, "EXTERNAL"), "todo");
        assert_eq!(fleet.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        let text = fleet.delivered.lock().unwrap()[0].1.clone();
        assert!(text.contains("owner deployment hold") && text.contains("EXTERNAL"));
        assert!(text.contains("implement a missing component yourself"));
        // Incidental edits and advancing an unrelated task do not buy another turn.
        store.write(|conn| {
            conn.execute("UPDATE issues SET rev=rev+1, log='checked again', last_verified_at=?1 WHERE id='PARKED'", [now_f64() as i64])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.reason,
            "blocker-recovery-unchanged"
        );
        assert_eq!(fleet.delivered.lock().unwrap().len(), 1);
        // Actual output becoming available re-arms recovery; the explicit hold stays.
        store.write(|conn| {
            conn.execute("UPDATE issues SET status='verified', evidence='library test passed' WHERE id='EXTERNAL'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.outcome,
            "blocker-recovery"
        );
        assert_eq!(drive_status(&store, "PARKED"), "backlog");
        assert_eq!(drive_events(&store, "task.blocker_recovery"), 2);
    }

    /// A lane with many parked cards gets one blocker review per lane interval,
    /// not one per card (2026-10-06: gs12-model got 471 in 24 h). Interval 0
    /// disables recovery for the scope; another lane is unaffected.
    #[tokio::test]
    async fn blocker_recovery_is_capped_per_lane_not_walked_card_by_card() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        for lane in ["lane", "other", "off"] {
            opt_in_backlog_dispatch(home.path(), lane);
        }
        std::fs::OpenOptions::new().append(true).open(home.path().join("sessions/off.env")).map(|mut f| {
            use std::io::Write as _;
            writeln!(f, "{BLOCKER_RECOVERY_LANE_INTERVAL_KEY}=0").unwrap();
        }).unwrap();
        let (_dir, state, store) = drive_state();
        for (id, lane) in [("P1", "lane"), ("P2", "lane"), ("P3", "lane"), ("Q1", "other"), ("R1", "off")] {
            drive_card(&store, id, "backlog", "agent", "code");
            let (id, lane) = (id.to_string(), lane.to_string());
            store.write(move |conn| {
                conn.execute("UPDATE issues SET session=?2, blocked_on='peer availability' WHERE id=?1", rusqlite::params![id, lane])?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            }).unwrap();
        }
        let fleet = BoundaryFleet::default();
        let clear = |store: &crate::db::SharedStore| store.write(|conn| {
            conn.execute("DELETE FROM steering_queue", [])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        assert_eq!(drive_lane(&state, &fleet, "lane").await.outcome, "blocker-recovery");
        // The interval holds a WORKING lane; an idle one is not held (ee1fd734d,
        // an_idle_lane_gets_its_next_blocker_review_without_waiting_an_hour).
        // Recent card activity makes it working without a doing card, which
        // would stop drive_lane at the WIP cap before blocker recovery.
        store.write(|conn| {
            conn.execute("INSERT INTO _amux_state_events (rev, entity_type, entity_id, mutation, at) \
                VALUES (1, 'task', 'P1', '\"Updated\"', ?1)", [chrono::Utc::now().to_rfc3339()])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        *LANE_ACTIVITY.lock().unwrap() = None;
        assert!(!lane_is_idle(&store.read().unwrap(), "lane").unwrap(), "the lane reads as working");
        for _ in 0..3 {
            clear(&store);
            let r = drive_lane(&state, &fleet, "lane").await;
            assert_ne!(r.outcome, "blocker-recovery", "the next parked card waits for the lane interval: {r:?}");
        }
        clear(&store);
        assert_eq!(drive_lane(&state, &fleet, "other").await.outcome, "blocker-recovery", "another lane has its own interval");
        clear(&store);
        assert_ne!(drive_lane(&state, &fleet, "off").await.outcome, "blocker-recovery", "interval 0 disables recovery");
        let per_lane: i64 = store.read().unwrap().query_row(
            "SELECT COUNT(*) FROM session_events WHERE type='task.blocker_recovery' AND session='lane'", [], |r| r.get(0)).unwrap();
        assert_eq!(per_lane, 1, "three parked cards, one review inside the interval");
    }

    #[tokio::test]
    async fn pending_blocker_review_suppresses_more_reviews_and_generic_nudges() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        opt_in_backlog_dispatch(home.path(), "lane");
        let (_dir, state, store) = drive_state();
        for id in ["PARKED-A", "PARKED-B"] {
            drive_card(&store, id, "backlog", "agent", "code");
        }
        store.write(|conn| {
            conn.execute("UPDATE issues SET blocked_on='peer availability' WHERE id LIKE 'PARKED-%'",[])?;
            conn.execute("INSERT INTO steering_queue(id,session,text,queued_at,guard) VALUES ('board-blocker:first:1','lane','Review A',1,'board-drive')",[])?;
            Ok(crate::db::WriteOutcome {applied:true,events:vec![]})
        }).unwrap();
        let fleet = BoundaryFleet::default();
        for _ in 0..3 {
            assert_eq!(
                drive_lane(&state, &fleet, "lane").await.reason,
                "blocker-recovery-pending"
            );
        }
        assert!(fleet.delivered.lock().unwrap().is_empty());
        assert_eq!(drive_events(&store, "task.blocker_recovery"), 0);
        store
            .write(|conn| {
                conn.execute("DELETE FROM steering_queue", [])?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.outcome,
            "blocker-recovery"
        );
    }

    /// Over its done-WIP cap a lane is handed its oldest done card instead of
    /// a new todo; under it (or with the cap off) it gets the todo.
    #[tokio::test]
    async fn a_lane_over_its_done_cap_is_handed_its_oldest_done_card() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "NEW", "todo", "agent", "code");
        drive_card(&store, "OLD1", "done", "agent", "code");
        drive_card(&store, "OLD2", "done", "agent", "code");
        let capped = BoundaryFleet::default();
        capped.done_cap.store(2, std::sync::atomic::Ordering::SeqCst);
        let trace = drive_lane(&state, &capped, "lane").await;
        assert_eq!(trace.reason, "done-wip-cap", "{trace:?}");
        let sent = capped.delivered.lock().unwrap().clone();
        assert!(sent.iter().any(|(_, t)| t.contains("done-WIP cap") && t.contains("OLD")), "{sent:?}");
        assert!(!sent.iter().any(|(_, t)| t.contains("NEW")), "new work was handed out: {sent:?}");
        // The lane closes the review gap; the reviewer verifies (gs12 refuses
        // a lane's own verified move), so the handoff must not send it there.
        assert!(sent.iter().any(|(_, t)| t.contains("close the review gap") && t.contains("do not move it to verified yourself")), "{sent:?}");
        // A card the lane was already handed while in done is not re-asked
        // (gs12-compute, GC-107): the next unhanded one is, and once every done
        // card has been handed the cap holds without sending anything.
        let first = trace_card(&drive_lane(&state, &capped, "lane").await);
        let handed = |id: String| {
            store.write(move |c| {
                nudge_budget_record(c, "lane", &id, "idle-with-card", "done", now_f64())?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            }).unwrap();
        };
        handed(first.clone());
        let second = trace_card(&drive_lane(&state, &capped, "lane").await);
        assert_ne!(first, second, "an answered card is skipped for the next one");
        handed(second);
        let quiet = BoundaryFleet::default();
        quiet.done_cap.store(2, std::sync::atomic::Ordering::SeqCst);
        let trace = drive_lane(&state, &quiet, "lane").await;
        assert_eq!(trace.reason, "done-wip-cap", "the cap still holds new work: {trace:?}");
        assert!(quiet.delivered.lock().unwrap().is_empty(), "nothing re-asked once every done card was handed");
        let open = BoundaryFleet::default();
        open.done_cap.store(3, std::sync::atomic::Ordering::SeqCst);
        let trace = drive_lane(&state, &open, "lane").await;
        assert_ne!(trace.reason, "done-wip-cap", "{trace:?}");
    }

    fn trace_card(t: &LaneTrace) -> String {
        t.card.clone().unwrap_or_default()
    }

    /// A lane whose turn ended with background work still running gets its
    /// To Do card; one genuinely mid-turn does not (2026-10-04, gs12-planes
    /// and GP-213).
    #[tokio::test]
    async fn a_turn_ended_with_background_work_still_gets_its_todo() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "BG", "todo", "agent", "code");
        let busy = BoundaryFleet::default();
        busy.boundary.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(drive_lane(&state, &busy, "lane").await.reason, "mid-turn");
        assert!(busy.delivered.lock().unwrap().is_empty());
        let ended = BoundaryFleet::default();
        ended.boundary.store(false, std::sync::atomic::Ordering::SeqCst);
        ended.turn_ended.store(true, std::sync::atomic::Ordering::SeqCst);
        let trace = drive_lane(&state, &ended, "lane").await;
        assert_ne!(trace.reason, "mid-turn", "{trace:?}");
        assert!(
            ended.delivered.lock().unwrap().iter().any(|(_, t)| t.contains("BG")),
            "the To Do card was not delivered: {trace:?}"
        );
    }

    /// gs12-mvs, 2026-10-07: a backlog trigger that names an unfinished card
    /// keeps the card out of the drain however old the trigger is; once that
    /// card is done it drains as usual.
    #[test]
    fn a_trigger_naming_an_open_card_holds_the_card_past_the_stale_window() {
        let (_dir, _state, store) = drive_state();
        drive_card(&store, "GM-37", "backlog", "agent", "code");
        drive_card(&store, "GE1-24", "doing", "agent", "code");
        let stale = now_f64() as i64 - SOURCE_REF_STALE_S - 3600;
        store.write(move |c| {
            c.execute("UPDATE issues SET source_ref='GE1-24 lands on main, then rerun proof 43', last_verified_at=?1 WHERE id='GM-37'", [stale])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let ids = |s: &std::sync::Arc<crate::db::Store>| drainable_backlog_ids(&s.read().unwrap(), "lane", now_f64());
        assert!(!ids(&store).contains(&"GM-37".to_string()), "GE1-24 is open: GM-37 stays parked");
        store.write(|c| {
            c.execute("UPDATE issues SET status='done' WHERE id='GE1-24'", [])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        assert!(ids(&store).contains(&"GM-37".to_string()), "GE1-24 done: the stale trigger drains as before");
        let conn = store.read().unwrap();
        assert_eq!(trigger_waits_on_open_card(&conn, "X-1", Some("waiting on X-1 itself and NOPE-9")).unwrap(), None,
            "its own id and unknown ids do not hold it");
    }

    /// MSG-101729, 2026-10-30: a board audit rewrote source_ref on 71 of
    /// mxp-gs12's cards, which stamped last_verified_at, so every trigger read
    /// as fresh and parked its card for 24 h, including ones whose named card
    /// had finished. A trigger that names cards is judged by those cards
    /// however fresh it is; only prose keeps the 24 h rule.
    #[test]
    fn a_fresh_trigger_on_a_finished_card_releases_it_and_fresh_prose_still_parks() {
        let (_dir, _state, store) = drive_state();
        drive_card(&store, "GM-40", "backlog", "agent", "code");
        drive_card(&store, "GM-41", "backlog", "agent", "code");
        drive_card(&store, "GE1-30", "doing", "agent", "code");
        let fresh = now_f64() as i64 - 60;
        store.write(move |c| {
            c.execute("UPDATE issues SET source_ref='after GE1-30 lands', last_verified_at=?1 WHERE id='GM-40'", [fresh])?;
            c.execute("UPDATE issues SET source_ref='when amux resources reads memory under 80%', last_verified_at=?1 WHERE id='GM-41'", [fresh])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let ids = |s: &std::sync::Arc<crate::db::Store>| drainable_backlog_ids(&s.read().unwrap(), "lane", now_f64());
        assert!(!ids(&store).contains(&"GM-40".to_string()), "GE1-30 is open: GM-40 stays parked");
        assert!(!ids(&store).contains(&"GM-41".to_string()), "fresh prose parks for 24 h");
        store.write(|c| {
            c.execute("UPDATE issues SET status='done' WHERE id='GE1-30'", [])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        assert!(ids(&store).contains(&"GM-40".to_string()), "its trigger fired: GM-40 drains though confirmed a minute ago");
        assert!(!ids(&store).contains(&"GM-41".to_string()), "prose is still the worker's to judge");
        let conn = store.read().unwrap();
        let row = bs::get_issue(&conn, "GM-40").unwrap().unwrap();
        assert_eq!(trigger_park(&conn, &row, now_f64() as i64).unwrap(), TriggerPark::Fired(vec!["GE1-30".into()]));
        let prompt = pickup_prompt(&conn, "lane", &row);
        assert!(prompt.contains("[trigger met]") && prompt.contains("finished now (GE1-30)"), "{prompt}");
        let prose = bs::get_issue(&conn, "GM-41").unwrap().unwrap();
        assert!(!pickup_prompt(&conn, "lane", &prose).contains("[trigger met]"), "prose did not fire");
    }

    /// AF-1090: a trigger that mentions a card already finished when it was
    /// set is prose about that card, so it parks for 24 h like prose; a card
    /// that finishes AFTER the trigger was set still fires it.
    #[test]
    fn a_card_finished_before_the_trigger_was_set_is_context_not_its_dependency() {
        let (_dir, _state, store) = drive_state();
        drive_card(&store, "MGR-3", "backlog", "agent", "code");
        drive_card(&store, "MG-2184", "discarded", "agent", "code");
        drive_card(&store, "MGR-9", "backlog", "agent", "code");
        drive_card(&store, "MG-9", "doing", "agent", "code");
        let set = now_f64() as i64 - 60;
        store.write(move |c| {
            c.execute("UPDATE issues SET closed_at=?1 WHERE id='MG-2184'", [set - 9 * 3600])?;
            c.execute("UPDATE issues SET source_ref='row 7: shard-rs still changes (MG-2184 is discarded); re-proof once it has had no commit for 24 h', last_verified_at=?1 WHERE id='MGR-3'", [set])?;
            c.execute("UPDATE issues SET source_ref='after MG-9 lands', last_verified_at=?1 WHERE id='MGR-9'", [set])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let ids = |s: &std::sync::Arc<crate::db::Store>| drainable_backlog_ids(&s.read().unwrap(), "lane", now_f64());
        assert!(!ids(&store).contains(&"MGR-3".to_string()), "a card discarded before the trigger is context: MGR-3 parks as prose");
        assert!(!ids(&store).contains(&"MGR-9".to_string()), "MG-9 is open: MGR-9 stays parked");
        store.write(move |c| {
            c.execute("UPDATE issues SET status='done', closed_at=?1 WHERE id='MG-9'", [set + 30])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        assert!(ids(&store).contains(&"MGR-9".to_string()), "MG-9 finished after the trigger was set: it fired");
    }

    /// AF-1122: a finished card with no closed_at is dated by its last update.
    /// MF-4200's trigger named the discarded MG-2309 (no closed_at) as context
    /// and drained minutes after every re-park.
    #[test]
    fn a_finished_card_with_no_close_time_is_dated_by_its_last_update() {
        let (_dir, _state, store) = drive_state();
        drive_card(&store, "MF-4200", "backlog", "agent", "code");
        drive_card(&store, "MG-2309", "discarded", "agent", "code");
        drive_card(&store, "MF-9", "backlog", "agent", "code");
        drive_card(&store, "MG-9", "done", "agent", "code");
        let set = now_f64() as i64 - 60;
        store.write(move |c| {
            c.execute("UPDATE issues SET closed_at=NULL, updated=?1 WHERE id IN ('MG-2309','MG-9')", [set - 3600])?;
            c.execute("UPDATE issues SET source_ref='mxp-gs12 lands the scroll early-stop (ported onto the MG-2309 sliced scan)', last_verified_at=?1 WHERE id='MF-4200'", [set])?;
            c.execute("UPDATE issues SET source_ref='after MG-9 lands', last_verified_at=?1 WHERE id='MF-9'", [set])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let ids = |s: &std::sync::Arc<crate::db::Store>| drainable_backlog_ids(&s.read().unwrap(), "lane", now_f64());
        assert!(!ids(&store).contains(&"MF-4200".to_string()), "finished an hour before the trigger: context, so it parks as prose");
        // Review F1: a metadata edit after the trigger moves `updated` past it.
        // The change log's move into discarded still dates MG-2309 before.
        store.write(move |c| {
            c.execute("UPDATE issues SET updated=?1 WHERE id='MG-2309'", [set + 30])?;
            // The fixture's own insert logged MG-2309 entering discarded "now";
            // date that move an hour before the trigger, as MG-2309's was.
            c.execute("UPDATE board_change_log SET changed_at=?1 WHERE row_id='MG-2309' AND new_status='discarded'", [set - 3600])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        assert!(!ids(&store).contains(&"MF-4200".to_string()), "edited after the trigger, but the log dates the discard before it");
        store.write(move |c| {
            c.execute("UPDATE issues SET updated=?1 WHERE id='MG-9'", [set + 30])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        assert!(ids(&store).contains(&"MF-9".to_string()), "no close time and touched after the trigger: counted, so it fires");
    }

    /// AMUX-5668: an isolated lane's untouched todo/backlog cards move to a
    /// lane that can work them; its in-progress, fresh, needs-you and watch
    /// cards stay, and each moved card says so in its log.
    #[test]
    fn an_isolated_lanes_untouched_cards_move_to_its_handoff_lane() {
        let (_dir, _state, store) = drive_state();
        for (id, status, kind) in [("T", "todo", "code"), ("B", "backlog", "code"), ("D", "doing", "code"),
            ("W", "todo", "watch"), ("N", "todo", "code"), ("F", "todo", "code"), ("X", "done", "code")] {
            drive_card(&store, id, status, "agent", kind);
        }
        let now = now_f64();
        let moved = store.write(move |conn| {
            conn.execute("UPDATE issues SET updated=?1 WHERE id<>'F'", [now - 3.0 * 3600.0])?;
            conn.execute("INSERT INTO issue_tags (issue_id, tag) VALUES ('N', 'needs:you')", [])?;
            let ids = hand_off_isolated_cards(conn, "lane", "worker", now - 2.0 * 3600.0, now, "09:00")?;
            assert_eq!(ids, vec!["B".to_string(), "T".to_string()]);
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        });
        assert!(moved.is_ok());
        let rows: Vec<(String, String, String)> = store.read().unwrap()
            .prepare("SELECT id, session, COALESCE(log,'') FROM issues ORDER BY id").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().flatten().collect();
        for (id, session, log) in rows {
            let want = if id == "T" || id == "B" { "worker" } else { "lane" };
            assert_eq!(session, want, "{id}");
            assert_eq!(log.contains("handed off from isolated lane lane to worker"), want == "worker", "{id}: {log}");
        }
    }

    /// Through drive_lane: an isolated lane that is ALSO opted out of pickup
    /// (amux-helper's shape, CC_AUTO_PICKUP=0) still hands its cards off. The
    /// first version ran the handoff at the isolated skip, which an opted-out
    /// lane never reaches.
    #[tokio::test]
    async fn an_isolated_lane_opted_out_of_pickup_still_hands_its_cards_off() {
        let (_dir, state, store) = drive_state();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions/lane.env"), "AMUX_ISOLATED_HANDOFF=worker\n").unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        drive_card(&store, "OLD", "todo", "agent", "code");
        let old = now_f64() - 3.0 * 3600.0;
        store.write(move |c| {
            c.execute("UPDATE issues SET updated=?1 WHERE id='OLD'", [old])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let fleet = BoundaryFleet::default();
        fleet.isolated.store(true, std::sync::atomic::Ordering::SeqCst);
        fleet.enabled.store(false, std::sync::atomic::Ordering::SeqCst);
        fleet.extra_lanes.lock().unwrap().push("worker".into());
        drive_lane(&state, &fleet, "lane").await;
        let session: String = store.read().unwrap()
            .query_row("SELECT session FROM issues WHERE id='OLD'", [], |r| r.get(0)).unwrap();
        assert_eq!(session, "worker");
    }

    #[test]
    fn the_handoff_target_must_be_a_live_lane_that_is_not_isolated() {
        let lanes = vec!["iso".to_string(), "amux".to_string(), "other-iso".to_string()];
        let iso = |l: &str| l.ends_with("iso");
        assert_eq!(isolated_handoff_target("iso", Some("amux".into()), &lanes, iso), Some("amux".into()));
        assert_eq!(isolated_handoff_target("iso", None, &lanes, iso), None);
        assert_eq!(isolated_handoff_target("iso", Some("other-iso".into()), &lanes, iso), None, "isolated target");
        assert_eq!(isolated_handoff_target("iso", Some("gone".into()), &lanes, iso), None, "not a lane");
        assert_eq!(isolated_handoff_target("iso", Some("iso".into()), &lanes, iso), None, "itself");
    }

    #[tokio::test]
    async fn blocker_recovery_does_not_run_into_busy_isolated_or_stopped_workers() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "PARKED", "backlog", "agent", "code");
        store
            .write(|conn| {
                conn.execute(
                    "UPDATE issues SET blocked_on='peer availability' WHERE id='PARKED'",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let fleet = BoundaryFleet::default();
        fleet
            .boundary
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(drive_lane(&state, &fleet, "lane").await.reason, "mid-turn");
        fleet
            .boundary
            .store(true, std::sync::atomic::Ordering::SeqCst);
        fleet
            .isolated
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(drive_lane(&state, &fleet, "lane").await.reason, "isolated");
        fleet
            .isolated
            .store(false, std::sync::atomic::Ordering::SeqCst);
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.reason,
            "not-running-no-dispatchable-work"
        );
        assert!(fleet.delivered.lock().unwrap().is_empty());
        assert_eq!(drive_status(&store, "PARKED"), "backlog");
    }

    #[test]
    fn obsolete_needsyou_requests_get_review_without_approving_real_budget_holds() {
        let (_dir, _state, store) = drive_state();
        for id in ["OLD-ASK", "BUDGET", "OUTBOUND"] {
            drive_card(&store, id, "needsyou", "agent", "code");
        }
        store.write(|conn| {
            conn.execute("UPDATE issues SET ask_type='decision',ask_question='Which worker should implement the missing field?' WHERE id='OLD-ASK'", [])?;
            conn.execute("UPDATE issues SET ask_type='budget' WHERE id='BUDGET'", [])?;
            conn.execute("UPDATE issues SET ask_type='customer_outbound' WHERE id='OUTBOUND'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        let conn = store.read().unwrap();
        let reviews = blocker_recoveries_with_policy(
            &conn,
            "lane",
            &["budget".into(), "customer_outbound".into()],
        )
        .unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].card, "OLD-ASK");
        assert!(reviews[0].text.contains("\"ask_outside_policy\":true"));
        assert!(reviews[0]
            .text
            .contains("Never treat policy cleanup as permission"));
        assert_eq!(
            bs::get_issue(&conn, "OLD-ASK").unwrap().unwrap().status,
            "needsyou",
            "review is not an approval"
        );
        assert!(blocker_recoveries_with_policy(&conn, "lane", &["*".into()])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn cards_sharing_one_blocker_get_one_recovery_prompt_that_names_the_rest() {
        // AF-1098: 29 cards held by one owner-rule blocked_on got a prompt each.
        let (_dir, _state, store) = drive_state();
        for id in ["HOLD-1", "HOLD-2", "HOLD-3", "OTHER", "NO-NEXT"] {
            drive_card(&store, id, "backlog", "agent", "code");
        }
        store.write(|conn| {
            conn.execute("UPDATE issues SET blocked_on='scoped rule 2 holds it until the owner names it', next_action='wait for the owner to name it' WHERE id IN ('HOLD-1','HOLD-2','HOLD-3')", [])?;
            conn.execute("UPDATE issues SET blocked_on='a different hold', next_action='wait' WHERE id='OTHER'", [])?;
            // Same blocker but no next_action: about this card, never grouped.
            conn.execute("UPDATE issues SET blocked_on='scoped rule 2 holds it until the owner names it', next_action=NULL WHERE id='NO-NEXT'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        let conn = store.read().unwrap();
        let reviews = blocker_recoveries_with_policy(&conn, "lane", &["*".into()]).unwrap();
        let mut cards: Vec<&str> = reviews.iter().map(|r| r.card.as_str()).collect();
        cards.sort();
        assert_eq!(cards, vec!["HOLD-1", "NO-NEXT", "OTHER"], "one prompt for the shared hold, the others individual");
        let first = reviews.iter().find(|r| r.card == "HOLD-1").unwrap();
        assert!(first.text.contains("2 other card(s) in this lane: HOLD-2, HOLD-3"), "{}", first.text);
        assert!(!reviews.iter().find(|r| r.card == "OTHER").unwrap().text.contains("other card(s)"));
    }

    #[test]
    fn blocker_progress_notes_do_not_buy_another_model_turn() {
        // Recovery identity includes the scoped approval policy. Keep that
        // scope fixed while parallel tests install and remove fixture homes.
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (_dir, _state, store) = drive_state();
        drive_card(&store, "WAIT", "backlog", "agent", "code");
        store
            .write(|conn| {
                conn.execute(
                    "UPDATE issues SET blocked_on='input artifact missing' WHERE id='WAIT'",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let identity = blocker_recoveries(&store.read().unwrap(), "lane").unwrap()[0]
            .identity
            .clone();
        store.write(|conn| {
            conn.execute("UPDATE issues SET desc=desc||' Still waiting; checked again.',rev=rev+1 WHERE id='WAIT'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        assert_eq!(
            blocker_recoveries(&store.read().unwrap(), "lane").unwrap()[0].identity,
            identity
        );
        store.write(|conn| {
            conn.execute("UPDATE issues SET blocked_on='required artifact now available; validate its signature' WHERE id='WAIT'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        assert_ne!(
            blocker_recoveries(&store.read().unwrap(), "lane").unwrap()[0].identity,
            identity
        );
    }

    #[test]
    fn complying_with_the_recovery_prompt_does_not_re_arm_it() {
        // AMUX-4912. The prompt demands next_action, acceptance_criteria and
        // evidence, and the signature hashed all three, so doing as instructed
        // rotated the key and the SAME blocker came back. Measured by
        // mixpeek-fanout: 5 prompts on one card, each ~53s after an update, over
        // a static approval hold no re-prompt could unstick.
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (_dir, _state, store) = drive_state();
        drive_card(&store, "HELD", "backlog", "agent", "code");
        store.write(|conn| {
            conn.execute("UPDATE issues SET blocked_on='one IAM binding, grantable only by the owner' WHERE id='HELD'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        let identity = blocker_recoveries(&store.read().unwrap(), "lane").unwrap()[0]
            .identity
            .clone();
        // Every field the prompt tells the worker to write, in one turn.
        store
            .write(|conn| {
                conn.execute(
                "UPDATE issues SET next_action='Ask the owner to grant the binding, then retry',\
                 acceptance_criteria='[\"the binding exists on the service account\"]',\
                 evidence='checked 09:00 and 11:00; still absent',\
                 gate='[\"Implemented and merged\"]',\
                 ask_question='grant the binding?',ask_unblocks='the tenant roll',\
                 title='Held on one IAM binding',rev=rev+1 WHERE id='HELD'", [])?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        assert_eq!(
            blocker_recoveries(&store.read().unwrap(), "lane").unwrap()[0].identity,
            identity,
            "recording exactly what the prompt demanded re-armed the prompt"
        );
        // A genuinely different blocking condition still earns a turn.
        store.write(|conn| {
            conn.execute("UPDATE issues SET blocked_on='binding granted; the roll now fails on quota' WHERE id='HELD'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        assert_ne!(
            blocker_recoveries(&store.read().unwrap(), "lane").unwrap()[0].identity,
            identity,
            "a changed blocking condition must still re-arm"
        );
    }

    #[test]
    fn supplying_a_missing_continuation_re_arms_once_then_settles() {
        // AMUX-4912. next_action is hashed as the missing/present BOOLEAN the
        // eligibility test reads, never as text: supplying it clears a real
        // blocker and legitimately earns ONE turn, and rewording it afterwards
        // earns none.
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (_dir, _state, store) = drive_state();
        drive_card(&store, "NOCONT", "backlog", "agent", "code");
        store.write(|conn| {
            conn.execute("UPDATE issues SET blocked_on='waiting on an upstream artifact',next_action=NULL WHERE id='NOCONT'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        let missing = blocker_recoveries(&store.read().unwrap(), "lane").unwrap()[0]
            .identity
            .clone();
        store.write(|conn| {
            conn.execute("UPDATE issues SET next_action='Poll the upstream artifact, then validate it' WHERE id='NOCONT'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        let supplied = blocker_recoveries(&store.read().unwrap(), "lane").unwrap()[0]
            .identity
            .clone();
        assert_ne!(
            supplied, missing,
            "a missing continuation becoming present IS a changed blocker"
        );
        store.write(|conn| {
            conn.execute("UPDATE issues SET next_action='Poll the upstream artifact hourly, then validate its signature' WHERE id='NOCONT'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        assert_eq!(
            blocker_recoveries(&store.read().unwrap(), "lane").unwrap()[0].identity,
            supplied,
            "rewording a continuation that already exists is not a changed blocker"
        );
    }

    #[test]
    fn missing_continuation_backlog_is_prepared_instead_of_repeatedly_failing_claim() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        opt_in_backlog_dispatch(home.path(), "lane");
        let (_dir, _state, store) = drive_state();
        drive_card(&store, "INCOMPLETE", "backlog", "agent", "code");
        store
            .write(|conn| {
                conn.execute(
                    "UPDATE issues SET next_action=NULL WHERE id='INCOMPLETE'",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let conn = store.read().unwrap();
        assert!(matches!(
            select_pickup_with(&conn, "lane", now_f64(), true),
            Pickup::None { .. }
        ));
        let recovery = blocker_recoveries(&conn, "lane").unwrap();
        assert_eq!(recovery.len(), 1);
        assert_eq!(recovery[0].card, "INCOMPLETE");
        assert!(
            matches!(
                select_pickup_with(&conn, "lane", now_f64(), false),
                Pickup::DrainBacklog { .. }
            ),
            "the explicit continuation opt-out still works"
        );
    }

    #[tokio::test]
    async fn incomplete_intake_is_recoverable_and_delivery_failure_consumes_no_attempt() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        opt_in_backlog_dispatch(home.path(), "lane");
        let (_dir, state, store) = drive_state();
        drive_card(&store, "INCOMPLETE", "backlog", "agent", "code");
        store.write(|conn| {
            conn.execute("UPDATE issues SET next_action=NULL, blocked_on='needs an implementation decision' WHERE id='INCOMPLETE'", [])?;
            Ok(crate::db::WriteOutcome{applied:true,events:vec![]})
        }).unwrap();
        let fleet = BoundaryFleet::default();
        *fleet.delivery_error.lock().unwrap() = Some("queue unavailable".into());
        let failed = drive_lane(&state, &fleet, "lane").await;
        assert!(failed.reason.contains("delivery"), "{failed:?}");
        assert_eq!(drive_events(&store, "task.blocker_recovery"), 0);
        *fleet.delivery_error.lock().unwrap() = None;
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.outcome,
            "blocker-recovery"
        );
        assert!(fleet.delivered.lock().unwrap()[0]
            .1
            .contains("missing_next_action\":true"));
    }

    #[tokio::test]
    async fn the_driver_moves_a_resolved_blocked_card_to_todo() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "B-DEP", "verified", "agent", "chore");
        drive_card(&store, "B-CARD", "blocked", "agent", "chore");
        store
            .write(|conn| {
                conn.execute(
                    "UPDATE issues SET depends_on='[\"B-DEP\"]' WHERE id='B-CARD'",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        assert_eq!(unblock_resolved_blocked(&state).await, 1);
        assert_eq!(drive_status(&store, "B-CARD"), "todo");
        assert_eq!(
            unblock_resolved_blocked(&state).await,
            0,
            "a second pass has nothing left to move"
        );
    }

    #[test]
    fn lease_verdict_keeps_only_a_provably_live_holder() {
        assert_eq!(
            lease_verdict(false, true, false),
            (false, "holder_not_running")
        );
        assert_eq!(
            lease_verdict(false, false, true),
            (false, "holder_not_running"),
            "a stopped lane cannot be mid-turn, whatever a stale boundary probe says"
        );
        assert_eq!(lease_verdict(true, false, false), (true, "holder_mid_turn"));
        assert_eq!(lease_verdict(true, true, true), (true, "holder_child_work"));
        assert_eq!(
            lease_verdict(true, true, false),
            (false, "holder_idle_past_ttl")
        );
    }

    #[tokio::test]
    async fn an_expired_lease_on_a_mid_turn_holder_is_renewed_not_reclaimed() {
        let (_dir, state, store) = drive_state();
        expired_lease_card(&store, "T-LIVE");
        let fleet = BoundaryFleet::default();
        fleet
            .boundary
            .store(false, std::sync::atomic::Ordering::SeqCst); // mid-turn
        let r = reclaim_expired_leases(&state, &fleet).await;
        assert!(r.measured);
        assert_eq!((r.n_considered, r.reclaimed, r.extended), (1, 0, 1));
        assert_eq!(drive_status(&store, "T-LIVE"), "doing");
        let exp: i64 = store
            .read()
            .unwrap()
            .query_row(
                "SELECT lease_expires_at FROM issues WHERE id='T-LIVE'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            exp > now_f64() as i64,
            "renewal must push the expiry into the future"
        );
        assert_eq!(drive_events(&store, "task.lease_reclaimed"), 0);
    }

    #[tokio::test]
    async fn an_expired_lease_on_an_idle_holder_is_reclaimed_with_an_audit_row() {
        let (_dir, state, store) = drive_state();
        expired_lease_card(&store, "T-IDLE");
        let fleet = BoundaryFleet::default(); // running, at boundary, no child work
        let r = reclaim_expired_leases(&state, &fleet).await;
        assert_eq!((r.n_considered, r.reclaimed, r.extended), (1, 1, 0));
        assert_eq!(drive_status(&store, "T-IDLE"), "todo");
        assert_eq!(drive_events(&store, "task.lease_reclaimed"), 1);
        let (owner, gen): (Option<String>, i64) = store
            .read()
            .unwrap()
            .query_row(
                "SELECT lease_owner, lease_generation FROM issues WHERE id='T-IDLE'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(owner, None, "a reclaimed card carries no lease");
        assert!(
            gen > 1,
            "release bumps the generation so a stale claimant is recognizable"
        );
    }

    #[tokio::test]
    async fn a_stopped_holder_loses_its_lease_even_with_child_work_reported() {
        let (_dir, state, store) = drive_state();
        expired_lease_card(&store, "T-DEAD");
        let fleet = BoundaryFleet::default();
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        fleet
            .active_child
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let r = reclaim_expired_leases(&state, &fleet).await;
        assert_eq!((r.reclaimed, r.extended), (1, 0));
        assert_eq!(drive_status(&store, "T-DEAD"), "todo");
    }

    #[tokio::test]
    async fn a_heartbeat_renews_the_holders_lease_and_nobody_elses() {
        let (_dir, _state, store) = drive_state();
        expired_lease_card(&store, "T-HB");
        let read = |store: &std::sync::Arc<crate::db::Store>| -> (i64, i64, i64) {
            store.read().unwrap().query_row(
                "SELECT lease_heartbeat_at, lease_expires_at, updated FROM issues WHERE id='T-HB'", [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
        };
        let (hb0, _, updated0) = read(&store);
        let now = now_f64() as i64;
        let counts = std::sync::Arc::new(std::sync::Mutex::new((0usize, 0usize, 0usize)));
        let c2 = counts.clone();
        store
            .write(move |conn| {
                let other = bs::refresh_lease_heartbeat(conn, "someone-else", now)?;
                let mine = bs::refresh_lease_heartbeat(conn, "lane", now)?;
                // Throttled: a second report inside the gap writes nothing.
                let again = bs::refresh_lease_heartbeat(conn, "lane", now + 5)?;
                *c2.lock().unwrap() = (other, mine, again);
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        assert_eq!(*counts.lock().unwrap(), (0, 1, 0));
        let (hb, exp, updated) = read(&store);
        assert!(hb0 < now);
        assert_eq!(hb, now, "the holder's report moved the heartbeat");
        assert_eq!(exp, now + bs::lease_ttl_s());
        assert_eq!(updated, updated0, "a heartbeat is not a card edit");
    }

    fn drive_state() -> (
        tempfile::TempDir,
        AppState,
        std::sync::Arc<crate::db::Store>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store =
            std::sync::Arc::new(crate::db::Store::open(&dir.path().join("drive.db")).unwrap());
        let state = AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        (dir, state, store)
    }
    fn drive_card(
        store: &std::sync::Arc<crate::db::Store>,
        id: &str,
        status: &str,
        owner: &str,
        kind: &str,
    ) {
        let (id, status, owner, kind) = (
            id.to_string(),
            status.to_string(),
            owner.to_string(),
            kind.to_string(),
        );
        let now = now_f64() as i64;
        store.write(move |conn| {
            // These tests exercise dispatch and compensation, so the fixture
            // must satisfy the continuation contract regardless of host prefs.
            conn.execute("INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type,next_action) \
                          VALUES (?1,?1,'SCOPE: work\n- [ ] do it',?2,'lane',?3,?3,?4,?5,'Implement the scoped work')",
                rusqlite::params![id, status, now, owner, kind])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
    }
    fn drive_status(store: &std::sync::Arc<crate::db::Store>, id: &str) -> String {
        store
            .read()
            .unwrap()
            .query_row("SELECT status FROM issues WHERE id=?1", [id], |r| r.get(0))
            .unwrap()
    }
    fn drive_events(store: &std::sync::Arc<crate::db::Store>, kind: &str) -> i64 {
        store
            .read()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM session_events WHERE type=?1",
                [kind],
                |r| r.get(0),
            )
            .unwrap()
    }
    /// mvs-infra, 2026-09-24: a needs:you re-nag and an auto-pickup were pasted
    /// between two /clears on a lane with force-adherence off. Off means the
    /// board claims nothing and types nothing; on, the same card dispatches.
    #[tokio::test]
    async fn without_force_adherence_the_board_never_steers_the_worker() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "WORK-1", "todo", "agent", "code");
        let off = BoundaryFleet::default();
        off.adherence.store(false, std::sync::atomic::Ordering::SeqCst);
        let trace = drive_lane(&state, &off, "lane").await;
        assert_eq!(trace.reason, "board-adherence-off", "{trace:?}");
        assert!(off.delivered.lock().unwrap().is_empty());
        assert_eq!(drive_status(&store, "WORK-1"), "todo", "nothing may be claimed");

        let on = BoundaryFleet::default();
        let trace = drive_lane(&state, &on, "lane").await;
        assert_eq!(on.delivered.lock().unwrap().len(), 1, "{trace:?}");
    }

    /// The owner, 2026-09-24: decomposition is a background job and must not
    /// interrupt the worker. The "is a capture shell" nudge pasted board
    /// bureaucracy into mixpeek-general as a user turn (MG-1918). It reaches a
    /// lane only where the owner turned on force-adherence to the board.
    #[tokio::test]
    async fn a_capture_shell_nudge_reaches_the_lane_only_under_force_adherence() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "SHELL-1", "doing", "agent", "code");
        store.write(|conn| {
            conn.execute("UPDATE issues SET source='capture', creator='amux', next_action=NULL, \
                desc='**Prompt:** what is in my inbox?' WHERE id='SHELL-1'", [])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let shell_nudges = |fleet: &BoundaryFleet| {
            fleet.delivered.lock().unwrap().iter()
                .filter(|(_, t)| t.contains("is a capture shell")).count()
        };

        let quiet = BoundaryFleet::default();
        quiet.adherence.store(false, std::sync::atomic::Ordering::SeqCst);
        let trace = drive_lane(&state, &quiet, "lane").await;
        assert_eq!(shell_nudges(&quiet), 0, "default must not interrupt the worker: {trace:?}");

        let strict = BoundaryFleet::default();
        let trace = drive_lane(&state, &strict, "lane").await;
        assert_eq!(shell_nudges(&strict), 1, "force-adherence keeps the nudge: {trace:?}");
    }

    fn drive_claim(store: &std::sync::Arc<crate::db::Store>, id: &str) {
        let id = id.to_string();
        store.write(move |conn| {
            conn.execute(
                "INSERT INTO session_events (ts,session,type,data,source) VALUES (?1,'lane','task.claimed',?2,'test')",
                rusqlite::params![now_f64(), json!({"issue": id, "status": "doing"}).to_string()],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
    }
    fn drive_started(store: &std::sync::Arc<crate::db::Store>) {
        store
            .write(|conn| {
                conn.execute(
                    "INSERT INTO session_events (ts,session,type,data,source) \
                 VALUES (?1,'lane','session.started','{}','test')",
                    rusqlite::params![now_f64()],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
    }

    #[tokio::test]
    async fn suppressed_review_reminder_does_not_starve_ready_work() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "REVIEW-1", "review", "agent", "code");
        drive_card(&store, "READY-1", "todo", "agent", "code");
        let fleet = BoundaryFleet::default();
        fleet
            .suppress_about
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.outcome, "assigned", "{trace:?}");
        assert_eq!(drive_status(&store, "READY-1"), "doing");
        assert_eq!(drive_status(&store, "REVIEW-1"), "review");
        assert_eq!(
            fleet.delivered.lock().unwrap().len(),
            1,
            "only new work consumes a turn"
        );
    }

    #[test]
    fn already_asked_receipts_cannot_hide_older_pending_intake() {
        let conn = board_db();
        for n in 0..45 {
            let id = format!("RAW-{n:02}");
            add_card(
                &conn,
                &id,
                "lane",
                "backlog",
                "Fix parser",
                "**Prompt:** Fix the parser regression",
            );
            conn.execute("UPDATE issues SET creator='amux',source='capture',created=?2,updated=?2 WHERE id=?1",rusqlite::params![id,n+1]).unwrap();
            if n > 0 {
                conn.execute("INSERT INTO session_events(ts,session,type,data,idem,source) VALUES (1,'lane','advance.nudged','{}',?1,'test')",[format!("decompose:{id}")]).unwrap();
            }
        }
        assert_eq!(
            unnudged_capture_cleanup(&conn, "lane"),
            Some("RAW-00".into())
        );
    }

    #[test]
    fn queued_capture_gets_intake_even_with_an_existing_review_card() {
        let conn = board_db();
        add_card(
            &conn,
            "REVIEW-1",
            "lane",
            "review",
            "Review parser fix",
            "SCOPE: tests",
        );
        add_card(
            &conn,
            "RAW-1",
            "lane",
            "backlog",
            "1",
            "**Prompt:** 1. Fix parser\n2. Add regression",
        );
        conn.execute(
            "UPDATE issues SET creator='amux',source='capture' WHERE id='RAW-1'",
            [],
        )
        .unwrap();
        assert!(
            matches!(select_advance(&conn,"lane",&[],now_f64()), Advance::Nudge { card, kind: "decompose-asked", .. } if card=="RAW-1")
        );
    }

    #[tokio::test]
    async fn exact_stale_claim_does_not_disable_recovery_and_next_todo_pickup() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "ABANDONED", "doing", "agent", "code");
        drive_card(&store, "NEXT", "todo", "agent", "code");
        drive_claim(&store, "ABANDONED");
        store
            .write(|conn| {
                conn.execute(
                    "UPDATE issues SET updated=?1 WHERE id='ABANDONED'",
                    [now_f64() as i64 - 48 * 3600],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let fleet = BoundaryFleet::default();
        let recovery = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(recovery.outcome, "reclaim-stale", "{recovery:?}");
        assert_eq!(drive_status(&store, "ABANDONED"), "todo");
        assert_eq!(drive_events(&store, "pickup.reclaimed_stale"), 1);
        let pickup = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(pickup.card.as_deref(), Some("NEXT"), "{pickup:?}");
        assert_eq!(drive_status(&store, "NEXT"), "doing");
        assert_eq!(
            drive_status(&store, "ABANDONED"),
            "todo",
            "reclaimed card yields instead of churning"
        );
        assert_eq!(fleet.delivered.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn already_nudged_capture_claim_does_not_block_real_todo() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "SHELL", "doing", "agent", "code");
        drive_card(&store, "REAL", "todo", "agent", "code");
        drive_claim(&store, "SHELL");
        store.write(|conn| {
            conn.execute("UPDATE issues SET creator='amux',source='capture',desc='**Prompt:** continue please' WHERE id='SHELL'", [])?;
            conn.execute("INSERT INTO session_events(ts,session,type,data,idem) VALUES(?1,'lane','advance.nudged',?2,'decompose:SHELL')",
                rusqlite::params![now_f64() - 3600.0, json!({"issue":"SHELL","status":"doing"}).to_string()])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let fleet = BoundaryFleet::default();
        let pickup = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(pickup.card.as_deref(), Some("REAL"), "{pickup:?}");
        assert_eq!(drive_status(&store, "REAL"), "doing");
        assert_eq!(
            drive_status(&store, "SHELL"),
            "doing",
            "never silently discard the user's captured request"
        );
        assert_eq!(fleet.delivered.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn reviewed_blocker_yields_to_independent_verification_and_preserves_hold() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        opt_in_backlog_dispatch(home.path(), "lane");
        without_lane_recovery_cap(home.path(), "lane");
        let (_dir, state, store) = drive_state();
        drive_card(&store, "HELD", "backlog", "agent", "code");
        drive_card(&store, "READY", "done", "agent", "code");
        store
            .write(|conn| {
                conn.execute(
                    "UPDATE issues SET blocked_on='explicit owner deployment hold' WHERE id='HELD'",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let fleet = BoundaryFleet::default();
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.outcome,
            "blocker-recovery"
        );
        let second = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(second.outcome, "verify-nudge", "{second:?}");
        assert_eq!(second.card.as_deref(), Some("READY"));
        assert_eq!(drive_status(&store, "HELD"), "backlog");
        assert_eq!(drive_events(&store, "task.blocker_recovery"), 1);
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.reason,
            "blocker-recovery-unchanged"
        );
        assert_eq!(
            fleet.delivered.lock().unwrap().len(),
            2,
            "neither held work nor unchanged verification repeats"
        );
    }

    #[tokio::test]
    async fn container_and_already_asked_capture_do_not_hide_child_verification() {
        for capture in [false, true] {
            let (_dir, state, store) = drive_state();
            drive_card(
                &store,
                "CONTAINER",
                "doing",
                "agent",
                if capture { "code" } else { "epic" },
            );
            drive_card(&store, "CHILD", "done", "agent", "code");
            drive_claim(&store, "CONTAINER");
            if capture {
                store.write(|conn| {
                    conn.execute("UPDATE issues SET creator='amux',source='capture',desc='**Prompt:** continue please' WHERE id='CONTAINER'", [])?;
                    conn.execute("INSERT INTO session_events(ts,session,type,data,idem) VALUES(1,'lane','advance.nudged','{}','decompose:CONTAINER')", [])?;
                    Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
                }).unwrap();
            }
            let fleet = BoundaryFleet::default();
            let result = drive_lane(&state, &fleet, "lane").await;
            assert_eq!(
                result.outcome, "verify-nudge",
                "capture={capture}: {result:?}"
            );
            assert_eq!(
                drive_status(&store, "CONTAINER"),
                "doing",
                "selection never fabricates completion"
            );
        }
    }

    #[tokio::test]
    async fn partial_verification_progress_offers_other_cards_without_repeating_unresolved_ones() {
        let (_dir, state, store) = drive_state();
        for n in 0..10 {
            drive_card(&store, &format!("VERIFY-{n}"), "done", "agent", "code");
        }
        let fleet = BoundaryFleet::default();
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.outcome,
            "verify-nudge"
        );
        assert_eq!(drive_events(&store, "verify.nudge"), 1);
        drive_lane(&state, &fleet, "lane").await;
        assert_eq!(
            drive_events(&store, "verify.nudge"),
            1,
            "no progress means no extra paid turn"
        );
        store
            .write(|conn| {
                conn.execute(
                    "UPDATE issues SET status='verified' WHERE id='VERIFY-0'",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let second = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(second.outcome, "verify-nudge", "{second:?}");
        let messages = fleet.delivered.lock().unwrap();
        assert!(messages[1].1.contains("VERIFY-8") && messages[1].1.contains("VERIFY-9"));
        assert!(
            !messages[1].1.contains("VERIFY-1"),
            "unresolved member of previous batch stays quiet"
        );
        assert_eq!(drive_status(&store, "VERIFY-1"), "done");
    }

    /// Owner, 2026-12-14: board automation re-verified hundreds of old cards a
    /// day. A worker gets at most AMUX_VERIFY_BATCHES_PER_DAY batches in 24 h
    /// (default 2), and only cards finished in the last AMUX_VERIFY_MAX_AGE_DAYS.
    #[tokio::test]
    async fn verification_has_a_daily_budget_and_skips_cards_finished_long_ago() {
        let (_dir, state, store) = drive_state();
        for n in 0..40 {
            drive_card(&store, &format!("VB-{n:02}"), "done", "agent", "code");
        }
        store.write(|conn| {
            // Half were finished two months ago: never offered.
            conn.execute("UPDATE issues SET closed_at = CAST(strftime('%s','now') AS INTEGER) - 60*86400 WHERE id >= 'VB-20'", [])?;
            conn.execute("UPDATE issues SET closed_at = CAST(strftime('%s','now') AS INTEGER) - 3600 WHERE id < 'VB-20'", [])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let fleet = BoundaryFleet::default();
        let mut offered = 0;
        for round in 0..6 {
            let t = drive_lane(&state, &fleet, "lane").await;
            if t.outcome == "verify-nudge" {
                offered += 1;
            }
            // The worker clears its batch every time, so only the budget can stop the next one.
            store.write(move |conn| {
                conn.execute("UPDATE issues SET status='verified' WHERE status='done' AND id IN \
                    (SELECT id FROM issues WHERE status='done' AND id < 'VB-20' ORDER BY id LIMIT 8)", [])?;
                let _ = round;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            }).unwrap();
        }
        assert_eq!(offered, 2, "two batches a day by default, not one per cleared batch");
        let messages = fleet.delivered.lock().unwrap();
        assert!(messages.iter().all(|(_, m)| !m.contains("VB-2") && !m.contains("VB-3")), "no card finished two months ago is offered: {messages:?}");
    }

    /// Owner, 2026-12-16: Intent's one-off workers stayed alive. One is done
    /// only with nothing open, nothing scheduled, and a quiet day.
    #[test]
    fn an_intent_worker_is_done_only_when_nothing_is_left_and_it_sat_idle() {
        assert!(intent_worker_done(0, 0, 30.0, 24.0));
        assert!(!intent_worker_done(1, 0, 30.0, 24.0), "an open card keeps it");
        assert!(!intent_worker_done(0, 1, 30.0, 24.0), "an enabled schedule keeps it");
        assert!(!intent_worker_done(0, 0, 2.0, 24.0), "recent activity keeps it");
        assert!(intent_worker_done(0, 0, f64::INFINITY, 24.0), "never messaged and nothing open");
    }

    #[test]
    fn a_job_that_only_waits_still_keeps_a_terminal_open() {
        let has = |v: serde_json::Value| explain_has_background_work(&v);
        assert!(has(serde_json::json!({"provider_background_working": false, "background_shells_waiting": true})), "a commit queued for a build");
        assert!(has(serde_json::json!({"projection": {"background_jobs_total": 1, "background_jobs_running": 0}})));
        assert!(has(serde_json::json!({"subagents_working": true})));
        assert!(!has(serde_json::json!({"provider_background_working": false, "projection": {"background_jobs_total": 0}})));
    }

    #[tokio::test]
    async fn a_terminal_with_background_work_is_never_shut_down_for_being_idle() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let env = home.path().join("sessions/w.env");
        std::fs::write(&env, "CC_WORK=1\nCC_ISOLATED=1\nAMUX_RETIRE_WHEN_DONE=1\nAMUX_WORK_IDLE_MINUTES=0.000001\n").unwrap();
        let (_dir, state, _store) = drive_state();
        let fleet = BoundaryFleet::default();
        fleet.running.store(true, std::sync::atomic::Ordering::SeqCst);
        fleet.boundary.store(true, std::sync::atomic::Ordering::SeqCst);
        fleet.active_child.store(true, std::sync::atomic::Ordering::SeqCst);
        let r = retire_intent_workers(&state, &fleet).await;
        assert_eq!((r.n_considered, r.reaped_done), (1, 0));
        assert!(!std::fs::read_to_string(&env).unwrap().contains("CC_ARCHIVED"));
        fleet.active_child.store(false, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let r = retire_intent_workers(&state, &fleet).await;
        assert_eq!(r.reaped_done, 1, "with nothing running it does shut down");
    }

    /// Owner, 2026-12-25: retire "only when its definitely done (rather than
    /// waiting on something from the user)".
    #[tokio::test]
    async fn an_idle_terminal_with_something_open_is_never_shut_down() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let env = home.path().join("sessions/w.env");
        std::fs::write(&env, "CC_WORK=1\nCC_ISOLATED=1\nAMUX_RETIRE_WHEN_DONE=1\nAMUX_WORK_IDLE_MINUTES=0.000001\n").unwrap();
        let (_dir, state, _store) = drive_state();
        let fleet = BoundaryFleet::default();
        fleet.running.store(true, std::sync::atomic::Ordering::SeqCst);
        fleet.boundary.store(true, std::sync::atomic::Ordering::SeqCst);
        let far = 9_999_999_999.0;
        let left = |ask: &str, next: &str| crate::api::session_verbs::update_meta("w", &[("work_ask", serde_json::json!(ask)),
            ("work_next", serde_json::json!(next)), ("work_turn_at", serde_json::json!(1000.0)), ("work_turn_read_at", serde_json::json!(far))]);
        std::thread::sleep(std::time::Duration::from_millis(20));
        left("Should I land it?", "");
        assert_eq!(retire_intent_workers(&state, &fleet).await.reaped_done, 0, "it asked");
        left("", "Next I'll rerun the tests.");
        assert_eq!(retire_intent_workers(&state, &fleet).await.reaped_done, 0, "it stopped partway");
        left("", "");
        let locks = home.path().join("locks/detached");
        std::fs::create_dir_all(&locks).unwrap();
        let land = locks.join(std::process::id().to_string());
        std::fs::write(&land, "w\n").unwrap();
        assert_eq!(retire_intent_workers(&state, &fleet).await.reaped_done, 0, "its land is on the way");
        std::fs::remove_file(&land).unwrap();
        let record = home.path().join("run/unreleased.json");
        std::fs::create_dir_all(home.path().join("run")).unwrap();
        let left_behind = |worker: &str| std::fs::write(&record, serde_json::json!({"measured_at": 1, "measured": true, "n_considered": 1,
            "workers": [serde_json::to_value(crate::runtime_jobs::release_keeper::Unreleased { worker: worker.into(), ..Default::default() }).unwrap()]}).to_string()).unwrap();
        left_behind("w");
        assert_eq!(retire_intent_workers(&state, &fleet).await.reaped_done, 0, "its land was refused: its commits are not on main");
        left_behind("someone-else");
        assert_eq!(retire_intent_workers(&state, &fleet).await.reaped_done, 1, "nothing left: it closes");
    }

    #[tokio::test]
    async fn a_worker_with_no_idle_limit_set_is_never_retired() {
        // Opt-in (owner, 2026-12-24): an Intent worker and a Work terminal that
        // are idle, finished and stopped stay put unless a limit is set.
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let intent = home.path().join("sessions/i.env");
        let work = home.path().join("sessions/w.env");
        std::fs::write(&intent, "AMUX_RETIRE_WHEN_DONE=1\n").unwrap();
        std::fs::write(&work, "CC_WORK=1\nAMUX_RETIRE_WHEN_DONE=1\n").unwrap();
        let (_dir, state, _store) = drive_state();
        let fleet = BoundaryFleet::default();
        let r = retire_intent_workers(&state, &fleet).await;
        assert_eq!((r.n_considered, r.reaped_done), (2, 0));
        for f in [&intent, &work] {
            assert!(!std::fs::read_to_string(f).unwrap().contains("CC_ARCHIVED"), "{} was archived", f.display());
        }
        std::fs::write(&intent, "AMUX_RETIRE_WHEN_DONE=1\nAMUX_RETIRE_IDLE_HOURS=1\n").unwrap();
        let r = retire_intent_workers(&state, &fleet).await;
        assert_eq!(r.reaped_done, 1, "opted in, idle and finished: retired");
    }

    #[test]
    fn a_work_terminal_shuts_down_after_its_idle_limit_only_when_one_is_set() {
        let home = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions/w.env"), "CC_WORK=1\n").unwrap();
        assert_eq!(work_idle_hours("w"), 0.0, "no limit set: never shut down (opt-in)");
        std::fs::write(home.path().join("sessions/w.env"), "CC_WORK=1\nAMUX_WORK_IDLE_MINUTES=10\n").unwrap();
        let hours = work_idle_hours("w");
        assert!(!intent_worker_done(0, 0, 9.0 / 60.0, hours));
        assert!(intent_worker_done(0, 0, 11.0 / 60.0, hours));
        std::fs::write(home.path().join("sessions/w.env"), "CC_WORK=1\nAMUX_WORK_IDLE_MINUTES=0\n").unwrap();
        assert_eq!(work_idle_hours("w"), 0.0, "0 keeps it up");
    }

    #[test]
    fn an_intent_workers_open_work_is_read_from_its_cards_schedules_and_messages() {
        let (_dir, _state, store) = drive_state();
        drive_card(&store, "INT-1", "doing", "agent", "code");
        let conn = store.read().unwrap();
        let lane: String = conn.query_row("SELECT session FROM issues WHERE id='INT-1'", [], |r| r.get(0)).unwrap();
        let (open, scheds, _last) = intent_worker_load(&conn, &lane).unwrap();
        assert_eq!((open, scheds), (1, 0));
        let (open, _, last) = intent_worker_load(&conn, "nobody-at-all").unwrap();
        assert_eq!((open, last), (0, SignsOfLife::default()));
        // Deleting a schedule keeps its row and its enabled flag. On 2026-12-26 one
        // deleted that morning held a finished worker open (748 such rows on the host).
        store.write(|c| {
            for (id, deleted) in [("SCHED-kept", None), ("SCHED-gone", Some(5i64))] {
                c.execute("INSERT INTO schedules (id,title,session,command,enabled,created,updated,deleted) VALUES (?1,?1,'w','x',1,0,0,?2)", rusqlite::params![id, deleted])?;
            }
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        assert_eq!(intent_worker_load(&store.read().unwrap(), "w").unwrap().1, 1, "a deleted schedule is no work left");
    }

    #[test]
    fn idle_runs_from_the_newest_sign_of_life() {
        let now = 1_000_000.0;
        let ago = |h: f64| Some(now - h * 3600.0);
        let life = |message, wake, turn| SignsOfLife { message, wake, turn };
        assert_eq!(life(ago(43.0), None, None).idle_hours(now), 43.0);
        assert_eq!(life(ago(43.0), ago(1.0), ago(30.0)).idle_hours(now), 1.0, "a wake counts");
        assert_eq!(life(ago(43.0), ago(40.0), ago(2.0)).idle_hours(now), 2.0, "its own turn counts");
        assert_eq!(life(ago(3.0), ago(40.0), ago(30.0)).idle_hours(now), 3.0, "a message counts");
        assert!(life(None, None, None).idle_hours(now).is_infinite());
        assert!(life(ago(43.0), ago(0.1), None).just_woken(now));
        assert!(!life(ago(43.0), ago(24.0), None).just_woken(now), "a retirement after a full window is not the bug");
    }

    /// An Intent worker with no work left whose last message is `msg_h` hours old.
    fn quiet_intent_worker(home: &std::path::Path, store: &std::sync::Arc<crate::db::Store>, name: &str, msg_h: f64) {
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::write(home.join(format!("sessions/{name}.env")), "CC_DIR=/tmp\nAMUX_RETIRE_WHEN_DONE=1\nAMUX_RETIRE_IDLE_HOURS=24\n").unwrap();
        let (name, ts) = (name.to_string(), ((now_f64() - msg_h * 3600.0) * 1000.0) as i64);
        store.write(move |c| {
            crate::api::session_verbs::ensure_fleet_tables(c)?;
            c.execute("INSERT INTO cmd_history(session, text, type, ts) VALUES(?1, 'do it', 'send', ?2)", rusqlite::params![name, ts])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
    }
    fn is_archived(home: &std::path::Path, name: &str) -> bool {
        crate::config::parse_env_file(&home.join(format!("sessions/{name}.env"))).get("CC_ARCHIVED").map(String::as_str) == Some("1")
    }
    fn stopped_fleet() -> BoundaryFleet {
        let fleet = BoundaryFleet::default();
        fleet.running.store(false, std::sync::atomic::Ordering::SeqCst);
        fleet
    }

    /// 2026-12-22: subagent-server-gate, quiet 43 h, was woken at 08:54:17 and
    /// archived at 08:54:32. This is the real wake verb on an archived worker. A
    /// test home refuses the start itself, which is the harder case (as when the
    /// host is out of memory): only the wake is on record.
    #[tokio::test]
    async fn a_woken_intent_worker_keeps_a_full_idle_window() {
        let (dir, state, store) = drive_state();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        quiet_intent_worker(dir.path(), &store, "woken", 43.0);
        quiet_intent_worker(dir.path(), &store, "left-alone", 43.0);
        let env = dir.path().join("sessions/woken.env");
        std::fs::write(&env, format!("{}CC_ARCHIVED=1\n", std::fs::read_to_string(&env).unwrap())).unwrap();
        crate::api::session_verbs::wake_verb(&state, "woken").await;
        assert!(!is_archived(dir.path(), "woken"), "premise: the wake un-archived it");
        let report = retire_intent_workers(&state, &stopped_fleet()).await;
        assert_eq!((report.n_considered, report.reaped_done, report.errors), (2, 1, 0));
        assert!(!is_archived(dir.path(), "woken"), "a worker the owner just woke is kept");
        assert!(is_archived(dir.path(), "left-alone"), "control: the same worker without a wake retires");

        // Just short of a window later it is still kept; past one, it retires.
        let age = |h: f64| {
            let ts = now_f64() - h * 3600.0;
            store.write(move |c| {
                c.execute("UPDATE session_events SET ts=?1 WHERE session='woken' AND type='session.woken'", [ts])?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            }).unwrap();
        };
        age(23.5);
        retire_intent_workers(&state, &stopped_fleet()).await;
        assert!(!is_archived(dir.path(), "woken"));
        age(24.5);
        assert_eq!(retire_intent_workers(&state, &stopped_fleet()).await.reaped_done, 1);
        assert!(is_archived(dir.path(), "woken"), "a full window after the wake it retires again");
    }

    /// A Work terminal keeps its own short limit, counted from when it opened
    /// or last worked, not from the owner's last message.
    #[tokio::test]
    async fn a_work_terminal_counts_its_opening_and_its_last_turn() {
        let (dir, state, store) = drive_state();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        for (name, opened_min) in [("just-opened", 0), ("just-worked", 60), ("finished", 60)] {
            quiet_intent_worker(dir.path(), &store, name, 1.0);
            let env = dir.path().join(format!("sessions/{name}.env"));
            std::fs::write(&env, "CC_DIR=/tmp\nAMUX_RETIRE_WHEN_DONE=1\nCC_WORK=1\nAMUX_WORK_IDLE_MINUTES=10\n").unwrap();
            let opened = std::time::SystemTime::now() - std::time::Duration::from_secs(opened_min * 60);
            std::fs::File::options().write(true).open(&env).unwrap().set_modified(opened).unwrap();
        }
        let now = now_f64();
        store.write(move |c| {
            c.execute("INSERT INTO session_events(ts, session, type, data, source) VALUES(?1, 'just-worked', 'session.native_status', ?2, 'native-hook')",
                rusqlite::params![now - 300.0, serde_json::json!({"event": "Stop", "event_ts": now - 300.0}).to_string()])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        assert_eq!(retire_intent_workers(&state, &stopped_fleet()).await.reaped_done, 1);
        assert!(!is_archived(dir.path(), "just-opened"));
        assert!(!is_archived(dir.path(), "just-worked"));
        assert!(is_archived(dir.path(), "finished"));
    }

    #[tokio::test]
    async fn a_start_or_a_recent_turn_keeps_an_intent_worker() {
        let (dir, state, store) = drive_state();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        for name in ["started", "worked", "old-turn"] {
            quiet_intent_worker(dir.path(), &store, name, 43.0);
        }
        let now = now_f64();
        store.write(move |c| {
            c.execute("INSERT INTO session_events(ts, session, type, source) VALUES(?1, 'started', 'session.started', 'start_session')", [now - 60.0])?;
            c.execute("INSERT OR REPLACE INTO prefs(key, value) VALUES('session_reports', ?1)", [serde_json::json!({
                "worked": {"state": "idle", "ts": now - 3600.0}, "old-turn": {"state": "idle", "ts": now - 40.0 * 3600.0},
            }).to_string()])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        assert_eq!(retire_intent_workers(&state, &stopped_fleet()).await.reaped_done, 1);
        assert!(!is_archived(dir.path(), "started"));
        assert!(!is_archived(dir.path(), "worked"));
        assert!(is_archived(dir.path(), "old-turn"));
    }

    #[tokio::test]
    async fn stopped_worker_with_only_verification_work_wakes_once() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "DONE", "done", "agent", "code");
        let fleet = BoundaryFleet::default();
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let result = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(result.outcome, "verify-nudge", "{result:?}");
        assert_eq!(fleet.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        drive_lane(&state, &fleet, "lane").await;
        assert_eq!(
            fleet.starts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "unchanged batch cannot repeatedly restart a worker"
        );
    }

    #[tokio::test]
    async fn integrated_head_rearms_verification_once_without_daily_delay() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "DONE", "done", "agent", "code");
        let fleet = BoundaryFleet::default();
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.outcome,
            "verify-nudge"
        );
        let original = verification_contract(&store.read().unwrap(), "DONE").unwrap();
        crate::fanout_workspace::record_integrated_head(&store, "other-lane", "other").await;
        drive_lane(&state, &fleet, "lane").await;
        assert_eq!(
            drive_events(&store, "verify.nudge"),
            1,
            "another worker's merge cannot consume a turn"
        );

        crate::fanout_workspace::record_integrated_head(&store, "lane", "first").await;
        assert_ne!(
            verification_contract(&store.read().unwrap(), "DONE").unwrap(),
            original
        );
        // A stopped provider must also wake for the newly integrated output.
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.outcome,
            "verify-nudge"
        );
        assert_eq!(fleet.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        for _ in 0..3 {
            crate::fanout_workspace::record_integrated_head(&store, "lane", "first").await;
            drive_lane(&state, &fleet, "lane").await;
        }
        assert_eq!(
            drive_events(&store, "fanout.integrated"),
            2,
            "one receipt per changed worker output"
        );
        assert_eq!(
            drive_events(&store, "verify.nudge"),
            2,
            "receipt retries cannot spend more turns"
        );
        crate::fanout_workspace::record_integrated_head(&store, "lane", "second").await;
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.outcome,
            "verify-nudge"
        );
        assert_eq!(drive_events(&store, "verify.nudge"), 3);
        assert_eq!(
            drive_status(&store, "DONE"),
            "done",
            "integration never fabricates verification"
        );
    }

    #[tokio::test]
    async fn changed_verification_gate_rearms_once_but_log_churn_does_not() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "DONE", "done", "agent", "code");
        let fleet = BoundaryFleet::default();
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.outcome,
            "verify-nudge"
        );
        store
            .write(|c| {
                c.execute(
                    "UPDATE issues SET rev=rev+1,log='checked again' WHERE id='DONE'",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        drive_lane(&state, &fleet, "lane").await;
        assert_eq!(drive_events(&store, "verify.nudge"), 1);
        store
            .write(|c| {
                c.execute(
                    "INSERT INTO session_gates(session,status,gate) VALUES('lane','verified',?1)",
                    [json!(["Reproduce the current output with recorded evidence"]).to_string()],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        assert_eq!(
            drive_lane(&state, &fleet, "lane").await.outcome,
            "verify-nudge"
        );
        drive_lane(&state, &fleet, "lane").await;
        assert_eq!(drive_events(&store, "verify.nudge"), 2);
        assert_eq!(drive_status(&store, "DONE"), "done");
    }

    #[test]
    fn asked_capture_prefix_cannot_hide_review_work_beyond_the_old_scan_limit() {
        let conn = board_db();
        for n in 0..45 {
            let id = format!("RAW-{n}");
            add_card(
                &conn,
                &id,
                "lane",
                "doing",
                "1",
                "**Prompt:** 1. Fix parser",
            );
            conn.execute(
                "UPDATE issues SET creator='amux',source='capture' WHERE id=?1",
                [&id],
            )
            .unwrap();
            conn.execute("INSERT INTO session_events(ts,session,type,data,idem) VALUES(1,'lane','advance.nudged','{}',?1)",
                [format!("decompose:{id}")]).unwrap();
        }
        add_card(
            &conn,
            "REVIEW",
            "lane",
            "review",
            "Verify the parser bounds",
            "SCOPE: parser regression",
        );
        assert!(
            matches!(select_advance(&conn,"lane",&[],now_f64()), Advance::Nudge { card, .. } if card == "REVIEW")
        );
    }

    #[test]
    fn advance_scans_past_asked_captures_and_confirmed_reminders() {
        let conn = board_db();
        add_card(
            &conn,
            "RAW",
            "lane",
            "doing",
            "1",
            "**Prompt:** 1. Fix parser",
        );
        add_card(
            &conn,
            "REVIEW",
            "lane",
            "review",
            "Verify parser bounds",
            "SCOPE: parser regression",
        );
        conn.execute(
            "UPDATE issues SET creator='amux',source='capture' WHERE id='RAW'",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO session_events(ts,session,type,data,idem) VALUES(1,'lane','advance.nudged','{}','decompose:RAW')", []).unwrap();
        let next = select_advance(&conn, "lane", &[], now_f64());
        assert!(matches!(&next, Advance::Nudge { card, .. } if card == "REVIEW"));
        let Advance::Nudge {
            target, card, text, ..
        } = next
        else {
            unreachable!()
        };
        let row = bs::get_issue(&conn, &card).unwrap().unwrap();
        let identity = reminder_identity(&target, &text, &row, 0.0);
        conn.execute("INSERT INTO steering_history(id,session,text,queued_at,delivered_at,outcome) VALUES(?1,'lane',?2,1,2,'sent')",
            rusqlite::params![format!("{identity}:{}", row.rev), text]).unwrap();
        add_card(
            &conn,
            "OTHER",
            "lane",
            "review",
            "Verify unrelated fix",
            "SCOPE: separate regression",
        );
        conn.execute("UPDATE issues SET updated=1 WHERE id='OTHER'", [])
            .unwrap();
        assert!(
            matches!(select_advance(&conn,"lane",&[],now_f64()), Advance::Nudge { card, .. } if card == "OTHER")
        );
        // A failed/voided attempt is not confirmation and must not be skipped.
        conn.execute("UPDATE steering_history SET outcome='void:card-stale'", [])
            .unwrap();
        assert!(
            matches!(select_advance(&conn,"lane",&[],now_f64()), Advance::Nudge { card, .. } if card == "REVIEW")
        );
    }

    #[tokio::test]
    async fn refused_verification_nudge_retries_without_consuming_cooldown() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "VERIFY-1", "done", "agent", "code");
        let fleet = BoundaryFleet::default();
        *fleet.delivery_error.lock().unwrap() = Some("queue unavailable".into());
        let refused = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(refused.reason, "nudge-delivery-failed", "{refused:?}");
        assert_eq!(drive_events(&store, "verify.nudge"), 0);
        assert!(fleet.delivered.lock().unwrap().is_empty());
        *fleet.delivery_error.lock().unwrap() = None;
        let accepted = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(accepted.outcome, "verify-nudge", "{accepted:?}");
        assert_eq!(drive_events(&store, "verify.nudge"), 1);
        drive_lane(&state, &fleet, "lane").await;
        assert_eq!(
            fleet.delivered.lock().unwrap().len(),
            1,
            "unchanged batch stays quiet"
        );
    }

    #[tokio::test]
    async fn completed_verification_batch_drains_next_batch_without_daily_delay() {
        let (_dir, state, store) = drive_state();
        for n in 0..10 {
            drive_card(&store, &format!("VERIFY-{n}"), "done", "agent", "code");
        }
        let fleet = BoundaryFleet::default();
        let first = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(first.outcome, "verify-nudge", "{first:?}");
        // Observe exactly which cards the driver offered, then simulate the
        // worker completing those cards. Do not age or delete the cooldown.
        store
            .write(|conn| {
                conn.execute(
                    "UPDATE issues SET status='verified' WHERE id IN \
                (SELECT value FROM json_each((SELECT data FROM session_events \
                 WHERE type='verify.nudge' ORDER BY id DESC LIMIT 1),'$.cards'))",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        assert_eq!(done_card_count(&store.read().unwrap(), "lane"), 2);
        let next = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(next.outcome, "verify-nudge", "{next:?}");
        assert_eq!(drive_events(&store, "verify.nudge"), 2);
        assert_eq!(fleet.delivered.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn refused_advance_nudge_preserves_retry_budget() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "ADVANCE-1", "doing", "agent", "code");
        let fleet = BoundaryFleet::default();
        *fleet.delivery_error.lock().unwrap() = Some("queue unavailable".into());
        let refused = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(refused.reason, "nudge-delivery-failed", "{refused:?}");
        assert_eq!(drive_events(&store, "advance.nudged"), 0);
        *fleet.delivery_error.lock().unwrap() = None;
        let accepted = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(accepted.outcome, "advance-nudged", "{accepted:?}");
        assert_eq!(drive_events(&store, "advance.nudged"), 1);
    }

    #[tokio::test]
    async fn atomic_claim_rolls_back_when_the_causal_marker_is_rejected() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "ATOMIC", "todo", "agent", "code");
        store
            .write(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER reject_marker BEFORE INSERT ON session_events \
                WHEN NEW.type='task.claimed' BEGIN SELECT RAISE(ABORT, 'marker'); END;",
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        assert!(!claim_card(&state, "lane", "ATOMIC").await);
        assert_eq!(drive_status(&store, "ATOMIC"), "todo");
        assert_eq!(drive_events(&store, "task.claimed"), 0);
    }

    #[tokio::test]
    // The standard mutex deliberately serializes process-global test settings
    // for the complete asynchronous dispatch, so the environment cannot change
    // between selection and delivery.
    #[allow(clippy::await_holding_lock)]
    async fn auto_drain_starts_only_the_eligible_backlog_card_with_an_atomic_claim() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        opt_in_backlog_dispatch(home.path(), "lane");
        std::env::remove_var(DISPATCH_BACKLOG_KEY);
        let (_dir, state, store) = drive_state();
        drive_card(&store, "READY", "backlog", "agent", "code");
        drive_card(&store, "HUMAN", "backlog", "human", "code");
        drive_card(&store, "WATCH", "backlog", "agent", "watch");
        let fleet = BoundaryFleet::default();
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.outcome, "assigned", "{trace:?}");
        assert_eq!(trace.card.as_deref(), Some("READY"));
        assert_eq!(drive_status(&store, "READY"), "doing");
        assert_eq!(drive_status(&store, "HUMAN"), "backlog");
        assert_eq!(drive_status(&store, "WATCH"), "backlog");
        assert_eq!(drive_events(&store, "task.claimed"), 1);
        assert_eq!(fleet.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        let delivered = fleet.delivered.lock().unwrap();
        assert_eq!(delivered.len(), 1);
        assert!(delivered[0].1.contains("READY"));
    }

    #[tokio::test]
    async fn idle_worker_receives_next_card_without_restart() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "IDLE", "todo", "agent", "code");
        let fleet = BoundaryFleet::default();
        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.outcome, "assigned", "{trace:?}");
        assert_eq!(drive_status(&store, "IDLE"), "doing");
        assert_eq!(fleet.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(fleet.delivered.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn start_failure_leaves_no_false_doing_or_working_marker() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "STARTFAIL", "todo", "agent", "code");
        let fleet = BoundaryFleet::default();
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        *fleet.start_error.lock().unwrap() = Some("provider rejected restart".into());
        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.reason, "start-failed");
        assert_eq!(drive_status(&store, "STARTFAIL"), "todo");
        assert_eq!(drive_events(&store, "task.claimed"), 0);
    }

    #[tokio::test]
    async fn delivery_failure_and_vanished_worker_compensate_claims() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "REFUSED", "todo", "agent", "code");
        let fleet = BoundaryFleet::default();
        *fleet.delivery_error.lock().unwrap() = Some("worker vanished before queue insert".into());
        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.reason, "delivery-failed-released");
        assert_eq!(drive_status(&store, "REFUSED"), "todo");
        assert_eq!(drive_events(&store, "task.claimed"), 1);
        assert_eq!(drive_events(&store, "task.released"), 1);
        assert!(fleet.delivered.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stopped_exact_live_claim_restarts_and_resumes_same_card() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "RESUME", "doing", "agent", "code");
        // This unrelated Doing row fills the ordinary WIP cap. It must not
        // prevent recovery of the exact causal claim.
        drive_card(&store, "STALE-OTHER", "doing", "agent", "code");
        drive_claim(&store, "RESUME");
        let fleet = BoundaryFleet::default();
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        fleet
            .boundary
            .store(false, std::sync::atomic::Ordering::SeqCst);

        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.outcome, "resumed", "{trace:?}");
        assert_eq!(trace.card.as_deref(), Some("RESUME"));
        assert_eq!(drive_status(&store, "RESUME"), "doing");
        assert_eq!(
            drive_events(&store, "task.claimed"),
            1,
            "resume must not create a second claim"
        );
        assert_eq!(drive_events(&store, "task.resumed"), 1);
        assert_eq!(fleet.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        {
            let delivered = fleet.delivered.lock().unwrap();
            assert_eq!(delivered.len(), 1);
            assert!(delivered[0].1.contains("RESUME"));
            assert!(delivered[0].1.contains("resume this still-owned task"));
        }

        // Another idle sweep in the SAME worker generation preserves the
        // exact runtime card but must not enqueue or record another resume.
        fleet
            .boundary
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let repeated = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(repeated.reason, "active-claim-current", "{repeated:?}");
        assert_eq!(fleet.delivered.lock().unwrap().len(), 1);
        assert_eq!(drive_events(&store, "task.resumed"), 1);
        assert_eq!(drive_events(&store, "task.resume_suppressed"), 1);
    }

    #[tokio::test]
    async fn running_exact_claim_beats_unrelated_doing_without_resteering_owner() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "EXACT", "doing", "agent", "code");
        drive_card(&store, "SUBAGENT", "doing", "agent", "code");
        drive_card(&store, "STALE", "doing", "agent", "code");
        drive_claim(&store, "EXACT");
        let fleet = BoundaryFleet::default();

        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.reason, "active-claim-current", "{trace:?}");
        assert_eq!(trace.card.as_deref(), Some("EXACT"));
        assert!(fleet.delivered.lock().unwrap().is_empty());
        assert_eq!(drive_events(&store, "task.resumed"), 0);
        assert_eq!(drive_events(&store, "task.resume_suppressed"), 1);
    }

    #[tokio::test]
    async fn live_fleet_boundary_reuses_its_tick_snapshot_and_structured_truth() {
        let (_dir, state, _) = drive_state();
        let mut signals = crate::api::sessions_legacy::tests::signals();
        signals.running.insert("amux-lane".into());
        signals.started.insert("lane".into(), signals.now - 7200.0);
        signals.codex_turns.insert(
            "lane".into(),
            crate::api::session_verbs::CodexTurnSignal {
                state: "active".into(),
                ts: signals.now - 3600.0,
                heartbeat_ts: signals.now - 3500.0,
                boundary: "task_started".into(),
                rollout_file: None,
            },
        );
        let mut fleet = LiveFleet {
            state,
            signals: Some(signals),
        };
        // There is no real lane/pane in this fixture. A per-lane reload or the
        // old pane-only gate would refuse, instead of using the tick snapshot.
        assert!(fleet.at_boundary("lane").await);
        assert!(fleet.at_boundary("lane").await);
        fleet
            .signals
            .as_mut()
            .unwrap()
            .provider_child_activity
            .insert("lane".into());
        assert!(!fleet.at_boundary("lane").await);
        assert!(!fleet.at_boundary("unknown-worker").await);
    }

    #[tokio::test]
    async fn current_claim_advances_once_then_obeys_cooldown_across_repeated_ticks() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "CURRENT", "doing", "agent", "code");
        drive_claim(&store, "CURRENT");
        store
            .write(|conn| {
                conn.execute(
                    "UPDATE session_events SET ts=ts-?1 WHERE type='task.claimed'",
                    [ADVANCE_COOLDOWN_S + 1.0],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let fleet = BoundaryFleet::default();
        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_ne!(
            trace.outcome, "skipped",
            "Current must reach canonical advancement: {trace:?}"
        );
        assert_eq!(trace.card.as_deref(), Some("CURRENT"));
        assert_eq!(drive_events(&store, "advance.nudged"), 1);
        assert_eq!(drive_events(&store, "task.resumed"), 0);
        for _ in 0..3 {
            let trace = drive_lane(&state, &fleet, "lane").await;
            assert_eq!(trace.reason, "active-claim-current", "{trace:?}");
            assert!(trace.detail.contains("cooldown"), "{trace:?}");
        }
        assert_eq!(fleet.delivered.lock().unwrap().len(), 1);
        assert_eq!(drive_events(&store, "task.resume_suppressed"), 1);
    }

    #[tokio::test]
    async fn conflicting_exact_claims_are_given_to_the_model_not_a_human() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "FIRST", "doing", "agent", "code");
        drive_card(&store, "SECOND", "doing", "agent", "code");
        drive_claim(&store, "FIRST");
        drive_claim(&store, "SECOND");
        let fleet = BoundaryFleet::default();

        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.outcome, "claim-reconcile", "{trace:?}");
        assert!(
            trace.detail.contains("FIRST") && trace.detail.contains("SECOND"),
            "{trace:?}"
        );
        {
            let delivered = fleet.delivered.lock().unwrap();
            assert_eq!(delivered.len(), 1, "one stable reconciliation request");
            assert!(delivered[0].1.contains("FIRST") && delivered[0].1.contains("SECOND"));
            assert!(delivered[0].1.contains("not a human decision"));
            assert!(delivered[0].1.contains("Keep exactly one"));
        }
        assert_eq!(drive_events(&store, "task.resumed"), 0);
        assert_eq!(drive_events(&store, "task.claim_reconcile_requested"), 1);

        let repeated = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(repeated.reason, "claim-reconcile-cooldown", "{repeated:?}");
        assert_eq!(
            fleet.delivered.lock().unwrap().len(),
            1,
            "cooldown prevents duplicate queue rows"
        );
        assert_eq!(drive_events(&store, "task.claim_reconcile_requested"), 1);

        store
            .write(|conn| {
                conn.execute(
                    "UPDATE session_events SET ts=ts-?1 WHERE session='lane'",
                    [CLAIM_RECONCILE_BASE_S + 1.0],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let retried = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(retried.outcome, "claim-reconcile", "{retried:?}");
        assert_eq!(
            fleet.delivered.lock().unwrap().len(),
            2,
            "an unresolved conflict is retried after its backoff"
        );
        assert_eq!(drive_events(&store, "task.claim_reconcile_requested"), 2);
    }

    #[tokio::test]
    async fn stopped_worker_is_woken_to_reconcile_conflicting_claims() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "FIRST", "doing", "agent", "code");
        drive_card(&store, "SECOND", "doing", "agent", "code");
        drive_claim(&store, "FIRST");
        drive_claim(&store, "SECOND");
        let fleet = BoundaryFleet::default();
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        fleet
            .boundary
            .store(false, std::sync::atomic::Ordering::SeqCst);

        assert_eq!(
            exact_resume_card(&store.read().unwrap(), "lane").unwrap(),
            None,
            "a conflict has no singular launch card; it is not a launch error"
        );
        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.outcome, "claim-reconcile", "{trace:?}");
        assert_eq!(fleet.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(fleet.delivered.lock().unwrap().len(), 1);
        assert_eq!(drive_events(&store, "task.claim_reconcile_requested"), 1);
    }

    #[tokio::test]
    async fn failed_claim_reconciliation_delivery_retries_next_tick() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "FIRST", "doing", "agent", "code");
        drive_card(&store, "SECOND", "doing", "agent", "code");
        drive_claim(&store, "FIRST");
        drive_claim(&store, "SECOND");
        let fleet = BoundaryFleet::default();
        *fleet.delivery_error.lock().unwrap() = Some("queue offline".into());

        let failed = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(
            failed.reason, "claim-reconcile-delivery-failed",
            "{failed:?}"
        );
        assert_eq!(drive_events(&store, "task.claim_reconcile_requested"), 0);
        assert_eq!(drive_events(&store, "task.claim_reconcile_failed"), 1);

        *fleet.delivery_error.lock().unwrap() = None;
        let retried = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(retried.outcome, "claim-reconcile", "{retried:?}");
        assert_eq!(fleet.delivered.lock().unwrap().len(), 1);
        assert_eq!(drive_events(&store, "task.claim_reconcile_requested"), 1);
    }

    #[tokio::test]
    async fn active_worker_does_not_receive_a_duplicate_resume_delivery() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "ACTIVE", "doing", "agent", "code");
        drive_claim(&store, "ACTIVE");
        let fleet = BoundaryFleet::default();
        fleet
            .boundary
            .store(false, std::sync::atomic::Ordering::SeqCst);

        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.reason, "mid-turn", "{trace:?}");
        assert!(fleet.delivered.lock().unwrap().is_empty());
        assert_eq!(drive_events(&store, "task.resumed"), 0);
    }

    #[tokio::test]
    async fn live_child_restores_its_exact_parked_todo_claim_without_redelivery() {
        let (_dir, state, store) = drive_state();
        // Exact live specimen: the parent claimed the task, then parked the
        // row in To Do while a delegated agent kept running.
        drive_card(&store, "CHILD-1", "todo", "agent", "code");
        drive_claim(&store, "CHILD-1");
        let fleet = BoundaryFleet::default();
        fleet
            .boundary
            .store(false, std::sync::atomic::Ordering::SeqCst);
        fleet
            .active_child
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.reason, "active-child-claim-restored", "{trace:?}");
        assert_eq!(trace.card.as_deref(), Some("CHILD-1"));
        assert_eq!(drive_status(&store, "CHILD-1"), "doing");
        assert_eq!(drive_events(&store, "task.claimed"), 2);
        assert!(fleet.delivered.lock().unwrap().is_empty());

        // The next tick observes the now-correct Doing state and is a no-op.
        let repeated = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(
            repeated.reason, "active-child-claim-current",
            "{repeated:?}"
        );
        assert_eq!(drive_events(&store, "task.claimed"), 2);
    }

    #[tokio::test]
    async fn live_child_never_revives_a_prior_task_across_a_newer_cardless_turn() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "OLD-1", "todo", "agent", "code");
        drive_claim(&store, "OLD-1");
        store
            .write(|conn| {
                conn.execute(
                    "INSERT INTO session_events (ts,session,type,data,source) \
                 VALUES (?1,'lane','task.cardless',?2,'prompt-capture')",
                    rusqlite::params![
                        now_f64() + 0.001,
                        json!({"reason": "informational-query"}).to_string(),
                    ],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let fleet = BoundaryFleet::default();
        fleet
            .boundary
            .store(false, std::sync::atomic::Ordering::SeqCst);
        fleet
            .active_child
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.reason, "mid-turn", "{trace:?}");
        assert_eq!(drive_status(&store, "OLD-1"), "todo");
        assert_eq!(drive_events(&store, "task.claimed"), 1);
    }

    #[tokio::test]
    async fn resume_delivery_failure_keeps_exact_claim_for_truthful_retry() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "RETRY", "doing", "agent", "code");
        drive_claim(&store, "RETRY");
        let fleet = BoundaryFleet::default();
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        *fleet.delivery_error.lock().unwrap() = Some("worker vanished before queue insert".into());

        let failed = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(failed.reason, "resume-delivery-failed", "{failed:?}");
        assert_eq!(drive_status(&store, "RETRY"), "doing");
        assert_eq!(drive_events(&store, "task.claimed"), 1);
        assert_eq!(drive_events(&store, "task.resume_failed"), 1);
        assert_eq!(drive_events(&store, "task.resumed"), 0);
        assert!(fleet.delivered.lock().unwrap().is_empty());

        *fleet.delivery_error.lock().unwrap() = None;
        let retried = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(retried.outcome, "resumed", "{retried:?}");
        assert_eq!(retried.card.as_deref(), Some("RETRY"));
        assert_eq!(
            drive_events(&store, "task.claimed"),
            1,
            "retry must preserve the old claim"
        );
        assert_eq!(drive_events(&store, "task.resumed"), 1);
    }

    #[tokio::test]
    async fn a_new_worker_generation_gets_exactly_one_new_recovery_delivery() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "RESTART", "doing", "agent", "code");
        drive_claim(&store, "RESTART");
        let fleet = BoundaryFleet::default();
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);

        let first = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(first.outcome, "resumed", "{first:?}");
        assert_eq!(fleet.delivered.lock().unwrap().len(), 1);

        // This durable lifecycle event is emitted by the canonical launcher in
        // production. It is the causal boundary, so a worker restart recovers
        // the same Doing card once even across a server-process restart.
        drive_started(&store);
        let restarted = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(restarted.outcome, "resumed", "{restarted:?}");
        assert_eq!(fleet.delivered.lock().unwrap().len(), 2);
        assert_eq!(drive_events(&store, "task.resumed"), 2);

        let repeated = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(repeated.reason, "active-claim-current", "{repeated:?}");
        assert_eq!(fleet.delivered.lock().unwrap().len(), 2);
        assert_eq!(drive_events(&store, "task.resumed"), 2);
    }

    #[tokio::test]
    async fn startup_and_board_drive_share_one_durable_resume_per_generation_and_retry_failure() {
        use crate::api::session_verbs as sv;
        let (dir, state, store) = drive_state();
        let _home = crate::api::settings::test_env::set_home(dir.path());
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("lane.env"),
            format!("CC_DIR=\"{}\"\nCC_ISOLATED=0\nCC_AUTO_PICKUP=1\n", dir.path().display()),
        )
        .unwrap();
        drive_card(&store, "ATE-92", "doing", "agent", "code");
        drive_claim(&store, "ATE-92");
        let context = sv::StructuredResumeContext {
            session: "lane".into(),
            card: Some("ATE-92".into()),
            cwd: dir.path().to_string_lossy().into(),
        };
        for generation_number in 1..=2 {
            let token = format!("swap-{generation_number}");
            let pending = json!({"cc_cwd": context.cwd, "pending_structured_resume": 1,
                "pending_structured_resume_context": &context, "pending_structured_resume_token": token});
            let meta_path = sessions.join("lane.meta.json");
            // Use the same meta path shape as the launcher.
            std::fs::write(&meta_path, pending.to_string()).unwrap();
            let start_data = json!({"resume_context": &context, "resume_token": token, "resume_reason": "provider swap"}).to_string();
            store.write(move |conn| {
                conn.execute("INSERT INTO session_events(ts,session,type,data) VALUES (?1,'lane','session.started',?2)",
                    rusqlite::params![now_f64(), start_data])?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            }).unwrap();
            let generation: i64 = store
                .read()
                .unwrap()
                .query_row(
                    "SELECT MAX(id) FROM session_events WHERE type='session.started'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let Resume::Claim {
                prompt,
                delivery_id,
                ..
            } = select_resume(&store.read().unwrap(), "lane", now_f64(), false)
            else {
                panic!("new generation needs recovery")
            };
            assert!(prompt.contains(&context.cwd) && prompt.contains("amux board show ATE-92"));
            assert!(!prompt.contains("board ls --session") && !prompt.contains(".amux/logs"));
            if generation_number == 1 {
                store.write(|conn| { conn.execute_batch("CREATE TRIGGER refuse_resume BEFORE INSERT ON steering_queue BEGIN SELECT RAISE(ABORT,'injected queue failure'); END;")?;
                    Ok(crate::db::WriteOutcome { applied: true, events: vec![] }) }).unwrap();
                assert!(sv::enqueue_generation_resume(
                    &state,
                    &context,
                    generation,
                    "provider swap"
                )
                .await
                .is_err());
                assert_eq!(
                    std::fs::read_to_string(&meta_path).unwrap(),
                    pending.to_string()
                );
                assert_eq!(drive_events(&store, "task.resumed"), 0);
                store
                    .write(|conn| {
                        conn.execute_batch("DROP TRIGGER refuse_resume;")?;
                        Ok(crate::db::WriteOutcome {
                            applied: true,
                            events: vec![],
                        })
                    })
                    .unwrap();
            }
            // Startup and a board tick selected before either producer commits.
            let (startup, board) = tokio::join!(
                sv::enqueue_generation_resume(&state, &context, generation, "provider swap"),
                sv::steer_enqueue_idempotent_report(
                    &state,
                    "lane",
                    &prompt,
                    sv::BOARD_DRIVE_GUARD,
                    "",
                    &delivery_id
                ),
            );
            let startup = startup.unwrap();
            let board = board.unwrap();
            assert_eq!(startup.id, board.id);
            assert_ne!(
                startup.disposition == sv::StableEnqueueDisposition::New,
                board.disposition == sv::StableEnqueueDisposition::New
            );
            let queued: i64 = store
                .read()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM steering_queue WHERE id=?1",
                    [&delivery_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(queued, 1);
            let accepted: Value =
                serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
            assert!(
                accepted.get("pending_structured_resume_context").is_none(),
                "accepted queue commit consumes only its own pending token: {accepted}"
            );
            for _ in 0..3 {
                let again =
                    sv::enqueue_generation_resume(&state, &context, generation, "provider swap")
                        .await
                        .unwrap();
                assert_eq!(
                    again.disposition,
                    sv::StableEnqueueDisposition::AlreadyQueued
                );
                assert!(matches!(
                    select_resume(&store.read().unwrap(), "lane", now_f64(), false),
                    Resume::Current { .. }
                ));
            }
            // Persist delivery, then reopen the DB to simulate a server/model
            // process losing every in-memory receipt.
            let delivered_id = delivery_id.clone();
            store.write(move |conn| {
                conn.execute("INSERT INTO steering_history(id,session,text,queued_at,delivered_at) SELECT id,session,text,queued_at,?1 FROM steering_queue WHERE id=?2", rusqlite::params![now_f64(), delivered_id])?;
                conn.execute("DELETE FROM steering_queue WHERE id=?1", [&delivered_id])?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            }).unwrap();
            let mut reopened_state = state.clone();
            reopened_state.store =
                std::sync::Arc::new(crate::db::Store::open(&dir.path().join("drive.db")).unwrap());
            let recovered = sv::enqueue_generation_resume(
                &reopened_state,
                &context,
                generation,
                "provider swap",
            )
            .await
            .unwrap();
            assert_eq!(
                recovered.disposition,
                sv::StableEnqueueDisposition::AlreadyDelivered
            );
            assert_eq!(drive_events(&store, "task.resumed"), generation_number);
        }
    }

    #[tokio::test]
    async fn crash_after_durable_enqueue_recovers_receipt_without_redelivery() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "CRASH", "doing", "agent", "code");
        drive_claim(&store, "CRASH");
        let fleet = BoundaryFleet::default();
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        *fleet.resume_disposition.lock().unwrap() = Some(ResumeDelivery::AlreadyDelivered);

        // Simulate a prior process which durably committed/delivered the stable
        // steering id, then died before appending task.resumed. The retry must
        // restore that causal receipt without handing the prompt to the lane.
        let recovered = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(recovered.reason, "resume-commit-recovered", "{recovered:?}");
        assert!(fleet.delivered.lock().unwrap().is_empty());
        assert_eq!(drive_events(&store, "task.resumed"), 1);

        let repeated = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(repeated.reason, "active-claim-current", "{repeated:?}");
        assert!(fleet.delivered.lock().unwrap().is_empty());
        assert_eq!(drive_events(&store, "task.resumed"), 1);
    }

    #[tokio::test]
    async fn protected_exact_claims_never_wake_a_stopped_worker() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "WATCH", "doing", "agent", "watch");
        drive_card(&store, "EPIC", "doing", "agent", "epic");
        drive_card(&store, "HUMAN", "doing", "human", "code");
        drive_card(&store, "TRIGGER", "doing", "agent", "code");
        drive_card(&store, "BLOCKED", "doing", "agent", "code");
        drive_card(&store, "DEP", "doing", "agent", "code");
        for id in ["WATCH", "EPIC", "HUMAN", "TRIGGER", "BLOCKED"] {
            drive_claim(&store, id);
        }
        store.write(|conn| {
            let now = now_f64() as i64;
            conn.execute("UPDATE issues SET source_ref='watch:condition', last_verified_at=?1 WHERE id='TRIGGER'", [now])?;
            conn.execute("UPDATE issues SET session='other' WHERE id='DEP'", [])?;
            conn.execute("UPDATE issues SET depends_on='[\"DEP\"]' WHERE id='BLOCKED'", [])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let fleet = BoundaryFleet::default();
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);

        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(
            trace.reason, "not-running-no-dispatchable-work",
            "{trace:?}"
        );
        assert_eq!(fleet.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(fleet.delivered.lock().unwrap().is_empty());
    }

    #[tokio::test]
    // See `auto_drain_starts_only_the_eligible_backlog_card_with_an_atomic_claim`.
    #[allow(clippy::await_holding_lock)]
    async fn backlog_delivery_failure_compensates_back_to_backlog() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        opt_in_backlog_dispatch(home.path(), "lane");
        std::env::remove_var(DISPATCH_BACKLOG_KEY);
        let (_dir, state, store) = drive_state();
        drive_card(&store, "BACKLOG-REFUSED", "backlog", "agent", "code");
        let fleet = BoundaryFleet::default();
        *fleet.delivery_error.lock().unwrap() = Some("steering target is archived".into());
        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.reason, "delivery-failed-released");
        assert_eq!(drive_status(&store, "BACKLOG-REFUSED"), "backlog");
        assert_eq!(drive_events(&store, "task.claimed"), 1);
        assert_eq!(drive_events(&store, "task.released"), 1);
        assert_eq!(drive_events(&store, "backlog.drained"), 0);
    }

    #[tokio::test]
    // See `auto_drain_starts_only_the_eligible_backlog_card_with_an_atomic_claim`.
    #[allow(clippy::await_holding_lock)]
    async fn blocked_todo_with_eligible_backlog_wakes_exact_backlog_card() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        opt_in_backlog_dispatch(home.path(), "lane");
        std::env::remove_var(DISPATCH_BACKLOG_KEY);
        let (_dir, state, store) = drive_state();
        drive_card(&store, "DEP", "doing", "agent", "code");
        drive_card(&store, "BLOCKED", "todo", "agent", "code");
        drive_card(&store, "BACKLOG", "backlog", "agent", "code");
        store
            .write(|conn| {
                conn.execute("UPDATE issues SET session='other' WHERE id='DEP'", [])?;
                conn.execute(
                    "UPDATE issues SET depends_on='[\"DEP\"]' WHERE id='BLOCKED'",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let fleet = BoundaryFleet::default();
        fleet
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.card.as_deref(), Some("BACKLOG"));
        assert_eq!(drive_status(&store, "BACKLOG"), "doing");
        assert_eq!(drive_status(&store, "BLOCKED"), "todo");
    }

    /// The live Tailspin topology: TSPIN-2459 was Doing while both its
    /// `blocked_on` text and TSPIN-2496 dependency said it could not proceed.
    /// It consumed WIP, appeared as current, and left independent queue work
    /// waiting for a human nudge. The sweep must durably park it first; the
    /// same tick can then dispatch eligible work without re-steering the block.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn blocked_tailspin_doing_is_parked_and_independent_work_keeps_draining() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        let (_dir, state, store) = drive_state();
        drive_card(&store, "TSPIN-2459", "doing", "agent", "code");
        drive_card(&store, "TSPIN-2496", "backlog", "agent", "code");
        drive_card(&store, "TSPIN-NEXT", "todo", "agent", "code");
        drive_claim(&store, "TSPIN-2459");
        store
            .write(|conn| {
                conn.execute(
                    "UPDATE issues SET depends_on='[\"TSPIN-2496\"]', \
                         blocked_on='writer stopped at cursor 429000 pending renewed clearance' \
                     WHERE id='TSPIN-2459'",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();

        // Defence in depth: even before the lifecycle writer runs, the stale
        // Doing label cannot hold WIP against independent work.
        let before = store.read().unwrap();
        assert_eq!(
            claimed(&select_pickup_with(&before, "lane", now_f64(), false)),
            Some("TSPIN-NEXT"),
            "an unfinished dependency must not consume the WIP slot"
        );
        drop(before);

        assert_eq!(normalize_blocked_doing(&state).await, 1);
        assert_eq!(drive_status(&store, "TSPIN-2459"), "backlog");
        assert_eq!(drive_events(&store, "task.blocked_normalized"), 1);

        let fleet = BoundaryFleet::default();
        let trace = drive_lane(&state, &fleet, "lane").await;
        assert_eq!(trace.outcome, "assigned", "{trace:?}");
        assert_eq!(trace.card.as_deref(), Some("TSPIN-NEXT"), "{trace:?}");
        assert_eq!(drive_status(&store, "TSPIN-NEXT"), "doing");
        assert_eq!(drive_status(&store, "TSPIN-2496"), "backlog");
        assert_eq!(
            drive_events(&store, "task.resumed"),
            0,
            "the stale blocked claim must not be resumed or advertised current"
        );
    }

    #[tokio::test]
    async fn stale_subagent_and_protected_work_never_wake_or_claim() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "STALE", "todo", "agent", "code");
        let busy = BoundaryFleet::default();
        busy.boundary
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(drive_lane(&state, &busy, "lane").await.reason, "mid-turn");
        assert_eq!(drive_status(&store, "STALE"), "todo");

        let (_dir, state, store) = drive_state();
        drive_card(&store, "HUMAN", "todo", "human", "code");
        drive_card(&store, "EPIC", "backlog", "agent", "epic");
        drive_card(&store, "WATCH", "todo", "agent", "watch");
        drive_card(&store, "TRIGGER", "backlog", "agent", "code");
        drive_card(&store, "DEP", "doing", "agent", "code");
        drive_card(&store, "BLOCKED", "todo", "agent", "code");
        store
            .write(|conn| {
                let now = now_f64() as i64;
                conn.execute(
                    "UPDATE issues SET source_ref='watch', last_verified_at=?1 WHERE id='TRIGGER'",
                    [now],
                )?;
                conn.execute("UPDATE issues SET session='other' WHERE id='DEP'", [])?;
                conn.execute(
                    "UPDATE issues SET depends_on='[\"DEP\"]' WHERE id='BLOCKED'",
                    [],
                )?;
                Ok(crate::db::WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
        let stopped = BoundaryFleet::default();
        stopped
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            drive_lane(&state, &stopped, "lane").await.reason,
            "not-running-no-dispatchable-work"
        );
        assert_eq!(stopped.starts.load(std::sync::atomic::Ordering::SeqCst), 0);

        // AMUX-4542: an isolated lane is skipped before the wake decision, so
        // a stopped isolated worker is never started for dispatch either.
        let isolated = BoundaryFleet::default();
        isolated
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        isolated
            .isolated
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            drive_lane(&state, &isolated, "lane").await.reason,
            "isolated"
        );
        assert_eq!(isolated.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        let opted = BoundaryFleet::default();
        opted
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        opted
            .enabled
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(drive_lane(&state, &opted, "lane").await.reason, "opted-out");
        // A lane whose board only records (AMUX_BOARD_STEERS off, the default)
        // is never started, claimed for or typed into, even with pickup on.
        let records = BoundaryFleet::default();
        records.running.store(false, std::sync::atomic::Ordering::SeqCst);
        records.steers.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(drive_lane(&state, &records, "lane").await.reason, "board-records-only");
        assert_eq!(records.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(records.delivered.lock().unwrap().is_empty(), "nothing typed into a records-only lane");
    }

    /// AMUX-4542. A RUNNING isolated lane at a turn boundary, with a claimable
    /// todo card, is skipped before any claim: no task.claimed event, nothing
    /// delivered, and the card is still todo. Before the fix every tick
    /// claimed, was refused by the delivery gate, and reverted (314 claims of
    /// desktop/DESKT-30 in one window).
    #[tokio::test]
    async fn an_isolated_lane_is_never_claimed_for_because_delivery_would_refuse_it() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "ISO", "todo", "agent", "code");
        let isolated = BoundaryFleet::default();
        isolated
            .isolated
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let trace = drive_lane(&state, &isolated, "lane").await;
        assert_eq!(trace.reason, "isolated", "{trace:?}");
        assert_eq!(
            drive_events(&store, "task.claimed"),
            0,
            "no claim to revert"
        );
        assert!(
            isolated.delivered.lock().unwrap().is_empty(),
            "nothing typed into an isolated lane"
        );
        let conn = store.read().unwrap();
        let status: String = conn
            .query_row("SELECT status FROM issues WHERE id='ISO'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "todo");

        // The control: the same lane NOT isolated claims and delivers.
        drop(conn);
        let ordinary = BoundaryFleet::default();
        let trace = drive_lane(&state, &ordinary, "lane").await;
        assert_eq!(drive_events(&store, "task.claimed"), 1, "{trace:?}");
        assert_eq!(ordinary.delivered.lock().unwrap().len(), 1, "{trace:?}");
    }

    #[tokio::test]
    async fn concurrent_tick_claims_once_and_model_provider_restart_uses_start_seam() {
        let (_dir, state, store) = drive_state();
        drive_card(&store, "RACE", "todo", "agent", "code");
        let one = BoundaryFleet::default();
        let two = BoundaryFleet::default();
        let (a, b) = tokio::join!(
            drive_lane(&state, &one, "lane"),
            drive_lane(&state, &two, "lane")
        );
        assert_eq!(
            [a.outcome, b.outcome]
                .iter()
                .filter(|v| **v == "assigned")
                .count(),
            1
        );
        assert_eq!(drive_events(&store, "task.claimed"), 1);
        assert_eq!(
            one.delivered.lock().unwrap().len() + two.delivered.lock().unwrap().len(),
            1
        );

        let (_dir, state, store) = drive_state();
        drive_card(&store, "RESTART", "todo", "agent", "code");
        let restart = BoundaryFleet::default();
        restart
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        restart
            .boundary
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            drive_lane(&state, &restart, "lane").await.card.as_deref(),
            Some("RESTART")
        );
        assert_eq!(restart.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[allow(clippy::too_many_arguments)]
    fn add_card(conn: &Connection, id: &str, session: &str, status: &str, title: &str, desc: &str) {
        let now = now_f64() as i64;
        conn.execute(
            "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type) \
             VALUES (?1,?2,?3,?4,?5,?6,?6,'agent','code')",
            rusqlite::params![id, title, desc, status, session, now],
        )
        .expect("insert");
    }

    fn tag(conn: &Connection, id: &str, t: &str, added_at: f64) {
        conn.execute(
            "INSERT INTO issue_tags (issue_id, tag, added_at) VALUES (?1,?2,?3)",
            rusqlite::params![id, t, added_at],
        )
        .expect("tag");
    }

    /// ATE-139 from MSG-68664: the owner's text went to the worker directly
    /// and the planner filed a card in the background. Pickup must not prompt
    /// the worker about work it already has. The same card from a WITHHELD
    /// message (force-adherence, delivery='board') is the delivery, so it
    /// must still dispatch. Covers the multi-card plan via task_ids.
    #[test]
    fn a_card_planned_from_a_delivered_message_is_documentation_not_a_pickup() {
        let conn = board_db();
        let desc = "SCOPE: x\n- [ ] do it";
        let card = |id: &str| {
            add_card(&conn, id, "lane", "todo", "Create SECOND.txt", desc);
            conn.execute(
                "UPDATE issues SET source='command', next_action='Write the file' WHERE id=?1",
                [id],
            )
            .unwrap();
        };
        let message = |card_id: &str, delivery: &str, delivered: bool, task_ids: &str| {
            conn.execute(
                "INSERT INTO cmd_history(text,type,session,ts,delivery,delivered_at,card_id,intake_result) \
                 VALUES ('Create SECOND.txt','user','lane',1,?1,?2,?3,?4)",
                rusqlite::params![
                    delivery,
                    delivered.then_some(1i64),
                    card_id,
                    format!("{{\"task_ids\":{task_ids}}}")
                ],
            )
            .unwrap();
        };

        card("WITHHELD-1");
        message("WITHHELD-1", "board", false, "[\"WITHHELD-1\"]");
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)),
            Some("WITHHELD-1"),
            "a withheld message's card is the delivery and must dispatch"
        );
        conn.execute("DELETE FROM issues WHERE id='WITHHELD-1'", []).unwrap();

        card("SENT-1");
        card("SENT-2");
        message("SENT-1", "direct", true, "[\"SENT-1\",\"SENT-2\"]");
        let pick = select_pickup_with(&conn, "lane", now_f64(), false);
        assert_eq!(
            claimed(&pick),
            None,
            "the worker already has this text; no pickup prompt: {pick:?}"
        );
        assert_eq!(eligible_todo_count(&conn, "lane", now_f64()), 0);
    }

    fn claimed(p: &Pickup) -> Option<&str> {
        match p {
            Pickup::Claim { card, .. } => Some(card),
            _ => None,
        }
    }

    // prose_dependency was removed (KISS simplification): cards with prose
    // references to other cards are now picked up normally. Structured
    // depends_on is the only dependency mechanism.

    #[test]
    fn stale_reclaim_cools_the_reclaimed_card_so_the_next_card_runs() {
        let conn = board_db();
        let now = now_f64();
        add_card(
            &conn,
            "BR-51",
            "byo-ray",
            "todo",
            "Reclaimed old card",
            "SCOPE: x",
        );
        add_card(
            &conn,
            "BR-142",
            "byo-ray",
            "todo",
            "Independent queued work",
            "SCOPE: y",
        );
        conn.execute("UPDATE issues SET pos=-100 WHERE id='BR-51'", [])
            .unwrap();
        assert_eq!(
            claimed(&select_pickup_with(&conn, "byo-ray", now, false)),
            Some("BR-51"),
            "control: without the reclaim event the old card wins"
        );
        conn.execute(
            "INSERT INTO session_events (ts,session,type,data) VALUES (?1,'byo-ray', \
            'pickup.reclaimed_stale','{\"issue\":\"BR-51\"}')",
            [now],
        )
        .unwrap();
        assert_eq!(eligible_todo_count(&conn, "byo-ray", now), 1);
        assert_eq!(
            claimed(&select_pickup_with(&conn, "byo-ray", now, false)),
            Some("BR-142"),
            "recovery must unblock different work, not immediately reclaim the same card"
        );
        let later = now + reclaim_cooldown_s() + 1.0;
        assert_eq!(eligible_todo_count(&conn, "byo-ray", later), 2);
        assert_eq!(
            claimed(&select_pickup_with(&conn, "byo-ray", later, false)),
            Some("BR-51"),
            "reclaimed work stays reachable after its bounded cooldown"
        );
    }

    // ---- pickup scoring (AMUX-3779) --------------------------------------

    /// Full-control insert for scoring tests: pick the type, creation time,
    /// board position and pin. Desc/title are the same non-junk shape the
    /// passing pickup tests use, so the refusal guards let the card through.
    #[allow(clippy::too_many_arguments)]
    fn add_full(
        conn: &Connection,
        id: &str,
        session: &str,
        status: &str,
        item_type: &str,
        created: i64,
        pos: f64,
        pinned: i64,
    ) {
        conn.execute(
            "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type,pos,pinned) \
             VALUES (?1, 'Work item ' || ?1, 'SCOPE: real work\n- [ ] do it', ?2,?3,?4,?4,'agent',?5,?6,?7)",
            rusqlite::params![id, status, session, created, item_type, pos, pinned],
        )
        .expect("insert full");
    }

    /// A non-terminal card in some OTHER lane that depends on `target` — counts
    /// toward `target`'s critical path without competing as a pickup candidate.
    fn add_dependent(conn: &Connection, id: &str, target: &str) {
        conn.execute(
            "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type,depends_on) \
             VALUES (?1,?1,'x','todo','other', 0, 0,'agent','code', ?2)",
            rusqlite::params![id, format!("[\"{target}\"]")],
        )
        .expect("insert dependent");
    }

    #[test]
    fn scoring_picks_the_oldest_todo_not_the_newest() {
        // Default (scoring on). Legacy pos-order would pick the newest card,
        // which sits at the top of the column; scoring surfaces the starved one.
        let conn = board_db();
        let now = 1_000_000.0;
        add_full(
            &conn,
            "OLD",
            "lane",
            "todo",
            "code",
            now as i64 - 3 * 86400,
            -1024.0,
            0,
        );
        add_full(
            &conn, "NEW", "lane", "todo", "code", now as i64, -99999.0, 0,
        ); // topmost pos
        let p = select_pickup_with(&conn, "lane", now, false);
        assert_eq!(
            claimed(&p),
            Some("OLD"),
            "the 3-day-old card must be worked before the fresh one"
        );
    }

    #[test]
    fn a_pinned_todo_leads_regardless_of_age() {
        let conn = board_db();
        let now = 1_000_000.0;
        add_full(
            &conn,
            "OLD",
            "lane",
            "todo",
            "code",
            now as i64 - 5 * 86400,
            -1024.0,
            0,
        );
        add_full(&conn, "PIN", "lane", "todo", "code", now as i64, -50.0, 1); // pinned, fresh
        let p = select_pickup_with(&conn, "lane", now, false);
        assert_eq!(
            claimed(&p),
            Some("PIN"),
            "a pinned card is the hard human override"
        );
    }

    #[test]
    fn a_pinned_backlog_card_drains_before_an_older_unpinned_one() {
        // The scored TODO pickup already honors pin; this pins the BACKLOG drain
        // order, which bypasses scoring and was strict FIFO by age. A human who
        // pins a backlog task expects the lane to promote THAT one first when it
        // drains its backlog, not the oldest by accident (AMUX-4498 follow-up).
        let conn = board_db();
        let now = 1_000_000.0;
        add_full(
            &conn,
            "OLDB",
            "lane",
            "backlog",
            "code",
            now as i64 - 5 * 86400,
            0.0,
            0,
        );
        add_full(&conn, "PINB", "lane", "backlog", "code", now as i64, 0.0, 1); // pinned, fresher
        let order = drainable_backlog_ids(&conn, "lane", now);
        assert_eq!(
            order.first().map(String::as_str),
            Some("PINB"),
            "a pinned backlog card must drain first, ahead of an older unpinned one: {order:?}"
        );
    }

    #[test]
    fn a_p0_tag_lifts_a_fresh_bug_over_an_older_chore() {
        let conn = board_db();
        let now = 1_000_000.0;
        add_full(
            &conn,
            "CHORE",
            "lane",
            "todo",
            "chore",
            now as i64 - 2 * 86400,
            -1024.0,
            0,
        );
        add_full(&conn, "BUG", "lane", "todo", "bug", now as i64, -50.0, 0);
        tag(&conn, "BUG", "p0", now);
        let p = select_pickup_with(&conn, "lane", now, false);
        assert_eq!(
            claimed(&p),
            Some("BUG"),
            "a fresh p0 bug must outrank a 2-day-old chore"
        );
    }

    #[test]
    fn dependents_lift_a_card_on_the_critical_path() {
        let conn = board_db();
        let now = 1_000_000.0;
        add_full(
            &conn, "PLAIN", "lane", "todo", "code", now as i64, -99999.0, 0,
        ); // topmost
        add_full(&conn, "DEP", "lane", "todo", "code", now as i64, -50.0, 0);
        add_dependent(&conn, "D1", "DEP");
        add_dependent(&conn, "D2", "DEP");
        let p = select_pickup_with(&conn, "lane", now, false);
        assert_eq!(
            claimed(&p),
            Some("DEP"),
            "the card two others depend on must lead"
        );
    }

    #[test]
    fn type_and_tag_weights_are_ordered() {
        assert!(type_weight("blocker") > type_weight("code"));
        assert!(type_weight("bug") > type_weight("doc"));
        assert_eq!(type_weight("chore"), 0);
        assert_eq!(
            type_weight("unknown-legacy"),
            6,
            "unknown defaults code-like"
        );
        assert!(tag_severity(&["p0".into()]) > tag_severity(&["p1".into()]));
        assert_eq!(tag_severity(&["nope".into()]), 0);
    }

    #[test]
    fn an_eligible_todo_is_selected_and_the_prompt_names_the_card() {
        let conn = board_db();
        add_card(
            &conn,
            "T-1",
            "lane",
            "todo",
            "Fix the parser",
            "SCOPE: real work\n- [ ] do it",
        );
        let p = select_pickup_with(&conn, "lane", now_f64(), false);
        assert_eq!(claimed(&p), Some("T-1"), "an eligible todo must be claimed");
        let Pickup::Claim { prompt, .. } = &p else {
            unreachable!()
        };
        assert!(
            prompt.contains("T-1"),
            "the prompt must name the card id: {prompt}"
        );
    }

    /// AC-223, hit three times in one session by two different lanes. A card
    /// marked needs:you is BLOCKED ON A HUMAN; handing it to an agent is handing
    /// out a decision its owner has not made.
    #[test]
    fn a_needs_you_card_is_never_picked_up() {
        for t in ["needs:you", "needs:you:decision", "NEEDS:YOU"] {
            let conn = board_db();
            add_card(
                &conn,
                "T-1",
                "lane",
                "todo",
                "Ask the owner about pricing",
                "SCOPE: x\n- [ ] y",
            );
            tag(&conn, "T-1", t, now_f64());
            let p = select_pickup_with(&conn, "lane", now_f64(), false);
            assert!(
                claimed(&p).is_none(),
                "{t} must exempt the card from pickup"
            );
            assert_eq!(
                eligible_todo_count(&conn, "lane", 1_000_000.0),
                0,
                "{t} must not count as eligible"
            );
        }
    }

    /// AMUX-3006 (owner: "fix the backlog thing so it drives on its own"). A lane
    /// holding ONLY backlog with nothing dispatchable in todo is the idle-drain
    /// case — board-drive dispatches `todo`, so that queue never moves on its own.
    /// The discriminator is the drain INPUTS: backlog candidates exist AND
    /// eligible_todo_count is 0. A lane with a todo is dispatched, not drained.
    /// AF-516 — a card BLOCKED with a named cause must not be drained.
    ///
    /// `amux board block <ID> --on <cause>` sets `blocked_on` and deliberately
    /// leaves status alone ("so its lifecycle position survives"), and its own
    /// help promises the card is "Excluded from `amux board ready` until
    /// unblocked". `ready` honoured that field; the drain predicates did not, so
    /// backend's BACKE-3548 was claimed and moved to `doing` with `blocked_on`
    /// still set. Two mechanisms disagreeing about the same field.
    ///
    /// Its own test, not appended to the drain-candidate test: fixtures added
    /// mid-body leak into that test's later assertions, which is how the first
    /// version of this cell broke an unrelated one.
    #[test]
    fn a_card_blocked_on_a_named_cause_is_not_drainable() {
        let conn = board_db();
        let now = now_f64();
        conn.execute(
            "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type,blocked_on) \
             VALUES ('BL-1','waiting on a peer reply','x','backlog','blk',?1,?1,'agent','code','mvs-infra: partition eviction')",
            rusqlite::params![now as i64],
        )
        .unwrap();
        let listed: Vec<String> = backlog_candidates(&conn, "blk", now as i64)
            .into_iter()
            .map(|c| c.0)
            .collect();
        assert!(
            listed.is_empty(),
            "the drain NUDGE offered a blocked card: {listed:?}"
        );
        let counted = backlog_nudge_population(&conn, "blk", now as i64)
            .unwrap()
            .len() as i64;
        assert_eq!(
            counted, 0,
            "the actual nudge denominator must exclude blocked cards too"
        );
        assert!(
            !should_drain_nudge(0, 0, counted, 0),
            "blocked-only backlog cannot trigger escalation"
        );
        assert!(
            drainable_backlog_ids(&conn, "blk", now).is_empty(),
            "the DRAIN itself offered a blocked card"
        );
        conn.execute("UPDATE issues SET due=date('now') WHERE id='BL-1'", [])
            .unwrap();
        let (due_promotions, due_total) = backlog_due_promotions(&conn);
        assert!(
            due_promotions.is_empty(),
            "an arrived date cannot overrule an unsatisfied external blocker: {due_promotions:?}"
        );
        assert_eq!(
            due_total, 0,
            "blocked work is not an eligible revisit candidate"
        );

        // THE CONTROL, and it is what keeps the clause from being a ban on
        // draining: an EMPTY blocked_on is the overwhelmingly common state — 413
        // of 438 backlog cards when measured — and must stay drainable. Without
        // it, excluding on `blocked_on IS NOT NULL` rather than `= ''` would
        // silence the entire drain and still pass the assertions above.
        conn.execute(
            "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type,blocked_on) \
             VALUES ('BL-2','ordinary parked work','x','backlog','blk',?1,?1,'agent','code','')",
            rusqlite::params![now as i64],
        )
        .unwrap();
        let listed: Vec<String> = backlog_candidates(&conn, "blk", now as i64)
            .into_iter()
            .map(|c| c.0)
            .collect();
        assert_eq!(
            listed,
            vec!["BL-2".to_string()],
            "an unblocked card must still drain"
        );
        assert_eq!(
            drainable_backlog_ids(&conn, "blk", now),
            vec!["BL-2".to_string()]
        );
    }

    /// AF-514. mixpeek-studio's MS-1331/MS-1314/MS-1275 each auto-drained 3+
    /// times a day: their real deferral horizon is weeks, but the only lever
    /// with any teeth (`source_ref` + a `last_verified_at` inside
    /// `SOURCE_REF_STALE_S`, 24h) capped what they could honestly express at
    /// a day, so they had to re-affirm daily and each affirmation cost a
    /// drain-and-re-park cycle. Measured on the live board before this: gating
    /// on `source_ref` (93% of backlog) or a future `due` (65%) would each
    /// silence most of the drain fleet-wide — a signal everything carries
    /// cannot mark anything. `defer:focused` is rare by construction instead:
    /// nothing sets it by default, so its own test does not need a "does this
    /// silence the drain" control the way `blocked_on`'s does — a tag is
    /// opt-in the same way `--on` naming a cause is.
    /// Owner, 2026-10-31: "tell the worker to capture the task in a issue and
    /// keep it there dont automatically flush it". A card in triage is offered
    /// by no drain, promotion, blocker review or backlog-triage nudge, and an
    /// isolated lane's hand-off leaves it; accepted, it is offered again.
    #[test]
    fn a_card_in_triage_stays_in_backlog_until_accepted() {
        let conn = board_db();
        let now = now_f64();
        // TB-1 is drainable; TB-3 is also promotable (its dependency TB-0 is
        // verified), so the promotion arm is checked on it.
        add_card(&conn, "TB-1", "lane", "backlog", "kept for later", "SCOPE: x");
        add_card(&conn, "TB-0", "lane", "verified", "the dependency", "SCOPE: x");
        add_card(&conn, "TB-3", "lane", "backlog", "waits on TB-0", "SCOPE: x");
        conn.execute("UPDATE issues SET created=?1 WHERE id='TB-1'", [now as i64 - BACKLOG_STALE_AGE_S - 3600]).unwrap();
        conn.execute("UPDATE issues SET depends_on='[\"TB-0\"]' WHERE id='TB-3'", []).unwrap();
        // Controls: before triage, each mechanism sees its card.
        assert!(drainable_backlog_ids(&conn, "lane", now).contains(&"TB-1".to_string()));
        assert_eq!(stale_backlog_candidates(&conn, "lane", now as i64).len(), 1);
        let promo = bs::get_issue(&conn, "TB-3").unwrap().unwrap();
        assert!(still_promotable(&conn, &promo, PromoteArm::DepsCleared), "control: TB-3's dependency is verified");
        tag(&conn, "TB-1", "triage", now);
        tag(&conn, "TB-3", "triage", now);
        let row = bs::get_issue(&conn, "TB-1").unwrap().unwrap();
        assert!(in_triage(&row));
        assert!(drainable_backlog_ids(&conn, "lane", now).is_empty(), "the drain never offers a card in triage (TB-1, TB-3)");
        assert!(stale_backlog_candidates(&conn, "lane", now as i64).is_empty(), "the backlog-triage nudge leaves it");
        let promo = bs::get_issue(&conn, "TB-3").unwrap().unwrap();
        assert!(!still_promotable(&conn, &promo, PromoteArm::DepsCleared), "no promotion arm moves it");
        assert!(blocker_recoveries(&conn, "lane").unwrap().iter().all(|r| r.card != "TB-1" && r.card != "TB-3"), "no blocker review asks about it");
        let moved = hand_off_isolated_cards(&conn, "lane", "other", now + 10.0 * 86400.0, now, "09:00").unwrap();
        assert!(!moved.contains(&"TB-1".to_string()), "an isolated lane's hand-off leaves it where the owner put it");
        // Accepted: offered again; TB-3, still in triage, is not.
        conn.execute("DELETE FROM issue_tags WHERE issue_id='TB-1' AND tag='triage'", []).unwrap();
        assert_eq!(drainable_backlog_ids(&conn, "lane", now), vec!["TB-1".to_string()]);
    }

    #[test]
    fn a_card_tagged_defer_focused_is_not_drainable_regardless_of_source_ref_or_due() {
        let conn = board_db();
        let now = now_f64();
        add_card(
            &conn,
            "MS-1",
            "studio",
            "backlog",
            "large focused turn",
            "SCOPE: x",
        );
        tag(&conn, "MS-1", "defer:focused", now);
        assert!(
            drainable_backlog_ids(&conn, "studio", now).is_empty(),
            "a defer:focused card must never be offered to the drain"
        );

        // THE POINT OF THIS CARD, pinned directly: neither existing lever
        // changes the verdict, because neither is what is excluding it.
        conn.execute(
            "UPDATE issues SET source_ref='not needed for weeks', last_verified_at=?1, \
             due=date('now') WHERE id='MS-1'",
            rusqlite::params![now as i64],
        )
        .unwrap();
        assert!(
            drainable_backlog_ids(&conn, "studio", now).is_empty(),
            "a fresh source_ref or an arrived due date must not override the tag"
        );

        // THE CONTROL: removing the tag (the only interface -- PATCH tags,
        // no new column) makes it drainable again, same as any ordinary card.
        // Also clears the fresh source_ref set above -- otherwise THAT lever
        // alone would still exclude it, and this cell would prove nothing
        // about the tag specifically.
        conn.execute("DELETE FROM issue_tags WHERE issue_id='MS-1'", [])
            .unwrap();
        conn.execute(
            "UPDATE issues SET source_ref='', last_verified_at=NULL WHERE id='MS-1'",
            [],
        )
        .unwrap();
        assert_eq!(
            drainable_backlog_ids(&conn, "studio", now),
            vec!["MS-1".to_string()],
            "clearing the tag must restore ordinary drain eligibility"
        );

        // AND A DIFFERENT TAG must not accidentally match -- this excludes an
        // exact tag, not a prefix the way needs:you% does, so a lane naming
        // something merely SIMILAR does not silently get the same exclusion.
        add_card(
            &conn,
            "MS-2",
            "studio",
            "backlog",
            "unrelated work",
            "SCOPE: x",
        );
        tag(&conn, "MS-2", "defer:focused-ish", now);
        assert_eq!(
            drainable_backlog_ids(&conn, "studio", now),
            vec!["MS-1".to_string(), "MS-2".to_string()],
            "a tag that merely starts with defer:focused must not match the exact exclusion"
        );
    }

    /// AMUX-4782: a claim event with no `.issue` must not stop the fleet.
    ///
    /// The dispatch predicate used to be a CORRELATED leading-wildcard LIKE over
    /// `session_events.data`, re-walked for every candidate row, per lane. On
    /// the live board that cost 3073ms for 117 candidates; the non-correlated
    /// `id NOT IN (SELECT json_extract(...))` form returned the identical rows
    /// in 227ms, of which 218ms was transport.
    ///
    /// The rewrite carries one hazard the LIKE did not have, and it is the
    /// reason this test exists rather than a benchmark. `x NOT IN (set)` is
    /// NULL, not TRUE, when the set contains a NULL. So a SINGLE malformed
    /// claim event whose data has no `.issue` would make the predicate reject
    /// EVERY card on EVERY lane, and board-drive would go quietly idle with a
    /// full queue. `json_extract(...) IS NOT NULL` inside the subquery is what
    /// makes that impossible, and deleting it must fail here.
    #[test]
    fn a_claim_event_without_an_issue_id_cannot_empty_the_dispatch_queue() {
        let conn = board_db();
        let now = now_f64();
        add_card(&conn, "GOOD-1", "lane", "todo", "dispatchable", "SCOPE: x");
        add_card(&conn, "GOOD-2", "lane", "todo", "dispatchable", "SCOPE: x");

        // Baseline: both cards are dispatchable with no claim events at all.
        assert_eq!(
            eligible_todo_count(&conn, "lane", now),
            2,
            "premise: both cards dispatchable before any event exists"
        );

        // A REAL claim removes exactly its own card, which pins that the
        // rewrite still does the job the LIKE was there to do.
        conn.execute(
            "INSERT INTO session_events (ts,session,type,data,source) \
             VALUES (?1,'lane','task.claimed','{\"issue\":\"GOOD-1\"}','test')",
            [now],
        )
        .unwrap();
        assert_eq!(
            eligible_todo_count(&conn, "lane", now),
            1,
            "a genuine claim must still exclude its own card"
        );

        // THE TRAP: an event of a matching type whose payload has no `issue`.
        // Under `NOT IN` with an unguarded subquery this yields NULL for every
        // row and the count collapses to 0.
        conn.execute(
            "INSERT INTO session_events (ts,session,type,data,source) \
             VALUES (?1,'lane','task.claimed','{\"note\":\"no issue field\"}','test')",
            [now],
        )
        .unwrap();
        assert_eq!(
            eligible_todo_count(&conn, "lane", now),
            1,
            "a malformed claim event must not reject every card; if this reads 0 the \
             `json_extract(...) IS NOT NULL` guard is gone and the fleet stops dispatching"
        );

        // Non-JSON data is the same hazard by a different route.
        conn.execute(
            "INSERT INTO session_events (ts,session,type,data,source) \
             VALUES (?1,'lane','task.claimed','not json at all','test')",
            [now],
        )
        .unwrap();
        assert_eq!(
            eligible_todo_count(&conn, "lane", now),
            1,
            "unparseable event data must not reject every card either"
        );
    }

    #[test]
    fn nudge_population_uses_dispatch_rules_and_discloses_display_truncation() {
        let conn = board_db();
        let now = now_f64() as i64;
        for i in 0..12 {
            add_card(
                &conn,
                &format!("READY-{i:02}"),
                "lane",
                "backlog",
                "ready",
                "SCOPE: x",
            );
        }
        for id in [
            "BLOCKED",
            "FRESH",
            "STALE",
            "CAPTURE",
            "HUMAN",
            "WATCH",
            "EPIC",
            "DEPENDENT",
            "CLAIMED",
        ] {
            add_card(&conn, id, "lane", "backlog", "parked", "SCOPE: x");
        }
        conn.execute("UPDATE issues SET blocked_on='waiting on peer', source_ref='condition', last_verified_at=0 WHERE id='BLOCKED'", []).unwrap();
        conn.execute(
            "UPDATE issues SET source_ref='condition', last_verified_at=?1 WHERE id='FRESH'",
            [now],
        )
        .unwrap();
        conn.execute(
            "UPDATE issues SET source_ref='condition', last_verified_at=?1 WHERE id='STALE'",
            [now - SOURCE_REF_STALE_S - 1],
        )
        .unwrap();
        conn.execute("UPDATE issues SET source='capture', source_ref='delivered', last_verified_at=0 WHERE id='CAPTURE'", []).unwrap();
        tag(&conn, "HUMAN", "needs:you", now as f64);
        conn.execute("UPDATE issues SET type='watch' WHERE id='WATCH'", [])
            .unwrap();
        conn.execute("UPDATE issues SET type='epic' WHERE id='EPIC'", [])
            .unwrap();
        conn.execute(
            "UPDATE issues SET depends_on='[\"MISSING\"]' WHERE id='DEPENDENT'",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO session_events (ts,session,type,data,source) VALUES (?1,'lane','task.claimed','{\"issue\":\"CLAIMED\"}','test')", [now as f64]).unwrap();
        let population = backlog_nudge_population(&conn, "lane", now).unwrap();
        let ids: Vec<_> = population.iter().map(|row| row.0.clone()).collect();
        assert_eq!(
            ids.len(),
            13,
            "12 ready plus one stale unblocked trigger: {ids:?}"
        );
        assert!(ids.contains(&"STALE".to_string()));
        assert!(ids
            .iter()
            .all(|id| id.starts_with("READY-") || id == "STALE"));
        assert_eq!(ids, drainable_backlog_ids(&conn, "lane", now as f64));
        let display = &population[..8];
        let text = backlog_drain_text(display, population.len() as i64);
        assert!(
            text.contains("13 drainable") && text.contains("5 more eligible card(s)"),
            "{text}"
        );
        assert!(should_drain_nudge(0, 0, population.len() as i64, 0));
    }

    // Callsite interest is process-wide, even with a thread-local subscriber.
    // Run log contracts alone so concurrent subscriber registration cannot hide
    // the diagnostic under test. Keep the production calls and every assertion.
    fn diagnostic_test_ran_in_child(test: &str) -> bool {
        if std::env::var("AMUX_BOARD_LOG_TEST_CHILD").as_deref() == Ok(test) {
            return false;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("AMUX_BOARD_LOG_TEST_CHILD", test)
            .output()
            .expect("run isolated board diagnostic contract");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("1 passed"),
            "diagnostic child did not run: {stdout}"
        );
        true
    }

    #[test]
    fn nudge_population_logs_exclusions_and_refuses_unreadable_input() {
        if diagnostic_test_ran_in_child("runtime_jobs::board_drive::tests::nudge_population_logs_exclusions_and_refuses_unreadable_input") {
            return;
        }
        #[derive(Clone)]
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let output = bytes.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || Sink(output.clone()))
            .finish();
        let conn = board_db();
        add_card(&conn, "READY", "lane", "backlog", "ready", "SCOPE: x");
        add_card(&conn, "PARKED", "lane", "backlog", "parked", "SCOPE: x");
        conn.execute(
            "UPDATE issues SET blocked_on='peer reply' WHERE id='PARKED'",
            [],
        )
        .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            assert_eq!(
                backlog_nudge_population(&conn, "lane", now_f64() as i64)
                    .unwrap()
                    .len(),
                1
            );
            assert!(backlog_nudge_population(
                &Connection::open_in_memory().unwrap(),
                "lane",
                now_f64() as i64
            )
            .is_err());
            // The population query itself works, but its dependency on tags does not.
            conn.execute("ALTER TABLE issue_tags RENAME TO unavailable_tags", [])
                .unwrap();
            assert!(backlog_nudge_population(&conn, "lane", now_f64() as i64).is_err());
        });
        let log = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(
            log.contains("backlog_nudge_population")
                && log.contains("measured=true")
                && log.contains("n_considered=2")
                && log.contains("eligible=1")
                && log.contains("excluded=1")
                && log.contains("listed=1"),
            "{log}"
        );
        assert!(
            log.contains("backlog_nudge_population_unmeasured")
                && log.contains("measured=false")
                && log.contains("why_unmeasured="),
            "{log}"
        );
    }

    #[test]
    fn delivered_capture_is_not_redispatched_after_its_trigger_ages() {
        let conn = board_db();
        add_card(
            &conn,
            "DELIVERED",
            "lane",
            "backlog",
            "Owner follow-up",
            "SCOPE: already delivered",
        );
        add_card(
            &conn,
            "ORDINARY",
            "lane",
            "backlog",
            "Independent work",
            "SCOPE: ready to dispatch",
        );
        conn.execute("UPDATE issues SET source='capture',source_ref='Already delivered; claim explicitly',last_verified_at=1 WHERE id='DELIVERED'", []).unwrap();
        assert_eq!(drainable_backlog_ids(&conn, "lane", now_f64()), vec!["ORDINARY".to_string()],
            "an aged observation must not replay a delivered owner prompt; ordinary backlog remains eligible");
    }

    #[test]
    fn a_lane_with_only_backlog_is_a_drain_candidate_a_lane_with_a_todo_is_not() {
        let conn = board_db();
        let now = now_f64();
        // The tailspin shape: fresh backlog, nothing in todo/doing.
        add_card(
            &conn,
            "B-1",
            "lane",
            "backlog",
            "fresh batch item one",
            "SCOPE: x",
        );
        add_card(
            &conn,
            "B-2",
            "lane",
            "backlog",
            "fresh batch item two",
            "SCOPE: x",
        );
        assert_eq!(
            eligible_todo_count(&conn, "lane", 1_000_000.0),
            0,
            "a backlog-only lane has nothing dispatchable — this is what makes it a drain, not a pickup"
        );
        let cands = backlog_candidates(&conn, "lane", now as i64);
        assert_eq!(
            cands.len(),
            2,
            "both backlog cards are drain candidates: {cands:?}"
        );
        let text = backlog_drain_text(&cands, 2);
        assert!(
            text.contains("idle") && text.contains("B-1") && text.contains("backlog"),
            "the drain prompt must name the stall and a concrete card: {text}"
        );

        // Control that proves the discriminator can fail: a todo card is
        // DISPATCHED (eligible > 0), so the lane is never in the drain branch.
        add_card(
            &conn,
            "T-1",
            "lane2",
            "todo",
            "actionable",
            "SCOPE: x\n- [ ] y",
        );
        assert!(
            eligible_todo_count(&conn, "lane2", 1_000_000.0) > 0,
            "a lane with a todo is dispatched by the normal path, not drained"
        );

        // CORRECTLY-PARKED backlog is NOT drainable (mixpeek-autopilot, AMUX-3006):
        // a standing tripwire (fires on a condition, no honest path to todo) and a
        // card armed on a FRESH (recently re-verified) source_ref trigger must NOT
        // appear as drain candidates — nudging them churns a compliant lane with no
        // exit but a false close. Add both to a fresh lane whose ONLY other cards
        // are parked. CH-1's last_verified_at is `now`, i.e. re-confirmed today.
        conn.execute(
            "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type) \
             VALUES ('TW-1','burn>=90% page watch','x','backlog','parked',?1,?1,'agent','tripwire')",
            rusqlite::params![now as i64],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type,source_ref,last_verified_at) \
             VALUES ('CH-1','chore blocked on a credential','x','backlog','parked',?1,?1,'agent','chore','clickhouse://blocked',?1)",
            rusqlite::params![now as i64],
        )
        .unwrap();
        let parked = backlog_candidates(&conn, "parked", now as i64);
        assert!(
            parked.is_empty(),
            "a tripwire and a FRESHLY-verified source_ref-triggered card are correctly parked, not drainable: {parked:?}"
        );

        // SOURCE_REF_STALE_S: a trigger nobody has re-checked in 24h+ is NOT a
        // live park — it must return as a drain candidate exactly like an
        // unset source_ref would (AMUX-2984 shape: a card sat 56 days behind a
        // `--trigger` nobody ever refreshed, invisible to this nudge the whole
        // time). CH-2 carries a source_ref but NO last_verified_at at all
        // (NULL — never even stamped once), which must count as stale, not live.
        conn.execute(
            "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type,source_ref) \
             VALUES ('CH-2','self-noted, not an external trigger','x','backlog','parked',?1,?1,'agent','chore','do this later when convenient')",
            rusqlite::params![now as i64],
        )
        .unwrap();
        let parked_with_stale = backlog_candidates(&conn, "parked", now as i64);
        assert_eq!(
            parked_with_stale.iter().map(|(id, _, _)| id.as_str()).collect::<Vec<_>>(),
            vec!["CH-2"],
            "a source_ref never re-verified must drain like an unset one, and CH-1/TW-1 must stay excluded: {parked_with_stale:?}"
        );
    }

    /// AMUX-3005: an EPIC is a container, not a work unit — its children carry
    /// the work — so it must never be dispatched (auto-picked) or drained. The
    /// epic AMUX-3005 was auto-claimed as if it were a task; `epic` now joins
    /// tripwire/watch in the exclusion. Control first (a `code` card on the same
    /// lane IS dispatchable) so the assertion cannot pass vacuously.
    #[test]
    fn an_epic_is_never_dispatched_or_drained() {
        let conn = board_db();
        let now = now_f64();
        // Control: a real code todo on the epic's lane IS dispatchable.
        add_card(
            &conn,
            "C-1",
            "elane",
            "todo",
            "real work",
            "SCOPE: x\n- [ ] y",
        );
        assert!(
            eligible_todo_count(&conn, "elane", 1_000_000.0) > 0,
            "control: a code todo must be dispatchable, or this test proves nothing"
        );
        // An epic in TODO is not dispatchable — the count ignores it, so the lane
        // is dispatched on C-1 alone, never handed the epic.
        conn.execute(
            "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type) \
             VALUES ('EP-1','[EPIC] command center','x','todo','elane',?1,?1,'agent','epic')",
            rusqlite::params![now as i64],
        )
        .unwrap();
        assert_eq!(
            eligible_todo_count(&conn, "elane", 1_000_000.0),
            1,
            "the epic must NOT add to the dispatchable count — only C-1 is"
        );
        // An epic in BACKLOG is not a drain candidate on an otherwise-empty lane.
        conn.execute(
            "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type) \
             VALUES ('EP-2','[EPIC] other','x','backlog','elane2',?1,?1,'agent','epic')",
            rusqlite::params![now as i64],
        )
        .unwrap();
        assert!(
            backlog_candidates(&conn, "elane2", now as i64).is_empty(),
            "an epic in backlog is a container, not drainable work"
        );
    }

    /// Resolution follows the existing type-specific verification boundary.
    #[test]
    fn dependencies_require_verified_completion_for_runtime_changes() {
        assert!(bs::dependency_is_resolved("done", "chore"));
        assert!(bs::dependency_is_resolved("done", "doc"));
        assert!(bs::dependency_is_resolved("verified", "code"));
        for item_type in ["code", "ops", "blocker", "tripwire"] {
            assert!(
                !bs::dependency_is_resolved("done", item_type),
                "{item_type} still needs verification"
            );
        }
        for status in ["doing", "review", "discarded", "quarantined", "backlog"] {
            assert!(
                !bs::dependency_is_resolved(status, "chore"),
                "{status} is not successful resolution"
            );
        }
    }

    #[test]
    fn backlog_promotes_only_when_every_dependency_is_terminal() {
        let conn = board_db();
        // Dependencies in the states that matter.
        let dep = |id: &str, status: &str| {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,type,updated,created) \
                 VALUES (?1,?1,?2,'me','agent','code',100,100)",
                rusqlite::params![id, status],
            )
            .expect("dep");
        };
        dep("A-done", "done");
        conn.execute("UPDATE issues SET type='chore' WHERE id='A-done'", [])
            .unwrap();
        dep("A-code-done", "done");
        dep("A-discarded", "discarded");
        dep("A-verified", "verified");
        dep("A-open", "doing");

        // Parked backlog cards of every shape (owner_type='agent').
        let parked = |id: &str, typ: &str, deps: &str| {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,type,depends_on,updated,created) \
                 VALUES (?1,?1,'backlog','me','agent',?2,?3,100,100)",
                rusqlite::params![id, typ, deps],
            )
            .expect("parked");
        };
        parked("P-all-terminal", "code", r#"["A-done","A-verified"]"#); // promote
        parked("P-unverified", "code", r#"["A-code-done"]"#);
        parked("P-discarded", "code", r#"["A-discarded"]"#);
        parked("P-one-open", "code", r#"["A-done","A-open"]"#); // NOT: one dep still open
        parked("P-missing", "code", r#"["A-done","GONE"]"#); // NOT: a dep resolves to nothing
        parked("W-watch", "watch", r#"["A-done"]"#); // NOT: dormant type
        parked("E-epic", "epic", r#"["A-verified"]"#); // NOT: container type
                                                       // A triggers-only park: NULL depends_on, terminal-deps irrelevant.
        conn.execute(
            "INSERT INTO issues (id,title,status,session,owner_type,type,updated,created) \
             VALUES ('P-nodeps','P-nodeps','backlog','me','agent','code',100,100)",
            [],
        )
        .unwrap();
        // A human's card with a completed dep — ethos rule 8, never swept.
        conn.execute(
            "INSERT INTO issues (id,title,status,session,owner_type,type,depends_on,updated,created) \
             VALUES ('H-1','H-1','backlog','me','human','code','[\"A-done\"]',100,100)",
            [],
        )
        .unwrap();

        let (got, _held) = backlog_dep_promotions(&conn, 1_000_000);
        let ids: std::collections::HashSet<&str> = got.iter().map(|(i, _)| i.as_str()).collect();

        assert!(
            ids.contains("P-all-terminal"),
            "all-terminal deps must promote: {ids:?}"
        );
        assert!(
            !ids.contains("P-unverified"),
            "done code has not been verified"
        );
        assert!(
            !ids.contains("P-discarded"),
            "discarded is not successful completion"
        );
        assert!(!ids.contains("P-one-open"), "one open dep must NOT promote");
        assert!(
            !ids.contains("P-missing"),
            "a missing dep must NOT promote (conservative)"
        );
        assert!(
            !ids.contains("W-watch"),
            "a watch is dormant — never promote"
        );
        assert!(
            !ids.contains("E-epic"),
            "an epic is a container — never promote"
        );
        assert!(
            !ids.contains("P-nodeps"),
            "a card with no depends_on is not dependency-parked"
        );
        assert!(
            !ids.contains("H-1"),
            "never re-activate a human's card (ethos rule 8)"
        );
        assert_eq!(ids.len(), 1, "exactly the one promotable card: {ids:?}");

        // The cleared deps ride along so the promotion log can name them.
        let (_, cleared) = got.iter().find(|(i, _)| i == "P-all-terminal").unwrap();
        assert_eq!(
            cleared.len(),
            2,
            "both cleared deps are reported for the log line"
        );
    }

    /// A card parked on a live `source_ref` trigger is NEVER promoted, even when
    /// every one of its `depends_on` is terminal — the trigger is the owner's own
    /// wake condition and outranks "deps done" (MG-1388, 2026-08-15: re-activated
    /// five times against explicit re-parks; ethos rule 8). The hold is COUNTED so
    /// it is visible in the drive report (ethos rule 4). A same-board control with
    /// terminal deps and NO trigger still promotes, so the guard is not vacuous.
    #[test]
    fn a_live_trigger_holds_a_card_even_when_its_deps_are_terminal() {
        let conn = board_db();
        conn.execute(
            "INSERT INTO issues (id,title,status,session,owner_type,type,updated,created) \
             VALUES ('A-done','A-done','verified','me','agent','code',100,100)",
            [],
        )
        .unwrap();
        // The MG-1388 shape: a terminal dep AND a live source_ref trigger, verified
        // by the owner within the last 24h.
        conn.execute(
            "INSERT INTO issues (id,title,status,session,owner_type,type,depends_on,source_ref,last_verified_at,updated,created) \
             VALUES ('T-armed','T-armed','backlog','me','agent','investigation','[\"A-done\"]',\
                     'some namespace holds both an archive- and a competitor-shaped collection',999_000,100,100)",
            [],
        )
        .unwrap();
        // The MB-53 shape: the same trigger, last verified 30 days ago -> promotes.
        conn.execute(
            "INSERT INTO issues (id,title,status,session,owner_type,type,depends_on,source_ref,last_verified_at,updated,created) \
             VALUES ('T-stale','T-stale','backlog','me','agent','investigation','[\"A-done\"]',\
                     'some namespace holds both an archive- and a competitor-shaped collection',100,100,100)",
            [],
        )
        .unwrap();
        // And a trigger that was NEVER verified -> promotes.
        conn.execute(
            "INSERT INTO issues (id,title,status,session,owner_type,type,depends_on,source_ref,updated,created) \
             VALUES ('T-never','T-never','backlog','me','agent','investigation','[\"A-done\"]',\
                     'some namespace holds both an archive- and a competitor-shaped collection',100,100)",
            [],
        )
        .unwrap();
        // Control: same terminal dep, NO trigger -> still promotes.
        conn.execute(
            "INSERT INTO issues (id,title,status,session,owner_type,type,depends_on,updated,created) \
             VALUES ('T-plain','T-plain','backlog','me','agent','code','[\"A-done\"]',100,100)",
            [],
        )
        .unwrap();
        // A whitespace-only source_ref is NOT a live trigger -> promotes.
        conn.execute(
            "INSERT INTO issues (id,title,status,session,owner_type,type,depends_on,source_ref,updated,created) \
             VALUES ('T-blank','T-blank','backlog','me','agent','code','[\"A-done\"]','   ',100,100)",
            [],
        )
        .unwrap();

        let (got, held) = backlog_dep_promotions(&conn, 1_000_000);
        let ids: std::collections::HashSet<&str> = got.iter().map(|(i, _)| i.as_str()).collect();
        assert!(
            !ids.contains("T-armed"),
            "a live-trigger park must NOT be promoted: {ids:?}"
        );
        assert!(
            ids.contains("T-stale"),
            "a trigger unverified for 30 days no longer holds a deps-cleared card (MB-53): {ids:?}"
        );
        assert!(
            ids.contains("T-never"),
            "a trigger that was never verified is not a live trigger (MB-53): {ids:?}"
        );
        assert!(
            ids.contains("T-plain"),
            "a no-trigger terminal-deps card still promotes (guard not vacuous): {ids:?}"
        );
        assert!(
            ids.contains("T-blank"),
            "a whitespace-only source_ref is not a live trigger: {ids:?}"
        );
        assert_eq!(
            held, 1,
            "exactly the one FRESH live-trigger card is counted as held"
        );
    }

    /// AMUX-3777: the HELD-CARD re-nag arm, which had NO coverage at all.
    ///
    /// Two arms emit `needsyou.renag`: one scans the lane's whole queue for the
    /// oldest stale ask, the other fires about the card the lane is CURRENTLY
    /// HOLDING. Both wrote `kind: "renag"`, so the ledger could not tell them
    /// apart — and the AMUX-3768 audit's empirical confirmation of this event
    /// type (0 during its dead window, 100 rows after the fix) was therefore a
    /// statement about the TYPE, not about either branch.
    ///
    /// Then the suite turned out to be no better than the ledger. Verified by
    /// mutation before writing this: replacing this arm's whole match with
    /// `None::<String>` — so it can never nudge — left all 78 board_drive tests
    /// GREEN. The branch could have been deleted outright and nothing would have
    /// said so.
    ///
    /// So this pins both halves: that the arm fires, and that it is now
    /// distinguishable from its sibling in the event data.
    #[test]
    fn the_held_card_renag_arm_fires_and_is_distinguishable_from_the_queue_scan_arm() {
        let conn = board_db();
        let now = now_f64();
        let stale = now - (needsyou_renag_days() + 2.0) * 86400.0;
        // The lane HOLDS this card (doing), it is tagged needs:you, and the ask
        // is older than the window. That is arm 2's precondition.
        add_card(
            &conn,
            "H-1",
            "lane",
            "doing",
            "held and unanswered",
            "SCOPE: x",
        );
        tag(&conn, "H-1", "needs:you", stale);

        // ARM 2 IS HEAVILY SHADOWED, which is why it had no coverage: the
        // queue-scan arm runs FIRST and its query selects ANY stale needs:you
        // card for the session — tag OR status, including cards in doing/review,
        // which is arm 2's entire population. It takes the OLDEST and returns.
        //
        // So arm 2 is reachable only through a narrow gap: the oldest pick is
        // inside its own dedupe window (so arm 1 falls through without
        // returning) while the HELD card is a different, un-nagged one. That is
        // this fixture. Discovered by writing the naive version first and
        // watching it hit arm 1 — variant 3 of random's taxonomy (an arm made
        // unreachable by an earlier one), found in the branch AMUX-3768 flagged
        // as uncountable.
        add_card(
            &conn,
            "A-0",
            "lane",
            "needsyou",
            "older, already nagged",
            "SCOPE: x",
        );
        tag(&conn, "A-0", "needs:you", stale - 86400.0);
        conn.execute(
            "INSERT INTO session_events (ts,session,type,data,source) \
             VALUES (?1,'lane','needsyou.renag','{\"issue\": \"A-0\"}','board-drive')",
            // 30 MINUTES, NOT 10. A `needsyou.renag` row is read by TWO
            // clocks: the per-card dedupe (3 days) and the PER-LANE advance
            // cooldown (15 min, which counts this type). At 10 minutes the
            // fixture tripped the cooldown and `select_advance` returned early,
            // so the test failed for a reason that had nothing to do with the
            // arm under test. 30 minutes is outside the cooldown and well
            // inside the dedupe window, which is the state being modelled.
            rusqlite::params![now - 1800.0],
        )
        .expect("dedupe the older pick");

        let Advance::Nudge { kind, card, .. } = select_advance(&conn, "lane", &[], now) else {
            panic!("a held needs:you card past the window must re-nag");
        };
        assert_eq!(
            card, "H-1",
            "the deduped older card must not be the one nudged about"
        );
        assert_eq!(
            kind, "renag-held",
            "the held-card arm must be distinguishable in the ledger from the queue scan — \
             sharing `renag` is what made its fire count uncountable"
        );

        // CONTROL: inside the window it must NOT nudge, or the assertion above
        // is just "any held needs:you card nudges" and the staleness gate is
        // untested.
        let conn2 = board_db();
        add_card(
            &conn2,
            "H-2",
            "lane",
            "doing",
            "held, asked recently",
            "SCOPE: x",
        );
        tag(&conn2, "H-2", "needs:you", now - 3600.0);
        assert!(
            matches!(
                select_advance(&conn2, "lane", &[], now),
                Advance::None {
                    reason: "needsyou",
                    ..
                }
            ),
            "a fresh ask is the human's to answer, not a lane to nag"
        );
    }

    /// A card parked by the DOCUMENTED transition — core's `Doing -> NeedsYou`,
    /// "stuck on the user, with the exact question" — carries the `needsyou`
    /// STATUS and, historically, no tag. The re-nag JOINed `issue_tags`, so it
    /// could not see that card; the same status also kept it out of auto-pickup
    /// (`status='todo'`) and out of the advance path (`doing`/`review`). Nothing
    /// handed it out and nothing brought it back, so taking the sanctioned exit
    /// was strictly worse than leaving the card in `todo`.
    ///
    /// Measured on the live board 2026-08-11: 23 of 38 open `needsyou` cards
    /// carried no tag, across six sessions, the oldest four days silent.
    #[test]
    fn a_status_only_needsyou_card_still_re_nags() {
        let conn = board_db();
        let now = now_f64();
        add_card(
            &conn,
            "N-1",
            "lane",
            "needsyou",
            "Ask the owner about pricing",
            "SCOPE: x",
        );
        // No tag(): status alone, which is the whole point of the case.
        let old = (now - 5.0 * 86400.0) as i64;
        conn.execute(
            "UPDATE issues SET updated=?1 WHERE id='N-1'",
            rusqlite::params![old],
        )
        .expect("age the ask");
        match select_advance(&conn, "lane", &[], now) {
            Advance::Nudge { card, kind, .. } => {
                assert_eq!(card, "N-1");
                assert_eq!(kind, "renag", "a 5-day-old unanswered ask must re-nag");
            }
            Advance::None { reason, detail } => {
                panic!("status-only needsyou never re-nagged: {reason} / {detail}")
            }
        }
    }

    /// The control that proves the test above can fail: the ONLY thing separating
    /// a fire from a no-fire is the age of the ask, so a green result cannot be
    /// coming from the query matching everything.
    #[test]
    fn a_fresh_status_only_needsyou_card_does_not_re_nag() {
        let conn = board_db();
        let now = now_f64();
        add_card(
            &conn,
            "N-1",
            "lane",
            "needsyou",
            "Ask the owner about pricing",
            "SCOPE: x",
        );
        let recent = (now - 3600.0) as i64;
        conn.execute(
            "UPDATE issues SET updated=?1 WHERE id='N-1'",
            rusqlite::params![recent],
        )
        .expect("freshen");
        assert!(
            !matches!(
                select_advance(&conn, "lane", &[], now),
                Advance::Nudge { kind: "renag", .. }
            ),
            "an ask made an hour ago is not stale and must not re-nag"
        );
    }

    /// The tagged path keeps its own clock. `issue_tags.added_at` is the ask
    /// time, NOT `issues.updated` — AC-178: `updated` is last-touch, so the
    /// cards carrying the most commentary were exactly the ones whose stale-ask
    /// check could never fire. Widening the query to status-only cards must not
    /// quietly demote the tagged ones onto the worse clock.
    #[test]
    fn a_tagged_ask_ages_from_the_tag_not_the_row() {
        let conn = board_db();
        let now = now_f64();
        add_card(
            &conn,
            "N-1",
            "lane",
            "todo",
            "Ask the owner about pricing",
            "SCOPE: x",
        );
        tag(&conn, "N-1", "needs:you", now - 5.0 * 86400.0);
        // Touched a minute ago — under `updated` this ask would look brand new.
        conn.execute(
            "UPDATE issues SET updated=?1 WHERE id='N-1'",
            rusqlite::params![(now - 60.0) as i64],
        )
        .expect("touch");
        assert!(
            matches!(
                select_advance(&conn, "lane", &[], now),
                Advance::Nudge { kind: "renag", .. }
            ),
            "a 5-day-old TAG on a freshly-touched row must still re-nag"
        );
    }

    /// The view must share the predicate of the mechanism it describes: the
    /// trace's `eligible_todos` and the selector must agree on every card.
    #[test]
    fn the_trace_count_agrees_with_the_selector() {
        let conn = board_db();
        add_card(&conn, "T-1", "lane", "todo", "real", "SCOPE: x\n- [ ] y");
        add_card(
            &conn,
            "T-2",
            "lane",
            "todo",
            "also real",
            "SCOPE: x\n- [ ] y",
        );
        add_card(&conn, "T-3", "lane", "todo", "human", "SCOPE: x\n- [ ] y");
        tag(&conn, "T-3", "needs:you", now_f64());
        conn.execute("UPDATE issues SET archived=1 WHERE id='T-2'", [])
            .expect("archive");
        assert_eq!(eligible_todo_count(&conn, "lane", 1_000_000.0), 1);
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)),
            Some("T-1")
        );
    }

    /// AMUX-2983 (gtm-videos): the auto-pickup claimed GV-648 while it was
    /// already `done`, because select_pickup drops its connection and the
    /// unconditional `SET status='doing'` claim would REOPEN a closed card and
    /// dispatch "work it now" — re-running finished, non-idempotent work. The
    /// compare-and-swap (`AND status='todo'`) must refuse the claim AND leave
    /// the card untouched. Needs a real Store (write path), not board_db().
    #[tokio::test]
    async fn claim_refuses_a_closed_card_and_does_not_reopen_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        let state = crate::api::AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let ins = |id: &str, status: &str| {
            let (id, status) = (id.to_string(), status.to_string());
            store
                .write(move |conn| {
                    conn.execute(
                        "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type) \
                         VALUES (?1,'t','',?2,'lane',100,100,'agent','code')",
                        rusqlite::params![id, status],
                    )?;
                    Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
                })
                .unwrap();
        };
        let status_of = |id: &str| -> String {
            store
                .read()
                .unwrap()
                .query_row("SELECT status FROM issues WHERE id=?1", [id], |r| r.get(0))
                .unwrap()
        };
        // The GV-648 shape: a DONE card. The claim must refuse and not reopen.
        ins("GV-1", "done");
        assert!(
            !claim_card(&state, "lane", "GV-1").await,
            "claiming a done card must return false"
        );
        assert_eq!(
            status_of("GV-1"),
            "done",
            "a done card must NOT be reopened to 'doing'"
        );
        // The control that proves the swap can succeed: a real todo claims.
        ins("T-1", "todo");
        assert!(
            claim_card(&state, "lane", "T-1").await,
            "a todo card claims"
        );
        assert_eq!(status_of("T-1"), "doing");
        // And a second claim of the now-doing card refuses (idempotent).
        assert!(
            !claim_card(&state, "lane", "T-1").await,
            "re-claiming a doing card must refuse"
        );
    }

    /// AMUX-3450: the CLI help always promised "claim a todo/backlog card";
    /// the server refused backlog, and a peer's handover (AF-127) relied on
    /// the promise. The MANUAL claim path (`claim_card_from` "backlog") takes
    /// a parked card; the auto-pickup path (`claim_card` = "todo") must still
    /// REFUSE one, because parking a card todo->backlog mid-race is exactly
    /// how an owner defeats a racing pickup — widening that CAS would let
    /// pickup steal deliberately parked work.
    #[tokio::test]
    async fn backlog_claims_manually_but_never_via_the_todo_cas() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        let state = crate::api::AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        store
            .write(move |conn| {
                conn.execute(
                    "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type) \
                     VALUES ('B-1','t','','backlog','lane',100,100,'agent','code')",
                    [],
                )?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .unwrap();
        let read_row = |col: &str| -> String {
            store
                .read()
                .unwrap()
                .query_row(
                    &format!("SELECT COALESCE({col},'') FROM issues WHERE id='B-1'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert!(
            !claim_card(&state, "lane", "B-1").await,
            "the todo CAS must refuse a parked card"
        );
        assert_eq!(
            read_row("status"),
            "backlog",
            "the refused claim must leave it parked"
        );
        assert!(
            claim_card_from(&state, "lane", "B-1", "backlog").await,
            "an explicit manual claim of a named backlog card must work"
        );
        assert_eq!(read_row("status"), "doing");
        // Mechanism check, deliberately last (AF-125 ordering): a backlog card
        // is never queue-dispatched, so "Auto-picked up from queue" here would
        // be a false statement in the card's own log.
        let log = read_row("log");
        assert!(
            log.contains("Claimed from backlog by lane"),
            "the card log must record the claim as what it was: {log}"
        );
    }

    /// AF-79 ("auto-pickup dispatches cards owned by another session"). The
    /// dispatch predicate keys on the card's OWNER (`i.session=?1`), so a card is
    /// only ever offered to the lane that owns it, never to the lane that
    /// CREATED it, and never to an idle peer. This kills two of the three
    /// hypotheses in one shot: `?1` is the owning lane (not a group, not the
    /// creator), and there is no second selection that keys on attribution. The
    /// incident card was owned by amux-frustrations at pickup and only reassigned
    /// to amux one second AFTER the claim; the predicate never disagreed with the
    /// owner. Control: the owner IS offered exactly the card, so the assertion can
    /// fail.
    /// AMUX-3948/3946. Auto-pickup must not hand a lane a card that `doing`
    /// would then refuse.
    ///
    /// `claim_card` swaps todo->doing with a direct SQL CAS, bypassing the PATCH
    /// gate entirely, so before this the continuation gate was refusable by hand
    /// and bypassable by waiting for pickup.
    ///
    /// BOTH ARMS, because the gate-on arm alone would pass for a pickup that
    /// selected nothing at all, and the gate-off arm alone would pass for a
    /// pickup that ignored the gate. Neither is the property.
    #[test]
    fn pickup_skips_a_card_that_cannot_say_what_to_do_next() {
        let conn = board_db();
        add_card(
            &conn,
            "AF-90",
            "lane",
            "todo",
            "no continuation",
            "SCOPE: real\n- [ ] do it",
        );

        // GATE OFF: the card is workable and pickup offers it. Without this the
        // cell below passes for a pickup that is simply broken.
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)),
            Some("AF-90"),
            "with the gate off this is an ordinary claimable card"
        );

        // GATE ON, no next_action: skipped, because `doing` would refuse it and
        // pickup's promise is "work it now".
        assert!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), true)).is_none(),
            "a card with no next_action must not be handed out as ready to work"
        );

        // GATE ON, WITH a next_action: offered again. This is the arm that keeps
        // the gate from being a blanket refusal that empties every opted-in
        // lane's queue.
        conn.execute(
            "UPDATE issues SET next_action='Rerun compatibility test 07 against KubeRay 1.4' \
             WHERE id='AF-90'",
            [],
        )
        .unwrap();
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), true)),
            Some("AF-90"),
            "satisfying the gate makes it claimable again, or the gate is a mute"
        );
    }

    /// Goal-spec-12, 2026-09-30: a worker under an orchestrator filed defects
    /// onto its own board and pickup would have handed them back as work.
    #[test]
    fn delegated_only_pickup_skips_cards_the_lane_filed_for_itself() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        let _g = crate::api::settings::test_env::set_home(home.path());
        let conn = board_db();
        add_card(&conn, "GM-9", "lane", "todo", "self-filed defect", "SCOPE: real\n- [ ] do it");
        // Control first: without the setting, the self-filed card is offered.
        assert_eq!(claimed(&select_pickup_with(&conn, "lane", now_f64(), false)), Some("GM-9"));
        std::fs::write(home.path().join("sessions/lane.env"), "AMUX_PICKUP_DELEGATED_ONLY=1\n").unwrap();
        assert!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)).is_none(),
            "a card the lane filed for itself must not be dispatched under delegated-only"
        );
        assert_eq!(eligible_todo_count(&conn, "lane", now_f64()), 0, "the eligible count shares the filter");
        add_card(&conn, "GM-6", "lane", "todo", "assigned by the orchestrator", "SCOPE: real\n- [ ] do it");
        conn.execute("UPDATE issues SET requested_by='orchestrator' WHERE id='GM-6'", []).unwrap();
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)),
            Some("GM-6"),
            "a card another lane requested is still dispatched"
        );
        assert_eq!(eligible_todo_count(&conn, "lane", now_f64()), 1);
    }

    #[test]
    fn pickup_offers_a_card_only_to_its_session_owner() {
        let conn = board_db();
        // Owned by `amux`; a different lane created it (as in the incident).
        add_card(
            &conn,
            "AF-78",
            "amux",
            "todo",
            "owned by amux",
            "SCOPE: real\n- [ ] do it",
        );
        assert!(
            claimed(&select_pickup_with(
                &conn,
                "amux-frustrations",
                now_f64(),
                false
            ))
            .is_none(),
            "a card owned by 'amux' must never be offered to a non-owner lane"
        );
        assert_eq!(
            eligible_todo_count(&conn, "amux-frustrations", 1_000_000.0),
            0,
            "and it must not count as eligible for the non-owner"
        );
        assert_eq!(
            claimed(&select_pickup_with(&conn, "amux", now_f64(), false)),
            Some("AF-78"),
            "the owning lane is the only one the card is dispatched to"
        );
    }

    /// AF-79 ROOT CAUSE: the card's own log could not say WHICH lane a pickup
    /// handed it to. "Auto-picked up from queue" named no lane, so a legitimate
    /// same-owner claim followed by a reassignment read as a cross-owner dispatch,
    /// and the incident was un-reconstructable from the card. The claim log line
    /// must NAME the claimer (same-owner case) AND record a reassignment when the
    /// prior owner differs. The latter is the safety net for a mis-dispatch every
    /// caller is supposed to prevent, so it must be real, not merely claimed
    /// (ethos rule 6). On the pre-fix code the bare "Auto-picked up from queue"
    /// line fails the first assertion.
    #[tokio::test]
    async fn claim_log_names_the_lane_and_records_a_reassignment() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        let state = crate::api::AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let ins = |id: &str, owner: &str| {
            let (id, owner) = (id.to_string(), owner.to_string());
            store
                .write(move |conn| {
                    conn.execute(
                        "INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type) \
                         VALUES (?1,'t','','todo',?2,100,100,'agent','code')",
                        rusqlite::params![id, owner],
                    )?;
                    Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
                })
                .unwrap();
        };
        let log_of = |id: &str| -> String {
            store
                .read()
                .unwrap()
                .query_row(
                    "SELECT COALESCE(log,'') FROM issues WHERE id=?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap()
        };

        // Same-owner claim (the auto-pickup case): the log names the claimer and
        // does NOT invent a reassignment.
        ins("AF-78", "amux-frustrations");
        assert!(
            claim_card(&state, "amux-frustrations", "AF-78").await,
            "a todo card claims"
        );
        let log = log_of("AF-78");
        assert!(
            log.contains("Auto-picked up from queue by amux-frustrations"),
            "the claim log must name the claiming lane so a pickup is reconstructable: {log:?}"
        );
        assert!(
            !log.contains("reassigned"),
            "a same-owner claim is not a reassignment: {log:?}"
        );

        // Cross-owner claim (unreachable from the guarded callers; the safety net
        // for a real mis-dispatch): the log records the ownership change.
        ins("AF-99", "amux");
        assert!(
            claim_card(&state, "amux-frustrations", "AF-99").await,
            "a todo card claims"
        );
        let log = log_of("AF-99");
        assert!(
            log.contains("by amux-frustrations") && log.contains("reassigned from amux"),
            "a cross-owner claim must record the reassignment in the card log: {log:?}"
        );

        // AND IT MUST REACH THE LEDGER (AMUX-3776). The card log and a
        // tracing::warn were the only records, so a sweep of `session_events`
        // could not find this violation at all — while the ordinary path emits
        // `task.claimed` right beside it. The asymmetry is the bug: the branch
        // that is supposed to be impossible was the one leaving no row.
        //
        // It also blocks the (reached, taken) instrument AMUX-3768 proposes,
        // which can only see branches that RECORD: this one would report
        // dead-by-absence forever while being perfectly reachable.
        let rows = |t: &str| -> Vec<String> {
            store
                .read()
                .unwrap()
                .prepare("SELECT COALESCE(data,'') FROM session_events WHERE type=?1")
                .and_then(|mut st| {
                    st.query_map([t], |r| r.get::<_, String>(0))
                        .map(|r| r.flatten().collect())
                })
                .unwrap_or_default()
        };
        let cross = rows("claim.cross_owner");
        assert_eq!(
            cross.len(),
            1,
            "exactly the ONE cross-owner claim files a row: {cross:?}"
        );
        assert!(
            cross[0].contains("AF-99") && cross[0].contains("amux"),
            "the row must name the card and the prior owner, or it cannot be investigated: {}",
            cross[0]
        );
        // CONTROL: the same-owner claim above must NOT have filed one, or this
        // type says nothing and the ledger is noisier for no gain.
        assert!(
            !cross[0].contains("AF-78"),
            "a same-owner claim is not a violation: {}",
            cross[0]
        );
        assert_eq!(
            rows("task.claimed").len(),
            2,
            "both claims still emit task.claimed — the new type is ADDITIONAL, not a \
             replacement, or every existing consumer of the claim ledger silently loses a row"
        );
    }

    /// AMUX-4040. A lane AT THE CAP must still repair its own queue.
    ///
    /// The owner, 2026-09-02, rtsp-connection: "it has tons of todo and backlog it
    /// should've kept going". 13 todo cards, `ready: []`, every one blocked, and
    /// the entire queue hung off a single edge — RC-67 depends on RC-66, a
    /// `backlog` card owned by that same lane, which is exactly the
    /// self-resolvable case `PromoteDeps` exists for. RC-80 held the one WIP
    /// slot, so the promotion pass (which lives inside the candidate loop) was
    /// never reached, and the lane went idle over a full queue it could not
    /// advance.
    ///
    /// Promoting a dep CLAIMS NOTHING and takes no slot, so being at the cap is
    /// not a reason to leave the queue broken. The control below is the half
    /// that keeps this a repair rather than a hole: with nothing promotable, a
    /// capped lane must still be told `wip-cap` and handed no work.
    /// AMUX-4055. An empty To Do column with actionable backlog is work the
    /// Serialises the three tests that mutate `AMUX_DISPATCH_BACKLOG_WHEN_IDLE`.
    ///
    /// The variable is PROCESS-GLOBAL and cargo runs tests as threads in ONE
    /// process, so `remove_var` in the default-on test and `set_var(.., "0")`
    /// in the other two are the same memory. Interleave them and the default-on
    /// test reads "0" between its own remove_var and its assertion, then fails
    /// with "default-on backlog dispatch did not run" — a red that points at
    /// the dispatcher and is really this.
    ///
    /// MEASURED, not theorised: 1 failure in 12 consecutive runs of this module
    /// with the auto-builder idle and the worktree clean, so build contention
    /// (AMUX-3853) was ruled out first. It also survived a full-suite run once
    /// and failed the next, which is what makes it expensive — it reads as a
    /// regression in whatever landed that day.
    ///
    /// Poisoning is recovered rather than propagated: one panicking test must
    /// not convert the other two into failures that hide their own result.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Backlog dispatch is OFF by default since 0d2a0757 (owner, 2026-09-24:
    /// "every board toggle disabled by default except decompose onto board").
    /// A test that exercises the drain opts its lane in at WORKER scope inside
    /// its own temp home, which is how a real worker turns it on, rather than
    /// relying on the old default or mutating the shared process env.
    /// Per-card blocker-recovery tests exercise the card budget, not the
    /// per-lane cap; a microsecond interval takes the lane cap out of play.
    fn without_lane_recovery_cap(home: &std::path::Path, lane: &str) {
        use std::io::Write as _;
        let dir = home.join("sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("{lane}.env"))).unwrap();
        writeln!(f, "{BLOCKER_RECOVERY_LANE_INTERVAL_KEY}=0.000001").unwrap();
    }

    fn opt_in_backlog_dispatch(home: &std::path::Path, lane: &str) {
        use std::io::Write as _;
        let dir = home.join("sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("{lane}.env")))
            .unwrap();
        writeln!(f, "{DISPATCH_BACKLOG_KEY}=1").unwrap();
    }

    /// Backlog dispatch is OFF unless the lane opts in (0d2a0757, the owner
    /// 2026-09-24: "all new workers should have every board toggle disabled by
    /// default except decompose onto board"). This used to pin default-ON.
    /// Scope files only: the process env is the operator override and is
    /// cleared so it cannot stand in for either answer.
    #[test]
    fn backlog_dispatch_is_off_by_default_and_supports_an_explicit_opt_in() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // The default must be tested against an actually empty scope chain,
        // not the developer machine's ~/.amux global configuration.
        let home = tempfile::tempdir().expect("temp home");
        let _home = crate::api::settings::test_env::set_home(home.path());
        std::env::remove_var(DISPATCH_BACKLOG_KEY);
        let build = || {
            let conn = board_db();
            // No todo at all: the only state where this may fire.
            add_card(&conn, "B-1", "lane", "backlog", "oldest", "SCOPE: x\n- [ ] y");
            add_card(&conn, "B-2", "lane", "backlog", "newer", "SCOPE: x\n- [ ] y");
            conn.execute("UPDATE issues SET created=100 WHERE id='B-1'", []).unwrap();
            conn.execute("UPDATE issues SET created=200 WHERE id='B-2'", []).unwrap();
            conn
        };

        // DEFAULT OFF: an empty scope chain moves no backlog card.
        match select_pickup_with(&build(), "lane", now_f64(), false) {
            Pickup::None { reason, .. } => assert_eq!(reason, "no-eligible-card"),
            other => panic!("backlog dispatch must be off by default: {other:?}"),
        }

        // EXPLICIT OPT-IN at worker scope: the oldest eligible card drains.
        opt_in_backlog_dispatch(home.path(), "lane");
        match select_pickup_with(&build(), "lane", now_f64(), false) {
            Pickup::DrainBacklog {
                card,
                backlog_left,
                todo_refusals,
                ..
            } => {
                assert_eq!(card, "B-1", "oldest first, so a starved card is not starved further");
                assert_eq!(backlog_left, 2, "the count reports what is drainable, before the move");
                assert_eq!(todo_refusals, 0, "an empty todo queue has no refusals");
            }
            other => panic!("an opted-in lane must drain backlog: {other:?}"),
        }
    }

    /// The trace must SAY why a drain declined (AMUX-4055 follow-up).
    ///
    /// The owner asked "why hasn't it drained" three times in one morning. The
    /// answer was good — all 20 of tailspin's backlog cards sat inside the
    /// 24h parked-trigger window, the oldest by 2.3 hours — and it existed
    /// nowhere in the product. The trace said `no-eligible-card` and never
    /// mentioned that a drain had been considered and declined.
    #[test]
    fn the_trace_says_why_a_drain_declined() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let conn = board_db();
        add_card(
            &conn,
            "P-1",
            "lane",
            "backlog",
            "parked on a trigger",
            "SCOPE: x",
        );
        conn.execute(
            "UPDATE issues SET source_ref='watch:thing', last_verified_at=?1 WHERE id='P-1'",
            rusqlite::params![now_f64() as i64],
        )
        .unwrap();

        // OPTED IN, nothing drainable: the note must name the split, because
        // "1 backlog" reads as ignored work and "1 backlog, 1 parked" reads as
        // a lane correctly waiting.
        std::env::set_var(DISPATCH_BACKLOG_KEY, "1");
        match select_pickup_with(&conn, "lane", now_f64(), false) {
            Pickup::None { detail, .. } => {
                assert!(
                    detail.contains("drain: ON"),
                    "the note must say the drain ran: {detail}"
                );
                assert!(
                    detail.contains("parked"),
                    "...and that the cards are parked: {detail}"
                );
            }
            other => panic!("a fully parked backlog must not drain: {other:?}"),
        }

        // EXPLICITLY opted out: say so and name the control. An absent note and
        // a lane with no backlog are otherwise the same silence.
        std::env::set_var(DISPATCH_BACKLOG_KEY, "0");
        match select_pickup_with(&conn, "lane", now_f64(), false) {
            Pickup::None { detail, .. } => assert!(
                detail.contains("drain: OFF"),
                "a lane with backlog and the switch off must say so: {detail}"
            ),
            other => panic!("expected no-eligible-card: {other:?}"),
        }
        std::env::remove_var(DISPATCH_BACKLOG_KEY);
    }

    /// The two cards this must never touch, even when opted in.
    #[test]
    fn a_drain_skips_a_human_parked_card_and_a_live_trigger() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var(DISPATCH_BACKLOG_KEY, "1");
        let conn = board_db();
        // Parked ON A HUMAN.
        add_card(
            &conn,
            "H-1",
            "lane",
            "backlog",
            "waiting on a person",
            "SCOPE: x",
        );
        conn.execute(
            "INSERT INTO issue_tags (issue_id, tag) VALUES ('H-1','needs:you')",
            [],
        )
        .unwrap();
        // Parked on a LIVE TRIGGER: a source_ref its owner re-confirmed recently.
        // Draining this would override a deliberate re-park, which is MG-1388.
        add_card(
            &conn,
            "T-1",
            "lane",
            "backlog",
            "waiting on a condition",
            "SCOPE: x",
        );
        conn.execute(
            "UPDATE issues SET source_ref='watch:thing', last_verified_at=?1 WHERE id='T-1'",
            rusqlite::params![now_f64() as i64],
        )
        .unwrap();
        match select_pickup_with(&conn, "lane", now_f64(), false) {
            Pickup::None { reason, .. } => assert_eq!(reason, "no-eligible-card"),
            other => {
                panic!("neither a human-parked nor a trigger-parked card may drain: {other:?}")
            }
        }
        std::env::remove_var(DISPATCH_BACKLOG_KEY);
    }

    #[test]
    fn a_capped_lane_still_promotes_its_own_blocked_dependency() {
        let conn = board_db();
        // The cap is full, exactly as rtsp-connection's was.
        add_card(
            &conn,
            "RC-80",
            "lane",
            "doing",
            "holding the slot",
            "SCOPE: x",
        );
        // ...and the head of the chain is blocked by this lane's OWN backlog card.
        add_card(
            &conn,
            "RC-66",
            "lane",
            "backlog",
            "the parked blocker",
            "SCOPE: x",
        );
        add_card(
            &conn,
            "RC-67",
            "lane",
            "todo",
            "blocked head",
            "SCOPE: x\n- [ ] y",
        );
        conn.execute(
            "UPDATE issues SET depends_on=?1 WHERE id='RC-67'",
            rusqlite::params!["[\"RC-66\"]"],
        )
        .expect("set dep");

        match select_pickup_with(&conn, "lane", now_f64(), false) {
            Pickup::PromoteDeps {
                blocked_card,
                promoted,
            } => {
                assert_eq!(blocked_card, "RC-67");
                assert_eq!(promoted, vec!["RC-66"]);
            }
            other => panic!(
                "a capped lane must still unblock its own queue; \
                 leaving it blocked is what kept rtsp-connection idle over 13 todos: {other:?}"
            ),
        }
    }

    /// THE CONTROL. Same capped lane, nothing promotable: the cap must still be
    /// reported and no work handed out, or the fix above has turned the WIP
    /// guard into a hole.
    #[test]
    fn a_capped_lane_with_nothing_promotable_still_reports_the_cap() {
        let conn = board_db();
        add_card(
            &conn,
            "D-1",
            "lane",
            "doing",
            "holding the slot",
            "SCOPE: x",
        );
        // Blocked by ANOTHER lane's card — not this lane's to promote.
        add_card(
            &conn,
            "X-9",
            "other",
            "backlog",
            "someone else's blocker",
            "SCOPE: x",
        );
        add_card(
            &conn,
            "T-2",
            "lane",
            "todo",
            "blocked by a peer",
            "SCOPE: x\n- [ ] y",
        );
        conn.execute(
            "UPDATE issues SET depends_on=?1 WHERE id='T-2'",
            rusqlite::params!["[\"X-9\"]"],
        )
        .expect("set dep");
        match select_pickup_with(&conn, "lane", now_f64(), false) {
            Pickup::None { reason, .. } => assert_eq!(reason, "wip-cap"),
            other => panic!("another lane's backlog card is not ours to promote: {other:?}"),
        }
    }

    /// AMUX-4042. The owner chose auto-reclaim over escalation for the case the
    /// drive had already given up on: byo-ray held BR-51 in `doing` for 42h
    /// with no `next_action` while 5 todos sat unclaimable, and the trace read
    /// "advance: budget-spent (all 1 candidate(s) have spent their 3-nudge 24h
    /// budget — repeating the prompt is not the fix)". The system was right
    /// that nudging was exhausted and had no next move.
    ///
    /// Each cell below is one guard, because the whole safety argument for
    /// amux moving somebody's card rests on them holding.
    #[test]
    fn an_abandoned_doing_card_is_reclaimed_but_only_under_every_guard() {
        let stale = now_f64() - 8.0 * 3600.0; // past the 6h default
        let setup = |touched: f64, with_todo: bool| {
            let conn = board_db();
            add_card(&conn, "BR-51", "lane", "doing", "abandoned", "SCOPE: x");
            conn.execute(
                "UPDATE issues SET updated=?1 WHERE id='BR-51'",
                rusqlite::params![touched as i64],
            )
            .expect("age the card");
            if with_todo {
                add_card(
                    &conn,
                    "BR-3",
                    "lane",
                    "todo",
                    "waiting behind it",
                    "SCOPE: x\n- [ ] y",
                );
            }
            conn
        };

        // THE SPECIMEN: untouched past the window, with work waiting behind it.
        match select_pickup_with(&setup(stale, true), "lane", now_f64(), false) {
            Pickup::ReclaimStale {
                card,
                held_h,
                blocking,
            } => {
                assert_eq!(card, "BR-51");
                assert!(
                    held_h >= 6.0,
                    "held_h must report the real idle time: {held_h}"
                );
                assert_eq!(blocking, 1, "and how much work it was holding up");
            }
            other => panic!("an abandoned card holding the only slot must be reclaimed: {other:?}"),
        }

        // GUARD 2: a card touched recently is being worked, however long it has
        // been open. This is what stops the reclaim from racing a live lane.
        match select_pickup_with(&setup(now_f64() - 60.0, true), "lane", now_f64(), false) {
            Pickup::None { reason, .. } => assert_eq!(reason, "wip-cap"),
            other => panic!("a card touched a minute ago is not abandoned: {other:?}"),
        }

        // GUARD 3: with nothing to unblock, reclaiming only churns the board.
        match select_pickup_with(&setup(stale, false), "lane", now_f64(), false) {
            Pickup::None { reason, .. } => assert_eq!(reason, "wip-cap"),
            other => panic!("no claimable work means no reason to take the card: {other:?}"),
        }
    }

    /// GUARD 4, and the one that keeps this from touching a human's card: a
    /// `doing` card tagged `needs:you` is parked ON A PERSON. The same query
    /// that decides what holds WIP excludes it, so it is never a reclaim
    /// candidate — and because it does not hold WIP, the lane is not capped by
    /// it either.
    #[test]
    fn a_needs_you_card_is_never_reclaimed() {
        let conn = board_db();
        add_card(
            &conn,
            "H-1",
            "lane",
            "doing",
            "waiting on a human",
            "SCOPE: x",
        );
        conn.execute(
            "UPDATE issues SET updated=?1 WHERE id='H-1'",
            rusqlite::params![(now_f64() - 48.0 * 3600.0) as i64],
        )
        .expect("age it");
        conn.execute(
            "INSERT INTO issue_tags (issue_id, tag) VALUES ('H-1','needs:you')",
            [],
        )
        .expect("tag it");
        add_card(
            &conn,
            "T-9",
            "lane",
            "todo",
            "behind it",
            "SCOPE: x\n- [ ] y",
        );
        // Any other outcome is fine — the card does not hold WIP, so the lane is
        // free to be handed T-9. The one thing that must never happen is the
        // reclaim.
        let got = select_pickup_with(&conn, "lane", now_f64(), false);
        assert!(
            !matches!(got, Pickup::ReclaimStale { .. }),
            "a card parked on a human must never be auto-reclaimed: {got:?}"
        );
    }

    #[test]
    fn a_session_at_the_wip_cap_gets_nothing() {
        let conn = board_db();
        add_card(&conn, "D-1", "lane", "doing", "already working", "SCOPE: x");
        add_card(&conn, "T-1", "lane", "todo", "next", "SCOPE: x\n- [ ] y");
        match select_pickup_with(&conn, "lane", now_f64(), false) {
            Pickup::None { reason, detail } => {
                assert_eq!(reason, "wip-cap");
                assert!(
                    detail.contains("D-1"),
                    "the trace must name what is held: {detail}"
                );
            }
            _ => panic!("a lane holding a doing card must not be handed a second"),
        }
    }

    /// The owner/wingtip 2026-08-04: an ARCHIVED `doing` card consumed a lane's whole
    /// WIP-1 budget forever while the board hid it — the lane rendered
    /// "IN PROGRESS 0" while being structurally unable to take work. Archiving
    /// means CLEARED; a cleared card cannot be in progress.
    #[test]
    fn an_archived_doing_card_does_not_hold_wip() {
        let conn = board_db();
        add_card(&conn, "D-1", "lane", "doing", "cleared", "SCOPE: x");
        conn.execute("UPDATE issues SET archived=1 WHERE id='D-1'", [])
            .expect("archive");
        add_card(&conn, "T-1", "lane", "todo", "next", "SCOPE: x\n- [ ] y");
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)),
            Some("T-1")
        );
    }

    /// AMUX-3757, the owner 2026-08-26: "why do i need to push @tailspin to
    /// continue despite it having so many tasks in its backlog".
    ///
    /// Because typing at a lane disabled its auto-pickup. Every prompt is
    /// auto-captured as a `doing` card whose desc is still literally
    /// `**Prompt:** <what he typed>`, and that card counted against WIP-1. The
    /// specimen is TSPIN-2225, titled "Why are you stopping" — the complaint
    /// about the lane stopping was the thing holding the slot that kept it
    /// stopped. Measured that day: 14 of 52 running lanes idle at the cap with
    /// 281 cards stranded behind them.
    ///
    /// The second cell is the one that makes this a gate rather than a hole. A
    /// RESHAPED card — desc rewritten into a real definition, which is the exit
    /// the decompose nudge asks for — must go back to holding WIP, because at
    /// that point it IS work in progress. Without it, `NOT (creator='amux')`
    /// alone would exempt every amux-minted card forever and this test would
    /// look identical.
    #[test]
    fn a_capture_shell_does_not_hold_the_wip_slot_but_a_reshaped_card_does() {
        let conn = board_db();
        add_card(
            &conn,
            "C-1",
            "lane",
            "doing",
            "Why are you stopping",
            "**Prompt:** why are you stopping? you should continue",
        );
        conn.execute("UPDATE issues SET creator='amux' WHERE id='C-1'", [])
            .expect("mint");
        add_card(&conn, "T-1", "lane", "todo", "next", "SCOPE: x\n- [ ] y");
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)),
            Some("T-1"),
            "an unanswered prompt is not work in progress; the lane must still be dealt"
        );

        // Reshaped: same card, same creator, a real definition.
        conn.execute(
            "UPDATE issues SET \"desc\"='SCOPE: fix the stall\n- [ ] repro' WHERE id='C-1'",
            [],
        )
        .expect("reshape");
        conn.execute("UPDATE issues SET status='todo' WHERE id='T-1'", [])
            .expect("reset");
        match select_pickup_with(&conn, "lane", now_f64(), false) {
            Pickup::None { reason, detail } => {
                assert_eq!(reason, "wip-cap");
                assert!(
                    detail.contains("C-1"),
                    "the reshaped card holds the slot: {detail}"
                );
            }
            other => panic!(
                "a reshaped capture is real work and must hold WIP, got {:?}",
                claimed(&other)
            ),
        }
    }

    /// AMUX-4677: the carve-out has to reach the DRAIN, not only the summary.
    ///
    /// A capture shell is excluded from `drainable_backlog_rows` and from its
    /// denominator, so a delegated hand-off that lands in backlog as a shell is
    /// never dealt and never counted as parked either. This runs the SQL mirror
    /// of `is_capture_shell` end to end, which the predicate-level cells in
    /// `board_store` cannot: they compare the two, and agreeing wrongly is a
    /// state they both pass.
    /// AF-1653: the backlog drain offers cards in pickup order, so a newer
    /// card tagged S1 comes before an older untagged one. It took them
    /// oldest-first, and mixpeek-frustrations closed 13 S1 and 144 S3 cards
    /// in a week with 63 S1/S2 cards waiting.
    #[test]
    fn the_backlog_drain_offers_a_severity_tagged_card_before_an_older_untagged_one() {
        let conn = board_db();
        add_card(&conn, "OLD-S3", "lane", "backlog", "an old S3 defect", "severity: S3");
        add_card(&conn, "NEW-S1", "lane", "backlog", "a new S1 defect", "severity: S1");
        conn.execute("UPDATE issues SET created = created - 7200 WHERE id='OLD-S3'", []).expect("age");
        tag(&conn, "NEW-S1", "s1", now_f64());
        let dealt: Vec<String> = drainable_backlog_rows(&conn, "lane", now_f64())
            .expect("drainable")
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(dealt, vec!["NEW-S1", "OLD-S3"], "severity before age");
        assert_eq!(tag_severity(&["sev:S2".to_string()]), 1_000, "the sev:S2 form counts");
    }

    /// The frustration lanes write severity as a description field and tag
    /// nothing (12-08: 46 mixpeek-frustrations backlog cards read
    /// "severity: S2", none tagged). The field alone must order the drain.
    #[test]
    fn the_backlog_drain_reads_severity_from_the_description_field() {
        let conn = board_db();
        add_card(&conn, "OLD-S3", "lane", "backlog", "an old S3 defect", "FRUSTRATION\nseverity: S3\nsymptom: x");
        add_card(&conn, "NEW-S2", "lane", "backlog", "a new S2 defect", "FRUSTRATION\nseverity: S2\nsymptom: y");
        conn.execute("UPDATE issues SET created = created - 7200 WHERE id='OLD-S3'", []).expect("age");
        let dealt: Vec<String> = drainable_backlog_rows(&conn, "lane", now_f64())
            .expect("drainable")
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(dealt, vec!["NEW-S2", "OLD-S3"], "an untagged S2 by its description field, before an older S3");
        assert_eq!(desc_severity("- severity: S1 (prod down)"), 5_000);
        assert_eq!(desc_severity("the severity: S1 rule is discussed here"), 0, "only a field line counts");
    }

    #[test]
    fn a_captured_delegation_is_dispatchable_and_captured_chatter_is_not() {
        let conn = board_db();
        add_card(
            &conn,
            "C-ASK",
            "lane",
            "backlog",
            "ASK: pick up MF-1165",
            concat!(
                "**Prompt:** ASK (owner, resumed you for this): pick up MF-1165 on the finances ",
                "board, WS5 of epic MF-1168.\nCard has full scope + acceptance."
            ),
        );
        add_card(
            &conn,
            "C-CHAT",
            "lane",
            "backlog",
            "landed",
            "**Prompt:** landed 3f79021a; say the word if you want me to ask about MF-1165 next",
        );
        conn.execute(
            "UPDATE issues SET creator='amux' WHERE id IN ('C-ASK','C-CHAT')",
            [],
        )
        .expect("mint");

        let dealt: Vec<String> = drainable_backlog_rows(&conn, "lane", now_f64())
            .expect("drainable")
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(
            dealt,
            vec!["C-ASK"],
            "the delegation is work; the status line is not"
        );
        assert_eq!(
            backlog_by_type_count(&conn, "lane"),
            1,
            "and the denominator agrees, so 0 drainable stays distinguishable from no backlog"
        );
    }

    #[test]
    fn wip_capacity_uses_the_capture_predicate_and_rejects_an_unreadable_population() {
        let conn = board_db();
        add_card(
            &conn,
            "C-1",
            "lane",
            "doing",
            "Unanswered",
            "\n  **Prompt:** continue",
        );
        conn.execute("UPDATE issues SET creator='amux' WHERE id='C-1'", [])
            .unwrap();
        assert!(
            wip_holding_ids(&conn, "lane", None).unwrap().is_empty(),
            "WIP must use is_capture_shell's whitespace handling too"
        );
        conn.execute(
            "UPDATE issues SET \"desc\"='SCOPE: real work' WHERE id='C-1'",
            [],
        )
        .unwrap();
        assert_eq!(wip_holding_ids(&conn, "lane", None).unwrap(), vec!["C-1"]);
        assert!(wip_holding_ids(&conn, "lane", Some("C-1"))
            .unwrap()
            .is_empty());

        let unreadable = Connection::open_in_memory().unwrap();
        assert!(
            wip_holding_ids(&unreadable, "lane", None).is_err(),
            "a missing population must not masquerade as free capacity"
        );
        match select_pickup_with(&unreadable, "lane", now_f64(), false) {
            Pickup::None { reason, .. } => assert_eq!(reason, "wip-unmeasured"),
            _ => panic!("unreadable WIP must not permit a pickup"),
        }
    }

    #[test]
    fn wip_exemptions_and_failed_measurements_write_distinct_log_signals() {
        if diagnostic_test_ran_in_child("runtime_jobs::board_drive::tests::wip_exemptions_and_failed_measurements_write_distinct_log_signals") {
            return;
        }
        #[derive(Clone)]
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = bytes.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || Sink(sink.clone()))
            .finish();
        let conn = board_db();
        add_card(
            &conn,
            "C-1",
            "lane",
            "doing",
            "Unanswered",
            "**Prompt:** continue",
        );
        conn.execute("UPDATE issues SET creator='amux' WHERE id='C-1'", [])
            .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            assert!(wip_holding_ids(&conn, "lane", None).unwrap().is_empty());
            assert!(wip_holding_ids(&Connection::open_in_memory().unwrap(), "lane", None).is_err());
        });
        let log = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(
            log.contains("capture_shells_exempt")
                && log.contains("measured=true")
                && log.contains("n_considered=1")
                && log.contains("capture_shells=1")
                && log.contains("n_holding=0"),
            "{log}"
        );
        assert!(
            log.contains("wip_unmeasured")
                && log.contains("measured=false")
                && log.contains("why_unmeasured="),
            "{log}"
        );
    }

    /// AMUX-3758. The number that answers "we need to rethink how we do amux
    /// because this isn't working" is a FLEET number, and every existing view
    /// is per-lane.
    ///
    /// The median is hand-rolled SQL (`ORDER BY ... DESC LIMIT 1 OFFSET n/2`),
    /// which is exactly the kind of expression that returns a plausible number
    /// while being wrong — so the fixture uses ages whose median is not the
    /// mean and not an endpoint. 2/10/30 has mean 14 and median 10; an
    /// off-by-one in the OFFSET lands on 2 or 30, and averaging lands on 14.
    #[test]
    fn a_decomposed_capture_epic_is_not_asked_to_decompose_again() {
        let conn = board_db();
        add_card(
            &conn,
            "EPIC-1",
            "lane",
            "doing",
            "Build the invoice tool",
            "**Prompt:** build and review the invoice tool",
        );
        conn.execute(
            "UPDATE issues SET type='epic', source='capture', creator='amux' WHERE id='EPIC-1'",
            [],
        )
        .unwrap();
        add_card(
            &conn,
            "CHILD-1",
            "lane",
            "doing",
            "Implement the parser",
            "SCOPE: parse strict integer cents\n- [ ] malformed amounts fail",
        );
        conn.execute("UPDATE issues SET epic='EPIC-1' WHERE id='CHILD-1'", [])
            .unwrap();
        assert!(unnudged_capture_cleanup(&conn, "lane").is_none());
        match select_advance(&conn, "lane", &[], now_f64()) {
            Advance::Nudge { card, kind, .. } => {
                assert_eq!(card, "CHILD-1");
                assert_ne!(kind, "decompose-asked");
            }
            _ => panic!("advance must target the executable child"),
        }
    }

    #[test]
    fn the_queue_shape_reports_the_dispatchable_slice_and_the_age_of_the_human_backlog() {
        let conn = board_db();
        let now = now_f64();
        add_card(&conn, "T-1", "lane", "todo", "workable", "SCOPE: x");
        add_card(
            &conn,
            "T-PARKED",
            "lane",
            "todo",
            "waiting on owner",
            "SCOPE: x",
        );
        tag(&conn, "T-PARKED", "needs:you:decision", now);
        for (n, days) in [("N-1", 2.0), ("N-2", 10.0), ("N-3", 30.0)] {
            add_card(&conn, n, "lane", "needsyou", "asked a human", "SCOPE: x");
            conn.execute(
                "UPDATE issues SET updated=?1 WHERE id=?2",
                rusqlite::params![(now - days * 86400.0) as i64, n],
            )
            .expect("age");
        }
        for n in ["B-1", "B-2", "B-3", "B-4", "B-5", "B-6"] {
            add_card(&conn, n, "lane", "backlog", "parked", "SCOPE: x");
        }
        // An ARCHIVED card is cleared, and must not inflate the denominator —
        // otherwise dispatchable_pct falls as the board is TIDIED, which reads
        // as the fleet getting worse.
        add_card(&conn, "Z-1", "lane", "backlog", "cleared", "SCOPE: x");
        conn.execute("UPDATE issues SET archived=1 WHERE id='Z-1'", [])
            .expect("archive");

        let s = fleet_queue_shape(&conn);
        assert_eq!(
            s["open_total"],
            json!(11),
            "2 raw todo + 3 needsyou + 6 backlog: {s}"
        );
        assert_eq!(s["dispatchable_todo"], json!(1));
        assert_eq!(
            s["dispatchable_pct"],
            json!(9.1),
            "1 of 11, to one decimal: {s}"
        );
        assert_eq!(s["by_status"]["todo"], json!(2));
        assert_eq!(s["by_status"]["backlog"], json!(6));
        assert_eq!(s["by_status"]["needsyou"], json!(3));
        let med = s["needsyou_median_age_d"].as_f64().expect("a median");
        assert!(
            (med - 10.0).abs() < 0.5,
            "the MIDDLE of 2/10/30 days, not the mean (14) and not an endpoint: got {med}"
        );

        // A fleet with a genuinely empty board reads zero for the same headline,
        // so `open_total` is what tells the two apart (ethos rule 4).
        let empty = board_db();
        let e = fleet_queue_shape(&empty);
        assert_eq!(e["dispatchable_pct"], json!(0.0));
        assert_eq!(
            e["open_total"],
            json!(0),
            "zero%% with zero open is 'nothing to do': {e}"
        );
        assert!(e["needsyou_median_age_d"].is_null(), "no pile, no age: {e}");
    }

    /// AMUX-3759, the owner: "theres also way too much tokens used for some reason
    /// in between tasks".
    ///
    /// The pickup handed the lane a card ID and 500 characters, so the lane
    /// spent MODEL CALLS fetching back text amux already had. Measured
    /// 2026-08-26: an auto-pickup turn takes a median of 22 tool steps where a
    /// human-prompted turn takes 3, at a median resident context of 308k tokens
    /// per call — so a saved fetch is worth ~300k input tokens against ~1k of
    /// extra prompt. On the live queue the cap truncated 86% of todo cards and
    /// discarded 108,820 characters of definition.
    ///
    /// Two cells, and the second is the one that matters: a cut excerpt must
    /// SAY it was cut. Silent truncation is indistinguishable from a short
    /// card, so the lane works confidently from half a definition — the AF-161
    /// shape, absence reading as emptiness.
    #[test]
    fn the_pickup_excerpt_carries_the_card_and_admits_when_it_does_not() {
        let conn = board_db();
        let short = "SCOPE: rotate the key\n- [ ] do it";
        add_card(&conn, "P-1", "lane", "todo", "short card", short);
        let row = bs::get_issue(&conn, "P-1").unwrap().unwrap();
        let p = pickup_prompt(&conn, "lane", &row);
        assert!(
            p.contains("rotate the key"),
            "the whole definition must ride along: {p}"
        );
        assert!(
            !p.contains("excerpt cut at"),
            "a card that fits is not truncated and must not claim to be: {p}"
        );

        // A card longer than the cap. 6,000 chars is between this fleet's p75
        // (3,652) and its max (10,299), so it is a real card, not a synthetic
        // extreme — and it is over the 4000 default while being under what a
        // "just raise it a lot" cap would catch.
        let long = format!("SCOPE: big one\n{}", "x".repeat(6000));
        add_card(&conn, "P-2", "lane", "todo", "long card", &long);
        let row = bs::get_issue(&conn, "P-2").unwrap().unwrap();
        let p = pickup_prompt(&conn, "lane", &row);
        assert!(
            p.contains("excerpt cut at"),
            "a truncated excerpt must announce itself: {}",
            &p[..p.len().min(400)]
        );
        assert!(
            p.contains("GET /api/board/P-2"),
            "and name the read that returns the rest, or the admission is useless"
        );
        // The old 500-char cap is the regression this guards: the excerpt must
        // carry MUCH more than a stub, or the lane is back to fetching.
        let quoted = p.matches('x').count();
        assert!(
            quoted > 3000,
            "the excerpt must carry the card, not a 500-char stub (got {quoted} body chars)"
        );
    }

    /// THE PICKUP PROMPT MUST STAY READABLE BY THE STALE-PICKUP GUARD, and this
    /// is deliberately in board_drive.rs rather than beside the parser: it fails
    /// in the file someone is editing when they reword the template.
    ///
    /// Its predecessor lived next to `pickup_card_id` and fed a HAND-WRITTEN
    /// copy of the template, which is why it was green for the entire outage.
    /// 03ed2b6c (2026-08-26 17:36) shortened "Claimed board card <ID> from your
    /// queue" to "Claimed <ID> —", the parser kept the old literal, and from
    /// that commit `pickup_card_id` returned None for every real pickup: the
    /// AMUX-3052 guard voided nothing for 17 hours across 97 deliveries. Three
    /// were provably stale on arrival (AF-267/amux-frustrations 44s, TSPIN-2242
    /// 33s, NISSA-89 18s after their cards closed) and each cost a lane a turn
    /// being told to redo finished work.
    ///
    /// A test that mints its own input can only ever pin ITSELF. This one runs
    /// the real producer into the real parser.
    /// MB-55: the budget is keyed on (session, card, kind) and resets only on
    /// a STATUS change, the one write the nudge cannot ask for.
    #[test]
    fn nudge_budget_backs_off_then_spends_and_a_status_change_resets_it() {
        let conn = board_db();
        let (s, c, k) = ("lane", "CARD-1", "blocker-recovery");
        let t0 = 1_000_000.0;
        assert_eq!(
            nudge_budget_check(&conn, s, c, k, "backlog", t0).unwrap(),
            NudgeBudget::Admit { n: 0 }
        );
        assert_eq!(
            nudge_budget_record(&conn, s, c, k, "backlog", t0).unwrap(),
            1
        );
        // 1h backoff after the first delivery.
        assert!(matches!(
            nudge_budget_check(&conn, s, c, k, "backlog", t0 + 10.0).unwrap(),
            NudgeBudget::Held { n: 1, .. }
        ));
        assert_eq!(
            nudge_budget_check(&conn, s, c, k, "backlog", t0 + 3601.0).unwrap(),
            NudgeBudget::Admit { n: 1 }
        );
        // 4h after the second, 24h after the third.
        assert_eq!(
            nudge_budget_record(&conn, s, c, k, "backlog", t0 + 3601.0).unwrap(),
            2
        );
        assert!(matches!(
            nudge_budget_check(&conn, s, c, k, "backlog", t0 + 3601.0 + 3.0 * 3600.0).unwrap(),
            NudgeBudget::Held { n: 2, .. }
        ));
        assert_eq!(
            nudge_budget_record(&conn, s, c, k, "backlog", t0 + 20_000.0).unwrap(),
            3
        );
        assert!(matches!(
            nudge_budget_check(&conn, s, c, k, "backlog", t0 + 20_000.0 + 23.0 * 3600.0).unwrap(),
            NudgeBudget::Held { n: 3, .. }
        ));
        assert_eq!(
            nudge_budget_record(&conn, s, c, k, "backlog", t0 + 200_000.0).unwrap(),
            4
        );
        // Four deliveries with no status change: spent, whatever the clock says.
        assert_eq!(
            nudge_budget_check(&conn, s, c, k, "backlog", t0 + 9_000_000.0).unwrap(),
            NudgeBudget::Spent { n: 4 }
        );
        // Another kind on the same card has its own budget.
        assert_eq!(
            nudge_budget_check(&conn, s, c, "idle-with-card", "backlog", t0).unwrap(),
            NudgeBudget::Admit { n: 0 }
        );
        // A status change resets it.
        assert_eq!(
            nudge_budget_check(&conn, s, c, k, "doing", t0 + 9_000_000.0).unwrap(),
            NudgeBudget::Admit { n: 0 }
        );
        assert_eq!(
            nudge_budget_record(&conn, s, c, k, "doing", t0 + 9_000_000.0).unwrap(),
            1
        );
    }

    /// AMUX-4953. The idle nudge tells the worker to write desc, next_action,
    /// acceptance_criteria and evidence, then used a key that hashed all four.
    /// Complying rotated it and earned another nudge; doing nothing did not.
    #[test]
    fn writing_what_the_idle_nudge_asked_for_does_not_earn_another_idle_nudge() {
        let conn = board_db();
        add_card(
            &conn,
            "IDLE-1",
            "lane",
            "doing",
            "Report",
            "Current requirements",
        );
        let mut row = bs::get_issue(&conn, "IDLE-1").unwrap().unwrap();
        let before = idle_reminder_identity("lane", "idle nudge", &row, 10.0);

        // EVERY field the nudge's own text asks the worker to write.
        row.desc = "current state, as the nudge asked for".into();
        row.next_action = Some("what the next actor should do".into());
        row.acceptance_criteria = Some("[\"include gamma\"]".into());
        row.evidence = Some("the command and its result line".into());
        assert_eq!(
            idle_reminder_identity("lane", "idle nudge", &row, 10.0),
            before,
            "complying with the nudge must not rotate the key it is suppressed by"
        );

        // THE CONTROLS, and the half that must not rot. A key that ignored
        // everything would satisfy the assertion above.
        row.status = "review".into();
        assert_ne!(
            idle_reminder_identity("lane", "idle nudge", &row, 10.0),
            before,
            "a status change is a new situation"
        );
        row.status = "doing".into();
        row.lease_generation += 1;
        assert_ne!(
            idle_reminder_identity("lane", "idle nudge", &row, 10.0),
            before,
            "a re-claim is a new situation"
        );
        row.lease_generation -= 1;
        assert_ne!(
            idle_reminder_identity("lane", "idle nudge", &row, 20.0),
            before,
            "a worker restart is a new situation"
        );
        assert_ne!(
            idle_reminder_identity("lane", "a different nudge", &row, 10.0),
            before,
            "different nudge text is a different reminder"
        );
    }

    /// The GENERAL reminder is deliberately unchanged: tracking requirement
    /// changes is intended there, and this pins that AMUX-4953 did not sweep it.
    #[test]
    fn the_general_reminder_still_tracks_requirements_after_the_idle_key_was_narrowed() {
        let conn = board_db();
        add_card(
            &conn,
            "GEN-1",
            "lane",
            "doing",
            "Report",
            "Current requirements",
        );
        let mut row = bs::get_issue(&conn, "GEN-1").unwrap().unwrap();
        let before = reminder_identity("lane", "finish", &row, 10.0);
        row.acceptance_criteria = Some("[\"include gamma\"]".into());
        assert_ne!(reminder_identity("lane", "finish", &row, 10.0), before);
        row.acceptance_criteria = None;
        row.desc = "rewritten".into();
        assert_ne!(reminder_identity("lane", "finish", &row, 10.0), before);
    }

    #[test]
    fn reminder_identity_ignores_heartbeat_but_tracks_requirements_and_worker_lifetime() {
        let conn = board_db();
        add_card(
            &conn,
            "STATE-1",
            "lane",
            "doing",
            "Report",
            "Current report requirements",
        );
        let mut row = bs::get_issue(&conn, "STATE-1").unwrap().unwrap();
        let before = reminder_identity("lane", "finish", &row, 10.0);
        row.rev += 1;
        row.updated += 1;
        row.log = Some("heartbeat".into());
        assert_eq!(reminder_identity("lane", "finish", &row, 10.0), before);
        assert_ne!(reminder_identity("lane", "finish", &row, 20.0), before);
        row.acceptance_criteria = Some("[\"include gamma\"]".into());
        assert_ne!(reminder_identity("lane", "finish", &row, 10.0), before);
    }

    #[test]
    fn pickup_delivers_current_criteria_and_effective_gate_without_a_lookup_turn() {
        let conn = board_db();
        add_card(
            &conn,
            "BRIEF-1",
            "lane",
            "doing",
            "Report",
            "Generate the report",
        );
        conn.execute("UPDATE issues SET type='chore',next_action='Read the existing seed first',acceptance_criteria='[\"names.txt contains alpha and beta\"]' WHERE id='BRIEF-1'",[]).unwrap();
        let row = bs::get_issue(&conn, "BRIEF-1").unwrap().unwrap();
        let prompt = pickup_prompt(&conn, "lane", &row);
        assert!(prompt.contains("Read the existing seed first"));
        assert!(prompt.contains("names.txt contains alpha and beta"));
        for gate in bs::effective_gate_configured(&conn, &row, TaskStatus::Done) {
            assert!(prompt.contains(&gate));
        }
        assert!(prompt.contains("--checked"));
        assert!(!prompt.contains("decision only the owner can make"));
        assert_eq!(
            crate::api::session_verbs::pickup_card_id(&prompt).as_deref(),
            Some("BRIEF-1")
        );
    }

    #[test]
    fn a_lane_losing_ground_is_told_its_trend_and_a_keeping_up_lane_is_not() {
        use crate::runtime_jobs::board_drain::trend_from;
        // Live, mixpeek-frustrations 2026-09-29.
        let n = trend_note(&trend_from(1007, 50, 46, 1696, 1546));
        assert!(n.contains("1696 cards opened and 1546 closed (net +150)") && n.contains("46 closed against a 220/day average"), "{n}");
        assert!(n.contains("your call") && n.contains("amux board discard") && !n.contains('\u{2014}'), "{n}");
        assert!(n.contains("does not empty"), "{n}");
        // Live, mvs-infra: gaining overall (88 opened, 134 closed) but only 9 closed in 24h.
        let m = trend_note(&trend_from(120, 5, 9, 88, 134));
        assert!(m.contains("close rate dropped") && !m.contains("does not empty"), "{m}");
        assert!(trend_note(&trend_from(60, 10, 30, 70, 210)).is_empty());
        assert!(trend_note(&trend_from(30, 2, 2, 25, 10)).is_empty(), "net +15 is under the 20 floor");
        assert!(trend_note(&crate::runtime_jobs::board_drain::Trend::unmeasured()).is_empty());
    }

    #[test]
    fn pickup_prompt_round_trips_through_the_stale_guard() {
        let conn = board_db();
        add_card(
            &conn,
            "RT-42",
            "lane",
            "doing",
            "round trip",
            "SCOPE: whatever\n- [ ] x",
        );
        let row = bs::get_issue(&conn, "RT-42").unwrap().unwrap();
        let prompt = pickup_prompt(&conn, "lane", &row);

        assert_eq!(
            crate::api::session_verbs::pickup_card_id(&prompt).as_deref(),
            Some("RT-42"),
            "the stale-pickup guard cannot read the id out of the prompt this file mints, \
             so it will void nothing and every stale pickup ships: {}",
            &prompt[..prompt.len().min(200)]
        );

        // The id must be the FIRST token after the anchor — the property the
        // parser actually depends on, and the one a reword breaks silently.
        let after = prompt
            .split_once(PICKUP_ANCHOR)
            .expect("the prompt must open with PICKUP_ANCHOR")
            .1;
        assert!(
            after.starts_with("RT-42"),
            "the card id must be the first token after the anchor: {}",
            &after[..after.len().min(80)]
        );
    }

    /// The nudge and the WIP query must agree about whether a capture shell
    /// BLOCKS anything.
    ///
    /// They stopped agreeing the moment AMUX-3757 exempted capture shells from
    /// the cap: the nudge still opened "is a capture shell holding your WIP
    /// slot", which is now false. Caught within the hour, by the nudge being
    /// delivered to the lane that had just written the exemption — which is
    /// luck, not a check.
    ///
    /// A nudge asserting a blockage that does not exist is worse than a silent
    /// one. Its entire persuasive force is "this is blocking you", so a lane
    /// acts on fictional urgency, and the honest reason to dispose of a capture
    /// shell (no status is a true statement about it, so it sits on the board
    /// reading like work forever) goes unsaid.
    ///
    /// Both halves are derived from the SAME card here, so changing either one
    /// alone fails.
    #[test]
    fn the_decompose_nudge_does_not_claim_a_blockage_the_wip_query_exempts() {
        let conn = board_db();
        add_card(
            &conn,
            "C-9",
            "lane",
            "doing",
            "Why are you stopping",
            "**Prompt:** why are you stopping?",
        );
        conn.execute("UPDATE issues SET creator='amux' WHERE id='C-9'", [])
            .expect("mint");
        add_card(
            &conn,
            "T-9",
            "lane",
            "todo",
            "real work",
            "SCOPE: x\n- [ ] y",
        );

        // The MECHANISM: it does not hold the slot.
        let blocks_pickup = matches!(
            select_pickup_with(&conn, "lane", now_f64(), false),
            Pickup::None {
                reason: "wip-cap",
                ..
            }
        );
        assert!(
            !blocks_pickup,
            "AMUX-3757: a capture shell must not hold the WIP slot"
        );

        // The VIEW: so it must not say it does.
        let Advance::Nudge { text, kind, .. } = select_advance(&conn, "lane", &[], now_f64())
        else {
            panic!("a capture shell in doing must still draw a decompose nudge");
        };
        assert_eq!(kind, "decompose-asked");
        assert!(
            !text.to_lowercase().contains("wip slot"),
            "the nudge claims a blockage the pickup query exempts: {text}"
        );
        // And it must still give the lane somewhere to GO, or removing the
        // false claim just leaves an unmotivated chore.
        //
        // The exits, not the prose. My first version asserted the literal
        // phrase "done or not-done" and went red on 03ed2b6c's compression,
        // which says the same thing in different words. That is the coupling my
        // own notes warn about — a text assertion measures wording, not
        // behaviour — and the sibling test one screen down had already learned
        // it: "a wording rewrite must be free; an exit losing its command must
        // not be" (AMUX-3707).
        for cmd in [
            "amux board discard",
            "amux board retitle",
            "amux board decompose",
        ] {
            assert!(
                text.contains(cmd),
                "the ask must still reach its exit `{cmd}`: {text}"
            );
        }
    }

    /// A few bounced cards must not freeze unrelated ready work lane-wide.
    #[test]
    fn bounced_cards_do_not_freeze_unrelated_ready_work() {
        let conn = board_db();
        let now = now_f64();
        for n in 1..=3 {
            add_card(
                &conn,
                &format!("B-{n}"),
                "lane",
                "todo",
                "bounced back",
                "SCOPE: x\n- [ ] y",
            );
            conn.execute(
                "INSERT INTO session_events (session, type, ts, data) VALUES ('lane','task.claimed',?1,?2)",
                rusqlite::params![now - 30.0 * n as f64, format!("{{\"issue\":\"B-{n}\",\"status\":\"doing\"}}")],
            )
            .expect("claim event");
        }
        add_card(
            &conn,
            "T-1",
            "lane",
            "todo",
            "fresh work",
            "SCOPE: x\n- [ ] y",
        );
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now, false)),
            Some("T-1")
        );
    }

    /// The owner/backend 2026-08-11: BACKE-3249 sat `doing` + needs:you for 31
    /// hours, holding the lane's whole WIP-1 budget while 28 eligible todos
    /// waited behind it. A card blocked on a HUMAN is parked, not in
    /// progress — idling the lane does not answer the human faster. The
    /// control half: the needs:you card itself must never be re-dispatched
    /// (that exemption already exists in the candidate query; this asserts
    /// releasing WIP did not loosen it).
    #[test]
    fn a_needs_you_doing_card_does_not_hold_wip() {
        let conn = board_db();
        let now = now_f64();
        add_card(
            &conn,
            "D-1",
            "lane",
            "doing",
            "waiting on the owner",
            "SCOPE: x",
        );
        tag(&conn, "D-1", "needs:you", now - 31.0 * 3600.0);
        add_card(
            &conn,
            "T-1",
            "lane",
            "todo",
            "next real work",
            "SCOPE: x\n- [ ] y",
        );
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now, false)),
            Some("T-1"),
            "a human-blocked doing card must not idle the lane"
        );
        // Sub-tagged asks are the same state (the LIKE form both loops share).
        let conn2 = board_db();
        add_card(
            &conn2,
            "D-2",
            "lane",
            "doing",
            "waiting on a decision",
            "SCOPE: x",
        );
        tag(&conn2, "D-2", "needs:you:decision", now);
        add_card(&conn2, "T-2", "lane", "todo", "next", "SCOPE: x\n- [ ] y");
        assert_eq!(
            claimed(&select_pickup_with(&conn2, "lane", now, false)),
            Some("T-2")
        );
    }

    /// An armed tripwire "costs nothing until it fires" and can never be
    /// completed by working it — one held a lane's entire WIP-1 budget.
    #[test]
    fn dormant_types_neither_hold_wip_nor_get_dispatched() {
        let conn = board_db();
        add_card(&conn, "W-1", "lane", "doing", "watch prod", "SCOPE: x");
        conn.execute("UPDATE issues SET type='watch' WHERE id='W-1'", [])
            .expect("type");
        add_card(&conn, "W-2", "lane", "todo", "tripwire card", "SCOPE: x");
        conn.execute("UPDATE issues SET type='tripwire' WHERE id='W-2'", [])
            .expect("type");
        add_card(&conn, "T-1", "lane", "todo", "real", "SCOPE: x\n- [ ] y");
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)),
            Some("T-1"),
            "the watch must not hold WIP and the tripwire must not be dispatched"
        );
    }

    /// Ethos rule 8: a session-tagged HUMAN commitment is queued to the lane for
    /// visibility only. Silently executing it is an agent deciding a person's
    /// work is its own (AMUX-1471).
    #[test]
    fn a_human_owned_card_is_never_auto_run() {
        let conn = board_db();
        add_card(
            &conn,
            "H-1",
            "lane",
            "todo",
            "The owner: call the bank",
            "SCOPE: x\n- [ ] y",
        );
        conn.execute("UPDATE issues SET owner_type='human' WHERE id='H-1'", [])
            .expect("owner");
        assert!(claimed(&select_pickup_with(&conn, "lane", now_f64(), false)).is_none());
        assert_eq!(eligible_todo_count(&conn, "lane", now_f64()), 0);
    }

    /// py:14515, AMUX-1857: sessions legitimately return owner-blocked cards to
    /// todo after doing the workable prep; without the cooldown auto-pickup
    /// re-claimed the same card at the very next idle — infinite churn.
    #[test]
    fn a_recently_claimed_card_cools_down_but_the_dead_zone_is_closed() {
        // Brief per-card anti-spin window, never a multi-hour hidden state.
        let conn = board_db();
        add_card(
            &conn,
            "T-1",
            "lane",
            "todo",
            "returned",
            "SCOPE: x\n- [ ] y",
        );
        let claim_at = |ts: f64| {
            conn.execute("DELETE FROM session_events WHERE data LIKE '%T-1%'", [])
                .ok();
            conn.execute(
                "INSERT INTO session_events (ts,session,type,data,source) \
                 VALUES (?1,'lane','task.claimed','{\"issue\": \"T-1\"}','board-drive')",
                rusqlite::params![ts],
            )
            .expect("event");
        };
        claim_at(now_f64() - 60.0);
        assert!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)).is_none(),
            "a card claimed 1m ago is inside the brief cooldown and must not re-deal"
        );
        claim_at(now_f64() - 10.0 * 60.0);
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)),
            Some("T-1"),
            "a card claimed 10m ago must not leave the lane stalled"
        );
    }

    #[test]
    fn a_ranked_card_outranks_any_age_and_age_still_orders_a_tier() {
        let mut p0 = vec!["P0".to_string()];
        assert!(tag_severity(&p0) > 24 * 180, "six months of age must not beat a p0");
        p0[0] = "p1".into();
        assert!(tag_severity(&p0) > 24 * 30, "a month of age must not beat a p1");
        assert!(tag_severity(&["p0".into()]) > tag_severity(&["p1".into()]));
        assert!(tag_severity(&["p0".into()]) < 10_000, "a pin still leads");
    }

    /// Age is priority input, not a hidden lifecycle state.
    #[test]
    fn an_old_todo_remains_dispatchable_by_default() {
        let conn = board_db();
        add_card(&conn, "T-1", "lane", "todo", "fossil", "SCOPE: x\n- [ ] y");
        conn.execute(
            "UPDATE issues SET updated=?1 WHERE id='T-1'",
            rusqlite::params![now_f64() as i64 - 8 * 86400],
        )
        .expect("age");
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)),
            Some("T-1")
        );
    }

    /// py:14581, AMUX-2128: refusals used to RETURN, so one refusable card at the
    /// head of the queue stalled the whole lane — 81 clean todos sat behind
    /// refusable heads. A refusal must try the next candidate.
    #[test]
    fn a_refusable_head_does_not_stall_the_queue() {
        let conn = board_db();
        // pos orders the queue, so the shell is first.
        add_card(
            &conn,
            "S-1",
            "lane",
            "todo",
            "shell",
            "**Prompt:** do a thing for me",
        );
        conn.execute("UPDATE issues SET pos=1, creator='amux' WHERE id='S-1'", [])
            .expect("pos");
        add_card(&conn, "T-1", "lane", "todo", "real", "SCOPE: x\n- [ ] y");
        conn.execute("UPDATE issues SET pos=2 WHERE id='T-1'", [])
            .expect("pos");
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)),
            Some("T-1")
        );
    }

    #[test]
    fn an_irreversible_operation_is_never_auto_executed() {
        let conn = board_db();
        add_card(
            &conn,
            "T-1",
            "lane",
            "todo",
            "cleanup",
            "SCOPE: x\n- [ ] run git reset --hard on the shared checkout",
        );
        assert!(claimed(&select_pickup_with(&conn, "lane", now_f64(), false)).is_none());
    }

    #[test]
    fn a_card_blocked_by_an_open_dependency_is_skipped_and_a_closed_one_is_not() {
        let conn = board_db();
        add_card(&conn, "B-1", "other", "doing", "blocker", "SCOPE: x");
        add_card(
            &conn,
            "T-1",
            "lane",
            "todo",
            "dependent",
            "SCOPE: x\n- [ ] y",
        );
        conn.execute(
            "UPDATE issues SET depends_on='[\"B-1\"]' WHERE id='T-1'",
            [],
        )
        .expect("dep");
        assert!(claimed(&select_pickup_with(&conn, "lane", now_f64(), false)).is_none());
        conn.execute("UPDATE issues SET status='verified' WHERE id='B-1'", [])
            .expect("close");
        assert_eq!(
            claimed(&select_pickup_with(&conn, "lane", now_f64(), false)),
            Some("T-1")
        );
    }

    /// When a todo card is blocked only by the same session's own backlog cards,
    /// select_pickup returns PromoteDeps so drive_lane can promote them and
    /// dispatch the todo on the next tick — no human or cross-lane action needed.
    /// Mirrors the live byo-ray incident (2026-08-30): BR-10 blocked by BR-9
    /// (own backlog), budget spent, lane idle indefinitely.
    #[test]
    fn own_backlog_dep_returns_promote_deps() {
        let conn = board_db();
        // Same session owns both cards: the backlog dep and the todo that needs it.
        add_card(
            &conn,
            "D-1",
            "lane",
            "backlog",
            "prerequisite work",
            "SCOPE: x",
        );
        add_card(
            &conn,
            "D-2",
            "lane",
            "todo",
            "downstream work",
            "SCOPE: x\n- [ ] y",
        );
        conn.execute(
            "UPDATE issues SET depends_on='[\"D-1\"]' WHERE id='D-2'",
            [],
        )
        .expect("dep");
        match select_pickup_with(&conn, "lane", now_f64(), false) {
            Pickup::PromoteDeps {
                blocked_card,
                promoted,
            } => {
                assert_eq!(blocked_card, "D-2");
                assert_eq!(promoted, vec!["D-1"]);
            }
            other => panic!("expected PromoteDeps, got {other:?}"),
        }
    }

    /// If the dep is another session's card (even if backlog), it is NOT
    /// self-resolvable — select_pickup must leave it as all-candidates-refused.
    #[test]
    fn other_session_backlog_dep_does_not_promote() {
        let conn = board_db();
        add_card(
            &conn,
            "X-1",
            "other-lane",
            "backlog",
            "other session dep",
            "SCOPE: x",
        );
        add_card(
            &conn,
            "X-2",
            "lane",
            "todo",
            "blocked card",
            "SCOPE: x\n- [ ] y",
        );
        conn.execute(
            "UPDATE issues SET depends_on='[\"X-1\"]' WHERE id='X-2'",
            [],
        )
        .expect("dep");
        match select_pickup_with(&conn, "lane", now_f64(), false) {
            Pickup::None { reason, .. } => {
                assert_eq!(reason, "all-candidates-refused");
            }
            other => panic!("expected None/all-candidates-refused, got {other:?}"),
        }
    }

    /// ATE-37 / live mvs-research acceptance case. A todo that exists but
    /// cannot run is not queued work; it must not prevent an opted-in lane from
    /// advancing independent backlog work. MR-14 was blocked on human-owned
    /// MR-27 while MR-150 and other backlog work were independent, and the lane would
    /// otherwise stop forever after its current card completed.
    #[test]
    fn a_blocked_todo_does_not_hide_actionable_backlog_from_auto_drain() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::api::settings::test_env::set_home(home.path());
        opt_in_backlog_dispatch(home.path(), "lane");
        let conn = board_db();
        let now = now_f64();
        add_card(
            &conn,
            "H-1",
            "human",
            "todo",
            "external prerequisite",
            "SCOPE: x",
        );
        add_card(
            &conn,
            "T-1",
            "lane",
            "todo",
            "blocked todo",
            "SCOPE: x\n- [ ] y",
        );
        conn.execute(
            "UPDATE issues SET depends_on='[\"H-1\"]' WHERE id='T-1'",
            [],
        )
        .expect("dep");
        add_card(
            &conn,
            "B-0",
            "lane",
            "backlog",
            "older blocked backlog",
            "SCOPE: x\n- [ ] y",
        );
        conn.execute(
            "UPDATE issues SET depends_on='[\"H-1\"]', created=1 WHERE id='B-0'",
            [],
        )
        .expect("blocked backlog dep");
        add_card(
            &conn,
            "B-1",
            "lane",
            "backlog",
            "independent backlog",
            "SCOPE: x\n- [ ] y",
        );
        conn.execute("UPDATE issues SET created=2 WHERE id='B-1'", [])
            .expect("backlog order");

        match select_pickup_with(&conn, "lane", now, false) {
            Pickup::DrainBacklog {
                card,
                backlog_left,
                todo_refusals,
                ..
            } => {
                assert_eq!(card, "B-1");
                assert_eq!(backlog_left, 1);
                assert_eq!(
                    todo_refusals, 1,
                    "the trace must expose the blocked todo bypass"
                );
            }
            other => panic!("blocked todo must not strand independent backlog: {other:?}"),
        }
    }

    /// Invariant 20: silence is the correct output for an empty board, and the
    /// trace must SAY so rather than being absent.
    #[test]
    fn an_empty_queue_produces_a_reason_not_a_silent_return() {
        let conn = board_db();
        match select_pickup_with(&conn, "lane", now_f64(), false) {
            Pickup::None { reason, detail } => {
                assert_eq!(reason, "no-eligible-card");
                assert!(
                    !detail.is_empty(),
                    "an empty board must still explain itself"
                );
            }
            _ => panic!("nothing should have been claimed"),
        }
    }

    #[test]
    fn every_shell_in_the_queue_produces_a_decompose_ask_not_silence() {
        let conn = board_db();
        add_card(
            &conn,
            "S-1",
            "lane",
            "todo",
            "shell one",
            "**Prompt:** please do a thing",
        );
        conn.execute("UPDATE issues SET creator='amux' WHERE id='S-1'", [])
            .expect("creator");
        add_card(
            &conn,
            "S-2",
            "lane",
            "todo",
            "shell two",
            "**Prompt:** capture session prompt",
        );
        conn.execute("UPDATE issues SET creator='amux' WHERE id='S-2'", [])
            .expect("creator");
        match select_pickup_with(&conn, "lane", now_f64(), false) {
            Pickup::Decompose { ids, text } => {
                assert_eq!(ids.len(), 2);
                assert!(
                    text.contains("S-1") && text.contains("S-2"),
                    "must name the ids: {text}"
                );
            }
            _ => panic!("an all-shell queue must ask for a decomposition"),
        }
    }

    // --- advance ---------------------------------------------------------

    #[test]
    fn a_lane_holding_a_doing_card_is_nudged_with_the_gate_for_the_next_status() {
        let conn = board_db();
        add_card(
            &conn,
            "D-1",
            "lane",
            "doing",
            "the work",
            "SCOPE: x\n- [ ] y",
        );
        match select_advance(&conn, "lane", &[], now_f64()) {
            Advance::Nudge {
                target,
                card,
                text,
                kind,
                ..
            } => {
                assert_eq!(target, "lane");
                assert_eq!(card, "D-1");
                assert_eq!(kind, "advance-nudged");
                assert!(text.contains("D-1"), "must name the card: {text}");
                assert!(text.contains("review"), "must name the next status: {text}");
            }
            Advance::None { reason, detail } => panic!("expected a nudge, got {reason}: {detail}"),
        }
    }

    /// AMUX-2270: a session that DID what option 4 told it to do — record the
    /// human blocker on the card — got nagged again the next night, and the
    /// night after. An instruction you can comply with and still be re-asked is
    /// the ethos rule 3 shape.
    #[test]
    fn a_fresh_needs_you_card_is_quiet_not_nudged() {
        let conn = board_db();
        add_card(&conn, "D-1", "lane", "doing", "asked the owner", "SCOPE: x");
        tag(&conn, "D-1", "needs:you", now_f64() - 3600.0);
        match select_advance(&conn, "lane", &[], now_f64()) {
            Advance::None { reason, .. } => assert_eq!(reason, "needsyou"),
            Advance::Nudge { text, .. } => panic!("must stay quiet on a fresh ask: {text}"),
        }
    }

    #[test]
    fn a_stale_needs_you_ask_gets_exactly_one_renag_per_window() {
        let conn = board_db();
        add_card(&conn, "D-1", "lane", "doing", "asked the owner", "SCOPE: x");
        let asked = now_f64() - 10.0 * 86400.0;
        tag(&conn, "D-1", "needs:you", asked);
        conn.execute(
            "UPDATE issues SET updated=?1 WHERE id='D-1'",
            rusqlite::params![asked as i64],
        )
        .expect("age");
        let first = select_advance(&conn, "lane", &[], now_f64());
        let Advance::Nudge { kind, .. } = &first else {
            panic!("a 10-day-old ask must be re-nagged once");
        };
        assert_eq!(*kind, "renag");
        // Record the fire the way drive_lane does, then assert the dedupe holds.
        conn.execute(
            "INSERT INTO session_events (ts,session,type,data,source) \
             VALUES (?1,'lane','needsyou.renag','{\"issue\": \"D-1\"}','board-drive')",
            rusqlite::params![now_f64()],
        )
        .expect("event");
        match select_advance(&conn, "lane", &[], now_f64() + 1.0) {
            Advance::None { .. } => {}
            Advance::Nudge { text, .. } => {
                panic!("re-nag must not repeat inside the window: {text}")
            }
        }
    }

    /// AF-465 REVERSED the old py:12979 behaviour: re-stating a needs:you card no
    /// longer silences the re-nag. Re-statement as a silence lever was an abuse
    /// vector (a lane could keep a human's ask quiet forever by touching the card
    /// each window, and any desc write tripped it), and it silenced only after the
    /// first re-nag — so the escape the old text advertised did not work the one
    /// time a lane tried it (AF-111). Now: MIN(added_at) is the monotonic ask
    /// clock, the cooldown is the only silence, and a re-stated but still-open ask
    /// past the window IS re-nagged.
    /// AF-552, reported by gtm-engine with two live instances (GE-537, GE-583).
    /// The nudge disclosed "This card is ARCHIVED" and then prescribed "clear
    /// needs:you and move the card" — which the board refuses on an archived
    /// card with `archived_task_immutable`. Adjacent sentences, contradicting.
    /// `amux board unarchive` had existed since AMUX-2492 and this text never
    /// named it, so gtm-engine cleared theirs by hand-PATCHing {"archived":0}.
    #[test]
    fn an_archived_needs_you_nudge_names_the_unarchive_step_it_requires() {
        let conn = board_db();
        add_card(&conn, "D-2", "lane", "doing", "asked the owner", "SCOPE: x");
        tag(&conn, "D-2", "needs:you", now_f64() - 10.0 * 86400.0);

        let arch = needsyou_renag_text(&conn, "lane", "D-2", "t", 10.0 * 86400.0, 1, now_f64())
            .expect("an archived needs:you card is still re-nagged");
        assert!(
            arch.contains("ARCHIVED"),
            "it must still disclose the state: {arch}"
        );
        assert!(
            arch.contains("amux board unarchive D-2"),
            "prescribing the move without the step that unblocks it is the defect: {arch}"
        );
        assert!(
            arch.contains("archived_task_immutable"),
            "name the refusal the lane will otherwise hit, so the recipe is checkable: {arch}"
        );

        // And the NON-archived nudge must not grow the instruction — a card that
        // is not archived needs no unarchive step, and a recipe that appears
        // when it does not apply is the same class of wrong.
        let plain = needsyou_renag_text(&conn, "lane", "D-2", "t", 10.0 * 86400.0, 0, now_f64())
            .expect("a live needs:you card is re-nagged too");
        assert!(!plain.contains("unarchive"), "not applicable here: {plain}");
        assert!(!plain.contains("ARCHIVED"), "not applicable here: {plain}");
    }

    #[test]
    fn re_stating_a_needs_you_card_no_longer_silences_the_renag() {
        let conn = board_db();
        add_card(&conn, "D-1", "lane", "doing", "asked the owner", "SCOPE: x");
        tag(&conn, "D-1", "needs:you", now_f64() - 10.0 * 86400.0);
        // Last re-nag was a full window+ ago (cooldown expired), then the card was
        // re-stated one minute after that fire.
        let renagged_at = now_f64() - 10.0 * 86400.0 + 1.0;
        conn.execute(
            "INSERT INTO session_events (ts,session,type,data,source) \
             VALUES (?1,'lane','needsyou.renag','{\"issue\": \"D-1\"}','board-drive')",
            rusqlite::params![renagged_at],
        )
        .expect("event");
        conn.execute(
            "UPDATE issues SET updated=?1 WHERE id='D-1'",
            rusqlite::params![(renagged_at + 60.0) as i64],
        )
        .expect("restate");
        let text = needsyou_renag_text(&conn, "lane", "D-1", "t", 10.0 * 86400.0, 0, now_f64());
        assert!(
            text.is_some(),
            "a re-stated ask past the cooldown MUST still be re-nagged (AF-465): re-statement is not a silence lever"
        );
        let text = text.unwrap();
        // And the message must not promise the removed escape, nor claim an
        // unverified owner-digest reminder.
        assert!(
            !text.contains("silences this"),
            "the re-nag must not promise re-statement silences it: {text}"
        );
        assert!(
            text.contains("OVERTAKEN"),
            "the re-nag must keep the one real lane action — clear an overtaken ask: {text}"
        );
    }

    /// AMUX-3751's gate, which shipped with no test of its own and whose only
    /// effect on the suite was turning three unrelated routing tests red.
    ///
    /// A card parked in `review` naming a reviewer that resolves to no worker
    /// reads HEALTHY — the status says someone is looking at it — while the
    /// nudge is addressed to a session that does not exist, so nobody is
    /// coming. Seven open cards sat that way on 2026-08-26, two of them naming
    /// `amux-rust`, a lane renamed to `amux` long before, because the rename
    /// cascade migrated `issues.session` and left `issues.reviewer` behind.
    ///
    /// Both cells, over the SAME card: the only thing that changes is whether
    /// the reviewer is reachable. A gate tested only on its refusal could be
    /// `|_| false` and look identical here.
    #[test]
    fn the_gate_refuses_a_reviewer_no_nudge_can_reach() {
        let conn = board_db();
        add_card(&conn, "R-9", "lane", "review", "needs a peer", "SCOPE: x");
        conn.execute("UPDATE issues SET reviewer='amux-rust' WHERE id='R-9'", [])
            .expect("rev");

        // AMUX-3821: the guarantee here is that no nudge is addressed to a
        // session that does not exist. It used to be enforced by nudging NOBODY,
        // which left the one party who can fix it — the owner, who wrote the
        // reviewer field — as the only party never told. The card then read
        // `review` while waiting on nobody. So the assertion is sharpened
        // rather than relaxed: the dead reviewer must not be the target, AND
        // the owner must be.
        match select_advance_with(&conn, "lane", &[], now_f64(), &|_, r| {
            Some(format!("`{r}` is not a registered worker"))
        }) {
            Advance::Nudge { target, text, .. } => {
                assert_ne!(
                    target, "amux-rust",
                    "never address a session that does not exist"
                );
                assert_eq!(
                    target, "lane",
                    "the OWNER wrote the field and is the one who can fix it"
                );
                assert!(
                    text.contains("amux-rust"),
                    "must name the dead reviewer: {text}"
                );
                assert!(
                    text.contains("not a registered worker"),
                    "and must carry the REASON, which already names both ways out: {text}"
                );
            }
            Advance::None { reason, detail } => {
                panic!("silence is what left the author untold ({reason}: {detail})")
            }
        }

        match select_advance_with(&conn, "lane", &[], now_f64(), &|_, n| {
            (n != "amux-rust").then(|| "not reachable".to_string())
        }) {
            Advance::Nudge { target, kind, .. } => {
                assert_eq!(target, "amux-rust", "a REACHABLE reviewer is still routed");
                assert_eq!(kind, "review-routed");
            }
            Advance::None { reason, detail } => {
                panic!("the gate must only refuse the unreachable case, got {reason}: {detail}")
            }
        }
    }

    /// A card in review with a named reviewer is the REVIEWER's work: pushing
    /// the author asks for a self-ack the transition refuses.
    #[test]
    fn a_review_card_routes_to_the_reviewer_not_the_author() {
        let conn = board_db();
        add_card(&conn, "R-1", "lane", "review", "needs a peer", "SCOPE: x");
        conn.execute("UPDATE issues SET reviewer='peer' WHERE id='R-1'", [])
            .expect("rev");
        match select_advance(&conn, "lane", &[], now_f64()) {
            Advance::Nudge {
                target, kind, text, ..
            } => {
                assert_eq!(target, "peer", "the reviewer is the one who can act");
                assert_eq!(kind, "review-routed");
                assert!(
                    text.contains("review->done"),
                    "must name the real transition: {text}"
                );
            }
            Advance::None { reason, detail } => panic!("expected routing, got {reason}: {detail}"),
        }
    }

    /// One finished board command as `interactions::middleware` writes it to
    /// the ledger: an unproven worker, so the lane is only `claimed`.
    fn ledger_board_write(conn: &Connection, card: &str, lane: &str, action: &str, decision: &str) {
        crate::api::ledger::append(conn, &crate::api::ledger::Event {
            event_id: format!("int:test-{}", ulid::Ulid::new()),
            ts_ms: chrono::Utc::now().timestamp_millis(),
            kind: "interaction".into(),
            action: Some(action.into()),
            resource: Some(format!("board:{card}")),
            decision: Some(decision.into()),
            source_table: Some("_amux_interactions".into()),
            ..Default::default()
        }
        .with_principal(&crate::api::ledger::Principal::anonymous(Some(format!("worker:{lane}")))));
    }

    /// The reviewer's board write is read from the ledger, and only a
    /// deliberate, allowed write on THIS card counts.
    #[test]
    fn reviewer_response_is_read_from_the_ledger_and_only_allowed_writes_on_the_card_count() {
        let conn = board_db();
        add_card(&conn, "R-3", "lane", "review", "needs a peer", "SCOPE: x");
        ledger_board_write(&conn, "R-3", "peer", "PATCH /api/board/R-3", "refused");
        ledger_board_write(&conn, "R-30", "peer", "PATCH /api/board/R-30", "allowed");
        ledger_board_write(&conn, "R-3", "peer", "POST /api/board/R-3/commits", "allowed");
        assert_eq!(reviewer_has_responded(&conn, "R-3", "peer"), None,
            "a refused write, another card's write and a non-deliberate route are not a response");
        ledger_board_write(&conn, "R-3", "peer", "POST /api/board/R-3/status-update", "allowed");
        assert_eq!(reviewer_has_responded(&conn, "R-3", "peer"), Some("board write"));
        // The author answers after the reviewer: the reviewer no longer outranks.
        std::thread::sleep(std::time::Duration::from_millis(3));
        ledger_board_write(&conn, "R-3", "lane", "PATCH /api/board/R-3", "allowed");
        assert_eq!(reviewer_has_responded(&conn, "R-3", "peer"), None,
            "a later write by someone else outranks the reviewer's");
    }

    /// AC-234: blocking a card IS a completed review action but leaves it in
    /// `review`, so without this the sweep re-nudges a reviewer whose analysis is
    /// already on the card — and AMUX-2498: the conclusion "the author owes the
    /// next move" must be ACTED on, not thrown away.
    /// AF-154. The test ABOVE seeds the board write itself, so it
    /// manufactures the precondition production has lacked since 2026-08-09
    /// and is structurally blind to the empty table — it passed for two weeks
    /// while the function it covers was guessing. This is the cell it could
    /// not be: NO board row anywhere (the live shape), a message from the
    /// reviewer that merely NAMES the card, and the demand that the sweep does
    /// NOT conclude the reviewer responded.
    #[test]
    fn a_message_naming_the_card_is_not_a_review_response_when_the_board_channel_is_empty() {
        let conn = board_db();
        add_card(&conn, "R-2", "lane", "review", "needs a peer", "SCOPE: x");
        conn.execute("UPDATE issues SET reviewer='peer' WHERE id='R-2'", [])
            .expect("rev");
        // The reviewer names the card in a message — an announcement, a
        // hand-off, a status ping. Not a review action.
        conn.execute(
            "INSERT INTO cmd_history (text,type,session,ts,origin) \
             VALUES ('filed R-2 for you, taking a look later','direct','lane',?1,'peer')",
            rusqlite::params![chrono::Utc::now().timestamp_millis()],
        )
        .expect("seed the reviewer message");
        // PROVE THE FIXTURE IS REAL before asserting on its absence. My first
        // cut used .ok() on an INSERT with the wrong column names; it failed
        // silently, so the assertion below held for the trivial reason that no
        // message existed — and the mutation check caught it passing against
        // the pre-fix behaviour. A fixture I built is a claim, not a premise.
        assert!(
            reviewer_msg_engagement(&conn, "R-2", "peer") > 0,
            "fixture broken: the seeded message must be visible to the engagement probe, \
             or this test asserts nothing"
        );
        assert_eq!(
            reviewer_has_responded(&conn, "R-2", "peer"),
            None,
            "with NO board evidence, a message naming the card must not read as a response — \
             that is what left a review gate waiting on nothing"
        );

        // CONTROL, or the assertion above passes for a function that always
        // returns None: the SAME message plus a real board write by the
        // reviewer must still be detected.
        ledger_board_write(&conn, "R-2", "peer", "PATCH /api/board/R-2", "allowed");
        assert!(
            reviewer_has_responded(&conn, "R-2", "peer").is_some(),
            "a real board write by the reviewer must still count"
        );
    }

    #[test]
    fn a_reviewer_who_already_responded_is_not_renudged_and_the_author_is_told() {
        let conn = board_db();
        add_card(&conn, "R-1", "lane", "review", "needs a peer", "SCOPE: x");
        conn.execute("UPDATE issues SET reviewer='peer' WHERE id='R-1'", [])
            .expect("rev");
        ledger_board_write(&conn, "R-1", "peer", "PATCH /api/board/R-1", "allowed");
        match select_advance(&conn, "lane", &[], now_f64()) {
            Advance::Nudge {
                target, kind, text, ..
            } => {
                assert_eq!(target, "lane", "the ball is with the author");
                assert_eq!(kind, "advance-nudged");
                assert!(
                    text.contains("already responded"),
                    "the author must be told the reviewer answered: {text}"
                );
            }
            Advance::None { reason, detail } => {
                panic!("expected an author nudge, got {reason}: {detail}")
            }
        }
    }

    /// AMUX-2479: reviewer acks routinely arrive as inter-session MESSAGES, and a
    /// check that read board writes only re-nudged reviewers who had done the
    /// work. ENGAGEMENT, not approval — a round-1 BLOCK counts.
    #[test]
    fn a_reviewer_ack_delivered_as_a_message_counts_as_engagement() {
        let conn = board_db();
        conn.execute(
            "INSERT INTO cmd_history (text,type,session,ts,origin) \
             VALUES ('R-1 is blocked: three things must move back','direct','lane',?1,'peer')",
            rusqlite::params![chrono::Utc::now().timestamp_millis()],
        )
        .expect("msg");
        assert!(reviewer_msg_engagement(&conn, "R-1", "peer") > 0);
        // AC-316 defect 2: EXACT lane, never a prefix. `amux-cloud`'s message
        // must not read as engagement by the reviewer `amux`.
        assert_eq!(reviewer_msg_engagement(&conn, "R-1", "peer-cloud"), 0);
        // Word boundary: R-1 must not match R-1000.
        assert_eq!(reviewer_msg_engagement(&conn, "R-10", "peer"), 0);
    }

    /// AC-298: owning a card is not the same as being able to advance it. This
    /// nudge fired EIGHT times for one card whose blocker was in review awaiting
    /// someone else's sign-off — asking for something no honest action of the
    /// recipient's could produce.
    #[test]
    fn a_dependency_the_lane_cannot_act_on_is_not_nudged() {
        let conn = board_db();
        add_card(
            &conn,
            "B-1",
            "lane",
            "review",
            "blocker in review",
            "SCOPE: x",
        );
        conn.execute("UPDATE issues SET reviewer='peer' WHERE id='B-1'", [])
            .expect("rev");
        add_card(&conn, "D-1", "lane", "doing", "dependent", "SCOPE: x");
        conn.execute(
            "UPDATE issues SET depends_on='[\"B-1\"]' WHERE id='D-1'",
            [],
        )
        .expect("dep");
        // The dependent cannot be advanced; the independently actionable
        // review is still considered instead of the first refusal ending the lane.
        assert!(matches!(
            advance_card(
                &conn,
                "lane",
                &[],
                now_f64(),
                &|_, _| None,
                "D-1".into(),
                "doing".into()
            ),
            Advance::None {
                reason: "dep-not-actionable",
                ..
            }
        ));
        assert!(matches!(select_advance(&conn, "lane", &[], now_f64()),
            Advance::Nudge { card, .. } if card == "B-1"));
    }

    /// GCA-91: the dependency nudge told an agent to "drive its blocker through
    /// the gates" while the blocker was `needsyou` — parked on a human, so no
    /// action of the agent's could satisfy it. It must be suppressed, like the
    /// other unactionable-blocker cases. (The code also checks the `needs:you`
    /// TAG for the window where the blocker's own re-nag is on cooldown; that
    /// path is not unit-tested in isolation because a same-lane needs:you card is
    /// otherwise intercepted by its own re-nag before the dependent is reached.)
    #[test]
    fn a_dependency_parked_on_a_human_is_not_nudged() {
        let conn = board_db();
        add_card(
            &conn,
            "B-1",
            "lane",
            "needsyou",
            "waiting on the owner",
            "SCOPE: x",
        );
        add_card(&conn, "D-1", "lane", "doing", "dependent", "SCOPE: x");
        conn.execute(
            "UPDATE issues SET depends_on='[\"B-1\"]' WHERE id='D-1'",
            [],
        )
        .expect("dep");
        match select_advance(&conn, "lane", &[], now_f64()) {
            Advance::None { reason, detail } => {
                assert_eq!(reason, "dep-needsyou");
                assert!(
                    detail.contains("B-1") && detail.contains("needs:you"),
                    "{detail}"
                );
            }
            Advance::Nudge { text, .. } => {
                panic!("must not nudge a human-parked dependency: {text}")
            }
        }
    }

    /// AMUX-2500: the cap stays on saying the same thing again and LIFTS on
    /// continuing. A lane that moved the card we named has not stalled.
    #[test]
    fn progress_yields_the_cooldown_but_repetition_does_not() {
        let conn = board_db();
        add_card(&conn, "D-1", "lane", "doing", "the work", "SCOPE: x");
        conn.execute(
            "INSERT INTO session_events (ts,session,type,data,source) VALUES \
             (?1,'lane','advance.nudged','{\"issue\":\"D-1\",\"status\":\"doing\"}','board-drive')",
            rusqlite::params![now_f64() - 60.0],
        )
        .expect("event");
        match select_advance(&conn, "lane", &[], now_f64()) {
            Advance::None { reason, .. } => assert_eq!(reason, "cooldown"),
            Advance::Nudge { text, .. } => panic!("inside the cooldown with no progress: {text}"),
        }
        // The lane moved it. The next card should come immediately.
        conn.execute("UPDATE issues SET status='review' WHERE id='D-1'", [])
            .expect("move");
        match select_advance(&conn, "lane", &[], now_f64()) {
            Advance::Nudge { card, .. } => assert_eq!(card, "D-1"),
            Advance::None { reason, detail } => {
                panic!("progress must yield the cooldown, got {reason}: {detail}")
            }
        }
    }

    /// ATE-45, live PRIMI-204. The preceding capture shell had just been
    /// nudged, so its unchanged status put the whole Wingtip lane on cooldown.
    /// A new prompt explicitly saying "do not create or retain a board task"
    /// was then captured as a second `doing` card and never received the one
    /// model-judgment prompt that could discard it. The exception is narrow:
    /// it is per-card, only for the shared junk classifier, and the durable
    /// idem closes it immediately after the first delivery.
    #[test]
    fn a_new_capture_cleanup_bypasses_an_unrelated_lane_cooldown_once() {
        let conn = board_db();
        let now = now_f64();
        add_card(
            &conn,
            "PRIMI-203",
            "wingtip",
            "doing",
            "prior work",
            "SCOPE: real work",
        );
        conn.execute(
            "INSERT INTO session_events (ts,session,type,data,source) VALUES \
             (?1,'wingtip','advance.nudged',\
              '{\"issue\":\"PRIMI-203\",\"status\":\"doing\"}','board-drive')",
            rusqlite::params![now - 60.0],
        )
        .expect("prior lane nudge");
        add_card(
            &conn,
            "PRIMI-204",
            "wingtip",
            "doing",
            "Post-fix status verification only",
            "**Prompt:** Post-fix status verification only; do not create or retain a board task.",
        );
        conn.execute(
            "UPDATE issues SET source='capture', creator='amux' WHERE id='PRIMI-204'",
            [],
        )
        .expect("capture source");

        match select_advance(&conn, "wingtip", &[], now) {
            Advance::Nudge { card, kind, .. } => {
                assert_eq!(card, "PRIMI-204", "the new shell, not the cooldown holder");
                assert_eq!(kind, "decompose-asked");
            }
            Advance::None { reason, detail } => {
                panic!("new capture cleanup must bypass unrelated cooldown: {reason}: {detail}")
            }
        }

        conn.execute(
            "INSERT INTO session_events (ts,session,type,data,source,idem) VALUES \
             (?1,'wingtip','advance.nudged',\
              '{\"issue\":\"PRIMI-204\",\"status\":\"doing\"}',\
              'board-drive','decompose:PRIMI-204')",
            rusqlite::params![now],
        )
        .expect("durable per-card cleanup event");
        match select_advance(&conn, "wingtip", &[], now + 1.0) {
            Advance::None { reason, .. } => assert_eq!(reason, "cooldown"),
            Advance::Nudge { text, .. } => {
                panic!("the same shell must not be prompted twice: {text}")
            }
        }
    }

    #[test]
    fn an_enriched_capture_gets_one_disposition_after_spending_generic_nudges() {
        let conn = board_db();
        let now = now_f64();
        add_card(&conn, "MF-1231", "finances", "doing", "Make sure the entire board drains overnight",
            "**Prompt:** make sure the entire board drains overnight\n\nSCOPE: own all deployment and migration tasks.\n- [ ] verify every outcome\nSTATE: override landed; waiting for the resolver.");
        conn.execute(
            "UPDATE issues SET creator='amux', source='capture', type='ops' WHERE id='MF-1231'",
            [],
        )
        .unwrap();
        for age in [7200.0, 3600.0, 60.0] {
            conn.execute("INSERT INTO session_events(ts,session,type,data,source) VALUES (?1,'finances','advance.nudged','{\"issue\":\"MF-1231\",\"status\":\"doing\",\"kind\":\"advance-nudged\"}','board-drive')", [now-age]).unwrap();
        }
        assert!(wip_holding_ids(&conn, "finances", None).unwrap().is_empty());
        let Advance::Nudge {
            card, kind, text, ..
        } = select_advance(&conn, "finances", &[], now)
        else {
            panic!(
                "the first disposition must survive both cooldown and generic budget exhaustion"
            );
        };
        assert_eq!(card, "MF-1231");
        assert_eq!(kind, "decompose-asked");
        assert!(
            text.contains("amux board epic") && text.contains("refusal body"),
            "{text}"
        );
        conn.execute("INSERT INTO session_events(ts,session,type,data,source,idem) VALUES (?1,'finances','advance.nudged','{\"issue\":\"MF-1231\",\"status\":\"doing\",\"kind\":\"decompose-asked\"}','board-drive','decompose:MF-1231')", [now]).unwrap();
        for age in [1.0, 1800.0, 90000.0] {
            assert!(
                matches!(
                    select_advance(&conn, "finances", &[], now + age),
                    Advance::None { .. }
                ),
                "an ignored disposition must not buy another worker turn, even tomorrow"
            );
        }
        // A semantic repair, not elapsed time, makes this a real task again.
        conn.execute("UPDATE issues SET desc='SCOPE: verify resolver output for run 35234445237 and record rollout evidence' WHERE id='MF-1231'", []).unwrap();
        assert_eq!(
            wip_holding_ids(&conn, "finances", None).unwrap(),
            vec!["MF-1231"]
        );
        assert!(matches!(
            select_advance(&conn, "finances", &[], now + 90000.0),
            Advance::Nudge {
                kind: "advance-nudged",
                ..
            }
        ));
    }

    /// REBUILT FROM THE LIVE SPECIMEN, not a convenient fixture: amux-agent was
    /// routed AC-233 at 22:07:14, 22:08:14 and 22:09:14 — one per tick, stopping
    /// only when the per-CARD budget hit 3. The per-LANE cooldown never applied
    /// because the event is recorded under the REVIEWER while the lane that
    /// re-selects the card is the OWNER. Three nudges is the 24h budget, spent
    /// in three minutes.
    #[test]
    fn routing_a_review_quiets_the_owner_lane_for_the_cooldown() {
        let conn = board_db();
        add_card(&conn, "R-1", "lane", "review", "needs a peer", "SCOPE: x");
        conn.execute("UPDATE issues SET reviewer='peer' WHERE id='R-1'", [])
            .expect("rev");
        let Advance::Nudge { target, kind, .. } = select_advance(&conn, "lane", &[], now_f64())
        else {
            panic!("expected the first route");
        };
        assert_eq!((target.as_str(), kind), ("peer", "review-routed"));
        // Record it the way drive_lane does: advance.nudged under the REVIEWER
        // (budget + reviewer cooldown) and advance.routed under the OWNER.
        conn.execute(
            "INSERT INTO session_events (ts,session,type,data,source) VALUES \
             (?1,'peer','advance.nudged','{\"issue\":\"R-1\",\"status\":\"review\"}','board-drive'), \
             (?1,'lane','advance.routed','{\"issue\":\"R-1\",\"status\":\"review\"}','board-drive')",
            rusqlite::params![now_f64()],
        )
        .expect("events");
        match select_advance(&conn, "lane", &[], now_f64() + 60.0) {
            Advance::None { reason, .. } => assert_eq!(reason, "cooldown"),
            Advance::Nudge { target, .. } => {
                panic!("the owner lane must not re-route on the next tick (target {target})")
            }
        }
    }

    /// A board-drive message must never be the thing that wedges a lane's queue.
    /// Built from the live specimen: amux-rust had 10 steering messages stuck 4
    /// hours behind a head-of-line message carrying
    /// `@/Users/owner/.amux/uploads/x.png`. The send path's refusal is another
    /// lane's fix; not QUOTING a card's @-mention into a prompt is this one's.
    #[test]
    fn a_card_whose_text_opens_the_picker_is_pointed_at_not_quoted() {
        let conn = board_db();
        add_card(
            &conn,
            "T-1",
            "lane",
            "todo",
            "Fix the logo",
            "SCOPE: real work\n- [ ] see @/Users/owner/.amux/uploads/b7965e0b2a8f-image.png",
        );
        let Pickup::Claim { prompt, .. } = select_pickup_with(&conn, "lane", now_f64(), false)
        else {
            panic!("the card is otherwise dispatchable and must still be claimed");
        };
        assert!(prompt.contains("T-1"), "the card id must survive: {prompt}");
        assert!(
            prompt.contains("amux board show T-1"),
            "must point at the card: {prompt}"
        );
        // ...and the verb must EXIST. Asserting only that we TELL an agent to run
        // a command, while nothing checks the command is real, is how AF-66
        // shipped: `amux board show` fell through to the help text and exited 2,
        // and it is named precisely when the card body is withheld, i.e. when it
        // is the only way to read the card (AMUX-2140's shape).
        assert_cli_verbs_exist(&prompt);
        assert!(
            !crate::api::session_verbs::at_picker_text(&prompt),
            "a board-drive prompt must never open the picker: {prompt}"
        );
        // POSITIVE CONTROL: without an @-mention the desc is quoted in full, so
        // this test is measuring the filter and not a prompt that never quotes.
        let conn2 = board_db();
        add_card(
            &conn2,
            "T-2",
            "lane",
            "todo",
            "Fix the logo",
            "SCOPE: real work\n- [ ] do it",
        );
        let Pickup::Claim { prompt: p2, .. } = select_pickup_with(&conn2, "lane", now_f64(), false)
        else {
            panic!("expected a claim");
        };
        assert!(
            p2.contains("- [ ] do it"),
            "ordinary card text must be quoted: {p2}"
        );
        assert!(!p2.contains("withheld"));
    }

    /// REBUILT FROM THE INCIDENT'S OWN ARTIFACT, not from a convenient fixture:
    /// the end-to-end run queued `[amux auto-pickup] Claimed board card BDQ-1`
    /// and then, one tick later, `[amux] You went idle holding BDQ-1 in
    /// 'doing'`. A lane must not be told to drive a card it was handed seconds
    /// ago — that is restating an instruction it already has, which is the nudge
    /// shape that does not compound with a better model.
    #[test]
    fn a_lane_just_handed_a_card_is_not_immediately_told_to_advance_it() {
        let conn = board_db();
        add_card(
            &conn,
            "BDQ-1",
            "lane",
            "doing",
            "Port the parser guard",
            "SCOPE: real work",
        );
        conn.execute(
            "INSERT INTO session_events (ts,session,type,data,source) VALUES \
             (?1,'lane','task.claimed','{\"issue\":\"BDQ-1\",\"status\":\"doing\"}','board-drive')",
            rusqlite::params![now_f64() - 5.0],
        )
        .expect("event");
        match select_advance(&conn, "lane", &[], now_f64()) {
            Advance::None { reason, .. } => assert_eq!(reason, "cooldown"),
            Advance::Nudge { text, .. } => {
                panic!("a card claimed 5s ago must not draw an advance nudge: {text}")
            }
        }
        // ...but the claim does not buy silence forever: once the lane MOVES it,
        // progress yields the cooldown exactly as it does after a nudge.
        conn.execute("UPDATE issues SET status='review' WHERE id='BDQ-1'", [])
            .expect("move");
        assert!(
            matches!(
                select_advance(&conn, "lane", &[], now_f64()),
                Advance::Nudge { .. }
            ),
            "progress after a claim must still yield the cooldown"
        );
    }

    /// AMUX-2312: telling a lane that deploys nothing to drive every card to
    /// `verified` sets a target whose gate it cannot satisfy truthfully.
    #[test]
    fn verified_is_only_named_for_lanes_it_applies_to() {
        let conn = board_db();
        conn.execute(
            // OR REPLACE: the fixture now carries the REAL migrated schema, which
            // SEEDS the builtin statuses. The hand-rolled one created `statuses`
            // empty, so this plain INSERT used to be the only row — another way
            // the old fixture differed from production without saying so (AF-328).
            "INSERT OR REPLACE INTO statuses (id,label,position,gate,mode) \
             VALUES ('verified','Verified',6,NULL,'explicit')",
            [],
        )
        .expect("status");
        add_card(&conn, "D-1", "lane", "doing", "the work", "SCOPE: x");
        let Advance::Nudge { text, .. } = select_advance(&conn, "lane", &[], now_f64()) else {
            panic!("expected a nudge");
        };
        // ASSERT THE TERM AND ITS ABSENCE, not the sentence around it. The
        // property is which status the nudge AIMS AT; the phrasing carrying it
        // is free to change, and did (03ed2b6c compressed "close it out to
        // done" to "Close to done with evidence"). Pinning the sentence made a
        // wording pass look like an AMUX-2312 regression.
        assert!(text.contains("done"), "must aim at done: {text}");
        assert!(
            !text.contains("verified"),
            "and must NOT name verified for a lane that has not opted in — that is the whole \
             point of AMUX-2312: {text}"
        );
        // Opt the lane in by tag and the aim becomes verified.
        conn.execute(
            "INSERT INTO status_scope (status,scope_type,scope_value) VALUES ('verified','tag','infra')",
            [],
        )
        .expect("scope");
        conn.execute("DELETE FROM session_events", [])
            .expect("clear");
        let Advance::Nudge { text, .. } =
            select_advance(&conn, "lane", &["infra".into()], now_f64())
        else {
            panic!("expected a nudge");
        };
        assert!(
            text.contains("verified"),
            "must aim at verified once opted in: {text}"
        );
    }

    #[test]
    fn a_shell_card_in_doing_gets_a_split_ask_not_an_advance_nudge() {
        let conn = board_db();
        add_card(
            &conn,
            "S-1",
            "lane",
            "doing",
            "shell",
            "**Prompt:** please do a thing",
        );
        conn.execute(
            "UPDATE issues SET creator='amux', source='capture' WHERE id='S-1'",
            [],
        )
        .expect("capture shell");
        match select_advance(&conn, "lane", &[], now_f64()) {
            Advance::Nudge { kind, text, .. } => {
                assert_eq!(kind, "decompose-asked");
                // The nudge distinguishes not-work (discard) from
                // real-unfinished-work (promote to epic) — AMUX-3323, e8e648f.
                assert!(text.contains("not a unit of work"), "{text}");
                // Assert the EXITS, by the command that reaches each one, not by
                // the sentence that describes it. This cell used to pin the
                // literal prose ("PROMOTE it to an epic", "discard it"), which
                // measures wording and not behaviour: it was green for months
                // while the epic exit it was guarding named no command at all,
                // because `amux board epic` did not exist (AMUX-3707). A wording
                // rewrite must be free; an exit losing its command must not be.
                for cmd in [
                    "amux board discard",
                    "amux board retitle",
                    "amux board decompose",
                ] {
                    assert!(
                        text.contains(cmd),
                        "the decompose ask must reach its exit with `{cmd}`: {text}"
                    );
                }
                assert_cli_verbs_exist(&text);
                // And it must stay SHORT. The old text was ~250 words re-argued
                // on every one of ~42 daily firings; the cost the owner flagged is
                // the woken turn, but a lane that can act in one command does not
                // spend a turn working out how. 120 is slack over the current ~85,
                // not a target to grow into.
                let words = text.split_whitespace().count();
                assert!(
                    words <= 120,
                    "the decompose ask has grown back to {words} words: {text}"
                );
            }
            Advance::None { reason, detail } => {
                panic!("expected a split ask, got {reason}: {detail}")
            }
        }
    }

    // --- predicates ------------------------------------------------------

    #[test]
    fn norm_actor_flattens_the_real_origin_spellings() {
        assert_eq!(norm_actor("mixpeek-frustrations"), "mixpeek-frustrations");
        assert_eq!(norm_actor("mixpeek frustrations"), "mixpeek-frustrations");
        assert!(origin_matches(
            "mixpeek frustrations [manual:ip:1.2.3.4]",
            "mixpeek-frustrations"
        ));
        assert!(
            !origin_matches("amux-cloud", "amux"),
            "prefixes must not match (AC-316)"
        );
    }

    #[test]
    fn the_advance_ladder_and_the_reviewer_pairing_stay_derived() {
        assert_eq!(advance_target("doing"), Some(TaskStatus::Review));
        assert_eq!(advance_target("review"), Some(TaskStatus::Done));
        assert_eq!(advance_target("done"), Some(TaskStatus::Verified));
        assert_eq!(advance_target("todo"), None);
        // Derived from the enforcement set: review->done and done->verified are
        // the transitions that need a sign-off.
        assert!(reviewer_acts_next("review"));
        assert!(reviewer_acts_next("done"));
        assert!(
            !reviewer_acts_next("doing"),
            "doing->review is not a sign-off"
        );
    }

    /// RR-0052 Invariant 4. The verbs `needs` and `fail` shipped in 8ed50510
    /// and the nudge that fires at every idle boundary named neither, so the
    /// two exits a stuck worker most needs were reachable only by reading the
    /// CLI help — a capability that exists and reaches nobody (ethos rule 1).
    ///
    /// Every exit is asserted as the COMMAND, not the word: "blocked" as prose
    /// is what the nudge already said while the verb sat undiscovered.
    #[test]
    fn the_advance_nudge_names_every_exit_including_needs_and_fail() {
        let text = advance_text(AdvanceMsg {
            card: "AX-1",
            status: "doing",
            title: "A card in flight",
            gate_next: "review",
            gate_txt: "  [ ] Implemented and merged",
            term: "done",
            queued: 3,
            reviewer: "",
            ball_with_author: "",
            item_type: "code",
            has_evidence: true,
            approval_types: "budget, customer_outbound",
            unpickable: 0,
        });
        for cmd in [
            "amux board review AX-1",
            "amux board done AX-1",
            "amux board needs AX-1",
            "amux board fail AX-1",
            "amux board backlog AX-1",
        ] {
            assert!(
                text.contains(cmd),
                "the nudge must name `{cmd}`; got:\n{text}"
            );
        }
        // A reviewer holding the gate changes who acts, not which exits exist:
        // a lane waiting on feedback can still be blocked or defeated.
        let waiting = advance_text(AdvanceMsg {
            card: "AX-2",
            status: "review",
            title: "Waiting on a reviewer",
            gate_next: "done",
            gate_txt: "  [ ] Reviewed",
            term: "verified",
            queued: 0,
            reviewer: "peer-lane",
            ball_with_author: "",
            item_type: "code",
            has_evidence: true,
            approval_types: "budget",
            unpickable: 0,
        });
        assert!(
            waiting.contains("peer-lane"),
            "the reviewer must still be named:\n{waiting}"
        );
        assert!(
            waiting.contains("amux board needs AX-2"),
            "a waiting card can still be blocked:\n{waiting}"
        );
        assert!(
            waiting.contains("amux board fail AX-2"),
            "a waiting card can still fail:\n{waiting}"
        );
        assert!(
            waiting.contains("amux board verified AX-2"),
            "its terminal is verified, not done:\n{waiting}"
        );
    }

    /// AMUX-4748 follow-up: a queue depth must say how much of it is REACHABLE.
    ///
    /// On 2026-09-17 this lane sat idle while its nudge reported "14 more
    /// card(s) queued". All 14 were being refused at pickup by the continuation
    /// gate for a missing `next_action`. Nothing in the nudge said so, and a
    /// bare count reads as "there is work waiting", which is how the idle was
    /// read as the lane's fault rather than the queue's shape.
    #[test]
    fn the_queue_count_says_how_many_of_those_cards_pickup_would_refuse() {
        let msg = |queued: i64, unpickable: i64| {
            advance_text(AdvanceMsg {
                card: "AX-3",
                status: "doing",
                title: "A card in flight",
                gate_next: "review",
                gate_txt: "  [ ] Implemented and merged",
                term: "done",
                queued,
                unpickable,
                reviewer: "",
                ball_with_author: "",
                item_type: "code",
                has_evidence: true,
                approval_types: "budget",
            })
        };

        let stranded = msg(14, 14);
        assert!(
            stranded.contains("14 of them cannot be picked up"),
            "the nudge must say how many are unreachable:\n{stranded}"
        );
        assert!(
            stranded.contains("next_action"),
            "it must name WHY they are refused, or the count is a dead end:\n{stranded}"
        );
        // The remedy has to be a verb the CLI dispatches. AMUX-2140: a nudge
        // named `amux board claim`, the verb did not exist, the CLI printed
        // help and exited 0, so following the instruction exactly produced a
        // success signal and no claim.
        assert!(
            stranded.contains("amux board next "),
            "it must name the verb that fixes it:\n{stranded}"
        );

        // THE CONTROL, and it is the half that can actually be got wrong: a
        // healthy queue must not carry the clause. Without this the assertions
        // above pass on an implementation that prints the warning always, which
        // would tell every lane on every nudge that its queue is stranded.
        let healthy = msg(14, 0);
        assert!(
            healthy.contains("14 more queued"),
            "the plain count must survive:\n{healthy}"
        );
        assert!(
            !healthy.contains("cannot be picked up"),
            "a queue with nothing refused must not claim otherwise:\n{healthy}"
        );
    }

    // --- backlog triage ---------------------------------------------------

    /// The nudge shipped in 93398c6 with no test of its own. Pin the shape a
    /// lane actually reads: both totals, and every listed card with its age.
    #[test]
    fn backlog_triage_text_names_both_totals_and_every_card() {
        let cards = vec![
            (
                "B-1".to_string(),
                "Investigate the flaky retry".to_string(),
                20,
            ),
            (
                "B-2".to_string(),
                "Old finding nobody triaged".to_string(),
                45,
            ),
        ];
        let text = backlog_triage_text(&cards, 2, 6);
        assert!(
            text.contains("6 cards in `backlog`"),
            "must state the true backlog total: {text}"
        );
        assert!(
            text.contains("2 of which are over"),
            "must state the stale total: {text}"
        );
        assert!(
            text.contains("B-1") && text.contains("B-2"),
            "every listed card must appear: {text}"
        );
        assert!(
            text.contains("20d old") && text.contains("45d old"),
            "age must be shown: {text}"
        );
        assert!(!text.contains("more"), "nothing was dropped; got: {text}");
    }

    /// stale_backlog_candidates caps at LIMIT 10 but stale_backlog_count does
    /// not — the same view-vs-mechanism drift the verify-nudge test above
    /// pins. If the arithmetic disagrees, the prompt states a number the list
    /// cannot account for.
    #[test]
    fn backlog_triage_and_n_more_agrees_with_the_stale_total() {
        let cards: Vec<(String, String, i64)> = (0..10)
            .map(|i| (format!("B-{i}"), format!("card {i}"), 15 + i))
            .collect();
        let text = backlog_triage_text(&cards, 14, 20);
        assert!(
            text.contains("... and 4 more stale"),
            "14 - 10 = 4; got: {text}"
        );
        for (id, _, _) in &cards {
            assert!(
                text.contains(id.as_str()),
                "{id} listed in the candidates but absent from the prompt"
            );
        }
    }

    /// A lane with exactly as many stale cards as were listed must not be
    /// told there are "0 more" (mirrors no_and_n_more_line_when_nothing_was_dropped
    /// for the verify-nudge).
    #[test]
    fn no_backlog_and_n_more_line_when_nothing_was_dropped() {
        let cards = vec![("B-1".to_string(), "t".to_string(), 20)];
        let text = backlog_triage_text(&cards, 1, 1);
        assert!(!text.contains("more"), "nothing was dropped; got: {text}");
    }

    /// Titles are truncated to 65 chars so one runaway title can't blow out
    /// the whole nudge.
    #[test]
    fn backlog_triage_truncates_long_titles() {
        let long_title = "x".repeat(200);
        let cards = vec![("B-1".to_string(), long_title.clone(), 20)];
        let text = backlog_triage_text(&cards, 1, 1);
        assert!(
            !text.contains(&long_title),
            "the full 200-char title must not appear verbatim: {text}"
        );
        assert!(
            text.contains(&"x".repeat(65)),
            "the first 65 chars must survive: {text}"
        );
        assert!(
            !text.contains(&"x".repeat(66)),
            "must be truncated at exactly 65 chars: {text}"
        );
    }

    /// The nudge names the three sanctioned exits so a lane reading it has an
    /// honest path forward for every card shape (ethos rule 3).
    #[test]
    fn backlog_triage_text_names_the_three_triage_exits() {
        let cards = vec![("B-1".to_string(), "stale thing".to_string(), 30)];
        let text = backlog_triage_text(&cards, 1, 1);
        assert!(
            text.contains("archive"),
            "must offer the archive exit: {text}"
        );
        assert!(
            text.contains("`todo`"),
            "must offer the promote-to-todo exit: {text}"
        );
        assert!(
            text.contains("needs:you"),
            "must offer the needs:you exit: {text}"
        );
    }

    /// The DB predicates behind the triage nudge. Every excluded row must
    /// stay excluded from BOTH the count and the candidate list, or the
    /// nudge's headline and its list describe different sets (rule 4: a view
    /// must share the predicate of the mechanism it claims to describe).
    #[test]
    fn stale_backlog_predicates_exclude_everything_that_is_not_a_stale_agent_backlog_card() {
        let conn = board_db();
        let now = 100 * 86400; // day 100, arbitrary epoch anchor
        let old = now - BACKLOG_STALE_AGE_S - 86400; // 15 days old: stale
        let fresh = now - 86400; // 1 day old: not stale
        let ins = |id: &str,
                   session: &str,
                   status: &str,
                   owner: &str,
                   arch: i64,
                   del: Option<i64>,
                   created: i64| {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,archived,deleted,type,created,updated) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,'code',?8,?8)",
                rusqlite::params![id, format!("card {id}"), status, session, owner, arch, del, created],
            )
            .expect("insert");
        };
        ins("S-1", "lane", "backlog", "agent", 0, None, old); // the only one that qualifies
        ins("S-2", "lane", "backlog", "human", 0, None, old); // ethos rule 8: never sweep a human's card
        ins("S-3", "lane", "backlog", "agent", 1, None, old); // archived
        ins("S-4", "lane", "backlog", "agent", 0, Some(1), old); // deleted
        ins("S-5", "lane", "todo", "agent", 0, None, old); // not in backlog
        ins("S-6", "other", "backlog", "agent", 0, None, old); // another lane
        ins("S-7", "lane", "backlog", "agent", 0, None, fresh); // not yet stale

        let candidates = stale_backlog_candidates(&conn, "lane", now);
        let ids: Vec<&str> = candidates.iter().map(|(i, _, _)| i.as_str()).collect();
        assert_eq!(
            ids,
            vec!["S-1"],
            "only this lane's own live agent-owned stale backlog card"
        );
        assert_eq!(
            stale_backlog_count(&conn, "lane", now),
            1,
            "the count must share the candidates' predicate"
        );
    }

    /// Age is reported in whole days, and the oldest card leads the list —
    /// the nudge is meant to surface the longest-neglected work first.
    #[test]
    fn stale_backlog_candidates_orders_oldest_first_with_correct_age() {
        let conn = board_db();
        let now = 100 * 86400;
        let ins = |id: &str, created: i64| {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,archived,type,created,updated) \
                 VALUES (?1,?2,'backlog','lane','agent',0,'code',?3,?3)",
                rusqlite::params![id, format!("card {id}"), created],
            )
            .expect("insert");
        };
        ins("O-1", now - 20 * 86400); // 20d old
        ins("O-2", now - 30 * 86400); // 30d old
        ins("O-3", now - 15 * 86400); // 15d old, just past the cutoff

        let candidates = stale_backlog_candidates(&conn, "lane", now);
        let ids: Vec<&str> = candidates.iter().map(|(i, _, _)| i.as_str()).collect();
        assert_eq!(ids, vec!["O-2", "O-1", "O-3"], "oldest-first ordering");
        let ages: std::collections::HashMap<&str, i64> = candidates
            .iter()
            .map(|(i, _, a)| (i.as_str(), *a))
            .collect();
        assert_eq!(ages["O-2"], 30);
        assert_eq!(ages["O-1"], 20);
        assert_eq!(ages["O-3"], 15);
    }

    /// The candidate list caps at 10 (LIMIT 10 in the query, for prompt
    /// brevity) but the count must not — the same drift the "...and N more"
    /// arithmetic in backlog_triage_text depends on staying pinned.
    #[test]
    fn stale_backlog_candidates_caps_at_ten_but_the_count_does_not() {
        let conn = board_db();
        let now = 100 * 86400;
        for i in 0..15 {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,archived,type,created,updated) \
                 VALUES (?1,?2,'backlog','lane','agent',0,'code',?3,?3)",
                rusqlite::params![format!("C-{i}"), format!("card {i}"), now - (20 + i) * 86400],
            )
            .expect("insert");
        }
        let candidates = stale_backlog_candidates(&conn, "lane", now);
        assert_eq!(candidates.len(), 10, "capped for prompt brevity");
        assert_eq!(
            stale_backlog_count(&conn, "lane", now),
            15,
            "but the count sees all of them"
        );
    }

    /// A card created exactly at the 14-day boundary is not yet stale — the
    /// cutoff is a strict `<`, not `<=`.
    #[test]
    fn a_card_created_exactly_at_the_cutoff_is_not_yet_stale() {
        let conn = board_db();
        let now = 100 * 86400;
        let ins = |id: &str, created: i64| {
            conn.execute(
                "INSERT INTO issues (id,title,status,session,owner_type,archived,type,created,updated) \
                 VALUES (?1,?2,'backlog','lane','agent',0,'code',?3,?3)",
                rusqlite::params![id, format!("card {id}"), created],
            )
            .expect("insert");
        };
        ins("E-1", now - BACKLOG_STALE_AGE_S); // exactly 14 days old
        assert_eq!(
            stale_backlog_count(&conn, "lane", now),
            0,
            "exactly-14-days is not yet over 14 days"
        );
        ins("E-2", now - BACKLOG_STALE_AGE_S - 1); // one second past
        assert_eq!(
            stale_backlog_count(&conn, "lane", now),
            1,
            "one second past the cutoff is stale"
        );
    }
    /// The board verbs the SHIPPED bash CLI actually handles, parsed from
    /// `cmd_board()`'s own case labels. Reading the CLI source is the point: a
    /// hardcoded list here would drift from the CLI exactly like the docs did.
    fn cli_board_verbs() -> std::collections::HashSet<String> {
        const CLI: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../amux"));
        let start = CLI
            .find("cmd_board() {")
            .expect("the CLI defines cmd_board");
        // Stop at the next top-level function so a later function's labels
        // cannot smuggle a verb in (`show)` really does live in cmd_defaults).
        let rest = &CLI[start + 13..];
        let end = rest
            .find("\ncmd_")
            .map(|e| start + 13 + e)
            .unwrap_or(CLI.len());
        let body = &CLI[start..end];
        let re = regex::Regex::new(r"(?m)^\s{4}([a-z][a-z0-9|_-]*)\)").unwrap();
        let mut out = std::collections::HashSet::new();
        for c in re.captures_iter(body) {
            for v in c[1].split('|') {
                if !v.is_empty() {
                    out.insert(v.to_string());
                }
            }
        }
        out
    }

    /// Assert every `amux board <verb>` a generated prompt names is real.
    fn assert_cli_verbs_exist(prompt: &str) {
        let verbs = cli_board_verbs();
        // The parser must have found REAL verbs, or every membership test below
        // passes vacuously against an empty set.
        assert!(
            verbs.contains("done") && verbs.contains("doing") && verbs.contains("review"),
            "cli_board_verbs parsed {} labels and is missing known ones — the parser is broken, \
             so the assertions below would be meaningless: {verbs:?}",
            verbs.len()
        );
        let re = regex::Regex::new(r"amux board ([a-z][a-z0-9_-]*)").unwrap();
        for c in re.captures_iter(prompt) {
            let v = &c[1];
            assert!(
                verbs.contains(v),
                "this prompt tells an agent to run `amux board {v}`, which cmd_board() does not \
                 handle — it will fall through to the help text. Add the verb or fix the prompt \
                 (AF-66). Known verbs: {verbs:?}"
            );
        }
    }

    /// The capture-shell meter must move with the OUTCOMES, not just count
    /// nudges (AMUX-3707). A total alone cannot say whether a woken turn reached
    /// a foregone conclusion or did real judgment, and that ratio is the whole
    /// reason the number exists.
    #[test]
    fn the_capture_shell_meter_reports_the_outcome_split_not_just_a_total() {
        let conn = board_db();
        conn.execute("DELETE FROM session_events", [])
            .expect("clear");
        // Three nudged capture cards: one discarded (foregone), one promoted to
        // an epic (real judgment), one still open.
        add_card(
            &conn,
            "C-1",
            "lane",
            "discarded",
            "q",
            "**Prompt:** what is x",
        );
        add_card(
            &conn,
            "C-2",
            "lane",
            "doing",
            "real",
            "**Prompt:** do a thing",
        );
        add_card(&conn, "C-3", "lane", "doing", "open", "**Prompt:** another");
        conn.execute("UPDATE issues SET type='epic' WHERE id='C-2'", [])
            .expect("retype");
        for id in ["C-1", "C-2", "C-3"] {
            conn.execute(
                "INSERT INTO session_events (ts,session,type,data,idem,source) \
                 VALUES (?1,'lane','decompose-asked','{}',?2,'test')",
                rusqlite::params![now_f64(), format!("decompose:{id}")],
            )
            .expect("event");
        }
        let m = capture_shell_cost(&conn);
        assert_eq!(m["nudges"], 3, "{m}");
        assert_eq!(m["outcome_discarded"], 1, "{m}");
        assert_eq!(m["outcome_promoted_to_epic"], 1, "{m}");
        assert_eq!(m["still_open"], 2, "one discarded, two not resolved: {m}");
        // The ratio is the signal. 1 of 3 discarded = 33.3%.
        assert_eq!(m["discarded_pct"], 33.3, "{m}");

        // ...and it must MOVE when the outcomes move, or it is a constant with a
        // plausible value — the shape that gets believed and never rechecked.
        conn.execute("UPDATE issues SET status='discarded' WHERE id='C-3'", [])
            .expect("upd");
        let m2 = capture_shell_cost(&conn);
        assert_eq!(m2["outcome_discarded"], 2, "{m2}");
        assert_eq!(m2["discarded_pct"], 66.7, "{m2}");
        assert_eq!(m2["still_open"], 1, "{m2}");

        // NEVER 0.0 FOR A NONZERO COUNT (mixpeek-frustrations, replaying my own
        // claim against this code). One-decimal rounding survives 5-of-501 where
        // integer division does not, but it still collapses past a 2000:1 ratio
        // — and `nudges` grows ~42/day from 545, so that is weeks away, not
        // never. A rendered 0.0 beside a nonzero count is the same
        // zero-that-means-none as the nudge's "0% coverage".
        for _ in 0..5000 {
            conn.execute(
                "INSERT INTO session_events (ts,session,type,data,idem,source) \
                 VALUES (?1,'lane','decompose-asked','{}',?2,'test')",
                rusqlite::params![now_f64(), format!("decompose:pad{}", rand_pad())],
            )
            .expect("pad");
        }
        let m3 = capture_shell_cost(&conn);
        // THE PREMISE, asserted: the ratio must actually be past the floor, or
        // the guard below never fires and the cell passes against anything. The
        // first draft padded to 2100 and 2-of-2103 rounds to 0.1, not 0.0 — so
        // it was vacuous, and only a mutation run showed it. The floor is
        // n*100/nudges < 0.05, i.e. nudges > 2000*n.
        let nud = m3["nudges"].as_i64().unwrap();
        let disc = m3["outcome_discarded"].as_i64().unwrap();
        assert!(
            disc > 0 && nud > 2000 * disc,
            "premise: {disc} discarded of {nud} must be past the rounding floor: {m3}"
        );
        let d = m3["discarded_pct"].as_f64().expect("still a number");
        assert!(
            d > 0.0,
            "2 discarded out of >2000 must not render as 0.0 — that reads as 'none': {m3}"
        );

        // THE BOUNDARY, PINNED IN RUST — because I got it wrong in prose by
        // checking it in Python (mixpeek-frustrations caught it). Python's
        // round() is BANKER'S rounding and Rust's f64::round is half-AWAY-from-
        // zero, so the same expression disagrees at exactly the half-step: 1 of
        // 2000 is 0.05, times ten is 0.5, and Python gives 0 where Rust gives 1.
        // A boundary example verified in the wrong language is its own instance
        // of this thread's whole subject.
        //
        // So the floor is `nudges > 2000*n`, STRICTLY, and these cells say so in
        // the language that ships. They also pin the rounding mode: if
        // f64::round ever changed, or someone rewrote this with a helper that
        // rounds half-to-even, the first line goes red.
        let render = |n: i64, nudges: i64| -> f64 {
            let exact = n as f64 * 100.0 / nudges as f64;
            let rounded = (exact * 10.0).round() / 10.0;
            if rounded == 0.0 && n > 0 {
                exact
            } else {
                rounded
            }
        };
        assert_eq!(
            render(1, 2000),
            0.1,
            "1-of-2000 is exactly 0.5 and rounds AWAY from zero"
        );
        assert!(
            render(1, 2001) > 0.0,
            "the first ratio past the floor must not be 0.0"
        );
        assert!(
            render(1, 2001) < 0.05,
            "...and it is the exact value, not a rounded one"
        );
        assert_eq!(
            render(0, 2001),
            0.0,
            "a genuine ZERO still renders zero — the guard is \
                                          about nonzero counts, not about hiding zeros"
        );

        // AMUX-4677's pair, and it has to MOVE. `captured_delegations` on its
        // own cannot separate "the carve-out stopped selecting anything" from
        // "nobody delegated this week"; the denominator beside it can.
        // These fixtures carry no creator, so amux minted none of them yet.
        assert_eq!(m3["captured_envelopes"], 0, "{m3}");
        assert_eq!(m3["captured_delegations"], 0, "{m3}");
        add_card(
            &conn,
            "C-4",
            "lane",
            "backlog",
            "ASK",
            "**Prompt:** ASK (finances): pick up MF-1165",
        );
        conn.execute("UPDATE issues SET creator='amux'", [])
            .expect("mint");
        let m4 = capture_shell_cost(&conn);
        assert_eq!(
            m4["captured_envelopes"], 4,
            "all four are capture envelopes now: {m4}"
        );
        assert_eq!(
            m4["captured_delegations"], 1,
            "and exactly one is a delegation: {m4}"
        );
    }

    /// Distinct ids for the padding rows above. A counter, not randomness:
    /// `idem` is UNIQUE, and the test must not depend on a clock or an RNG.
    fn rand_pad() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        N.fetch_add(1, Ordering::Relaxed)
    }

    /// The check above can only be trusted if it FIRES. A prompt naming a verb
    /// that does not exist must panic — this is the exact AF-66 specimen, whose
    /// original test happily passed while `show` did not exist.
    #[test]
    #[should_panic(expected = "does not handle")]
    fn a_prompt_naming_a_nonexistent_board_verb_is_caught() {
        assert_cli_verbs_exist("read it with `amux board shwo AF-64`");
    }

    /// And the real verbs must pass, so the check is not simply always-panicking.
    /// THE PROSE THAT DOCUMENTS THIS FLAG MUST NAME THE REAL KEY (AF-449).
    ///
    /// AMUX-4055 shipped this switch on 2026-09-02 at 22:00, default off, named
    /// in no prompt, no doc and no nudge text. Within eleven hours the owner asked
    /// for it 23 times across BOTH repos — "there should be an environment
    /// variable in the scope" — for a switch that already existed. The friction
    /// sweep measured that at n=23 against a 0.54/day baseline with
    /// `prose_exists: false`.
    ///
    /// The fix was a paragraph in ~/.claude/CLAUDE.md, and a paragraph naming a
    /// constant is exactly the unenforceable prose the friction-themes contract
    /// warns about: rename the key and the documentation silently becomes a lie
    /// pointing at a variable nothing reads. So the doc is checked against the
    /// CONSTANT rather than against a copy of its text.
    ///
    /// ABSENT IS REPORTED, NOT PASSED. The global prompt is per-machine and is
    /// legitimately missing on a cloud image, so this cannot fail there — but a
    /// silent skip is how a check stops covering anything without saying so, and
    /// this file's own signal is that unnamed capabilities reach nobody. It
    /// prints why it could not measure.
    #[test]
    fn the_global_prompt_names_the_real_backlog_dispatch_key() {
        let Some(home) = std::env::var_os("HOME") else {
            println!("UNMEASURED: no HOME, cannot locate the global prompt");
            return;
        };
        let p = std::path::Path::new(&home).join(".claude/CLAUDE.md");
        let Ok(txt) = std::fs::read_to_string(&p) else {
            println!(
                "UNMEASURED: {} is absent (expected on a cloud image); \
                      the key/doc agreement is UNCHECKED on this box, not confirmed",
                p.display()
            );
            return;
        };
        assert!(
            txt.contains(DISPATCH_BACKLOG_KEY),
            "~/.claude/CLAUDE.md documents backlog dispatch but does not name {DISPATCH_BACKLOG_KEY}. \
             Either the key was renamed and the prose now points at a variable nothing reads, or the \
             paragraph was dropped — both leave the capability unnameable, which is the state \
             AMUX-4055 was in for eleven hours while the owner asked for it 23 times."
        );
        // The CONTROL. Asserting only "the key appears" would pass on a file
        // that mentions it in passing, so require the sentence that makes it
        // actionable: that `backlog` is not dispatched by default.
        // Case-INSENSITIVE: the property is that the behaviour is stated, not
        // that it is stated in lower case. Pinning the exact casing is the
        // hand-typed-fixture trap one level down — the first version of this
        // cell failed on "NOT dispatched by default", which says the same thing.
        let lower = txt.to_lowercase();
        assert!(
            lower.contains("backlog") && lower.contains("not dispatched by default"),
            "the key is named but the behaviour it changes is not stated; a reader learns the \
             variable exists and not what it is for"
        );
    }

    #[test]
    fn the_real_board_verbs_are_accepted() {
        assert_cli_verbs_exist("amux board show X, amux board done X, amux board reviewer X y");
    }
}

#[cfg(test)]
mod af579_decline_exit_tests {
    use super::*;

    /// AF-579. The pickup prompt named three exits: hand it to another lane, ask
    /// The owner, and NOT review. A lane that can do none of those had no sentence to
    /// follow, and the obvious move is the backlog drain's own input.
    ///
    /// PINS BOTH ARMS. Testing only the drain arm would pass on a function that
    /// ignores its argument and always warns, which would tell a lane with no
    /// drain that its working exit does not work.
    #[test]
    fn the_decline_exit_names_a_trigger_only_where_a_bare_backlog_would_come_back() {
        let drained = decline_exit_text(true);
        assert!(
            drained.contains("--trigger"),
            "a drain-enabled lane must get the exit that survives the drain: {drained}"
        );
        assert!(
            drained.contains("BARE `backlog` is not an exit"),
            "and be told WHY the obvious move fails, or it reads as style: {drained}"
        );

        let plain = decline_exit_text(false);
        assert!(
            plain.contains("amux board backlog"),
            "a lane with no drain still needs an exit named: {plain}"
        );
        assert!(
            !plain.contains("not an exit on this lane"),
            "and must NOT be told a bare backlog fails where it does not: {plain}"
        );

        // THE ARMS MUST DIFFER. Without this, one constant satisfies every
        // assertion above that the two arms happen to share.
        assert_ne!(drained, plain, "both lanes were given the same sentence");
    }

    /// NO RUN OF SPACES inside either arm. Rust line-continuations in a string
    /// literal need a trailing backslash; without it the source still compiles
    /// and the PROMPT renders "the          condition". I shipped exactly that
    /// in the first cut of this change, and the compiler cannot see it.
    #[test]
    fn neither_arm_renders_a_run_of_spaces() {
        for text in [decline_exit_text(true), decline_exit_text(false)] {
            assert!(
                !text.contains("   "),
                "a dropped line-continuation leaves a gap in the rendered prompt: {text}"
            );
        }
    }

    /// The live wiring: a sentence no prompt includes is a sentence nobody
    /// reads, which is the defect one layer up.
    #[test]
    fn the_pickup_prompt_carries_the_decline_exit() {
        let src = include_str!("board_drive.rs");
        // BOUND IT TO THE FUNCTION. Splitting only on the opening line leaves
        // `body` as the whole rest of the file, which contains THIS assertion's
        // own literal, so unwiring the call site left the cell green. A test
        // matching its own text is the self-referential trap ethos rule 7 names.
        let body = src
            .split_once("fn pickup_prompt(")
            .expect("pickup_prompt exists")
            .1;
        let body = body.split_once("\n}\n").expect("its closing brace").0;
        assert!(
            body.contains("decline_exit(session)"),
            "pickup_prompt must call decline_exit, or the exit reaches no lane"
        );
    }

    /// AF-1120: drive_lane runs once per lane per tick, and each synchronous
    /// `store.read()` in it waited for a pooled connection and ran its query on
    /// the runtime thread (2,265 blocking polls in one day, lane_loop up to
    /// 16 s). Its reads go through `read_async`, which runs on the blocking pool.
    #[test]
    fn drive_lane_reads_the_store_only_through_read_async() {
        let src = include_str!("board_drive.rs");
        // Bounded to the function, so this test's own literals are not in it.
        let body = src
            .split_once("async fn drive_lane<")
            .expect("drive_lane exists")
            .1;
        let body = body.split_once("\n}\n").expect("its closing brace").0;
        let sync_reads = body.matches(".read()").count();
        assert_eq!(sync_reads, 0, "drive_lane holds a runtime thread on {sync_reads} synchronous store read(s)");
        assert!(
            body.matches("read_async(").count() >= 10,
            "drive_lane's reads moved somewhere this test cannot see"
        );
    }

    /// AF-1120: a sample of the live server found the remaining holds OUTSIDE
    /// drive_lane: warn_losing_lanes, backlog_due_promotions and the two Doing
    /// scans ran their queries on the runtime thread in the tick around it.
    /// The whole tick path reads through the blocking pool.
    #[test]
    fn the_tick_path_reads_the_store_only_through_read_async() {
        let src = include_str!("board_drive.rs");
        for head in [
            "async fn drive_tick<",
            "async fn normalize_blocked_doing(",
            "async fn reclaim_expired_leases<",
            "async fn promote_due_backlog(",
            "async fn proof_for_capped_lane(",
        ] {
            let body = src.split_once(head).unwrap_or_else(|| panic!("{head} exists")).1;
            let body = body.split_once("\n}\n").expect("its closing brace").0;
            assert_eq!(body.matches(".read()").count(), 0, "{head} holds a runtime thread on a synchronous store read");
        }
    }
}

#[cfg(test)]
mod owner_stop_tests {
    /// GS-12 4.1: an owner's `amux stop` holds until the lane is started again;
    /// a stop from anywhere else (a crash path, the server) does not.
    #[test]
    fn an_owner_stop_holds_until_the_next_start() {
        let d = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&d.path().join("t.db")).unwrap();
        let ev = |ts: f64, session: &str, kind: &str, source: &str| {
            let (s, k, src) = (session.to_string(), kind.to_string(), source.to_string());
            store.write(move |c| {
                c.execute("INSERT INTO session_events(ts, session, type, data, source) VALUES(?1, ?2, ?3, NULL, ?4)",
                    rusqlite::params![ts, s, k, src])?;
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            }).unwrap();
        };
        ev(100.0, "lane-a", "session.started", "spawn");
        ev(200.0, "lane-a", "session.stopped", "api-stop");
        ev(100.0, "lane-b", "session.started", "spawn");
        ev(200.0, "lane-b", "session.stopped", "api-stop");
        ev(300.0, "lane-b", "session.started", "api-start");
        ev(100.0, "lane-c", "session.started", "spawn");
        ev(200.0, "lane-c", "session.stopped", "reaper");
        let conn = store.read().unwrap();
        assert!(super::owner_stopped(&conn, "lane-a"), "stopped by its owner, not started since");
        assert!(!super::owner_stopped(&conn, "lane-b"), "started again after the stop");
        assert!(!super::owner_stopped(&conn, "lane-c"), "a non-owner stop is recovered as before");
        assert!(!super::owner_stopped(&conn, "never-seen"));
    }
}

#[cfg(test)]
mod concurrent_cap_tests {
    use super::*;

    /// MSG-99658: deleted and archived `doing` cards counted as active lanes,
    /// and at the cap even an already-active lane was skipped.
    #[test]
    fn the_cap_counts_live_doing_lanes_and_never_skips_an_active_lane() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&dir.path().join("t.db")).unwrap();
        store
            .write(|conn| {
                for (id, session, status, archived, deleted) in [
                    ("C-1", "live", "doing", 0, None),
                    ("C-2", "archived-lane", "doing", 1, None),
                    ("C-3", "deleted-lane", "doing", 0, Some(1i64)),
                    ("C-4", "todo-lane", "todo", 0, None),
                ] {
                    conn.execute(
                        "INSERT INTO issues (id,title,status,session,created,updated,archived,deleted) VALUES (?1,'t',?2,?3,0,0,?4,?5)",
                        rusqlite::params![id, status, session, archived, deleted],
                    )?;
                }
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .unwrap();
        let conn = store.read().unwrap();
        let active = concurrent_active_lanes(&conn);
        assert_eq!(active.into_iter().collect::<Vec<_>>(), vec!["live".to_string()]);

        let full: BTreeSet<String> = ["a".to_string(), "b".to_string()].into_iter().collect();
        assert!(!concurrent_cap_blocks("a", &full, 2), "an already-active lane keeps working at the cap");
        assert!(concurrent_cap_blocks("c", &full, 2), "a new lane waits while the cap is full");
        assert!(!concurrent_cap_blocks("c", &full, 3), "below the cap a new lane may start");
        assert!(!concurrent_cap_blocks("c", &full, 0), "0 turns the cap off");
    }
}

#[cfg(test)]
mod wip_cap_scope_tests {
    /// MSG-99658 item 2: the WIP cap is per lane, worker scope over global,
    /// with the process env still winning and 1 as the floor.
    #[test]
    fn a_worker_scope_raises_its_own_wip_cap() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("sessions")).unwrap();
        std::fs::write(home.path().join("sessions").join("etl.env"), "AMUX_MAX_DOING_PER_SESSION=\"2\"\n").unwrap();
        assert_eq!(super::wip_cap_in(home.path(), "etl", None), 2, "the worker's own scope");
        assert_eq!(super::wip_cap_in(home.path(), "other", None), 1, "unset is 1");
        assert_eq!(super::wip_cap_in(home.path(), "etl", Some("3")), 3, "the process env wins");
        assert_eq!(super::wip_cap_in(home.path(), "etl", Some("0")), 1, "never below 1");
    }
}

#[cfg(test)]
mod lane_status_index_tests {
    use super::*;

    /// AF-1120: the per-lane status reads must narrow to the lane's cards in
    /// that status inside the index. On idx_issues_session they fetched every
    /// card the lane ever had from the table, which the server sample showed as
    /// page reads under lane_loop.
    #[test]
    fn a_lanes_status_reads_narrow_inside_the_index() {
        let home = tempfile::tempdir().unwrap();
        let store = crate::db::Store::open(&home.path().join("db")).unwrap();
        let conn = store.read().unwrap();
        for sql in [
            format!("SELECT COUNT(*) FROM issues i WHERE {}", dispatchable_where()),
            "SELECT i.id FROM issues i WHERE i.session=?1 AND i.status='backlog'".to_string(),
        ] {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let unbound = vec![rusqlite::types::Null; stmt.parameter_count()];
            let plan = stmt
                .query_map(rusqlite::params_from_iter(unbound), |r| r.get::<_, String>(3))
                .unwrap()
                .flatten()
                .collect::<Vec<_>>()
                .join("; ");
            assert!(plan.contains("idx_issues_session_status (session=? AND status=?)"), "{plan}");
        }
    }
}
