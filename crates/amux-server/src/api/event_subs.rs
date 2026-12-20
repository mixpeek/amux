//! Event subscriptions, the parts beside the engine in `signals.rs`
//! (docs/design/event-subscriptions.md; the owner, 2026-11-11: "workers can
//! 'subscribe' to events and there's a list of events across every piece of
//! activity it can listen to and define its own natural language -> filters
//! criteria").
//!
//! - The catalog: every event type actually emitted, with its count, fields
//!   and an example, computed from `session_events` and `board_change_log`.
//! - Filters: a JSON predicate over an event, checked by code on every event.
//! - Compile: the helper model turns plain words into a type pattern and a
//!   filter ONCE, at subscribe time, against the catalog's real fields.
//! - Judge: for fuzzy criteria, the model says yes or no on events the filter
//!   already passed, capped per subscription per hour.
//! - Notify: a post in #general by "amux events" (later fires of the same
//!   subscription reply in its thread) and a push to the owner's devices.
//! - Board CDC rows as `board.card.*` events.

use serde_json::{json, Map, Value};
use std::sync::Arc;

use super::mdai::ModelClient;
use super::AppState;

/// Columns 0157 adds, also added here when missing, so a store that runs only
/// `ensure_subscription_tables` (router tests) has the same shape.
const SUB_COLUMNS: &[(&str, &str)] = &[
    ("criteria", "TEXT NOT NULL DEFAULT ''"),
    ("filter", "TEXT NOT NULL DEFAULT ''"),
    ("owner", "TEXT NOT NULL DEFAULT ''"),
    ("judge", "INTEGER NOT NULL DEFAULT 0"),
    ("dedupe_key", "TEXT NOT NULL DEFAULT ''"),
    ("notify_post", "INTEGER"),
];
const FIRE_COLUMNS: &[(&str, &str)] = &[("event_id", "INTEGER"), ("dedupe_key", "TEXT NOT NULL DEFAULT ''")];

pub(crate) fn ensure_columns(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    for (table, cols) in [("signal_subscriptions", SUB_COLUMNS), ("signal_fires", FIRE_COLUMNS)] {
        let have: Vec<String> = conn
            .prepare(&format!("PRAGMA table_info({table})"))?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<_, _>>()?;
        for (name, ty) in cols {
            if !have.iter().any(|h| h == name) {
                // Two connections can race to add the same column; the loser's
                // "duplicate column" is the outcome both wanted.
                if let Err(e) = conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {name} {ty}"), []) {
                    if !e.to_string().contains("duplicate column") {
                        tracing::warn!(target: "amux::signals", table, column = name, error = %e,
                            verdict = "subscription_column_add_failed", "could not add an event-subscription column");
                        return Err(e);
                    }
                }
            }
        }
    }
    // event_dispatch_cursor is created by migration 0157.
    Ok(())
}

// ---- the event as a filter sees it ------------------------------------------

/// One flat object for filters and templates: `type`, `session`, `source`
/// and every top-level field of `data` (data wins only where it does not
/// collide with those three).
pub(crate) fn event_view(event_type: &str, session: &str, source: &str, data: &Value) -> Value {
    let mut m = Map::new();
    if let Some(o) = data.as_object() {
        for (k, v) in o {
            m.insert(k.clone(), v.clone());
        }
    }
    m.insert("type".into(), json!(event_type));
    m.insert("session".into(), json!(session));
    m.insert("source".into(), json!(source));
    Value::Object(m)
}

fn field<'a>(ev: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = ev;
    for part in path.split('.') {
        cur = cur.get(part)?;
    }
    Some(cur)
}

fn as_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn as_num(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// Whether `ev` passes `filter`. An empty or null filter passes everything.
/// Shapes: `{"all": [..]}`, `{"any": [..]}`, `{"not": f}`, and a condition
/// `{"field": "reason", "op": "eq", "value": "captcha"}` with ops `eq`, `ne`,
/// `in`, `contains` (case-insensitive), `regex`, `gt`, `lt` and `exists`.
/// A filter this code cannot read fails closed: it matches nothing.
pub(crate) fn filter_matches(filter: &Value, ev: &Value) -> bool {
    match filter {
        Value::Null => true,
        Value::Object(o) if o.is_empty() => true,
        Value::Object(o) => {
            if let Some(all) = o.get("all").and_then(Value::as_array) {
                return all.iter().all(|f| filter_matches(f, ev));
            }
            if let Some(any) = o.get("any").and_then(Value::as_array) {
                return any.iter().any(|f| filter_matches(f, ev));
            }
            if let Some(not) = o.get("not") {
                return !filter_matches(not, ev);
            }
            let (Some(path), Some(op)) = (o.get("field").and_then(Value::as_str), o.get("op").and_then(Value::as_str)) else {
                return false;
            };
            let want = o.get("value").unwrap_or(&Value::Null);
            let got = field(ev, path);
            match op {
                "exists" => got.is_some_and(|g| !g.is_null()),
                "eq" => got.is_some_and(|g| as_text(g).eq_ignore_ascii_case(&as_text(want))),
                // A field the event does not have is not "different": it fails,
                // like every other value operator.
                "ne" => got.is_some_and(|g| !g.is_null() && !as_text(g).eq_ignore_ascii_case(&as_text(want))),
                "in" => got.is_some_and(|g| {
                    want.as_array().is_some_and(|a| a.iter().any(|w| as_text(g).eq_ignore_ascii_case(&as_text(w))))
                }),
                "contains" => got.is_some_and(|g| as_text(g).to_lowercase().contains(&as_text(want).to_lowercase())),
                "regex" => got.is_some_and(|g| {
                    regex::RegexBuilder::new(&as_text(want)).case_insensitive(true).size_limit(1 << 16).build()
                        .is_ok_and(|re| re.is_match(&as_text(g)))
                }),
                "gt" => got.and_then(as_num).zip(as_num(want)).is_some_and(|(g, w)| g > w),
                "lt" => got.and_then(as_num).zip(as_num(want)).is_some_and(|(g, w)| g < w),
                _ => false,
            }
        }
        _ => false,
    }
}

/// Why `filter` cannot be read, if it cannot. [`filter_matches`] fails closed
/// on a shape it does not know, so a typo there saves as a trigger that never
/// fires and says nothing; this names the problem when the filter is written.
pub(crate) fn filter_problem(filter: &Value) -> Option<String> {
    const OPS: [&str; 8] = ["eq", "ne", "in", "contains", "regex", "gt", "lt", "exists"];
    match filter {
        Value::Null => None,
        Value::Object(o) if o.is_empty() => None,
        Value::Object(o) => {
            for k in ["all", "any"] {
                if let Some(v) = o.get(k) {
                    let Some(items) = v.as_array() else {
                        return Some(format!("\"{k}\" must be a list of filters"));
                    };
                    return items.iter().find_map(filter_problem);
                }
            }
            if let Some(n) = o.get("not") {
                return filter_problem(n);
            }
            let field = o.get("field").and_then(Value::as_str).map(str::trim).unwrap_or("");
            if field.is_empty() {
                return Some(format!("a condition needs \"field\" (or all/any/not): {filter}"));
            }
            let op = o.get("op").and_then(Value::as_str).unwrap_or("");
            if !OPS.contains(&op) {
                return Some(format!("op {op:?} on {field} is not one of {}", OPS.join(", ")));
            }
            let want = o.get("value").unwrap_or(&Value::Null);
            if op == "in" && !want.is_array() {
                return Some(format!("op \"in\" on {field} needs a list value"));
            }
            if op == "regex" {
                if let Err(e) = regex::RegexBuilder::new(&as_text(want)).size_limit(1 << 16).build() {
                    return Some(format!("regex on {field} does not compile: {e}"));
                }
            }
            None
        }
        other => Some(format!("a filter is a JSON object, not {other}")),
    }
}

/// `{{field}}` placeholders filled from the event view; unknown ones become
/// empty, so a dedupe key never carries a literal `{{...}}`.
pub(crate) fn fill(template: &str, ev: &Value) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(i) = rest.find("{{") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let Some(j) = after.find("}}") else {
            out.push_str(&rest[i..]);
            return out;
        };
        let key = after[..j].trim();
        if key == "data" {
            out.push_str(&ev.to_string());
        } else {
            out.push_str(&field(ev, key).map(as_text).unwrap_or_default());
        }
        rest = &after[j + 2..];
    }
    out.push_str(rest);
    out
}

