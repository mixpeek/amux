//! Outcomes and their stories (docs/design/ledger-tab.md; Vision A10, A13).
//!
//! AN OUTCOME is one thing that was finished, or is waiting to be, and that
//! someone other than the worker who made it can see or rely on: a message
//! sent outside, code merged, a page published, a permission or spend
//! granted, a phone call, a finished task. Each kind already has one table or
//! log that owns it, and this reads those (A10): nothing here is a copy that
//! can fall behind.
//!
//! A STORY is every recorded step behind one outcome, oldest first. A step is
//! in a story for one of three reasons, and says which (`link`):
//! - `direct`: the record names this item;
//! - `chain`: it is in the same request chain (trace), leading to a direct step;
//! - `nearby`: the same worker, around the same time. Shown as context and
//!   never counted as part of the outcome.
//!
//! What could not be found is listed in `gaps`, never left out silently (A5).

use super::ledger_words::{self as words, Row, Trust};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

/// (key, singular, plural, whether it leaves amux and so should have a person or a rule behind it).
pub const KINDS: &[(&str, &str, &str, bool)] = &[
    ("outbound", "Outside message", "Outside messages", true),
    ("email", "Email", "Emails", true),
    ("social", "Social post", "Social posts", true),
    ("crm", "Sales message", "Sales messages", true),
    ("call", "Phone call", "Phone calls", true),
    ("publish", "Published page", "Published pages", true),
    ("grant", "Spending request", "Spending requests", true),
    ("capability", "Permission request", "Permission requests", false),
    ("land", "Code change", "Code changes", false),
    ("task", "Task", "Tasks", false),
];
const PER_KIND: i64 = 1000;
/// Rows of one request chain read for a story.
const CHAIN_ROWS: i64 = 400;
const MAX_CHAINS: usize = 12;

#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub kind: &'static str,
    pub id: String,
    pub title: String,
    /// `done`, `waiting`, `moving`, `stopped` or `failed`.
    pub state: &'static str,
    pub state_label: String,
    pub who: String,
    pub started: i64,
    pub finished: Option<i64>,
    pub decided: Option<i64>,
    pub url: String,
    /// The words it was about, as proposed and as they went out.
    pub proposal: String,
    pub fin: String,
    pub note: String,
    /// The request that decided it, when its approval card kept one.
    pub decided_in: Option<(String, String)>,
    pub decided_by: String,
    pub standing: Option<i64>,
    /// Where the code is, for a code change.
    pub repo: String,
}

impl Outcome {
    pub fn key(&self) -> String {
        format!("{}:{}", self.kind, self.id)
    }
    pub fn at(&self) -> i64 {
        self.finished.unwrap_or(self.started)
    }
    pub fn leaves(&self) -> bool {
        KINDS.iter().any(|k| k.0 == self.kind && k.3)
    }
    pub fn json(&self, signoff: Value) -> Value {
        json!({
            "ref": self.key(), "kind": self.kind, "kind_label": KINDS.iter().find(|k| k.0 == self.kind).map(|k| k.1),
            "title": self.title, "state": self.state, "state_label": self.state_label,
            "who": self.who, "who_label": super::attribution::label(&self.who), "who_kind": words::kind_of(&self.who),
            "started_at": self.started, "finished_at": self.finished, "at": self.at(),
            "took_ms": self.finished.map(|f| (f - self.started).max(0)),
            "url": if self.url.starts_with("http") { json!(self.url) } else { Value::Null },
            "leaves_amux": self.leaves(), "signoff": signoff,
        })
    }
}

/// Which outcomes to read: those active since a time, or one by id.
#[derive(Debug, Clone, Copy)]
pub struct Pick<'a> {
    pub since: i64,
    pub until: i64,
    pub id: Option<&'a str>,
}

fn secs(v: Option<f64>) -> Option<i64> {
    v.filter(|s| *s > 0.0).map(|s| (s * 1000.0) as i64)
}

pub fn clip(s: &str, n: usize) -> String {
    let one = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= n {
        one
    } else {
        format!("{}…", one.chars().take(n).collect::<String>().trim_end())
    }
}

