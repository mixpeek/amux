//! The ledger in plain words (docs/design/ledger-tab.md; Vision A4, A5, A13).
//!
//! A ledger row says `POST /api/workers/x/send`, `unproven:no_token`. The
//! Ledger tab is read by people who do not know amux's internals, so this is
//! the one place that turns a row into who, what, on whose authority, and how
//! sure the server is. Everything here is pure over a row: the tab, the hourly
//! totals and the audit package all say the same thing about the same row.
//!
//! Two rules it keeps:
//! - A name the server did not prove is never shown as proof. [`Trust`] is
//!   `Proven`, `Named` (a name was given or inferred) or `None`.
//! - The owner's credential in a worker's hands is that worker's action, as
//!   `attribution::journal_actor` already says, never the owner's.

use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashMap;

/// (key, what the tab calls it). `check` is amux checking itself: counted, and
/// left out of every list unless asked for.
pub const CATEGORIES: &[(&str, &str)] = &[
    ("outside", "Sent outside"),
    ("decision", "Approvals and decisions"),
    ("task", "Tasks"),
    ("message", "Messages"),
    ("browser", "Browser and computer"),
    ("code", "Code"),
    ("file", "Files and documents"),
    ("schedule", "Scheduled work"),
    ("worker", "Workers"),
    ("access", "Access and settings"),
    ("other", "Other"),
    ("check", "Automatic checks"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    Proven,
    Named,
    None,
}

impl Trust {
    pub fn as_str(self) -> &'static str {
        match self {
            Trust::Proven => "proven",
            Trust::Named => "named",
            Trust::None => "none",
        }
    }
}

/// A ledger row as the tab reads it.
#[derive(Debug, Clone, Default)]
pub struct Row {
    pub seq: i64,
    pub event_id: String,
    pub ts: i64,
    pub kind: String,
    pub trace_id: Option<String>,
    pub parent_event_id: Option<String>,
    pub actor: String,
    pub claimed: Option<String>,
    pub on_behalf_of: Option<String>,
    pub authority: Option<String>,
    pub action: Option<String>,
    pub resource: Option<String>,
    pub output_hash: Option<String>,
    pub decision: Option<String>,
    pub outcome: Option<String>,
    pub source_table: Option<String>,
    pub source_id: Option<String>,
    pub span_id: Option<String>,
    pub parent_span_id: Option<String>,
    pub client: Option<String>,
}

pub const COLS: &str = "seq, event_id, ts, kind, trace_id, parent_event_id, actor, claimed, on_behalf_of, authority,
    action, resource, output_hash, decision, outcome, source_table, source_id, span_id, parent_span_id, client";

impl Row {
    pub fn read(r: &rusqlite::Row) -> rusqlite::Result<Row> {
        Ok(Row {
            seq: r.get(0)?,
            event_id: r.get(1)?,
            ts: r.get(2)?,
            kind: r.get(3)?,
            trace_id: r.get(4)?,
            parent_event_id: r.get(5)?,
            actor: r.get(6)?,
            claimed: r.get(7)?,
            on_behalf_of: r.get(8)?,
            authority: r.get(9)?,
            action: r.get(10)?,
            resource: r.get(11)?,
            output_hash: r.get(12)?,
            decision: r.get(13)?,
            outcome: r.get(14)?,
            source_table: r.get(15)?,
            source_id: r.get(16)?,
            span_id: r.get(17)?,
            parent_span_id: r.get(18)?,
            client: r.get(19)?,
        })
    }

    fn action(&self) -> &str {
        self.action.as_deref().unwrap_or("")
    }
    fn decision(&self) -> &str {
        self.decision.as_deref().unwrap_or("")
    }
    pub fn device(&self) -> Option<String> {
        let c: Value = serde_json::from_str(self.client.as_deref()?).ok()?;
        c["device"].as_str().filter(|d| !d.is_empty()).map(str::to_string)
    }
}

/// Rows for a WHERE clause (and ORDER BY / LIMIT) of this module's callers.
pub fn rows(conn: &Connection, tail: &str, args: &[&dyn rusqlite::ToSql]) -> rusqlite::Result<Vec<Row>> {
    let mut st = conn.prepare_cached(&format!("SELECT {COLS} FROM _amux_ledger WHERE {tail}"))?;
    let v = st.query_map(args, Row::read)?.collect();
    v
}

// ── Who ─────────────────────────────────────────────────────────────────────