// ---- the board as events ------------------------------------------------------

/// A `board_change_log` row as an event: `board.card.created`, `.moved` (the
/// status changed), `.updated` or `.deleted`. `session` is the card's lane.
pub(crate) fn board_event(conn: &rusqlite::Connection, row_id: &str, op: &str, old_status: Option<&str>,
    new_status: Option<&str>, changed_by: Option<&str>) -> (String, String, Value) {
    let (title, session, item_type) = conn
        .query_row("SELECT title, COALESCE(session,''), COALESCE(type,'') FROM issues WHERE id = ?1", [row_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
        .unwrap_or_default();
    let kind = match op {
        "INSERT" => "created",
        "DELETE" => "deleted",
        _ if old_status.is_some() && old_status != new_status => "moved",
        _ => "updated",
    };
    let data = json!({
        "id": row_id, "title": title, "lane": session, "card_type": item_type,
        "old_status": old_status, "status": new_status, "changed_by": changed_by,
    });
    (format!("board.card.{kind}"), session, data)
}

// ---- the catalog --------------------------------------------------------------

/// What each common type means. A type that is emitted and not listed here is
/// reported `documented: false`, so the catalog itself shows the drift.
const MEANINGS: &[(&str, &str)] = &[
    ("worker.deleted", "a worker was deleted: its folder (dir), the repo and branch checked out there, whether that folder is a linked worktree and still exists, and whether amux reclaimed its own worktree. A shell schedule with trigger_on=worker.deleted is the place for the owner's own cleanup (api/worker_deleted.rs)"),
    ("browser.blocked", "a browser route landed on a page it cannot get past by itself: reason captcha or bot_check, with provider, url, profile and worker"),
    ("browser.route.start", "a worker started a browser route (profile, url)"),
    ("browser.route.action", "a worker acted in a browser route (click, type, key) and the page it ended on"),
    ("browser.route.state", "a worker read a browser route's page"),
    ("browser.route.status", "a browser route's status was read"),
    ("browser.started", "a browser was launched for a profile"),
    ("browser.stopped", "a browser was stopped"),
    ("browser.navigated", "a browser went to a url"),
    ("email.received", "a new email arrived in a connected Gmail inbox: fields account (the inbox), from (\"Name <addr>\"), from_address, from_domain, to, cc, subject, snippet (the first lines), thread_id, message_id, labels, unread, bulk (true for a mailing list or newsletter). Match a sender with eq on from_address or from_domain, an inbox with eq on account, drop newsletters with bulk eq false; judge when the request is about what the mail means"),
    ("slack.message", "a person wrote in a Slack channel or DM the amux app's bot is in (Events API at /api/bridge/hook/slack, signature-checked; the bot's own posts are not events): fields team (workspace id), channel (id), channel_type (channel, group, im, mpim), user (Slack user id), text, ts, thread_ts (the thread's parent ts, empty for a top-level message), is_reply, key. Match a channel with eq on channel, a workspace with eq on team, top-level only with is_reply eq false; judge when the request is about what the message means. A reply is posted through the chat bridge (link the channel with /link) and held for the owner's approval"),
    ("linkedin.message_received", "a new LinkedIn message (read or not) to the owner (read from the ethan browser profile about every 45 minutes, without opening it): fields account, from_name, snippet (the list preview), time_label (LinkedIn's own label, such as 3:45 PM or Nov 14), is_inmail, sponsored, conversation_url (the inbox; the list has no per-thread link), key. Match a sender with eq on from_name, drop InMail with is_inmail eq false; judge when the request is about what the message means"),
    ("linkedin.notification", "a new card on the owner's LinkedIn notifications page (read from the ethan browser profile about every 45 minutes; opening that page clears LinkedIn's unread notification badge, for the owner too): fields account, kind (comment, reaction, mention, profile_view, repost, endorsement, connection_accepted, post_stats, post, milestone, job or other, classified from the text), actor (the first bold name, may be empty), text (the card's sentence), time_label, url (when the card links a post or profile), key. Match comments on the owner's posts with eq on kind comment, a person with contains on text or eq on actor; judge when the request is about what was said"),
    ("linkedin.invitation_received", "a new pending LinkedIn connection invitation to the owner (read from the ethan browser profile's received-invitations page about every 45 minutes; nothing is accepted or ignored): fields account, name, headline, note (the invitation's message, often empty), key. Match a person with eq on name, invitations with a message with ne on note \"\"; judge when the request is about who they are"),
    ("crm.channel.changed", "a watched CRM channel shows something new (a company's careers page lists a new job, a person's profile a new post): fields channel_id, kind (careers, website, linkedin, x, instagram, ...), owner_kind (contact or account), owner_id, owner_name, url, added (the new items, each with title and maybe url), n_added, summary, checked_by. Match a company or person with eq on owner_name or owner_id, a kind with eq on kind; judge when the request is about what the change means"),
    ("crm.touch.approved", "the owner approved a planned outreach touch in the CRM, so its assignee does it now (except an email with mailbox set, which the CRM sends itself from its sending pool, and a message with send_via set (imessage, sms, whatsapp, slack, telegram, discord), which the CRM sends itself: for those the assignee does nothing): fields id, contact_id, contact_name, account_name, channel (linkedin, x, email, ...), action (dm, comment, connect, email, ...), body (the approved text), target_url, assignee. A worker matches its own with eq on assignee"),
    ("crm.touch.done", "a CRM touch was done or failed: fields id, contact_id, contact_name, channel, action, status (done or failed), result, result_url, done_by"),
    ("crm.contact.replied", "a person in the CRM wrote back: an email from their address or a LinkedIn message from their exact name, attached to their activity: fields contact_id, name, channel (email or linkedin), subject, snippet, open_touches (planned, drafted or approved touches still open for them), planned (sequence steps a LinkedIn message's accept just planned). Stop a sequence when open_touches is over 0. Read it and record its intent with POST /api/crm/replies/<interaction_id>/intent"),
    ("crm.touch.due", "an open CRM touch's due day has come, announced once: fields id, contact_id, contact_name, account_name, channel, action, status (planned: draft it; drafted: waiting for the owner; approved: do it), sequence, step, due_date, assignee, next (what to do), brief_url (the person's brief to personalise from). A worker matches its own with eq on assignee"),
    ("crm.signup", "an amux Cloud order reached the CRM or changed status: the person, their company and a deal \"amux Cloud <slug>\" are made or updated from it: fields contact_id, name, email, account_id, account_name, deal_id, stage (lead, trial, won, lost), previous_stage, change (new or status), status (the Stripe subscription status), slug, url, plan, amount_usd, mode (live or test), source, ready, activation. Plan the welcome touch with eq on change new; skip test orders with eq on mode live"),
    ("crm.contact.booked", "a person in the CRM booked a meeting (a /demo booking logged as an inbound meeting, or a booking; a meeting note with no inbound direction is not one): their sequences stop, their deal moves to demo and a prep touch is planned for whoever worked them: fields contact_id, name, interaction_id, type, date, notes, stopped_sequences, skipped_touches, deal (the stage move, or null), prep_touch_id. Prepare the demo with eq on contact_id"),
    ("crm.deal.stage", "a CRM deal moved stage (lead, qualification, demo, trial, proposal, won, lost), kept in its stage history: fields deal_id, title, account_id, account_name, from, to, by, why, next_step. Watch closes with eq on to won; the owner's hand-offs with eq on to demo"),
    ("crm.mailbox.paused", "a sending inbox in the CRM's pool was paused because too many of its cold emails bounced over 7 days (AMUX_CRM_MAILBOX_MAX_BOUNCE_PCT): fields address, why, bounced_7d, sent_7d, bounce_rate. Clean the list (the bounced people are marked), then the owner sets it active again with PATCH /api/crm/mailboxes/<address>"),
    ("crm.touch.accepted", "a LinkedIn connection request from a CRM touch was accepted (recorded by the checking worker, or seen from a message they sent): fields id, contact_id, contact_name, channel, by, planned (the sequence step that waited for this accept and is now planned, or null). Send the follow-up DM with eq on contact_id"),
    ("crm.reply.classified", "a worker read a reply and recorded its intent, and the CRM made the move it implies: fields interaction_id, contact_id, name, intent (interested, book_later, objection, not_interested, referral), why, deal (the stage move, or null), referral_contact_id, note. Draft the booking push with eq on intent interested"),
    ("crm.funnel.changed", "a number in the CRM funnel (GET /api/crm/funnel, contract crm.funnel.v1) may have moved: fields contract, reason (deal_stage, booked, reply_classified), contact_id, sequences. Re-read the funnel instead of polling it"),
    ("board.card.created", "a board card was created (id, title, lane, status)"),
    ("board.card.moved", "a board card changed status (old_status, status)"),
    ("board.card.updated", "a board card was edited without a status change"),
    ("board.card.deleted", "a board card was deleted"),
    ("session.native_status", "a hook from a worker's own CLI: event is UserPromptSubmit (a turn started), PreToolUse, PostToolUse, or Stop (it finished its turn); session is the worker's name"),
    ("session.status_decided", "the status amux decided for a worker"),
    ("session.desc_updated", "a worker's description changed (from, to, by)"),
    ("session.context_low", "a worker is low on context"),
    ("message.sent", "a message was sent to a worker"),
    ("message.queued", "a message was queued for a busy worker"),
    ("message.delivered", "a queued message reached its worker"),
    ("deploy.wake", "a new build went live and a worker was told to check its commits"),
    ("chat.message", "a message in a worker's Chat tab"),
    ("task.renamed", "a worker's card title changed"),
    ("call.requested", "a worker asked amux to place a phone call (call_id, worker, to, contact, contact_name, goal)"),
    ("call.held", "a requested call is waiting for the owner's approval because its number is not on the allowlist"),
    ("call.started", "the call bridge accepted a call and is dialing (call_id, worker, to, contact)"),
    ("call.completed", "a call ended: status is completed, no_answer, busy, failed, canceled or declined, with outcome, worker, to, contact, contact_name, goal and duration_s"),
    // Harness events emitted through api/amux_events.rs.
    ("schedule.run.started", "a schedule started a run (schedule_id, title, kind shell or tmux, worker, run_id, source)"),
    ("schedule.run.finished", "a schedule's run finished: status ok, delivered, queued, refused or error, with exit_code for shell runs and secs it took"),
    ("file.version.recorded", "amux recorded a new version of a file (path, actor, source such as editor or api, seq, size in bytes)"),
    ("social.post.published", "a social post went live (platform, account, worker, post_id, url, origin api or queue)"),
    ("social.post.failed", "a social post did not go live: verdict failed, or uncertain when it may be live; with platform, account, worker and error"),
    ("land.result", "the land queue finished a land: verdict merged or refused, with worker, sha, merged_sha and why"),
    ("ci.main.green", "main's CI passed on a push the land queue made (repo, sha, lanes)"),
    ("ci.main.red", "main's CI failed on a push the land queue made (repo, sha, lanes)"),
    ("outbound.held", "an outbound message waits for the owner's approval (id, channel such as email, linkedin or whatsapp, worker)"),
    ("outbound.approved", "the owner approved a held outbound message (id, channel, worker, by)"),
    ("outbound.rejected", "the owner rejected a held outbound message (id, channel, worker, by)"),
    ("outbound.withdrawn", "the worker that filed a held outbound message withdrew it before the owner decided (id, channel, worker)"),
    ("scope.env.changed", "an env key was set or removed at a scope (level global, group or worker; name, key, op, actor). Values are never included"),
    ("scope.changed", "a scope capability other than env changed (level, name, capability, actor)"),
    ("resources.constraint.raised", "the machine became strained or critical: kind load, memory or disk, its value against the floor it crossed, and reasons"),
    ("resources.constraint.cleared", "the machine returned to ok from strained or critical"),
    // Types that were emitted without a description until 2026-12-20.
    ("browser.action", "a worker acted in a browser (action, url_before, url_after, latency_ms, http_status)"),
    ("browser.cdp.command", "a CDP command went through amux's logging proxy (command, profile)"),
    ("browser.cdp.granted", "a worker was given raw CDP access to a browser profile, with its reason"),
    ("browser.cdp.session", "a raw CDP session ended: commands sent, by method, duration"),
    ("browser.route.stop", "a worker stopped its browser route"),
    ("browser.route.screenshot", "a worker took a screenshot in a browser route"),
    ("browser.route.advance", "a browser route moved to its next backend because the current one could not reach the goal"),
    ("browser.observed", "a worker read a page's text and elements (url, element_count)"),
    ("browser.profile_saved", "a browser profile's sign-ins were saved (profile, domain_count)"),
    ("browser.profile_created", "a browser profile was created (profile, launched, launch_error)"),
    ("task.cardless", "a prompt ran without a board card (reason)"),
    ("task.cardless_rejected", "a substantive prompt asked to run without a card and was refused"),
    ("task.claimed", "a worker claimed a board card (issue, from status)"),
    ("task.blocker_recovery", "amux recovered a card that was blocked on something a worker can resolve"),
    ("task.resume_suppressed", "amux chose not to resume a worker on a card (cause, issue)"),
    ("task.captured", "a prompt was captured as a board card (issue, status, reason)"),
    ("task.attribution_pending", "a captured card is waiting for its worker attribution"),
    ("task.resumed", "amux resumed a worker on a card (cause, issue)"),
    ("task.blocked_normalized", "a card's blocked state was rewritten to the allowed reasons (from, to, blocked_on)"),
    ("task.lease_reclaimed", "a card's claim lease expired and was taken back (holder, silent_s, ttl_s)"),
    ("task.claim_reconcile_requested", "amux asked a worker to reconcile its claimed cards"),
    ("send.lifecycle_refused", "a message was refused because the sender or target worker is stopped or archived"),
    ("send.peer_input_refused", "a worker-to-worker message was refused (code, origin, target)"),
    ("send.isolated_refused", "a message to an isolated worker from another worker was refused"),
    ("steering.stalled", "queued steering for a worker has not been delivered (queued, oldest_age_s, blocked_reason)"),
    ("steering.undelivered", "a steering message could not reach its worker (blocked_reason, held_by)"),
    ("turn_end.owner_ask", "a worker ended its turn with a question for the owner (sentence)"),
    ("session.started", "a worker started (resumed, resume_reason, caller)"),
    ("session.auto_resumed", "amux resumed a worker by itself (reason, disposition)"),
    ("session.start_failed", "a worker failed to start (message)"),
    ("session.rate_limited", "a worker hit its model rate limit (reset_at)"),
    ("session.rate_limit_reset", "a worker's rate limit reset"),
    ("session.input_required", "a worker is waiting at a prompt that needs input"),
    ("session.composer_stuck", "text sat unsent in a worker's composer"),
    ("session.account_switch_answered", "amux answered an account-switch prompt for a worker (from, to)"),
    ("session.steer_dead_lettered", "a steering message expired before delivery (sender, age_s, reason)"),
    ("session.control_noop", "a pause, resume or stop request changed nothing (control)"),
    ("session.stopped", "a worker stopped"),
    ("session.rename.started", "a worker rename began (old, new)"),
    ("session.renamed", "a worker was renamed (old, new)"),
    ("session.own_draft_submitted", "amux submitted a draft the worker itself left in its composer"),
    ("autofix.filed", "autofix filed a card for a detected problem (detector, card, signature)"),
    ("autofix.inv_resolved", "an invariant autofix had filed a card for is passing again (card)"),
    ("autofix.quiet", "an autofix card's problem stopped recurring (card)"),
    ("backlog.drained", "amux moved backlog cards to todo for an idle worker (from, to, started)"),
    ("board.commit_mention", "a commit named a board card (card)"),
    ("board.bulk_migrated", "cards were moved in bulk between statuses (from, to, moved, refused)"),
    ("message.duplicate", "a message repeated one sent moments earlier and was flagged (prior_id, age_s)"),
    ("message.voided", "a queued message was cancelled before delivery (reason, became)"),
    ("claim.dependency_blocked", "a card claim was refused because the card waits on another (blocking, claimer)"),
    ("advance.nudged", "amux nudged a worker to advance a card (issue, kind, status)"),
    ("memory.dream", "a worker's memory was consolidated (bytes)"),
    ("verify.nudge", "amux asked a worker to verify its done cards (cards, done_count)"),
    ("goal_loop.park", "a goal loop parked because its goal needs the owner (goal, card)"),
    ("goal_loop.stall", "a goal loop stopped making progress (goal, similarity, span_s)"),
    ("advance.routed", "a card awaiting review was routed to its reviewer (issue, status, reviewer)"),
    ("board.overlap", "a new card looked like one already open (the cards it overlaps)"),
    ("ci.deploy_escalation", "the build was held back from deploying for long enough that autofix escalated it"),
    ("continue.nudge", "amux told an idle worker with open cards to continue"),
    ("fanout.integrated", "a fan-out worker's results were integrated into its parent's checkout"),
    ("fanout.decommissioned", "a finished fan-out worker was retired and its worktree removed"),
    ("health.sleep", "a sleep record arrived from HealthKit"),
    ("health.workout", "a workout record arrived from HealthKit"),
    ("needsyou.renag", "amux reminded the owner about a card waiting on them (issue, kind)"),
    ("pickup.decompose_nudge", "amux asked a worker to split a card that holds several tasks"),
    ("pickup.reclaimed_stale", "a card held too long without progress was taken back (issue, held_h, blocking)"),
    ("send.probe_refused", "a message that only probed a worker was refused"),
    ("send.stopped_refused", "a message to a stopped worker was refused"),
    ("session.codex_update_relaunch", "a Codex worker was relaunched after a CLI update"),
    ("session.conversation_recycled", "a worker's conversation was replaced with a fresh one"),
    ("session.rate_limit_answered", "amux answered a worker's rate-limit prompt by the owner's policy"),
    ("session.resume_mode_answered", "amux answered a worker's resume-mode prompt by the owner's policy"),
    ("session.stale_draft_cleared", "an old unsent draft was cleared from a worker's composer"),
    ("session.stop_failed", "a worker could not be stopped"),
    ("session.yolo_prompt_approved", "amux accepted a worker CLI's permission-mode prompt"),
    ("task.claim_reconcile_failed", "reconciling a worker's claimed cards failed"),
    ("task.resume_failed", "amux could not resume a worker on a card"),
    ("task.turn_ended_without_outcome", "a worker ended its turn on a card without recording an outcome"),
    ("worker.type_changed", "a worker's type changed (from, to)"),
];

pub(crate) fn meaning(event_type: &str) -> Option<&'static str> {
    MEANINGS.iter().find(|(t, _)| *t == event_type).map(|(_, m)| *m)
}

const SAMPLES_PER_TYPE: i64 = 20;

/// How long a computed catalog counts as fresh. Computing it groups a week of
/// session_events, and SQLite plans that as a walk of the whole table (1.0M
/// rows on 2026-12-10) that took 38-52s once the pages were cold, which made
/// the MCP `events` tool look hung (Muse, 2026-12-09). Event types change
/// slowly, so a stale catalog is served at once while a fresh one is
/// computed in the background ([`catalog_served`]), and the server warms it
/// at boot ([`warm_catalog`]).
pub(crate) const CATALOG_TTL_S: f64 = 900.0;

fn catalog_cache() -> &'static std::sync::Mutex<std::collections::HashMap<i64, (f64, Value)>> {
    static C: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<i64, (f64, Value)>>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// The last catalog computed for `days`, fresh or not, with its age.
pub(crate) fn cached_catalog(days: i64, now: f64) -> Option<(Value, f64)> {
    let c = catalog_cache().lock().ok()?;
    let (at, v) = c.get(&days)?;
    Some((v.clone(), now - at))
}

fn refreshing() -> &'static std::sync::Mutex<std::collections::HashSet<i64>> {
    static R: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<i64>>> = std::sync::OnceLock::new();
    R.get_or_init(Default::default)
}