fn cap(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// A channel by the name its service uses.
fn channel_name(id: &str) -> String {
    use super::connectors::label_of;
    match id {
        "imessage" => "iMessage".into(),
        "hackernews" => "Hacker News".into(),
        _ => label_of(id).or_else(|| label_of(&format!("google-{id}"))).map(String::from).unwrap_or_else(|| cap(id)),
    }
}

/// What a queued post says: its name in a list, and its full text. A draft is
/// the publish request as JSON; an old one is the caption alone.
fn post_text(draft: &str) -> (String, String) {
    let Ok(Value::Object(d)) = serde_json::from_str(draft) else { return (draft.into(), draft.into()) };
    let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (title, caption) = (s("title"), s("caption"));
    let files = d.get("files").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(String::from).chain([s("file")]);
    let mut full: Vec<String> = [title.clone(), caption.clone()].into_iter().filter(|t| !t.is_empty()).collect();
    full.extend(files.filter(|f| !f.is_empty()).map(|f| format!("File: {f}")));
    (if title.is_empty() { caption } else { title }, full.join("\n\n"))
}

/// `(state, words)` for an approval card.
fn card_state(decision: Option<&str>, done: &str, expired: bool) -> (&'static str, String) {
    match decision {
        None if expired => ("stopped", "Expired without an answer".into()),
        None => ("waiting", "Waiting for a person".into()),
        Some("approved") => ("done", done.into()),
        Some("rejected") => ("stopped", "Rejected".into()),
        Some("expired") => ("stopped", "Expired without an answer".into()),
        Some(d) => ("stopped", cap(d)),
    }
}

fn outbound(c: &Connection, p: Pick) -> rusqlite::Result<Vec<Outcome>> {
    let id = p.id.map(|i| i.trim_start_matches("OUT-").parse::<i64>().unwrap_or(-1));
    let mut st = c.prepare_cached(
        "SELECT o.id, o.worker, o.channel, o.action, o.recipient, o.target_url, o.body, o.draft_body, o.state,
                CAST(o.created_at AS REAL), CAST(o.decided_at AS REAL), CAST(o.done_at AS REAL), o.decided_by,
                o.decision_note, o.result_url, o.result_note, k.trace_id, k.span_id, k.standing_id
           FROM outbound_requests o LEFT JOIN _amux_approval_cards k ON k.approval_ref = 'outbound:OUT-' || o.id
          WHERE (?1 IS NULL OR o.id = ?1)
            AND (?1 IS NOT NULL OR (COALESCE(o.done_at, o.decided_at, o.created_at) * 1000 BETWEEN ?2 AND ?3))
          ORDER BY o.id DESC LIMIT ?4",
    )?;
    let v = st
        .query_map(params![id, p.since, p.until, PER_KIND], |r| {
            let (channel, action, to): (String, String, String) = (r.get(2)?, r.get(3)?, r.get(4)?);
            let (body, draft, state): (String, String, String) = (r.get(6)?, r.get(7)?, r.get(8)?);
            let (st, label) = match state.as_str() {
                "sent" => ("done", "Sent".to_string()),
                "held" => ("waiting", "Waiting for a person".into()),
                "approved" => ("moving", "Approved, not sent yet".into()),
                "failed" => ("failed", "Failed to send".into()),
                s => ("stopped", cap(s)),
            };
            let decided = secs(r.get(10)?);
            let result: String = r.get(14)?;
            let note: String = r.get(13)?;
            Ok(Outcome {
                kind: "outbound",
                id: format!("OUT-{}", r.get::<_, i64>(0)?),
                title: clip(&format!("{} on {}{}", cap(&action.replace('_', " ")), channel_name(&channel), if to.is_empty() { String::new() } else { format!(" to {to}") }), 140),
                state: st,
                state_label: label,
                who: words::norm(&r.get::<_, String>(1)?),
                started: secs(r.get(9)?).unwrap_or(0),
                finished: secs(r.get(11)?).or(if st == "stopped" { decided } else { None }),
                decided,
                url: if result.is_empty() { r.get(5)? } else { result },
                proposal: if draft.is_empty() { body.clone() } else { draft },
                fin: body,
                note: if note.is_empty() { r.get(15)? } else { note },
                decided_in: r.get::<_, Option<String>>(16)?.zip(r.get::<_, Option<String>>(17)?),
                decided_by: r.get(12)?,
                standing: r.get(18)?,
                ..Default::default()
            })
        })?
        .collect();
    v
}

/// The kinds whose approval card is their only row in the database.
fn cards(c: &Connection, p: Pick, kind: &str) -> rusqlite::Result<Vec<Outcome>> {
    let mut st = c.prepare_cached(
        "SELECT kind, item_id, requester, meta, filed_at, expires_at, decided_at, decision, reason, trace_id, span_id, standing_id
           FROM _amux_approval_cards
          WHERE kind IN ('email','publish','grant','capability','crm') AND (?5 = '' OR kind = ?5)
            AND (?1 IS NULL OR item_id = ?1)
            AND (?1 IS NOT NULL OR (COALESCE(decided_at, filed_at) * 1000 BETWEEN ?2 AND ?3))
          ORDER BY filed_at DESC LIMIT ?4",
    )?;
    let now = crate::config::now_f64();
    let v = st
        .query_map(params![p.id, p.since, p.until, PER_KIND * 2, kind], |r| {
            let kind = match r.get::<_, String>(0)?.as_str() {
                "email" => "email",
                "publish" => "publish",
                "grant" => "grant",
                "capability" => "capability",
                _ => "crm",
            };
            let id: String = r.get(1)?;
            let m: Value = serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or(Value::Null);
            let o = &m["outbound"];
            let s = |v: &Value| v.as_str().unwrap_or("").to_string();
            let to = s(&m["key"]).trim_start_matches("to:").to_string();
            let named = [&m["title"], &m["subject"], &o["subject"], &o["parent"]["subject"], &m["what"], &m["hint"]]
                .iter().map(|v| s(v)).find(|v| !v.is_empty()).unwrap_or_default();
            let title = match kind {
                "email" => format!("Email to {to}{}", if named.is_empty() { String::new() } else { format!(": {named}") }),
                "publish" => format!("Publish {}", if named.is_empty() { "a page".into() } else { named }),
                "grant" => format!("Spend{}", if named.is_empty() { String::new() } else { format!(": {named}") }),
                "capability" => format!("Permission: {}", if named.is_empty() { id.clone() } else { named }),
                _ => if named.is_empty() { format!("Sales message {id}") } else { named },
            };
            let decision: Option<String> = r.get(7)?;
            let expired = r.get::<_, Option<f64>>(5)?.is_some_and(|e| e > 0.0 && e < now);
            let done = match kind {
                "email" | "crm" => "Approved to send",
                "publish" => "Published",
                _ => "Granted",
            };
            let (state, state_label) = card_state(decision.as_deref(), done, expired);
            let decided = secs(r.get(6)?);
            let text = s(&o["text"]);
            Ok(Outcome {
                kind,
                id,
                title: clip(&title, 140),
                state,
                state_label,
                who: words::norm(&r.get::<_, String>(2)?),
                started: secs(r.get(4)?).unwrap_or(0),
                finished: decided.or(if state == "stopped" { secs(r.get(5)?) } else { None }),
                decided,
                proposal: text.clone(),
                fin: text,
                note: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                decided_in: r.get::<_, Option<String>>(9)?.zip(r.get::<_, Option<String>>(10)?),
                standing: r.get(11)?,
                ..Default::default()
            })
        })?
        .collect();
    v
}

fn social(c: &Connection, p: Pick) -> rusqlite::Result<Vec<Outcome>> {
    let id = p.id.map(|i| i.parse::<i64>().unwrap_or(-1));
    let mut st = c.prepare_cached(
        "SELECT q.id, q.platform, q.account, q.draft, q.status, q.url, q.session, CAST(q.created_at AS REAL),
                CAST(q.updated_at AS REAL), COALESCE(q.error,''), k.decided_at, k.trace_id, k.span_id, k.standing_id
           FROM social_queue q LEFT JOIN _amux_approval_cards k ON k.approval_ref = 'social:' || q.id
          WHERE (?1 IS NULL OR q.id = ?1) AND (?1 IS NOT NULL OR q.updated_at * 1000 BETWEEN ?2 AND ?3)
          ORDER BY q.id DESC LIMIT ?4",
    )?;
    let v = st
        .query_map(params![id, p.since, p.until, PER_KIND], |r| {
            let (platform, account, draft, status): (String, String, String, String) = (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
            let (state, label) = match status.as_str() {
                "posted" => ("done", "Posted".to_string()),
                "failed" => ("failed", "Failed to post".into()),
                "cancelled" | "rejected" => ("stopped", cap(&status)),
                "held" | "pending" => ("waiting", "Waiting for a person".into()),
                _ => ("moving", "Queued to post".into()),
            };
            let (name, text) = post_text(&draft);
            Ok(Outcome {
                kind: "social",
                id: r.get::<_, i64>(0)?.to_string(),
                title: clip(&format!("{} post{}: {name}", channel_name(&platform), if account.is_empty() { String::new() } else { format!(" from {account}") }), 140),
                state,
                state_label: label,
                who: words::norm(&r.get::<_, String>(6)?),
                started: secs(r.get(7)?).unwrap_or(0),
                finished: if matches!(state, "done" | "failed" | "stopped") { secs(r.get(8)?) } else { None },
                decided: secs(r.get(10)?),
                url: r.get(5)?,
                proposal: text.clone(),
                fin: text,
                note: r.get(9)?,
                decided_in: r.get::<_, Option<String>>(11)?.zip(r.get::<_, Option<String>>(12)?),
                standing: r.get(13)?,
                ..Default::default()
            })
        })?
        .collect();
    v
}

fn calls(c: &Connection, p: Pick) -> rusqlite::Result<Vec<Outcome>> {
    let mut st = c.prepare_cached(
        "SELECT id, worker, to_number, COALESCE(contact,''), goal, status, summary, approved_by, requested_at, approved_at, ended_at
           FROM calls WHERE (?1 IS NULL OR id = ?1) AND (?1 IS NOT NULL OR COALESCE(ended_at, requested_at) * 1000 BETWEEN ?2 AND ?3)
          ORDER BY requested_at DESC LIMIT ?4",
    )?;
    let v = st
        .query_map(params![p.id, p.since, p.until, PER_KIND], |r| {
            let (to, contact, goal, status): (String, String, String, String) = (r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?);
            let ended = secs(r.get(10)?);
            let state = match status.as_str() {
                "requested" | "held" => "waiting",
                "declined" | "cancelled" | "rejected" => "stopped",
                "failed" | "error" => "failed",
                _ if ended.is_some() => "done",
                _ => "moving",
            };
            Ok(Outcome {
                kind: "call",
                id: r.get(0)?,
                title: clip(&format!("Call to {}: {goal}", if contact.is_empty() { to } else { contact }), 140),
                state,
                state_label: if state == "waiting" { "Waiting for a person".into() } else { cap(&status.replace('_', " ")) },
                who: words::norm(&r.get::<_, String>(1)?),
                started: secs(r.get(8)?).unwrap_or(0),
                finished: ended,
                decided: secs(r.get(9)?),
                proposal: goal,
                fin: r.get(6)?,
                decided_by: r.get(7)?,
                ..Default::default()
            })
        })?
        .collect();
    v
}

fn lands(c: &Connection, p: Pick) -> rusqlite::Result<Vec<Outcome>> {
    let id = p.id.map(|i| i.parse::<i64>().unwrap_or(-1));
    let mut st = c.prepare_cached(
        "SELECT id, repo, lane, COALESCE(NULLIF(merged_sha,''), sha), state, COALESCE(reason,''), COALESCE(output,''), queued_at, done_at
           FROM land_queue WHERE (?1 IS NULL OR id = ?1) AND (?1 IS NOT NULL OR COALESCE(done_at, queued_at) * 1000 BETWEEN ?2 AND ?3)
          ORDER BY id DESC LIMIT ?4",
    )?;
    let v = st
        .query_map(params![id, p.since, p.until, PER_KIND], |r| {
            let (repo, sha, state): (String, String, String) = (r.get(1)?, r.get(3)?, r.get(4)?);
            let (st, label) = match state.as_str() {
                "merged" => ("done", "Merged"),
                "refused" => ("stopped", "Stopped by the checks"),
                "failed" => ("failed", "Failed"),
                _ => ("moving", "In the merge queue"),
            };
            let name = Path::new(&repo).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| repo.clone());
            let out: String = r.get(6)?;
            Ok(Outcome {
                kind: "land",
                id: r.get::<_, i64>(0)?.to_string(),
                title: format!("Code change {} in {name}", sha.chars().take(9).collect::<String>()),
                state: st,
                state_label: label.into(),
                who: words::norm(&r.get::<_, String>(2)?),
                started: secs(r.get(7)?).unwrap_or(0),
                finished: secs(r.get(8)?),
                note: if st == "done" { r.get(5)? } else { out },
                fin: sha,
                repo,
                ..Default::default()
            })
        })?
        .collect();
    v
}

fn tasks(c: &Connection, p: Pick) -> rusqlite::Result<Vec<Outcome>> {
    // A question to a person with no worker on it (an approval card, a failing
    // schedule) is not work that finished. What it approved is its own outcome,
    // and the answer is an action, so the list leaves the card out.
    // Two shapes, so the list walks the closed_at index and one id is a lookup.
    let tail = if p.id.is_some() { "id = ?1" } else { "closed_at BETWEEN ?2 AND ?3 AND status IN ('done','verified') AND ?1 IS NULL
        AND NOT (COALESCE(session,'') = '' AND COALESCE(type,'') = 'decision')" };
    let mut st = c.prepare_cached(&format!(
        "SELECT id, title, status, COALESCE(NULLIF(session,''), NULLIF(requested_by,''), creator, ''), created, closed_at, COALESCE(evidence,''), substr(desc, 1, 4000)
           FROM issues WHERE deleted IS NULL AND {tail} ORDER BY closed_at DESC LIMIT ?4"
    ))?;
    let v = st
        .query_map(params![p.id, p.since / 1000, p.until / 1000, PER_KIND], |r| {
            let status: String = r.get(2)?;
            let (state, label) = match status.as_str() {
                "verified" => ("done", "Done and confirmed working".to_string()),
                "done" => ("done", "Done, not yet confirmed".into()),
                "needsyou" => ("waiting", "Waiting for a person".into()),
                "discarded" => ("stopped", "Discarded".into()),
                _ => ("moving", "Being worked on".into()),
            };
            let owner: String = r.get(3)?;
            Ok(Outcome {
                kind: "task",
                id: r.get(0)?,
                title: clip(&r.get::<_, String>(1)?, 140),
                state,
                state_label: label,
                who: owner.strip_prefix("harness:").map(|h| format!("system:{h}")).unwrap_or_else(|| words::norm(&owner)),
                started: r.get::<_, i64>(4)? * 1000,
                finished: r.get::<_, Option<i64>>(5)?.filter(|_| matches!(state, "done" | "stopped")).map(|s| s * 1000),
                proposal: r.get(7)?,
                fin: r.get(6)?,
                ..Default::default()
            })
        })?
        .collect();
    v
}

/// Email that needed no approval: only the send log has it.
fn logged_email(home: &Path, p: Pick) -> Vec<Outcome> {
    let days = if p.id.is_some() { 400 } else { ((crate::config::now_f64() * 1000.0) as i64 - p.since) / 86_400_000 + 1 };
    let log = crate::integrations::email::read_email_log(home, days, 50_000, "");
    let Some(rows) = log["log"].as_array() else { return vec![] };
    rows.iter()
        .filter(|r| r["approval_id"].as_str().unwrap_or("").is_empty() && r["delivered"] == true && r["endpoint"] != "crm-warmup")
        .filter_map(|r| {
            let ts = chrono::DateTime::parse_from_rfc3339(r["ts"].as_str()?).ok()?;
            let ms = ts.timestamp_millis();
            let id = format!("log-{}", ts.timestamp_micros());
            let wanted = p.id.map(|i| i == id).unwrap_or(ms >= p.since && ms <= p.until);
            let s = |k: &str| match &r[k] {
                Value::String(v) => v.clone(),
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "),
                _ => String::new(),
            };
            let session = s("session");
            wanted.then(|| Outcome {
                kind: "email",
                title: clip(&format!("Email to {}: {}", s("to"), s("subject")), 140),
                id,
                state: "done",
                state_label: "Sent, no approval needed".into(),
                who: if session == "unattributed" { "anonymous".into() } else { words::norm(&session) },
                started: ms,
                finished: Some(ms),
                ..Default::default()
            })
        })
        .collect()
}

/// The sources that could not be read, by name. A missing table is said, not
/// shown as a quiet week.
pub type Unread = Vec<Value>;

pub fn list(c: &Connection, home: &Path, since: i64, until: i64, kind: &str) -> (Vec<Outcome>, Unread) {
    let p = Pick { since, until, id: None };
    let mut out = vec![];
    let mut unread = vec![];
    let want = |k: &str| kind.is_empty() || kind == k;
    let mut take = |name: &str, got: rusqlite::Result<Vec<Outcome>>| match got {
        Ok(v) => out.extend(v),
        Err(e) => unread.push(json!({"source": name, "why": e.to_string()})),
    };
    if want("outbound") { take("outside messages", outbound(c, p)); }
    if ["email", "publish", "grant", "capability", "crm"].iter().any(|k| want(k)) { take("approvals", cards(c, p, kind)); }
    if want("social") { take("social posts", social(c, p)); }
    if want("call") { take("phone calls", calls(c, p)); }
    if want("land") { take("code changes", lands(c, p)); }
    if want("task") { take("tasks", tasks(c, p)); }
    if want("email") { out.extend(logged_email(home, p)); }
    out.sort_by_key(|o| std::cmp::Reverse(o.at()));
    (out, unread)
}

pub fn find(c: &Connection, home: &Path, reference: &str) -> rusqlite::Result<Option<Outcome>> {
    let Some((kind, id)) = reference.split_once(':') else { return Ok(None) };
    let p = Pick { since: 0, until: i64::MAX, id: Some(id) };
    Ok(match kind {
        "outbound" => outbound(c, p)?,
        "email" if id.starts_with("log-") => logged_email(home, p),
        "email" | "publish" | "grant" | "capability" | "crm" => cards(c, p, kind)?,
        "social" => social(c, p)?,
        "call" => calls(c, p)?,
        "land" => lands(c, p)?,
        "task" => tasks(c, p)?,
        _ => vec![],
    }
    .into_iter()
    .next())
}

/// Everything still waiting for a person, oldest first, whatever its age.
pub fn waiting(c: &Connection) -> rusqlite::Result<Vec<Outcome>> {
    let all = Pick { since: 0, until: i64::MAX, id: None };
    let mut v = cards(c, all, "")?;
    v.extend(outbound(c, all)?);
    v.extend(social(c, all)?);
    v.extend(calls(c, all)?);
    v.retain(|o| o.state == "waiting");
    v.sort_by_key(|o| o.started);
    Ok(v)
}

/// The names one item goes by in the ledger's `resource` column.
fn resources(kind: &str, id: &str) -> Vec<String> {
    let mut v = vec![format!("item:{kind}:{id}")];
    if kind == "task" {
        v.push(format!("board:{id}"));
    } else if kind == "crm" {
        v.push(format!("item:crm_sequence:{id}"));
        v.push(format!("item:crm_touch:{id}"));
    }
    // `environment:<second path segment>`: only an id no other route could
    // use. A bare number there may be anything's.
    if id.parse::<i64>().is_err() {
        v.push(format!("environment:{id}"));
    }
    v
}

/// Who signed off, from the record of the decision itself.
pub fn signoff(c: &Connection, o: &Outcome) -> Value {
    let none = |why: &str| json!({"by": "none", "label": why});
    if let Some(id) = o.standing {
        return json!({"by": "rule", "label": format!("A standing approval the owner gave (#{id})"), "at": o.decided});
    }
    let mut found: Option<(String, Trust, i64)> = None;
    for r in resources(o.kind, &o.id).iter().filter(|r| r.starts_with("item:")) {
        let got = words::rows(c, "resource = ?1 AND kind = 'decision' AND decision IN ('approved','rejected','scheduled') ORDER BY ts DESC LIMIT 1", &[r]);
        if let Some(row) = got.ok().and_then(|v| v.into_iter().next()) {
            let (who, trust) = words::who(&row);
            found = Some((who, trust, row.ts));
            break;
        }
    }
    if found.is_none() {
        if let Some((trace, span)) = &o.decided_in {
            let got = words::rows(c, "trace_id = ?1 AND span_id = ?2 AND kind = 'interaction' LIMIT 1", &[trace, span]);
            if let Some(row) = got.ok().and_then(|v| v.into_iter().next()) {
                let (who, trust) = words::who(&row);
                found = Some((who, trust, row.ts));
            }
        }
    }
    if found.is_none() && !o.decided_by.is_empty() {
        found = Some((words::norm(&o.decided_by), Trust::Named, o.decided.unwrap_or(0)));
    }
    match found {
        Some((who, trust, at)) => json!({
            "by": match words::kind_of(&who) { "person" => "person", "worker" => "worker", "unknown" => "unknown", _ => "rule" },
            "who": who, "label": super::attribution::label(&who), "trust": trust.as_str(), "at": at,
        }),
        None if o.decided.is_some() => json!({"by": "unknown", "label": "Decided, and who decided was not recorded", "at": o.decided}),
        None if o.state == "waiting" => none("Waiting for a person"),
        None => none("No one signed off"),
    }
}

// ── A story ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Step {
    at: i64,
    until: i64,
    who: String,
    trust: Trust,
    text: String,
    category: &'static str,
    authority: String,
    link: &'static str,
    /// The ledger row, when the step is one.
    event: Option<String>,
    note: String,
    /// How many recorded actions this one line stands for.
    count: i64,
    /// Text kept on this step, as [{title, text}].
    kept: Vec<Value>,
}

impl Step {
    fn of(r: &Row, link: &'static str) -> Step {
        let (who, trust) = words::who(r);
        Step {
            at: r.ts, until: r.ts, who, trust, text: words::phrase(r), category: words::category(r), authority: words::authority(r),
            link, event: Some(r.event_id.clone()), note: if r.kind == "decision" { r.outcome.clone().unwrap_or_default() } else { String::new() },
            count: 1, kept: vec![],
        }
    }
    fn plain(at: i64, who: &str, text: String, category: &'static str, authority: &str, link: &'static str) -> Step {
        Step { at, until: at, who: who.into(), trust: Trust::Named, text, category, authority: authority.into(), link, event: None, note: String::new(), count: 1, kept: vec![] }
    }
}

fn mask(s: &str) -> String {
    super::session_verbs::redact_secrets(s)
}

pub fn text_block(title: &str, text: &str) -> Value {
    json!({"title": title, "kind": "text", "text": mask(&text.chars().take(20_000).collect::<String>())})
}

pub struct Message {
    pub id: i64,
    pub at: i64,
    to: String,
    text: String,
    kind: String,
    source: String,
    relayed: Option<String>,
    trace: Option<String>,
    pub span: Option<String>,
    pub parent: Option<String>,
}

/// Whether this workspace has sent a message yet. The server adds the trace and
/// sender columns to `cmd_history` with the first send (session_verbs.rs
/// `ensure_fleet_tables`), so without them there is no message to tell.
pub fn has_sent(c: &Connection) -> bool {
    c.prepare_cached("SELECT trace_id, span_id, parent_span_id, source_kind, source_ref, relayed_from FROM cmd_history LIMIT 0").is_ok()
}

pub fn messages(c: &Connection, tail: &str, arg: &str, limit: i64) -> rusqlite::Result<Vec<Message>> {
    if !has_sent(c) {
        return Ok(vec![]);
    }
    let mut st = c.prepare_cached(&format!(
        "SELECT id, ts, session, text, COALESCE(source_kind,''), COALESCE(source_ref,''), relayed_from, trace_id, span_id, parent_span_id
           FROM cmd_history WHERE {tail} ORDER BY ts LIMIT ?2"
    ))?;
    let v = st
        .query_map(params![arg, limit], |r| {
            Ok(Message { id: r.get(0)?, at: r.get(1)?, to: r.get(2)?, text: r.get(3)?, kind: r.get(4)?, source: r.get(5)?, relayed: r.get(6)?, trace: r.get(7)?, span: r.get(8)?, parent: r.get(9)? })
        })?
        .collect();
    v
}

impl Message {
    /// Who sent it, how sure that is, what it said, and on what authority.
    pub fn told(&self) -> (String, Trust, String, String) {
        let unproven = self.source.contains("(unproven)");
        let from = self.source.trim_end_matches(" (unproven)").trim();
        let (who, authority) = match self.kind.as_str() {
            "owner" => ("owner".to_string(), "Signed in as the owner"),
            "member" => (if from.contains(':') { from.into() } else { format!("member:{from}") }, "Signed in as a team member"),
            "schedule" => ("system:schedule".into(), "A schedule someone set up"),
            "worker" => (words::norm(from), if unproven { "Not verified: gave a name and no credential" } else { "The worker's own credential" }),
            "" => ("anonymous".into(), "Who sent this was not recorded"),
            k => (format!("system:{k}"), "Sent by amux"),
        };
        let trust = if who == "anonymous" { Trust::None } else if unproven { Trust::Named } else { Trust::Proven };
        (who, trust, format!("asked {}: \"{}\"", self.to, clip(&mask(&self.text), 160)), authority.to_string())
    }

    fn step(&self, link: &'static str) -> Step {
        let (who, trust, text, authority) = self.told();
        let mut s = Step::plain(self.at, &who, text, "message", &authority, link);
        s.trust = trust;
        s.note = self.relayed.as_deref().map(|r| format!("Passed on from {r}")).unwrap_or_default();
        s.kept = vec![text_block(&format!("The message (MSG-{})", self.id), &self.text)];
        s
    }
}

/// The rows of a chain that led to `from`, oldest first.
fn ancestors(rows: &[Row], from: &Row) -> Vec<Row> {
    let mut out = vec![];
    let mut seen = HashSet::new();
    let mut at = from.parent_span_id.clone();
    while let Some(span) = at.filter(|s| seen.insert(s.clone())) {
        let Some(r) = rows.iter().find(|r| r.span_id.as_deref() == Some(&span)) else { break };
        at = r.parent_span_id.clone();
        out.push(r.clone());
    }
    out.reverse();
    out
}

/// Tool calls in amux's worker trail, one line per worker.
fn tool_steps(c: &Connection, column: &str, key: &str, link: &'static str) -> rusqlite::Result<Vec<Step>> {
    let mut st = c.prepare_cached(&format!(
        "SELECT worker_id, tool, COUNT(*), MIN(created_at), MAX(created_at) FROM _amux_tool_events
          WHERE {column} = ?1 AND COALESCE(event_name,'') IN ('','tool_result') GROUP BY worker_id, tool"
    ))?;
    type Used = (i64, i64, i64, BTreeMap<String, i64>);
    let mut by: BTreeMap<String, Used> = BTreeMap::new();
    let ms = |s: String| chrono::DateTime::parse_from_rfc3339(&s).map(|t| t.timestamp_millis()).unwrap_or(0);
    for r in st.query_map([key], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?)))? {
        let (w, tool, n, first, last) = r?;
        let e = by.entry(w).or_insert((0, i64::MAX, 0, BTreeMap::new()));
        e.0 += n;
        e.1 = e.1.min(ms(first));
        e.2 = e.2.max(ms(last));
        let what = match tool.as_str() {
            "Bash" | "shell" | "exec_command" => "commands run",
            "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "apply_patch" => "file edits",
            "Read" | "Grep" | "Glob" | "LS" => "files read or searched",
            "WebSearch" | "WebFetch" => "web lookups",
            _ => "other tool uses",
        };
        *e.3.entry(what.into()).or_default() += n;
    }
    Ok(by
        .into_iter()
        .map(|(w, (n, first, last, what))| {
            let mut parts: Vec<_> = what.into_iter().collect();
            parts.sort_by_key(|p| std::cmp::Reverse(p.1));
            let told = parts.iter().map(|(k, v)| format!("{v} {k}")).collect::<Vec<_>>().join(", ");
            let mut s = Step::plain(first, &words::norm(&w), format!("did the work: {told}"), "worker", "Working inside its own session", link);
            (s.until, s.count, s.trust) = (last.max(first), n, Trust::Proven);
            s
        })
        .collect())
}