/// One spelling per actor. Policy receipts store a worker's bare name.
pub fn norm(a: &str) -> String {
    let a = a.trim();
    match a {
        "" | "anonymous" | "api-anonymous" | "unidentified" | "unproven" => "anonymous".into(),
        "owner-token" | "dashboard" => "owner".into(),
        "owner" | "policy" => a.into(),
        _ if a.contains(':') || a.starts_with("owner") => a.into(),
        _ => format!("worker:{a}"),
    }
}

/// Authorities the server itself established.
fn proves(authority: &str) -> bool {
    matches!(
        authority,
        "owner_credential" | "member_session" | "owner_policy" | "worker_token" | "app_token" | "schedule" | "capabilities"
    ) || authority.starts_with("harness:")
        || authority.starts_with("schedule_creator:")
}

/// Who did it, and how sure the server is.
pub fn who(r: &Row) -> (String, Trust) {
    let actor = norm(&r.actor);
    let claimed = r.claimed.as_deref().map(norm).filter(|c| c != "anonymous");
    let proven = proves(r.authority.as_deref().unwrap_or(""));
    match (actor.as_str(), claimed) {
        ("anonymous", Some(c)) => (c, Trust::Named),
        ("anonymous", None) => (actor, Trust::None),
        ("owner", Some(c)) if c.starts_with("worker:") => (c, Trust::Named),
        _ => (actor, if proven { Trust::Proven } else { Trust::Named }),
    }
}

/// `person`, `worker`, `app`, `automation` or `unknown`.
pub fn kind_of(actor: &str) -> &'static str {
    if actor == "owner" || actor.starts_with("owner ") || actor.starts_with("member:") || actor.starts_with("erased:") {
        "person"
    } else if actor == "anonymous" {
        "unknown"
    } else if actor.starts_with("app:") {
        "app"
    } else if actor.starts_with("system:") || actor.starts_with("policy") {
        "automation"
    } else {
        "worker"
    }
}

/// Why it was allowed (or not), for someone who has never seen amux's code.
pub fn authority(r: &Row) -> String {
    let a = r.authority.as_deref().unwrap_or("").trim();
    if let Some(c) = a.strip_prefix("schedule_creator:") {
        return format!("The authority of {}, who set up the schedule", c.trim_start_matches("worker:"));
    }
    if let Some(h) = a.strip_prefix("harness:") {
        return format!("A built-in amux rule ({})", h.replace(['-', '_'], " "));
    }
    let worker_with_owner_key = norm(&r.actor) == "owner" && r.claimed.as_deref().is_some_and(|c| c.starts_with("worker:"));
    let told = match a {
        "owner_credential" if worker_with_owner_key => "The owner's credential, used by a worker",
        "owner_credential" => "Signed in as the owner",
        "member_session" => "Signed in as a team member",
        "owner_policy" => "A rule the owner set",
        "worker_token" => "The worker's own credential",
        "app_token" => "The app's own credential",
        "schedule" => "A schedule someone set up",
        "capabilities" => "The worker's permission settings",
        "connector-token-scope" => "A connector credential from the vault",
        "recorded" => "Named by the system that recorded it, not checked",
        "inferred:process" => "Not verified: found from the program that sent it",
        "unproven:no_token" => "Not verified: gave a name and no credential",
        "unproven:unminted" => "Not verified: this worker has no credential yet",
        "unproven:invalid_token" | "unproven:wrong_token" => "Not verified: the credential did not match the name",
        "none" => "No identity was given",
        "" if r.kind == "policy" => "The default policy: allowed unless a rule refuses it",
        "" => "No authority was recorded",
        _ if a.starts_with("unproven") => "Not verified",
        _ if r.kind == "policy" => return format!("Policy rule \"{a}\""),
        _ => return a.replace('_', " "),
    };
    told.to_string()
}

/// `ok`, `blocked`, `warned` (a rule in report mode would have refused it) or `failed`.
pub fn verdict(r: &Row) -> &'static str {
    match r.decision() {
        "deny" | "refused" | "rate_limited" => "blocked",
        "would_deny" => "warned",
        "failed" => "failed",
        _ if r.outcome.as_deref() == Some("failed") => "failed",
        _ => "ok",
    }
}

// ── What ────────────────────────────────────────────────────────────────────