/// Recompute the catalog for `days` in the background, one at a time per `days`.
pub(crate) fn refresh_catalog(state: &AppState, days: i64) {
    if !refreshing().lock().map(|mut r| r.insert(days)).unwrap_or(false) {
        return;
    }
    let store = state.store.clone();
    tokio::spawn(async move {
        let t = std::time::Instant::now();
        let r = store.read_async(move |conn| Ok(catalog_remembered(conn, days)?)).await;
        if let Ok(mut set) = refreshing().lock() {
            set.remove(&days);
        }
        match r {
            Ok(_) => tracing::info!(days, took_ms = t.elapsed().as_millis() as u64, measured = true, n_considered = 1,
                verdict = "event_catalog_refreshed", "event catalog recomputed in the background"),
            Err(e) => tracing::warn!(days, error = %e, measured = false, n_considered = 0,
                verdict = "event_catalog_refresh_failed", "event catalog could not be recomputed; the last one is still served"),
        }
    });
}

/// The catalog a caller gets: the cached one at once (refreshed in the
/// background when older than [`CATALOG_TTL_S`]), or a computed one when
/// none exists yet.
pub(crate) async fn catalog_served(state: &AppState, days: i64) -> Result<Value, String> {
    if let Some((mut v, age)) = cached_catalog(days, crate::config::now_f64()) {
        if age >= CATALOG_TTL_S {
            refresh_catalog(state, days);
        }
        v["cached_age_s"] = json!(age.round());
        v["stale"] = json!(age >= CATALOG_TTL_S);
        return Ok(v);
    }
    state.store.read_async(move |conn| Ok(catalog_remembered(conn, days)?)).await.map_err(|e| e.to_string())
}