/// The revision a request wrote, from its receipt. The state journal keeps the
/// same number, so the two name each other exactly.
fn rev_of(c: &Connection, r: &Row) -> Option<i64> {
    let id = r.source_id.as_deref()?.split(':').next()?;
    let kept: Option<String> = c.query_row("SELECT acknowledgement FROM _amux_interactions WHERE id = ?1", [id], |r| r.get(0)).ok()?;
    serde_json::from_str::<Value>(&kept?).ok()?["global_rev"].as_i64()
}

/// The request that created a task. Its row cannot name the task, which had no
/// id yet, so it is found by the revision it wrote.
fn created_by(c: &Connection, id: &str) -> rusqlite::Result<Option<Row>> {
    let born: Option<(i64, String)> = c
        .query_row(
            "SELECT rev, at FROM _amux_state_events WHERE entity_type = 'task' AND entity_id = ?1 AND json_extract(mutation, '$.kind') = 'created' ORDER BY id LIMIT 1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((rev, at)) = born else { return Ok(None) };
    let Ok(at) = chrono::DateTime::parse_from_rfc3339(&at).map(|t| t.timestamp_millis()) else { return Ok(None) };
    // The row is written when the request settles, a few seconds later on a busy server.
    let near = words::rows(c, "resource = 'board:board' AND ts BETWEEN ?1 AND ?2 ORDER BY ts LIMIT 300", &[&(at - 1_000), &(at + 60_000)])?;
    Ok(near.into_iter().find(|r| rev_of(c, r) == Some(rev)))
}

/// A task's own moves, from the state journal. `by_rev` holds the requests that
/// made them: a move with one opens to its proof and names who the server saw.
fn moves(c: &Connection, id: &str, by_rev: &HashMap<i64, &Row>) -> rusqlite::Result<Vec<Step>> {
    let mut st = c.prepare_cached(
        "SELECT mutation, at, actor, rev FROM _amux_state_events WHERE entity_type = 'task' AND entity_id = ?1
            AND json_extract(mutation, '$.kind') IN ('created', 'status_changed') ORDER BY id LIMIT 400",
    )?;
    let rows = st.query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, i64>(3)?)))?;
    let mut out = vec![];
    for r in rows {
        let (m, at, actor, rev) = r?;
        let m: Value = serde_json::from_str(&m).unwrap_or(Value::Null);
        let at = chrono::DateTime::parse_from_rfc3339(&at).map(|t| t.timestamp_millis()).unwrap_or(0);
        let who = words::norm(actor.as_deref().unwrap_or(""));
        let text = match m["kind"].as_str() {
            Some("created") => "created a task".into(),
            _ => format!("moved the task from {} to {}", m["from"].as_str().unwrap_or("?"), m["to"].as_str().unwrap_or("?")),
        };
        let mut s = Step::plain(at, &who, text, "task", "Recorded with the change", "direct");
        if let Some(r) = by_rev.get(&rev) {
            (s.who, s.trust) = words::who(r);
            (s.authority, s.event) = (words::authority(r), Some(r.event_id.clone()));
        } else if who == "anonymous" {
            s.trust = Trust::None;
        }
        out.push(s);
    }
    Ok(out)
}