/// `POST /api/a/b?x` into (`POST`, [`a`, `b`]). A policy receipt keeps the path
/// in `resource` and no method.
fn call(r: &Row) -> (String, Vec<String>) {
    let raw = match r.kind.as_str() {
        "policy" => r.resource.as_deref().unwrap_or(""),
        _ => r.action(),
    };
    let (method, path) = raw.split_once(' ').unwrap_or(("POST", raw));
    let path = path.split('?').next().unwrap_or("");
    let segs = path.strip_prefix("/api/").map(|p| p.split('/').filter(|s| !s.is_empty()).map(str::to_string).collect()).unwrap_or_default();
    (method.to_string(), segs)
}

/// amux keeping itself in order: a hook reporting, a screen saving its layout.
fn housekeeping(s: &[&str]) -> bool {
    let last = s.last().copied().unwrap_or("");
    matches!(
        s,
        ["git", "staged-guard" | "observed-edits", ..]
            | ["palette" | "prefs" | "usage" | "presence" | "client-debug" | "otel" | "live" | "rt", ..]
            | ["outbound", "check"]
            | ["dictation", "clean" | "events"]
            | ["browser", "keepalive"]
            | ["computer", "mac", "broker", ..]
            | ["recordings", "sessions", _, "live"]
            | ["fs", "opened"]
    ) || (matches!(s.first(), Some(&"sessions" | &"workers"))
        && matches!(last, "report" | "commit-report" | "tracked-files" | "typing" | "read" | "resize" | "viewport"))
}

pub fn category(r: &Row) -> &'static str {
    match r.kind.as_str() {
        "decision" => return if r.action().starts_with("worker.") { "worker" } else { "decision" },
        "schedule" | "schedule_audit" | "schedule_authority" => return "schedule",
        "policy" if verdict(r) == "ok" => return "check",
        "scope" | "governance" | "ledger.rejoined" => return "access",
        _ => {}
    }
    let (_, segs) = call(r);
    let s: Vec<&str> = segs.iter().map(String::as_str).collect();
    if housekeeping(&s) {
        return "check";
    }
    match s.first().copied().unwrap_or("") {
        "outbound" | "email" | "social" | "calls" | "gmail" => "outside",
        "approvals" | "decisions" | "land-approvals" => "decision",
        "browser" | "cdp" | "computer" => "browser",
        "schedules" => "schedule",
        "board" | "requests" | "tasks" => "task",
        "sessions" | "workers" if matches!(s.last().copied(), Some("send" | "steer" | "queue")) => "message",
        "sessions" | "workers" | "groups" | "boxes" => "worker",
        "conversations" | "messages" | "chats" => "message",
        "git" | "land" | "land-queue" | "pull" => "code",
        "files" | "file" | "fs" | "upload" | "docs" | "doc" | "artifacts" | "page-links" => "file",
        "vault" | "connectors" | "grants" | "policy" | "org" | "env" | "scope" | "mfa" | "memories" | "settings" | "scim" => "access",
        _ if r.kind == "policy" => "access",
        _ => "other",
    }
}

pub fn category_label(key: &str) -> &'static str {
    CATEGORIES.iter().find(|c| c.0 == key).map(|c| c.1).unwrap_or("Other")
}

/// What a kind of item is called in a sentence.
pub fn item_word(kind: &str) -> &'static str {
    match kind {
        "email" => "email",
        "outbound" => "outside message",
        "social" => "social post",
        "chat" => "chat message",
        "crm" | "crm_touch" => "sales message",
        "crm_sequence" => "sales sequence",
        "publish" => "published page",
        "grant" => "spending request",
        "capability" => "permission request",
        "land" => "code change",
        "worker" => "worker",
        "call" => "phone call",
        "task" => "task",
        _ => "item",
    }
}