/// Compute the week's catalog once at boot, so no caller waits on a cold scan.
pub(crate) fn warm_catalog(state: &AppState) {
    refresh_catalog(state, 7);
}

/// [`catalog`], remembered. Call it inside the read so a caller that stops
/// waiting still leaves the result for the next one.
pub(crate) fn catalog_remembered(conn: &rusqlite::Connection, days: i64) -> rusqlite::Result<Value> {
    let v = catalog(conn, days)?;
    if let Ok(mut c) = catalog_cache().lock() {
        c.insert(days, (crate::config::now_f64(), v.clone()));
    }
    Ok(v)
}

/// Every type emitted in the last `days`, busiest first: count, last seen,
/// the field names in its recent `data`, one example and its meaning.
pub(crate) fn catalog(conn: &rusqlite::Connection, days: i64) -> rusqlite::Result<Value> {
    let since = crate::config::now_f64() - (days * 86_400) as f64;
    let mut stmt = conn.prepare(
        "SELECT type, COUNT(*), MAX(ts) FROM session_events WHERE ts >= ?1 GROUP BY type ORDER BY COUNT(*) DESC",
    )?;
    let types: Vec<(String, i64, f64)> =
        stmt.query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
    let mut sample = conn.prepare(
        "SELECT session, source, data FROM session_events WHERE type = ?1 ORDER BY id DESC LIMIT ?2",
    )?;
    let mut out = Vec::new();
    let mut considered = 0i64;
    for (t, n, last) in &types {
        considered += n;
        let rows: Vec<(String, String, Option<String>)> = sample
            .query_map(rusqlite::params![t, SAMPLES_PER_TYPE], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        let mut fields = std::collections::BTreeSet::new();
        let mut example = Value::Null;
        for (session, source, data) in &rows {
            let d: Value = data.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
            if let Some(o) = d.as_object() {
                fields.extend(o.keys().cloned());
            }
            if example.is_null() {
                example = clip(event_view(t, session, source, &d));
            }
        }
        out.push(entry(t, *n, *last as i64, fields, example));
    }
    // The board, from its change log (changed_at is seconds).
    let mut board = conn.prepare(
        "SELECT operation, (old_status IS NOT NULL AND COALESCE(old_status,'') <> COALESCE(new_status,'')), COUNT(*), MAX(changed_at) \
         FROM board_change_log WHERE changed_at >= ?1 GROUP BY 1, 2",
    )?;
    let rows: Vec<(String, bool, i64, f64)> = board
        .query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()
        .unwrap_or_default();
    let mut by_kind: std::collections::BTreeMap<&str, (i64, i64)> = Default::default();
    for (op, moved, n, last) in rows {
        let kind = match op.as_str() {
            "INSERT" => "board.card.created",
            "DELETE" => "board.card.deleted",
            _ if moved => "board.card.moved",
            _ => "board.card.updated",
        };
        let e = by_kind.entry(kind).or_insert((0, 0));
        e.0 += n;
        e.1 = e.1.max(last as i64);
    }
    let board_fields: std::collections::BTreeSet<String> =
        ["id", "title", "lane", "card_type", "old_status", "status", "changed_by"].iter().map(|s| s.to_string()).collect();
    for (kind, (n, last)) in by_kind {
        considered += n;
        out.push(entry(kind, n, last, board_fields.clone(), Value::Null));
    }
    // A type that exists in code but has not fired yet still belongs in the
    // list a subscriber picks from.
    for (t, _) in MEANINGS {
        if !out.iter().any(|e| e["type"] == *t) {
            out.push(entry(t, 0, 0, Default::default(), Value::Null));
        }
    }
    // A type in the event table with no description is a gap the source scan
    // (tests::every_emitted_type_is_documented) missed: say so once per type.
    static WARNED: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeSet<String>>> = std::sync::OnceLock::new();
    for e in out.iter().filter(|e| e["documented"] == false) {
        let t = e["type"].as_str().unwrap_or("").to_string();
        if WARNED.get_or_init(Default::default).lock().map(|mut w| w.insert(t.clone())).unwrap_or(false) {
            tracing::warn!(target: "amux::events", event_type = %t, count = e["count"].as_i64().unwrap_or(0), measured = true,
                n_considered = 1, verdict = "event_type_undocumented",
                "an event type in the table has no description in event_subs::MEANINGS; add one so the scheduler picker can explain it");
        }
    }
    Ok(json!({
        "measured": true, "n_considered": considered, "days": days,
        "types": out, "count": out.len(),
        "undocumented": out.iter().filter(|e| e["documented"] == false).count(),
    }))
}

/// The fields of a type amux itself emits, known before the first one fires.
/// A filter is checked against a type's fields, and a type seen 0 times has
/// none observed, so without this a subscription to it compiled and was then
/// refused ("the filter reads fields email.received does not have").
const BOARD_FIELDS: &[&str] = &["id", "title", "lane", "card_type", "old_status", "status", "changed_by"];

pub(crate) const DECLARED_FIELDS: &[(&str, &[&str])] = &[
    ("worker.deleted", super::worker_deleted::FIELDS),
    (
        "email.received",
        &["account", "from", "from_address", "from_domain", "to", "cc", "subject", "snippet", "thread_id", "message_id",
            "gmail_id", "labels", "unread", "bulk", "date"],
    ),
    ("slack.message", &["team", "channel", "channel_type", "user", "text", "ts", "thread_ts", "is_reply", "key"]),
    (
        "linkedin.message_received",
        &["account", "from_name", "snippet", "time_label", "is_inmail", "sponsored", "conversation_url", "key"],
    ),
    ("linkedin.notification", &["account", "kind", "actor", "text", "time_label", "url", "key"]),
    ("linkedin.invitation_received", &["account", "name", "headline", "note", "key"]),
    ("crm.channel.changed", &["channel_id", "kind", "owner_kind", "owner_id", "owner_name", "url", "added", "n_added", "summary", "checked_by"]),
    ("crm.touch.approved", &["id", "contact_id", "contact_name", "account_id", "account_name", "channel", "action", "body", "target_url", "assignee", "due_date", "sequence", "step", "mailbox", "send_via"]),
    ("crm.touch.done", &["id", "contact_id", "contact_name", "channel", "action", "status", "result", "result_url", "done_by"]),
    ("crm.contact.replied", &["contact_id", "name", "interaction_id", "channel", "subject", "snippet", "open_touches", "stopped_touches", "planned"]),
    ("crm.touch.due", &["id", "contact_id", "contact_name", "account_name", "channel", "action", "status", "sequence", "step", "due_date", "assignee", "next", "brief_url"]),
    ("crm.signup", &["contact_id", "name", "email", "account_id", "account_name", "deal_id", "stage", "previous_stage", "change", "status", "slug", "url", "plan", "amount_usd", "mode", "source", "ready", "activation"]),
    ("crm.contact.booked", &["contact_id", "name", "interaction_id", "type", "date", "notes", "stopped_sequences", "skipped_touches", "deal", "prep_touch_id"]),
    ("crm.deal.stage", &["deal_id", "title", "account_id", "account_name", "from", "to", "by", "why", "next_step"]),
    ("crm.touch.accepted", &["id", "contact_id", "contact_name", "channel", "by", "planned"]),
    ("crm.mailbox.paused", &["address", "why", "bounced_7d", "sent_7d", "bounce_rate"]),
    ("crm.reply.classified", &["interaction_id", "contact_id", "name", "intent", "why", "deal", "referral_contact_id", "call_touch_id", "note"]),
    ("crm.funnel.changed", &["contract", "reason", "contact_id", "sequences"]),
    ("board.card.moved", BOARD_FIELDS),
    ("board.card.created", BOARD_FIELDS),
    ("board.card.updated", BOARD_FIELDS),
    ("board.card.deleted", BOARD_FIELDS),
    ("schedule.run.started", &["schedule_id", "title", "kind", "worker", "run_id", "status", "source", "delivery"]),
    ("schedule.run.finished", &["schedule_id", "title", "kind", "worker", "run_id", "status", "exit_code", "secs", "source", "delivery"]),
    ("file.version.recorded", &["path", "actor", "source", "seq", "size"]),
    ("social.post.published", &["platform", "account", "worker", "post_id", "url", "verdict", "error", "origin"]),
    ("social.post.failed", &["platform", "account", "worker", "post_id", "url", "verdict", "error", "origin"]),
    ("land.result", &["land_id", "worker", "verdict", "sha", "shas", "merged_sha", "why"]),
    ("ci.main.green", &["repo", "sha", "base_sha", "lanes", "ci"]),
    ("ci.main.red", &["repo", "sha", "base_sha", "lanes", "ci"]),
    ("outbound.held", &["id", "channel", "action", "host", "worker", "state"]),
    ("outbound.approved", &["id", "channel", "action", "host", "worker", "state", "by", "note"]),
    ("outbound.rejected", &["id", "channel", "action", "host", "worker", "state", "by", "note"]),
    ("outbound.withdrawn", &["id", "channel", "action", "worker", "state", "by", "note"]),
    ("scope.env.changed", &["level", "name", "key", "op", "actor"]),
    ("scope.changed", &["level", "name", "capability", "actor"]),
    ("resources.constraint.raised", &["level", "from", "kind", "value", "floor", "reasons", "load_per_core", "mem_level", "disk_free_gb"]),
    ("resources.constraint.cleared", &["level", "from", "kind", "value", "floor", "reasons", "load_per_core", "mem_level", "disk_free_gb"]),
];

fn entry(t: &str, n: i64, last: i64, mut fields: std::collections::BTreeSet<String>, example: Value) -> Value {
    for (dt, df) in DECLARED_FIELDS {
        if *dt == t {
            fields.extend(df.iter().map(|f| f.to_string()));
        }
    }
    let mut fields: Vec<String> = fields.into_iter().collect();
    for base in ["type", "session", "source"] {
        if !fields.iter().any(|f| f == base) {
            fields.push(base.into());
        }
    }
    json!({
        "type": t, "count": n, "last_ts": last, "fields": fields, "example": example,
        "meaning": meaning(t), "documented": meaning(t).is_some(),
    })
}

/// An example small enough to read: long strings cut at 160 characters.
fn clip(v: Value) -> Value {
    match v {
        Value::String(s) if s.chars().count() > 160 => Value::String(format!("{}…", s.chars().take(160).collect::<String>())),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, clip(v))).collect()),
        Value::Array(a) => Value::Array(a.into_iter().take(5).map(clip).collect()),
        other => other,
    }
}