/// The same person doing the same thing again is one line with a count.
fn fold(steps: Vec<Step>) -> Vec<Step> {
    let mut out: Vec<Step> = vec![];
    for s in steps {
        if let Some(l) = out.last_mut() {
            if l.who == s.who && l.text == s.text && l.link == s.link && s.at - l.until < 1_800_000 && s.kept.is_empty() && l.kept.is_empty() {
                l.until = l.until.max(s.until);
                l.count += s.count;
                continue;
            }
        }
        out.push(s);
    }
    out
}

/// The rows that name an outcome, oldest first, amux's own checks left out.
fn direct_rows(c: &Connection, o: &Outcome) -> rusqlite::Result<Vec<Row>> {
    let mut direct: Vec<Row> = vec![];
    for r in resources(o.kind, &o.id) {
        direct.extend(words::rows(c, "resource = ?1 ORDER BY ts LIMIT 500", &[&r])?);
    }
    if o.kind == "task" {
        direct.extend(created_by(c, &o.id)?);
    }
    if let Some((t, s)) = &o.decided_in {
        direct.extend(words::rows(c, "trace_id = ?1 AND span_id = ?2 LIMIT 5", &[t, s])?);
    }
    direct.retain(|r| words::category(r) != "check");
    direct.sort_by_key(|r| (r.ts, r.seq));
    direct.dedup_by_key(|r| r.seq);
    // A decision and the request that carried it are one step.
    let decided: HashSet<String> = direct.iter().filter(|r| r.kind == "decision").filter_map(|r| r.trace_id.clone()).collect();
    direct.retain(|r| r.kind != "interaction" || !r.trace_id.as_ref().is_some_and(|t| decided.contains(t)));
    Ok(direct)
}