fn a(word: &str) -> String {
    format!("{} {word}", if word.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" })
}

/// What happened, in the past tense, with no subject: "approved an email".
pub fn phrase(r: &Row) -> String {
    let said = said(r);
    match verdict(r) {
        "blocked" => format!("was stopped: {said}"),
        "warned" => format!("{said} (a rule would have stopped this)"),
        "failed" => format!("{said}, and it failed"),
        _ => said,
    }
}

fn said(r: &Row) -> String {
    let res = r.resource.as_deref().unwrap_or("");
    match r.kind.as_str() {
        "decision" => {
            let mut p = res.splitn(3, ':').skip(1);
            let (kind, id) = (p.next().unwrap_or("item"), p.next().unwrap_or(""));
            let step = r.decision.as_deref().unwrap_or("decided");
            // Only short, readable ids help a reader.
            let id = if !id.is_empty() && id.len() <= 32 && !id.starts_with("apr_") { format!(" ({id})") } else { String::new() };
            return format!("{step} {}{id}", a(item_word(kind)));
        }
        // `schedule:SCHED-1 -> worker:x`: the schedule, then who it runs in.
        "schedule" | "schedule_authority" => return format!("ran the schedule {}", res.trim_start_matches("schedule:").split(" -> ").next().unwrap_or("")),
        "ledger.rejoined" => return "put the ledger's two files back into one record".into(),
        "scope" => return format!("changed settings for {}", res.trim_start_matches("scope:").replacen("global:global", "everyone", 1).replacen(':', " ", 1)),
        "schedule_audit" => {
            return format!("changed the schedule {} ({})", res.trim_start_matches("schedule:"), r.action().replace(['_', '-'], " "))
        }
        "governance" => {
            return match r.action() {
                "ledger.view" => format!("looked at the ledger ({})", res.trim_start_matches("ledger:")),
                "ledger.package" => "downloaded an audit package".into(),
                "audit.export" => "exported the audit record".into(),
                "legal_hold.place" => "placed a legal hold".into(),
                "legal_hold.lift" => "lifted a legal hold".into(),
                "person.erase" => "erased a person's name from the record".into(),
                "person.export" => "exported what is kept about a person".into(),
                x => x.replace(['.', '_'], " "),
            }
        }
        "policy" if !res.starts_with("/api/") => return format!("used {} ({res})", r.action().replace('_', " ")),
        _ => {}
    }
    let (method, segs) = call(r);
    let s: Vec<&str> = segs.iter().map(String::as_str).collect();
    let del = method == "DELETE";
    match s.as_slice() {
        ["sessions" | "workers", w, "send" | "steer" | "queue"] => format!("sent a message to {w}"),
        ["sessions" | "workers"] => "created a worker".into(),
        ["sessions" | "workers", w] => format!("{} the worker {w}", if del { "removed" } else { "changed" }),
        ["sessions" | "workers", w, verb, ..] => format!("{} on the worker {w}", verb.replace(['-', '_'], " ")),
        ["board"] => "created a task".into(),
        ["board", id] if del => format!("deleted the task {id}"),
        ["board", id] => format!("updated the task {id}"),
        ["board", id, "artifacts", ..] => format!("attached work to the task {id}"),
        ["board", id, ..] => format!("updated the task {id}"),
        ["outbound", id, "approve"] => format!("approved the outside message {id}"),
        ["outbound", id, "reject"] => format!("rejected the outside message {id}"),
        ["outbound", id, "done"] => format!("reported the outside message {id} as sent"),
        ["outbound", id, "edit"] => format!("edited the outside message {id}"),
        ["outbound", id, "withdraw"] => format!("withdrew the outside message {id}"),
        ["outbound", ..] => "asked to send a message outside".into(),
        ["email", "send"] => "sent an email, or asked to".into(),
        ["email", "reply"] => "replied to an email, or asked to".into(),
        ["email", "approve", ..] => "approved an email".into(),
        ["email", "reject", ..] => "rejected an email".into(),
        ["email", ..] => "worked on email".into(),
        ["social", ..] => "worked on a social post".into(),
        ["calls", ..] => "worked on a phone call".into(),
        ["browser", "start"] => "opened a browser".into(),
        ["browser", "stop"] => "closed a browser".into(),
        ["browser", "action"] => "took an action in a browser".into(),
        ["browser", "routing", ..] => "used a browser".into(),
        ["browser" | "cdp", ..] => "used a browser".into(),
        ["computer", ..] => "used an app on the computer".into(),
        ["schedules"] => "created a schedule".into(),
        ["schedules", id] if del => format!("deleted the schedule {id}"),
        ["schedules", id, "run"] => format!("ran the schedule {id} now"),
        ["schedules", id, ..] => format!("changed the schedule {id}"),
        ["conversations", _, "posts"] => "posted a message".into(),
        ["conversations" | "messages" | "chats", ..] => "updated a conversation".into(),
        ["land" | "land-queue", ..] => "sent code to be merged".into(),
        ["git", ..] => "recorded a code change".into(),
        ["files" | "file" | "fs" | "upload", ..] => if del { "deleted a file".into() } else { "changed a file".into() },
        ["docs" | "doc", ..] => "edited a document".into(),
        ["page-links", _, "approve"] => "approved a published page".into(),
        ["page-links", ..] => "changed a published page".into(),
        ["vault", ..] => "used the vault".into(),
        ["connectors", id, ..] => format!("used the connector {id}"),
        ["grants", ..] => "worked on a spending request".into(),
        ["policy", ..] => "changed the policy".into(),
        ["env" | "scope" | "settings", ..] => "changed settings".into(),
        ["org", ..] => "changed who has access".into(),
        ["memories", ..] => "changed what workers remember".into(),
        [] => r.action().replace(['_', '.', '-'], " "),
        [first, ..] => format!("{} {}", if del { "removed something in" } else { "used" }, first.replace(['-', '_'], " ")),
    }
}

/// The connector or outside service a row went through, for search.
pub fn connector(r: &Row) -> Option<String> {
    let (_, s) = call(r);
    match s.first()?.as_str() {
        "connectors" => s.get(1).cloned(),
        "email" | "gmail" => Some("email".into()),
        "social" | "calls" | "browser" => s.first().cloned(),
        _ => None,
    }
}

// ── The hourly totals ───────────────────────────────────────────────────────

pub const HOUR_MS: i64 = 3_600_000;

/// (hour, actor, category, trust, verdict) to a count.
pub type Totals = HashMap<(i64, String, &'static str, &'static str, &'static str), i64>;

pub fn tally(rows: &[Row]) -> (Totals, Vec<(i64, i64)>) {
    let mut t = Totals::new();
    let mut stops = vec![];
    for r in rows {
        let (actor, trust) = who(r);
        let v = verdict(r);
        *t.entry((r.ts - r.ts.rem_euclid(HOUR_MS), actor, category(r), trust.as_str(), v)).or_default() += 1;
        if matches!(v, "blocked" | "warned") {
            stops.push((r.seq, r.ts));
        }
    }
    (t, stops)
}

/// Take a person's name out of the totals, when it is taken out of the ledger
/// (governance.rs `erase`). Two rows can become one, so they are added up.
pub fn erase_person(conn: &Connection, email: &str, token: &str) -> rusqlite::Result<usize> {
    let hit = "lower(actor) IN (lower(?1), lower('member:' || ?1))";
    let n = conn.execute(
        &format!(
            "INSERT INTO _amux_ledger_rollup (hour, actor, category, trust, verdict, n)
             SELECT hour, ?2, category, trust, verdict, SUM(n) FROM _amux_ledger_rollup WHERE {hit}
              GROUP BY hour, category, trust, verdict
             ON CONFLICT DO UPDATE SET n = n + excluded.n"
        ),
        [email, token],
    )?;
    conn.execute(&format!("DELETE FROM _amux_ledger_rollup WHERE {hit}"), [email])?;
    Ok(n)
}

/// What every list shows of a row. `label` turns an actor into a name.
pub fn brief(r: &Row, label: &dyn Fn(&str) -> String) -> Value {
    let (actor, trust) = who(r);
    let cat = category(r);
    json!({
        "id": r.event_id, "seq": r.seq, "at": r.ts,
        "who": actor, "who_label": label(&actor), "who_kind": kind_of(&actor),
        "what": phrase(r), "category": cat, "category_label": category_label(cat),
        "authority": authority(r), "trust": trust.as_str(), "verdict": verdict(r),
        "for": r.on_behalf_of.as_deref().map(|o| label(&norm(o))),
        "device": r.device(), "reason": r.outcome.as_deref().filter(|_| r.kind == "decision" || verdict(r) != "ok"),
        "trace_id": r.trace_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, actor: &str, claimed: Option<&str>, authority: &str, action: &str, resource: &str, decision: &str) -> Row {
        Row {
            kind: kind.into(), actor: actor.into(), claimed: claimed.map(Into::into), authority: Some(authority.into()),
            action: Some(action.into()), resource: Some(resource.into()), decision: Some(decision.into()), ..Default::default()
        }
    }

    #[test]
    fn a_name_the_server_did_not_prove_is_never_proof() {
        let r = row("interaction", "anonymous", Some("worker:gtm"), "unproven:no_token", "POST /api/board", "board:board", "allowed");
        assert_eq!(who(&r), ("worker:gtm".into(), Trust::Named));
        assert!(authority(&r).starts_with("Not verified"));
        let r = row("interaction", "worker:gtm", None, "worker_token", "POST /api/board", "board:board", "allowed");
        assert_eq!(who(&r), ("worker:gtm".into(), Trust::Proven));
        let r = row("interaction", "anonymous", None, "none", "POST /api/board", "board:board", "allowed");
        assert_eq!(who(&r), ("anonymous".into(), Trust::None));
    }

    #[test]
    fn the_owners_credential_in_a_workers_hands_is_the_workers_action() {
        let r = row("interaction", "owner", Some("worker:gtm"), "owner_credential", "POST /api/outbound/OUT-1/approve", "environment:OUT-1", "allowed");
        assert_eq!(who(&r), ("worker:gtm".into(), Trust::Named));
        assert_eq!(authority(&r), "The owner's credential, used by a worker");
    }

    #[test]
    fn a_policy_receipt_that_allowed_is_a_check_and_one_that_refused_is_not() {
        let ok = row("policy", "gtm", None, "", "tool_use", "/api/board/X-1", "allow");
        assert_eq!((category(&ok), verdict(&ok)), ("check", "ok"));
        assert_eq!(who(&ok).0, "worker:gtm", "a receipt's bare name is a worker");
        let no = row("policy", "gtm", None, "no-deletes", "delete", "/api/board/X-1", "deny");
        assert_eq!((category(&no), verdict(&no)), ("task", "blocked"));
        assert_eq!(phrase(&no), "was stopped: updated the task X-1");
        assert_eq!(authority(&no), "Policy rule \"no-deletes\"");
    }

    #[test]
    fn sentences_name_the_thing_and_not_the_route() {
        let r = row("decision", "owner", None, "owner_credential", "outbound.approved", "item:outbound:OUT-54", "approved");
        assert_eq!(phrase(&r), "approved an outside message (OUT-54)");
        let r = row("interaction", "worker:a", None, "worker_token", "POST /api/workers/b/send", "worker:b", "allowed");
        assert_eq!((phrase(&r).as_str(), category(&r)), ("sent a message to b", "message"));
        let r = row("interaction", "worker:a", None, "worker_token", "POST /api/sessions/a/commit-report", "worker:a", "allowed");
        assert_eq!(category(&r), "check");
        let r = row("schedule_authority", "policy:scheduler", None, "schedule_creator:worker:a", "fire", "schedule:SCHED-1 -> worker:gone", "would_deny");
        assert_eq!(phrase(&r), "ran the schedule SCHED-1 (a rule would have stopped this)");
        let r = row("scope", "owner", None, "owner_credential", "AMUX_X", "scope:worker:backend", "applied");
        assert_eq!(phrase(&r), "changed settings for worker backend");
        for r in [row("interaction", "x", None, "", "POST /api/never-heard-of/it", "", "allowed"), row("x", "x", None, "", "", "", "")] {
            assert!(!phrase(&r).contains("/api/"));
        }
    }

    #[test]
    fn the_tally_counts_every_row_once_and_keeps_the_stops() {
        let mut a = row("interaction", "worker:a", None, "worker_token", "POST /api/board", "board:board", "allowed");
        a.ts = HOUR_MS + 5;
        let mut b = a.clone();
        b.ts = HOUR_MS + 9;
        let mut c = a.clone();
        (c.seq, c.decision) = (9, Some("refused".into()));
        let (t, stops) = tally(&[a, b, c]);
        assert_eq!(t.values().sum::<i64>(), 3);
        assert_eq!(t[&(HOUR_MS, "worker:a".to_string(), "task", "proven", "ok")], 2);
        assert_eq!(stops, vec![(9, HOUR_MS + 5)]);
    }

    #[test]
    fn erasing_a_person_from_the_totals_keeps_the_count() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../migrations/20261226173125_ledger_view.sql")).unwrap();
        c.execute_batch("INSERT INTO _amux_ledger_rollup VALUES (0,'member:Ann@x.com','task','proven','ok',2),(0,'member:ann@x.com','task','proven','ok',3),(0,'owner','task','proven','ok',1)").unwrap();
        erase_person(&c, "ann@x.com", "erased:era_1").unwrap();
        let got: Vec<(String, i64)> = c.prepare("SELECT actor, n FROM _amux_ledger_rollup ORDER BY actor").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
        assert_eq!(got, vec![("erased:era_1".to_string(), 5), ("owner".to_string(), 1)]);
    }
}