/// Recent events, newest last, for `amux events tail`: rows after `after_id`
/// whose type matches `pattern` (a glob, `*` for all).
pub(crate) fn recent(conn: &rusqlite::Connection, pattern: &str, after_id: i64, limit: i64) -> rusqlite::Result<Vec<Value>> {
    let after = if after_id <= 0 {
        conn.query_row("SELECT COALESCE(MAX(id),0) FROM session_events", [], |r| r.get::<_, i64>(0))? - 200
    } else {
        after_id
    };
    let mut stmt = conn.prepare(
        "SELECT id, ts, session, type, source, data FROM session_events WHERE id > ?1 ORDER BY id ASC LIMIT 2000",
    )?;
    let rows = stmt.query_map([after], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
            r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, ts, session, t, source, data) = row?;
        if !super::signals::glob_matches(pattern, &t) {
            continue;
        }
        let d: Value = data.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
        out.push(json!({"id": id, "ts": ts, "type": t, "session": session, "source": source, "data": clip(d)}));
        if out.len() as i64 >= limit {
            break;
        }
    }
    Ok(out)
}

/// How many of the last `days` of events a pattern and filter would have
/// matched, with up to three of them: the evidence shown before a
/// subscription is saved, and the number that says a filter is not silent.
pub(crate) fn backtest(conn: &rusqlite::Connection, pattern: &str, filter: &Value, days: i64) -> rusqlite::Result<Value> {
    let since = crate::config::now_f64() - (days * 86_400) as f64;
    let types: Vec<String> = conn
        .prepare("SELECT DISTINCT type FROM session_events WHERE ts >= ?1")?
        .query_map([since], |r| r.get(0))?
        .collect::<Result<Vec<String>, _>>()?
        .into_iter()
        .filter(|t| super::signals::glob_matches(pattern, t))
        .collect();
    let mut stmt = conn.prepare(
        "SELECT id, ts, session, source, data FROM session_events WHERE type = ?1 AND ts >= ?2 ORDER BY id DESC LIMIT 5000",
    )?;
    let (mut scanned, mut matched) = (0i64, 0i64);
    let mut examples = Vec::new();
    for t in &types {
        let rows: Vec<(i64, f64, String, String, Option<String>)> = stmt
            .query_map(rusqlite::params![t, since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<Result<_, _>>()?;
        for (id, ts, session, source, data) in rows {
            scanned += 1;
            let d: Value = data.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
            let ev = event_view(t, &session, &source, &d);
            if filter_matches(filter, &ev) {
                matched += 1;
                if examples.len() < 3 {
                    examples.push(json!({"id": id, "ts": ts, "event": clip(ev)}));
                }
            }
        }
    }
    // Board events live in the board's change log, not the ledger: a
    // board.card.* subscription read "0 of 0" over a busy board (live, 2026-11-11).
    let mut types = types;
    if ["board.card.created", "board.card.moved", "board.card.updated", "board.card.deleted"]
        .iter().any(|t| super::signals::glob_matches(pattern, t))
    {
        let mut stmt = conn.prepare(
            "SELECT seq, changed_at, row_id, operation, old_status, new_status, changed_by FROM board_change_log \
             WHERE table_name = 'issues' AND changed_at >= ?1 ORDER BY seq DESC LIMIT 5000",
        )?;
        type Raw = (i64, f64, String, String, Option<String>, Option<String>, Option<String>);
        let rows: Vec<Raw> = stmt
            .query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
            .collect::<Result<_, _>>()?;
        for (seq, ts, id, op, old, new, by) in rows {
            let (t, session, data) = board_event(conn, &id, &op, old.as_deref(), new.as_deref(), by.as_deref());
            if !super::signals::glob_matches(pattern, &t) {
                continue;
            }
            scanned += 1;
            if !types.contains(&t) {
                types.push(t.clone());
            }
            let ev = event_view(&t, &session, "board", &data);
            if filter_matches(filter, &ev) {
                matched += 1;
                if examples.len() < 3 {
                    examples.push(json!({"id": seq, "ts": ts, "event": clip(ev)}));
                }
            }
        }
    }
    Ok(json!({"measured": true, "n_considered": scanned, "types": types, "matched": matched, "examples": examples, "days": days}))
}

// ---- compile: words to a pattern and a filter ----------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Compiled {
    pub pattern: String,
    pub filter: Value,
    pub summary: String,
    pub judge: bool,
    pub dedupe_key: String,
}

pub(crate) fn compile_prompt(criteria: &str, catalog: &Value) -> String {
    let mut lines = Vec::new();
    for t in catalog["types"].as_array().into_iter().flatten() {
        let fields: Vec<&str> = t["fields"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        // A real example shows what the values look like: without one the
        // model read "mixpeek-general finishes its turn" as session_id =
        // mixpeek-general and native_status = idle (live, 2026-11-11), fields
        // that hold a uuid and a boolean.
        let example = if t["example"].is_null() { String::new() } else {
            let e = t["example"].to_string();
            format!("; example {}", e.chars().take(300).collect::<String>())
        };
        lines.push(format!(
            "- {} ({} in 7 days){}: fields {}{}",
            t["type"].as_str().unwrap_or(""),
            t["count"],
            t["meaning"].as_str().map(|m| format!(", {m}")).unwrap_or_default(),
            fields.join(", "),
            example
        ));
    }
    format!(
        "Turn a request to be told about something into an event subscription for amux.\n\n\
         Request: {criteria}\n\n\
         Event types amux emits, with their fields and a real example:\n{}\n\n\
         In every event, `session` is the amux name of the worker it is about (such as \"backend\"), and \
         `type` is the event type. Match a worker by `session`, never by an id field. When several types \
         carry the fields you need (a page's url or title is on every browser.route.* event), use the prefix \
         pattern rather than the busiest single type.\n\n\
         Answer with one JSON object inside <json></json> and nothing else:\n\
         {{\"pattern\": an event type from the list, or a prefix ending in \".*\",\n\
          \"filter\": a predicate over the fields, built from {{\"all\": [..]}}, {{\"any\": [..]}}, {{\"not\": f}} and \
         {{\"field\": name, \"op\": eq|ne|in|contains|regex|gt|lt|exists, \"value\": v}}, or {{}} for every event of the pattern,\n\
          \"summary\": one plain sentence saying what will match,\n\
          \"judge\": true only if the request needs judgement no filter can express,\n\
          \"dedupe_key\": a template such as \"{{{{session}}}}|{{{{url}}}}\" naming what makes two events the same occurrence, or \"\"}}\n\
         Use only field names from the list. If nothing in the list fits, answer <json>{{\"error\": \"why\"}}</json>.",
        lines.join("\n")
    )
}

/// The model's answer, checked against the catalog: the pattern must match a
/// type in it, and every field the filter reads must be one of those types'
/// fields. A wrong compile is refused here rather than saved as a filter that
/// silently matches nothing.
pub(crate) fn parse_compiled(out: &str, catalog: &Value) -> Result<Compiled, String> {
    let v = answer_json(out).ok_or_else(|| {
        format!("the model's answer held no JSON object: {:?}", out.chars().take(200).collect::<String>())
    })?;
    if let Some(e) = v.get("error").and_then(Value::as_str) {
        return Err(format!("no event fits: {e}"));
    }
    let pattern = v["pattern"].as_str().unwrap_or("").trim().to_string();
    let types: Vec<&Value> = catalog["types"].as_array().into_iter().flatten()
        .filter(|t| super::signals::glob_matches(&pattern, t["type"].as_str().unwrap_or(""))).collect();
    if pattern.is_empty() || types.is_empty() {
        return Err(format!("pattern {pattern:?} matches no event type amux emits"));
    }
    let known: std::collections::BTreeSet<&str> = types.iter()
        .flat_map(|t| t["fields"].as_array().into_iter().flatten().filter_map(Value::as_str)).collect();
    let filter = v.get("filter").cloned().unwrap_or(json!({}));
    let mut used = Vec::new();
    filter_fields(&filter, &mut used);
    let unknown: Vec<String> = used.into_iter()
        .filter(|f| !known.contains(f.split('.').next().unwrap_or(""))).collect();
    if !unknown.is_empty() && types.iter().any(|t| t["count"].as_i64().unwrap_or(0) > 0) {
        return Err(format!("the filter reads fields {pattern} does not have: {}", unknown.join(", ")));
    }
    Ok(Compiled {
        pattern,
        filter,
        summary: v["summary"].as_str().unwrap_or("").trim().to_string(),
        judge: v["judge"].as_bool().unwrap_or(false),
        dedupe_key: v["dedupe_key"].as_str().unwrap_or("").trim().to_string(),
    })
}

/// The JSON object in a model answer: inside `<json></json>` as asked, else a
/// fenced block, else the first `{...}` that parses. The live helper model
/// (2026-11-11) answered with a fenced block and no tags.
pub(crate) fn answer_json(out: &str) -> Option<Value> {
    if let Some(i) = out.find("<json>") {
        let rest = &out[i + 6..];
        if let Some(j) = rest.find("</json>") {
            if let Ok(v) = serde_json::from_str::<Value>(rest[..j].trim()) {
                return Some(v);
            }
        }
    }
    for (i, _) in out.match_indices('{') {
        let mut de = serde_json::Deserializer::from_str(&out[i..]).into_iter::<Value>();
        if let Some(Ok(v)) = de.next() {
            if v.is_object() {
                return Some(v);
            }
        }
    }
    None
}

fn filter_fields(f: &Value, out: &mut Vec<String>) {
    if let Some(o) = f.as_object() {
        for k in ["all", "any"] {
            for x in o.get(k).and_then(Value::as_array).into_iter().flatten() {
                filter_fields(x, out);
            }
        }
        if let Some(n) = o.get("not") {
            filter_fields(n, out);
        }
        if let Some(name) = o.get("field").and_then(Value::as_str) {
            out.push(name.to_string());
        }
    }
}

pub(crate) async fn compile(client: Arc<dyn ModelClient>, criteria: String, catalog: Value) -> Result<Compiled, String> {
    let prompt = super::session_verbs::redact_prompt_secrets(&compile_prompt(&criteria, &catalog));
    let model = super::mdai::resolve_model(None);
    let out = tokio::task::spawn_blocking(move || client.complete(&model, &prompt))
        .await
        .map_err(|e| e.to_string())??;
    parse_compiled(&out, &catalog)
}

// ---- judge ------------------------------------------------------------------------

/// Judge calls allowed per subscription per hour.
pub(crate) const JUDGE_PER_HOUR: usize = 30;

static JUDGED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<i64, Vec<i64>>>> = std::sync::OnceLock::new();

/// Whether this subscription may spend another judge call now (and counts it).
pub(crate) fn judge_allowed(sub_id: i64, now: i64) -> bool {
    let m = JUDGED.get_or_init(Default::default);
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    let calls = g.entry(sub_id).or_default();
    calls.retain(|t| now - t < 3600);
    if calls.len() >= JUDGE_PER_HOUR {
        return false;
    }
    calls.push(now);
    true
}

pub(crate) fn judge_prompt(criteria: &str, ev: &Value) -> String {
    format!(
        "Someone asked amux to tell them: {criteria}\n\nThis event just happened:\n{}\n\n\
         Does it match what they asked for? Decide from what the event shows: a title, a status, a reason. \
         A word in a URL is not enough: if the request is about what a page shows and the event has no \
         title, answer NO (a later event for the same page carries its title). If the event does not show \
         that it matches, answer NO. Answer YES or NO, and nothing else.",
        clip(ev.clone())
    )
}

pub(crate) fn judge_says_yes(out: &str) -> bool {
    out.trim().trim_matches(|c: char| !c.is_alphanumeric()).to_ascii_uppercase().starts_with("YES")
}

// ---- notify -------------------------------------------------------------------

/// Post a fire in #general as "amux events" (a reply under the subscription's
/// first notice, so one subscription is one thread) and push it to the owner's
/// devices. Returns the outcome and the root post id to keep.
pub(crate) async fn notify(state: &AppState, sub_name: &str, root: Option<i64>, text: &str, ev: &Value) -> (String, Option<i64>) {
    let worker = ev["worker"].as_str().or_else(|| ev["session"].as_str()).unwrap_or("").to_string();
    let body = if root.is_some() { text.to_string() } else { format!("**{sub_name}**\n\n{text}") };
    let posted = super::conversations::bridge_post(
        state, "g:general", super::conversations::EVENTS_AUTHOR, "amux events", &body, None, root, Box::new(|_, _| Ok(())),
    )
    .await;
    let url = if worker.is_empty() { "/#messages=g:general".to_string() } else { format!("/#peek={worker}") };
    let pushed = crate::push::send_all(state, &format!("amux: {sub_name}"), &text.chars().take(180).collect::<String>(),
        &worker, &format!("sub-{sub_name}"), &url).await;
    match posted {
        Ok(v) => {
            let id = v["id"].as_i64();
            (format!("posted:{}:push={}", id.unwrap_or(0), pushed.len()), root.or(id))
        }
        Err(e) => (format!("post_failed:{e}:push={}", pushed.len()), root),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(data: Value) -> Value {
        event_view("browser.blocked", "amux", "browser-api", &data)
    }

    /// Dotted event types written by the server's own source: the literal
    /// near an emit call, an `etype` choice, or a SQL insert into
    /// session_events. Test modules are skipped.
    fn emitted_in_source() -> std::collections::BTreeMap<String, String> {
        fn dotted(s: &str, quote: char) -> Vec<String> {
            s.split(quote)
                .skip(1)
                .step_by(2)
                .filter(|t| {
                    let parts: Vec<&str> = t.split('.').collect();
                    parts.len() >= 2
                        && parts.iter().all(|p| {
                            p.starts_with(|c: char| c.is_ascii_lowercase()) && p.chars().all(|c| c.is_ascii_lowercase() || c == '_')
                        })
                })
                .map(str::to_string)
                .collect()
        }
        fn walk(dir: &std::path::Path, out: &mut std::collections::BTreeMap<String, String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                    continue;
                }
                if p.extension().and_then(|x| x.to_str()) != Some("rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap();
                let text = text.split("#[cfg(test)]\nmod tests").next().unwrap_or("");
                let lines: Vec<&str> = text.lines().collect();
                for (i, l) in lines.iter().enumerate() {
                    let calls = ["emit_event(", "emit_event_store(", "amux_events::emit(", "let etype"].iter().any(|k| l.contains(k));
                    let sql = l.contains("INTO session_events");
                    let (span, quote) = match (calls, sql) {
                        (true, _) => (5, '"'),
                        (false, true) => (3, '\''),
                        _ => continue,
                    };
                    for near in lines.iter().skip(i).take(span) {
                        for t in dotted(near, quote) {
                            out.entry(t).or_insert_with(|| p.display().to_string());
                        }
                    }
                }
            }
        }
        let mut out = Default::default();
        walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut out);
        out
    }

    #[test]
    fn every_emitted_type_is_documented() {
        let found = emitted_in_source();
        // The scan has to see the types it is meant to guard, or an empty
        // result would pass.
        for must in ["schedule.run.finished", "land.result", "outbound.held", "session.started", "advance.routed", "fanout.integrated"] {
            assert!(found.contains_key(must), "the source scan lost {must}");
        }
        assert!(found.len() > 40, "the source scan found only {} types", found.len());
        let missing: Vec<String> = found.iter().filter(|(t, _)| meaning(t).is_none()).map(|(t, p)| format!("{t} ({p})")).collect();
        assert!(missing.is_empty(), "emitted without a description in MEANINGS: {missing:?}");
        let mut seen = std::collections::BTreeSet::new();
        for (t, _) in MEANINGS {
            assert!(seen.insert(*t), "{t} is described twice in MEANINGS");
        }
        for (t, _) in DECLARED_FIELDS {
            assert!(meaning(t).is_some(), "{t} declares fields but has no description");
        }
    }

    #[test]
    fn a_filter_reads_fields_with_every_operator() {
        let e = ev(json!({"reason": "captcha", "url": "https://www.google.com/recaptcha/api2/demo", "n": 5, "page": {"title": "Demo"}}));
        let c = |f: Value| filter_matches(&f, &e);
        assert!(c(json!({})));
        assert!(c(json!({"field": "reason", "op": "eq", "value": "CAPTCHA"})));
        assert!(!c(json!({"field": "reason", "op": "ne", "value": "captcha"})));
        assert!(c(json!({"field": "reason", "op": "in", "value": ["bot_check", "captcha"]})));
        assert!(c(json!({"field": "url", "op": "contains", "value": "RECAPTCHA"})));
        assert!(c(json!({"field": "url", "op": "regex", "value": "^https://www\\.google\\."})));
        assert!(c(json!({"field": "n", "op": "gt", "value": 4})) && !c(json!({"field": "n", "op": "lt", "value": 4})));
        assert!(c(json!({"field": "page.title", "op": "eq", "value": "demo"})), "dotted paths read nested data");
        assert!(c(json!({"field": "session", "op": "eq", "value": "amux"})), "the event's own session is a field");
        assert!(!c(json!({"field": "missing", "op": "exists"})));
        assert!(!c(json!({"field": "missing", "op": "ne", "value": "captcha"})), "ne on an absent field does not match");
        assert!(c(json!({"all": [{"field": "reason", "op": "eq", "value": "captcha"}, {"not": {"field": "n", "op": "gt", "value": 9}}]})));
        assert!(c(json!({"any": [{"field": "reason", "op": "eq", "value": "login"}, {"field": "n", "op": "eq", "value": 5}]})));
        assert!(!c(json!({"field": "reason", "op": "bogus", "value": "x"})), "an operator it cannot read fails closed");
        assert!(!c(json!("captcha")), "so does a filter that is not an object");
    }

    #[test]
    fn templates_fill_from_the_event_and_drop_unknown_names() {
        let e = ev(json!({"reason": "captcha", "url": "https://x/"}));
        assert_eq!(fill("{{session}}|{{url}}", &e), "amux|https://x/");
        assert_eq!(fill("{{ nope }}-{{reason}}", &e), "-captcha");
        assert_eq!(fill("open {{", &e), "open {{");
    }

    fn cat() -> Value {
        json!({"types": [
            {"type": "browser.blocked", "count": 2, "fields": ["reason", "url", "worker", "type", "session", "source"]},
            {"type": "session.native_status", "count": 900, "fields": ["status", "type", "session", "source"]},
        ]})
    }

    #[test]
    fn a_compile_is_checked_against_the_catalog() {
        let ok = parse_compiled(r#"Sure. <json>{"pattern":"browser.blocked","filter":{"field":"reason","op":"eq","value":"captcha"},"summary":"A browser hits a captcha","judge":false,"dedupe_key":"{{worker}}|{{url}}"}</json>"#, &cat()).unwrap();
        assert_eq!(ok.pattern, "browser.blocked");
        assert_eq!(ok.dedupe_key, "{{worker}}|{{url}}");
        assert!(parse_compiled(r#"<json>{"pattern":"browser.nope","filter":{}}</json>"#, &cat()).unwrap_err().contains("matches no event type"));
        assert!(parse_compiled(r#"<json>{"pattern":"browser.*","filter":{"field":"colour","op":"eq","value":"red"}}</json>"#, &cat())
            .unwrap_err().contains("colour"));
        assert!(parse_compiled(r#"<json>{"error":"amux records no weather"}</json>"#, &cat()).unwrap_err().contains("weather"));
        assert!(parse_compiled("KEEP", &cat()).is_err());
        // A fenced answer with no tags (the live helper model's shape) still parses.
        let fenced = "```json\n{\"pattern\": \"browser.blocked\", \"filter\": {\"field\": \"reason\", \"op\": \"eq\", \"value\": \"captcha\"}}\n```";
        assert_eq!(parse_compiled(fenced, &cat()).unwrap().pattern, "browser.blocked");
    }

    #[test]
    fn the_compile_prompt_shows_real_values_and_how_to_name_a_worker() {
        let c = json!({"types": [{"type": "session.native_status", "count": 9, "meaning": "hooks",
            "fields": ["event", "session_id", "session"], "example": {"event": "Stop", "session": "mixpeek-general", "session_id": "b61f"}}]});
        let p = compile_prompt("mixpeek-general finishes its turn", &c);
        assert!(p.contains("example {") && p.contains("\"event\":\"Stop\"") && p.contains("mixpeek-general"), "{p}");
        assert!(p.contains("Match a worker by `session`"), "{p}");
    }

    #[test]
    fn the_judge_answers_yes_or_no_and_is_capped() {
        let p = judge_prompt("a browser lands on a sign-in page", &json!({"url": "https://en.wikipedia.org/wiki/Login"}));
        assert!(p.contains("has no \\\ntitle, answer NO") || p.contains("title, answer NO"), "{p}");
        assert!(judge_says_yes("YES") && judge_says_yes(" yes.") && !judge_says_yes("No") && !judge_says_yes(""));
        let id = 987_654;
        for _ in 0..JUDGE_PER_HOUR {
            assert!(judge_allowed(id, 1000));
        }
        assert!(!judge_allowed(id, 1001), "capped within the hour");
        assert!(judge_allowed(id, 1000 + 3600), "the window moves");
    }

    #[test]
    fn board_rows_become_card_events() {
        let conn = crate::db::migrate::test_memdb();
        conn.execute("INSERT INTO issues (id,title,desc,status,session,created,updated,owner_type,type) VALUES ('A-1','Ship it','','done','w',1,1,'agent','task')", []).unwrap();
        let (t, s, d) = board_event(&conn, "A-1", "UPDATE", Some("doing"), Some("done"), Some("w"));
        assert_eq!((t.as_str(), s.as_str()), ("board.card.moved", "w"));
        assert_eq!((d["title"].as_str(), d["status"].as_str(), d["old_status"].as_str()), (Some("Ship it"), Some("done"), Some("doing")));
        assert_eq!(board_event(&conn, "A-1", "UPDATE", Some("done"), Some("done"), None).0, "board.card.updated");
        assert_eq!(board_event(&conn, "A-1", "INSERT", None, Some("todo"), None).0, "board.card.created");
    }

    #[test]
    fn a_computed_catalog_is_served_again_and_says_its_age_once_stale() {
        let conn = crate::db::migrate::test_memdb();
        let days = 61; // a key no other test uses
        assert!(cached_catalog(days, crate::config::now_f64()).is_none());
        let v = catalog_remembered(&conn, days).unwrap();
        let now = crate::config::now_f64();
        let (hit, age) = cached_catalog(days, now).expect("remembered");
        assert_eq!(hit, v);
        assert!(age < 5.0);
        let (_, old) = cached_catalog(days, now + CATALOG_TTL_S + 1.0).expect("a stale catalog is still served");
        assert!(old > CATALOG_TTL_S, "and says how old it is");
    }

    #[test]
    fn the_catalog_lists_emitted_types_with_fields_and_marks_the_undocumented() {
        let conn = crate::db::migrate::test_memdb();
        let now = crate::config::now_f64();
        for (t, d) in [("browser.blocked", r#"{"reason":"captcha","url":"u"}"#), ("weird.thing", r#"{"x":1}"#), ("weird.thing", r#"{"y":2}"#)] {
            conn.execute("INSERT INTO session_events (ts,session,type,data,source) VALUES (?1,'w',?2,?3,'t')", rusqlite::params![now, t, d]).unwrap();
        }
        let c = catalog(&conn, 7).unwrap();
        assert_eq!(c["measured"], true);
        let weird = c["types"].as_array().unwrap().iter().find(|t| t["type"] == "weird.thing").unwrap();
        assert_eq!(weird["count"], 2);
        assert_eq!(weird["documented"], false);
        let f: Vec<&str> = weird["fields"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(f.contains(&"x") && f.contains(&"y") && f.contains(&"session"), "{f:?}");
        let silent = c["types"].as_array().unwrap().iter().find(|t| t["type"] == "deploy.wake").unwrap();
        assert_eq!(silent["count"], 0, "a known type that has not fired is still listed");
        let b = backtest(&conn, "browser.*", &json!({"field": "reason", "op": "eq", "value": "captcha"}), 7).unwrap();
        assert_eq!((b["matched"].as_i64(), b["n_considered"].as_i64()), (Some(1), Some(1)));
    }
}