/// What the graph starts from: those rows, and every request chain about the
/// outcome, a task's messages included.
pub fn touched(c: &Connection, o: &Outcome) -> rusqlite::Result<(Vec<Row>, Vec<String>)> {
    let direct = direct_rows(c, o)?;
    let mut traces: Vec<String> = vec![];
    if o.kind == "task" {
        traces.extend(messages(c, "card_id = ?1", &o.id, 100)?.into_iter().filter_map(|m| m.trace));
    }
    traces.extend(direct.iter().filter_map(|r| r.trace_id.clone()));
    let mut seen = HashSet::new();
    traces.retain(|t| seen.insert(t.clone()));
    Ok((direct, traces))
}

/// One outcome's story. `sees` says whether the reader may see a worker's
/// steps; one they may not is kept in its place, without its details.
pub fn story(c: &Connection, o: &Outcome, sees: &dyn Fn(&str) -> bool, text_ok: bool) -> rusqlite::Result<Value> {
    let mut gaps: Vec<String> = vec![];
    let mut steps: Vec<Step> = vec![];
    // 1. The rows that name this item.
    let mut direct = direct_rows(c, o)?;

    // 2. What led to them, along each request chain.
    let chains: BTreeSet<String> = direct.iter().filter_map(|r| r.trace_id.clone()).collect();
    if chains.len() > MAX_CHAINS {
        gaps.push(format!("{} request chains touched this; the first {MAX_CHAINS} were followed.", chains.len()));
    }
    let have: HashSet<String> = direct.iter().map(|r| r.event_id.clone()).collect();
    let mut asked: BTreeMap<i64, Step> = BTreeMap::new();
    let mut added: HashSet<String> = HashSet::new();
    for t in chains.iter().take(MAX_CHAINS) {
        let rows = words::rows(c, "trace_id = ?1 ORDER BY ts LIMIT ?2", &[t, &CHAIN_ROWS])?;
        let sent = messages(c, "trace_id = ?1", t, 50)?;
        for d in direct.iter().filter(|r| r.trace_id.as_ref() == Some(t)) {
            let up = ancestors(&rows, d);
            let spans: HashSet<&str> = up.iter().chain([d]).filter_map(|r| r.parent_span_id.as_deref()).collect();
            // A worker's calls descend from the message last delivered to it.
            for m in sent.iter().filter(|m| m.span.as_deref().is_some_and(|s| spans.contains(s))) {
                asked.entry(m.id).or_insert_with(|| m.step("chain"));
            }
            for r in up {
                if words::category(&r) != "check" && !have.contains(&r.event_id) && added.insert(r.event_id.clone()) {
                    steps.push(Step::of(&r, "chain"));
                }
            }
        }
    }
    if o.kind == "task" {
        let on_card = messages(c, "card_id = ?1", &o.id, 100)?;
        let traces: BTreeSet<String> = on_card.iter().filter_map(|m| m.trace.clone()).collect();
        for m in on_card {
            asked.insert(m.id, m.step("direct"));
        }
        let by_rev: HashMap<i64, &Row> = direct.iter().filter(|r| r.kind == "interaction").filter_map(|r| Some((rev_of(c, r)?, r))).collect();
        let moved = moves(c, &o.id, &by_rev)?;
        let told: HashSet<String> = moved.iter().filter_map(|s| s.event.clone()).collect();
        steps.extend(moved);
        let mut tools = tool_steps(c, "task_id", &o.id, "direct")?;
        if tools.is_empty() {
            for t in traces.iter().take(MAX_CHAINS) {
                tools.extend(tool_steps(c, "trace_id", t, "chain")?);
            }
        }
        steps.extend(tools);
        direct.retain(|r| r.kind != "interaction" || !told.contains(&r.event_id) && !words::phrase(r).starts_with("updated the task"));
    }
    let origin = !asked.is_empty();
    steps.extend(asked.into_values());
    steps.extend(direct.iter().map(|r| Step::of(r, "direct")));

    // 3. The item's own start and end, where no recorded step already says it.
    let near = |steps: &[Step], at: i64, by: i64| steps.iter().any(|s| s.link == "direct" && (s.at - at).abs() < by);
    if o.kind != "task" && !steps.iter().any(|s| s.link == "direct" && s.at <= o.started + 5_000) {
        let text = match o.kind {
            "land" => "sent this code to be merged".to_string(),
            "email" if o.id.starts_with("log-") => "sent this email".into(),
            k => format!("asked to go ahead with this {}", words::item_word(k)),
        };
        steps.push(Step::plain(o.started, &o.who, text, "outside", "Named on the item itself", "direct"));
    }
    if let Some(d) = o.decided.filter(|d| !near(&steps, *d, 5_000)) {
        let s = signoff(c, o);
        let rule = s["by"] == "rule";
        let who = s["who"].as_str().map(str::to_string).unwrap_or_else(|| if rule { "policy:standing approval".into() } else { "anonymous".into() });
        let word = if o.state == "stopped" { "stopped this" } else { "approved this" };
        let mut st = Step::plain(d, &who, word.into(), "decision", if rule { "A standing approval the owner gave" } else { "Named on the item itself" }, "direct");
        st.trust = if rule { Trust::Proven } else if who == "anonymous" { Trust::None } else { Trust::Named };
        st.note = o.note.clone();
        steps.push(st);
    }
    if let Some(f) = o.finished.filter(|f| *f > o.started && Some(*f) != o.decided && !near(&steps, *f, 5_000)) {
        steps.push(Step::plain(f, if o.kind == "land" { "system:merge queue" } else { &o.who }, o.state_label.to_lowercase(), "other", "Recorded with the item", "direct"));
    }
    // 4. The browser, around the time it was sent.
    if let (Some(done), Some(w)) = (o.finished.filter(|_| matches!(o.kind, "outbound" | "social")), o.who.strip_prefix("worker:")) {
        let (n, first): (i64, Option<f64>) = c.query_row(
            "SELECT COUNT(*), MIN(ts) FROM session_events WHERE ts BETWEEN ?1 AND ?2 AND +session = ?3 AND type >= 'browser.' AND type < 'browser/'",
            params![(done - 600_000) as f64 / 1000.0, (done + 30_000) as f64 / 1000.0, w],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if n > 0 {
            let mut s = Step::plain(secs(first).unwrap_or(done), &o.who, format!("used a browser in the ten minutes before ({n} recorded steps)"), "browser",
                "The same worker around the same time. The record does not tie these steps to this outcome.", "nearby");
            (s.count, s.until, s.trust) = (n, done, Trust::Proven);
            steps.push(s);
        }
    }
    steps.sort_by_key(|s| (s.at, s.event.is_none()));
    let steps = fold(steps);

    // What a reader should not assume.
    if !origin {
        gaps.push("The record does not show what asked for this.".into());
    }
    let loose = steps.iter().filter(|s| s.link != "nearby" && s.trust != Trust::Proven).count();
    if loose > 0 {
        gaps.push(format!("{loose} of {} steps name who did it without proof of identity.", steps.iter().filter(|s| s.link != "nearby").count()));
    }
    if o.kind == "task" && !steps.iter().any(|s| s.text.starts_with("did the work")) {
        gaps.push("The worker's tool use for this task is no longer kept, or was not tied to it.".into());
    }

    // Who contributed: three counts, side by side. No blended score (the design says why).
    let mut by: BTreeMap<String, (i64, i64, i64)> = BTreeMap::new();
    for s in steps.iter().filter(|s| s.link != "nearby") {
        let e = by.entry(s.who.clone()).or_default();
        match s.category {
            "decision" => e.1 += 1,
            "message" => e.2 += 1,
            _ => e.0 += s.count,
        }
    }
    let hidden = |who: &str| words::kind_of(who) == "worker" && !sees(who);
    let shown = |who: &str| if hidden(who) { "Someone outside your access".to_string() } else { super::attribution::label(who) };
    let mut people: Vec<Value> = by
        .iter()
        .map(|(w, (actions, decisions, asks))| json!({"who": if hidden(w) { Value::Null } else { json!(w) }, "label": shown(w), "kind": words::kind_of(w),
            "actions": actions, "decisions": decisions, "requests": asks}))
        .collect();
    people.sort_by_key(|p| std::cmp::Reverse(p["actions"].as_i64().unwrap_or(0) + p["decisions"].as_i64().unwrap_or(0) + p["requests"].as_i64().unwrap_or(0)));

    let mut last = None;
    let out: Vec<Value> = steps
        .iter()
        .map(|s| {
            let gap = last.map(|l: i64| (s.at - l).max(0));
            last = Some(last.map_or(s.until, |l: i64| l.max(s.until)));
            let h = hidden(&s.who);
            json!({
                "at": s.at, "until": s.until, "after_ms": gap, "took_ms": s.until - s.at, "count": s.count,
                "who": if h { Value::Null } else { json!(s.who) }, "who_label": shown(&s.who), "who_kind": words::kind_of(&s.who),
                "what": if h { format!("took a step ({})", words::category_label(s.category).to_lowercase()) } else { s.text.clone() },
                "category": s.category, "category_label": words::category_label(s.category),
                "authority": if h { Value::Null } else { json!(s.authority) }, "trust": s.trust.as_str(), "link": s.link,
                "event": if h { Value::Null } else { json!(s.event) }, "note": if h { "" } else { s.note.as_str() },
                "kept": if h || !text_ok { json!([]) } else { json!(s.kept) }, "hidden": h,
            })
        })
        .collect();
    let mut content = vec![];
    if text_ok {
        let (first, second) = match o.kind {
            "task" => ("What was asked", "Evidence the worker gave"),
            "land" => ("", ""),
            "call" => ("The goal of the call", "What happened"),
            _ => ("What the worker proposed", "What went out"),
        };
        if o.kind == "land" {
            if !o.note.is_empty() { content.push(text_block(if o.state == "done" { "Why it was sent" } else { "What the checks said" }, &o.note)); }
        } else if !o.proposal.is_empty() && !o.fin.is_empty() && o.proposal != o.fin && !matches!(o.kind, "task" | "call") {
            content.push(json!({"title": "What changed before it went out", "kind": "diff", "before": mask(&o.proposal), "after": mask(&o.fin)}));
        } else {
            if !o.proposal.is_empty() { content.push(text_block(if o.state == "done" && o.proposal == o.fin { second } else { first }, &o.proposal)); }
            if !o.fin.is_empty() && o.fin != o.proposal { content.push(text_block(second, &o.fin)); }
        }
    }
    let wait = o.decided.map(|d| (d - o.started).max(0));
    let mut made = vec![];
    if o.kind == "task" {
        let mut st = c.prepare_cached("SELECT kind, ref_value, state, created_at FROM _amux_task_artifacts WHERE task_id = ?1 ORDER BY created_at LIMIT 100")?;
        made = st
            .query_map([&o.id], |r| Ok(json!({"kind": r.get::<_, String>(0)?, "ref": r.get::<_, String>(1)?, "state": r.get::<_, String>(2)?})))?
            .collect::<rusqlite::Result<_>>()?;
    }
    Ok(json!({
        "outcome": o.json(signoff(c, o)), "steps": out, "contributors": people, "content": content, "produced": made,
        "contribution_method": "Counts of recorded actions, decisions and requests. They show who was involved, not whose work was worth more.",
        "waited_for_person_ms": wait, "gaps": gaps, "measured": true, "n_considered": steps.len(),
    }))
}

#[cfg(test)]
#[path = "ledger_outcomes_tests.rs"]
mod tests;
