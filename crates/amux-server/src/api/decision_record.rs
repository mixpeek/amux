//! One attributed record of every decision about something a worker proposed.
//!
//! Owner, 2026-12-23: "capture ... store with attribution with the double
//! effect that it's good for policy rules", so that a customer can be told
//! "you've already been capturing these events". The ledger proves a decision
//! happened and stores hashes of it; what was proposed, what the person changed
//! and why were in five different stores or nowhere (2 of 10 rejected outbound
//! requests carried a reason).
//!
//! # One writer
//!
//! Every approval kind ends in `approval_cards::resolved_with`, which calls
//! [`capture`]. A kind whose text lives outside the database hands it over
//! first with [`stage`]. Nothing here decides anything, and a failure here
//! never fails the decision: it is a WARN and a count.
//!
//! # Two readers
//!
//! - `GET /api/decisions/rules`: decisions a person keeps making the same way,
//!   as suggested standing approvals. Suggested only: the owner makes a rule.
//! - `POST /api/decisions/export`: training examples, under three checks that
//!   the caller cannot skip silently (each withheld row is counted by reason):
//!   the consent recorded on the row, the consent in force now, and the terms
//!   of the model that wrote the text.
//!
//! # What makes a row worth keeping (research, docs/design/training-record.md)
//!
//! People approve nearly everything and miss more as they tire, so an approval
//! alone is weak evidence. The row therefore keeps how long the reviewer looked
//! ([`HEADER`]), how many they had just decided, and who or what decided: a
//! person, a rule, a clock or the worker itself.
//!
//! # Where the data is
//!
//! Owner, 2026-12-23: "data collection happens on the box either oss or cloud
//! it just doesn't leave unless we do it with them ie concierge". Every amux
//! captures, and nothing in amux sends a record anywhere. An export writes a
//! file on the same box, for a Concierge engagement the box's owner agreed to.
//!
//! Settings: `AMUX_DECISION_RECORDS=0` stops capture. `AMUX_TRAINING_CONSENT`
//! (scoped; owner-only) is `own` (models for this organization only) or
//! `shared`; unset means no export.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use axum::extract::{Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Digest;

use super::AppState;

/// What the reviewer's screen reports about the review, as JSON.
pub const HEADER: &str = "x-amux-review";
const CONSENT_KEY: &str = "AMUX_TRAINING_CONSENT";
/// Same-way decisions before a rule is suggested.
const RULE_MIN: i64 = 8;
/// Judged examples a narrow task is first worth testing with, and a usual
/// floor for a real run (AWS reinforcement fine-tuning guidance, 2026).
const PILOT_MIN: i64 = 100;
const TRAIN_MIN: i64 = 200;

static CAPTURED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);

/// The text a decision was about.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Content {
    pub worker: String,
    /// What the item does within its kind, such as `slack/post`.
    pub does: String,
    pub proposal: String,
    /// The words that went ahead. `None`: exactly the proposal.
    pub final_text: Option<String>,
    pub context: Value,
    pub proposed_at: Option<f64>,
}

type Staged = Mutex<HashMap<(String, String), Content>>;
fn staged() -> &'static Staged {
    static S: std::sync::OnceLock<Staged> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

/// Hand over the text of an item whose store is not the database, just before
/// its decision resolves. The decision takes it.
pub fn stage(kind: &str, item: &str, c: Content) {
    if let Ok(mut m) = staged().lock() {
        // A decision that never resolves (a send that failed) leaves its text
        // here; the next attempt replaces it, and this bounds the rest.
        if m.len() > 500 {
            m.clear();
        }
        m.insert((kind.into(), item.into()), c);
    }
}

tokio::task_local! {
    static REVIEW: Value;
}

/// Keep what the reviewer's screen reported for the length of the request.
pub async fn layer(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    match req.headers().get(HEADER).and_then(|v| v.to_str().ok()).map(parse_review) {
        Some(v) => REVIEW.scope(v, next.run(req)).await,
        None => next.run(req).await,
    }
}

/// Only the known fields, only as numbers and booleans: the header is the
/// client's own claim and is stored as one.
fn parse_review(raw: &str) -> Value {
    let v: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let mut out = serde_json::Map::new();
    for k in ["shown_ms", "position", "queue_len"] {
        if let Some(n) = v.get(k).and_then(Value::as_i64).filter(|n| (0..=86_400_000).contains(n)) {
            out.insert(k.into(), json!(n));
        }
    }
    for k in ["opened_full", "opened_context"] {
        if let Some(b) = v.get(k).and_then(Value::as_bool) {
            out.insert(k.into(), json!(b));
        }
    }
    Value::Object(out)
}

fn enabled() -> bool {
    std::env::var("AMUX_DECISION_RECORDS").map_or(true, |v| !matches!(v.trim(), "0" | "off" | "false"))
}

pub struct Decided<'a> {
    pub kind: &'a str,
    pub item: &'a str,
    pub decision: &'a str,
    pub by: &'a str,
    pub reason: Option<&'a str>,
    pub standing_id: Option<i64>,
}

/// Who or what decided. `by` is what each kind's own endpoint proved.
fn authority(by: &str, worker: &str, standing: Option<i64>) -> &'static str {
    let b = by.trim();
    if standing.is_some() || b == "policy" || b.starts_with("policy:") || b == "a scope grant" {
        "rule"
    } else if b == "its own time limit" {
        "clock"
    } else if b == "owner" || b.starts_with("member:") {
        "person"
    } else if !worker.is_empty() && (b == worker || b == format!("worker:{worker}")) || b.starts_with("worker:") {
        "worker"
    } else {
        "person_unproven"
    }
}

fn provider_of(model: &str) -> &'static str {
    let m = model.to_ascii_lowercase();
    if m.is_empty() {
        ""
    } else if m.contains("claude") {
        "anthropic"
    } else if m.starts_with("gpt") || m.contains("codex") || m.starts_with('o') && m[1..].starts_with(|c: char| c.is_ascii_digit()) {
        "openai"
    } else if m.contains("gemini") {
        "google"
    } else {
        "other"
    }
}

fn sha(s: &str) -> String {
    sha2::Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn mask(s: &str) -> String {
    super::session_verbs::redact_secrets(s)
}

fn mask_json(v: &Value) -> Value {
    match v {
        Value::String(s) => json!(mask(s)),
        Value::Array(a) => Value::Array(a.iter().map(mask_json).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), mask_json(v))).collect()),
        other => other.clone(),
    }
}

/// The text of a kind that lives in the database. `None`: nothing to read.
fn load(conn: &Connection, kind: &str, item: &str) -> rusqlite::Result<Option<Content>> {
    match kind {
        "outbound" => {
            let Some(n) = item.trim_start_matches("OUT-").parse::<i64>().ok() else { return Ok(None) };
            conn.query_row(
                "SELECT worker, channel, action, body, COALESCE(draft_body,''), recipient, target_url, context, created_at
                   FROM outbound_requests WHERE id = ?1",
                [n],
                |r| {
                    let (body, draft): (String, String) = (r.get(3)?, r.get(4)?);
                    let ctx: Value = serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or(Value::Null);
                    Ok(Content {
                        worker: r.get(0)?,
                        does: format!("{}/{}", r.get::<_, String>(1)?, r.get::<_, String>(2)?),
                        proposal: if draft.is_empty() { body.clone() } else { draft.clone() },
                        final_text: (!draft.is_empty()).then_some(body),
                        context: json!({"to": r.get::<_, String>(5)?, "target": r.get::<_, String>(6)?, "asked": ctx}),
                        proposed_at: r.get::<_, Option<f64>>(8)?,
                    })
                },
            )
            .optional()
        }
        "social" => conn
            .query_row(
                "SELECT session, platform, draft, account, created_at FROM social_queue WHERE id = ?1",
                [item.parse::<i64>().unwrap_or(-1)],
                |r| {
                    Ok(Content {
                        worker: r.get(0)?,
                        does: r.get(1)?,
                        proposal: r.get(2)?,
                        context: json!({"to": r.get::<_, String>(3)?}),
                        proposed_at: r.get::<_, Option<f64>>(4)?,
                        ..Default::default()
                    })
                },
            )
            .optional(),
        "chat" => conn
            .query_row(
                "SELECT p.author_key, b.platform, p.body, b.conversation, b.created_at
                   FROM bridge_outbound b JOIN conversation_posts p ON p.id = b.post_id WHERE b.id = ?1",
                [item],
                |r| {
                    Ok(Content {
                        worker: r.get::<_, String>(0)?.trim_start_matches("worker:").to_string(),
                        does: r.get(1)?,
                        proposal: r.get(2)?,
                        context: json!({"to": r.get::<_, String>(3)?}),
                        proposed_at: r.get::<_, Option<f64>>(4)?,
                        ..Default::default()
                    })
                },
            )
            .optional(),
        _ => Ok(None),
    }
}

/// Who asked, when, and the structured facts, for any kind that files a card.
fn card(conn: &Connection, kind: &str, item: &str) -> rusqlite::Result<Option<(String, Value, f64)>> {
    conn.query_row(
        "SELECT requester, meta, filed_at FROM _amux_approval_cards WHERE approval_ref = ?1",
        [format!("{kind}:{item}")],
        |r| Ok((r.get(0)?, serde_json::from_str(&r.get::<_, String>(1)?).unwrap_or(Value::Null), r.get(2)?)),
    )
    .optional()
}

fn consent(home: &std::path::Path, worker: &str) -> (String, String) {
    match super::needs_input_auto::scoped_with_source(home, worker, CONSENT_KEY) {
        Some((v, src)) if matches!(v.trim(), "own" | "shared") => (v.trim().to_string(), src),
        Some((_, src)) => ("none".into(), src),
        None => ("none".into(), String::new()),
    }
}

/// Record a decision. Never fails its caller.
pub async fn capture(store: &crate::db::SharedStore, d: Decided<'_>) {
    let given = staged().lock().ok().and_then(|mut m| m.remove(&(d.kind.to_string(), d.item.to_string())));
    if !enabled() {
        return;
    }
    let home = crate::config::amux_home();
    let review = REVIEW.try_with(Clone::clone).unwrap_or_else(|_| json!({}));
    let trace = super::trace::current();
    let row = match store.read() {
        Ok(c) => build(&c, &home, &d, given, review, trace.map(|t| (t.trace_id, t.span_id)), crate::config::now_f64()),
        Err(e) => {
            FAILED.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(kind = d.kind, item = d.item, error = %e, measured = false, verdict = "decision_record_failed", "a decision was not recorded");
            return;
        }
    };
    let res = match row {
        Ok(row) => store
            .write_async(move |conn| {
                let n = insert(conn, &row)?;
                Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
            })
            .await
            .map(|_| ())
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    match res {
        Ok(()) => {
            CAPTURED.fetch_add(1, Ordering::Relaxed);
        }
        Err(e) => {
            FAILED.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(kind = d.kind, item = d.item, error = %e, measured = false,
                verdict = "decision_record_failed", "a decision was made but not recorded");
        }
    }
}

/// [`capture`] for a caller already inside a write.
pub fn capture_in(conn: &Connection, d: &Decided<'_>) {
    if !enabled() {
        return;
    }
    let res = build(conn, &crate::config::amux_home(), d, None, json!({}), None, crate::config::now_f64()).and_then(|r| insert(conn, &r));
    if let Err(e) = res {
        FAILED.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(kind = d.kind, item = d.item, error = %e, measured = false,
            verdict = "decision_record_failed", "a decision was not recorded");
    }
}

#[derive(Debug, Clone, Default)]
struct Row {
    id: String,
    kind: String,
    item: String,
    workflow: String,
    action: String,
    actor: String,
    authority: String,
    reason: String,
    captured: bool,
    content: Content,
    final_text: String,
    review: Value,
    prior: i64,
    standing: Option<i64>,
    model: String,
    conversation: String,
    attempt: String,
    trace: Option<(String, String)>,
    consent: (String, String),
    at: f64,
}

fn build(
    conn: &Connection,
    home: &std::path::Path,
    d: &Decided<'_>,
    given: Option<Content>,
    review: Value,
    trace: Option<(String, String)>,
    now: f64,
) -> rusqlite::Result<Row> {
    let found = match given {
        Some(c) => Some(c),
        None => load(conn, d.kind, d.item)?,
    };
    let captured = found.is_some();
    let mut c = found.unwrap_or_default();
    if let Some((asked_by, meta, filed)) = card(conn, d.kind, d.item)? {
        if c.worker.is_empty() {
            c.worker = asked_by;
        }
        if c.context.is_null() {
            c.context = meta;
        }
        c.proposed_at = c.proposed_at.or(Some(filed));
    }
    c.proposal = mask(&c.proposal);
    c.context = mask_json(&c.context);
    let went = c.final_text.as_deref().map(mask);
    let approved = d.decision == "approved";
    let edited = went.as_deref().is_some_and(|f| f.trim() != c.proposal.trim());
    // The request's proven person or worker, where there is one (attribution.rs,
    // whose ledger row for this item also holds the device). A rule or a time
    // limit stays itself, whoever's request it answered in, and so does a worker
    // taking its own item back: its request may carry the owner's bearer, and it
    // was recorded as the owner's refusal (decision-record.spec.ts, 2026-12-24).
    let mut auth = authority(d.by, &c.worker, d.standing_id);
    let who = super::attribution::current().filter(|w| !matches!(auth, "rule" | "clock" | "worker") && w.principal.actor != "anonymous");
    let actor = who.as_ref().map_or_else(|| d.by.to_string(), |w| w.principal.actor.clone());
    if who.is_some() {
        auth = authority(&actor, &c.worker, None);
    }
    let action = match d.decision {
        "approved" if edited => "edited",
        "rejected" if auth == "worker" => "withdrawn",
        other => other,
    };
    let before = c.proposed_at.unwrap_or(now);
    // The model that wrote it: the worker's last recorded turn before the item was filed.
    let (model, conversation) = conn
        .query_row(
            "SELECT model, conversation FROM token_ledger WHERE session = ?1 AND ts <= ?2 AND model <> '' ORDER BY ts DESC LIMIT 1",
            params![c.worker, before as i64 + 60],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
        .unwrap_or_default();
    let attempt = conn
        .query_row(
            "SELECT CAST(attempt_id AS TEXT) FROM task_episodes WHERE worker = ?1 AND started_at <= ?2 AND (ended_at IS NULL OR ended_at >= ?2)
              ORDER BY started_at DESC LIMIT 1",
            params![c.worker, before],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or_default();
    let prior = conn.query_row(
        "SELECT COUNT(*) FROM decision_records WHERE actor = ?1 AND decided_at > ?2",
        params![actor, now - 3600.0],
        |r| r.get(0),
    )?;
    let workflow = if c.does.is_empty() { d.kind.to_string() } else { format!("{}/{}", d.kind, c.does) };
    let consent = consent(home, &c.worker);
    Ok(Row {
        id: format!("dec_{}", ulid::Ulid::new().to_string().to_lowercase()),
        kind: d.kind.into(),
        item: d.item.into(),
        workflow,
        action: action.into(),
        actor,
        authority: auth.into(),
        reason: mask(d.reason.unwrap_or("").trim()),
        captured,
        final_text: if approved { went.unwrap_or_else(|| c.proposal.clone()) } else { String::new() },
        content: c,
        review,
        prior,
        standing: d.standing_id,
        model,
        conversation,
        attempt,
        trace,
        consent,
        at: now,
    })
}

fn insert(conn: &Connection, r: &Row) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT OR IGNORE INTO decision_records
           (id, kind, item_id, workflow, worker, action, actor, authority, reason, proposal, final, content_captured,
            context, review, prior_reviews_1h, options, standing_id, provider, model, conversation, task_attempt, amux_build,
            trace_id, span_id, consent, consent_source, content_sha, proposed_at, decided_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29)",
        params![
            r.id, r.kind, r.item, r.workflow, r.content.worker, r.action, r.actor, r.authority, r.reason,
            r.content.proposal, r.final_text, r.captured,
            if r.content.context.is_null() { "{}".to_string() } else { r.content.context.to_string() },
            r.review.to_string(), r.prior, r#"["approve","edit","reject"]"#, r.standing,
            provider_of(&r.model), r.model, r.conversation, r.attempt, crate::activation::served().short,
            r.trace.as_ref().map(|t| &t.0), r.trace.as_ref().map(|t| &t.1),
            r.consent.0, r.consent.1, sha(r.content.proposal.trim()), r.content.proposed_at, r.at
        ],
    )
}

/// What happened to a decided item afterwards. Outbound and social sends are
/// written by the store's own triggers; this is for everything else.
pub fn outcome(conn: &Connection, kind: &str, item: &str, what: &str, detail: &str, at: f64) -> rusqlite::Result<usize> {
    if !enabled() {
        return Ok(0);
    }
    conn.execute(
        "INSERT OR IGNORE INTO decision_outcomes (kind, item_id, what, detail, at) VALUES (?1,?2,?3,?4,?5)",
        params![kind, item, what, mask(detail), at],
    )
}

/// Replace a person's name on the decisions they made (governance::erase).
pub fn erase_person(conn: &Connection, email: &str, token: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE decision_records SET actor = ?2 WHERE lower(actor) IN (lower(?1), lower('member:' || ?1))",
        params![email, token],
    )
}

// ── Reading ──────────────────────────────────────────────────────────────────

fn bad(status: StatusCode, code: &str, why: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "code": code, "error": why.into()}))).into_response()
}

/// A request that names a worker is that worker's, whatever credential came with
/// it: one that also carried the owner's bearer read the whole record
/// (decision-record.spec.ts, 2026-12-24). A member's requests name them as
/// `member:<email>`, which is a person.
fn names_a_worker(h: &HeaderMap) -> bool {
    super::org::local_member_actor(h).is_none()
        && ["x-amux-session", "x-amux-worker"].iter().any(|k| h.get(*k).and_then(|v| v.to_str().ok()).is_some_and(|v| !v.trim().is_empty()))
}

fn refuse_reader(h: &HeaderMap) -> Option<Response> {
    (names_a_worker(h) || !super::governance::can_read(h)).then(|| bad(StatusCode::FORBIDDEN, "decisions_read_refused",
        "the owner, an auditor or an admin reads the decision record; it holds the text of what was decided"))
}

#[derive(Deserialize, Default)]
struct ListQuery {
    workflow: Option<String>,
    worker: Option<String>,
    limit: Option<i64>,
}

fn row_json(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let parse = |s: String| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null);
    Ok(json!({
        "id": r.get::<_, String>("id")?, "kind": r.get::<_, String>("kind")?, "item_id": r.get::<_, String>("item_id")?,
        "workflow": r.get::<_, String>("workflow")?, "worker": r.get::<_, String>("worker")?,
        "action": r.get::<_, String>("action")?, "actor": r.get::<_, String>("actor")?, "authority": r.get::<_, String>("authority")?,
        "reason": r.get::<_, String>("reason")?, "proposal": r.get::<_, String>("proposal")?, "final": r.get::<_, String>("final")?,
        "content_captured": r.get::<_, bool>("content_captured")?, "context": parse(r.get("context")?), "review": parse(r.get("review")?),
        "prior_reviews_1h": r.get::<_, Option<i64>>("prior_reviews_1h")?, "standing_id": r.get::<_, Option<i64>>("standing_id")?,
        "provider": r.get::<_, String>("provider")?, "model": r.get::<_, String>("model")?,
        "conversation": r.get::<_, String>("conversation")?, "task_attempt": r.get::<_, String>("task_attempt")?,
        "span_id": r.get::<_, Option<String>>("span_id")?, "consent": r.get::<_, String>("consent")?,
        "content_sha": r.get::<_, String>("content_sha")?,
        "proposed_at": r.get::<_, Option<f64>>("proposed_at")?, "decided_at": r.get::<_, f64>("decided_at")?,
    }))
}

fn rows(conn: &Connection, workflow: Option<&str>, worker: Option<&str>, limit: i64) -> rusqlite::Result<Vec<Value>> {
    let mut st = conn.prepare(
        "SELECT * FROM decision_records WHERE (?1 IS NULL OR workflow = ?1 OR kind = ?1) AND (?2 IS NULL OR worker = ?2)
          ORDER BY decided_at DESC LIMIT ?3",
    )?;
    let it = st.query_map(params![workflow, worker, limit], row_json)?;
    it.collect()
}

fn with_read(state: &AppState, f: impl FnOnce(&Connection) -> rusqlite::Result<Value>) -> Response {
    match state.store.read() {
        Ok(c) => match f(&c) {
            Ok(v) => Json(v).into_response(),
            Err(e) => bad(StatusCode::INTERNAL_SERVER_ERROR, "read_failed", e.to_string()),
        },
        Err(e) => bad(StatusCode::SERVICE_UNAVAILABLE, "store_busy", e.to_string()),
    }
}

async fn list(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<ListQuery>) -> Response {
    if let Some(r) = refuse_reader(&headers) {
        return r;
    }
    with_read(&state, |c| {
        let out = rows(c, q.workflow.as_deref(), q.worker.as_deref(), q.limit.unwrap_or(50).clamp(1, 500))?;
        let n: i64 = c.query_row("SELECT COUNT(*) FROM decision_records", [], |r| r.get(0))?;
        Ok(json!({"decisions": out, "measured": true, "n_considered": n, "capture_on": enabled(),
            "captured_since_start": CAPTURED.load(Ordering::Relaxed), "failed_since_start": FAILED.load(Ordering::Relaxed)}))
    })
}

/// Per workflow: how much human judgment there is, how good it is, and how far
/// it is from a first training run. Counts, never contents.
fn readiness_in(conn: &Connection) -> rusqlite::Result<Value> {
    let mut st = conn.prepare(
        "SELECT workflow, COUNT(*),
                SUM(authority='person'), SUM(authority='person' AND action='approved'), SUM(authority='person' AND action='edited'),
                SUM(authority='person' AND action='rejected'), SUM(authority='person' AND reason<>''),
                SUM(authority='person' AND content_captured=1), SUM(authority='person' AND content_captured=1 AND consent<>'none'),
                COUNT(DISTINCT CASE WHEN authority='person' THEN actor END),
                SUM(authority='person' AND json_extract(review,'$.shown_ms') IS NOT NULL),
                SUM(authority='rule'),
                (SELECT COUNT(DISTINCT o.item_id) FROM decision_outcomes o WHERE o.kind = d.kind
                   AND EXISTS (SELECT 1 FROM decision_records x WHERE x.kind=o.kind AND x.item_id=o.item_id AND x.workflow=d.workflow))
           FROM decision_records d GROUP BY workflow ORDER BY 3 DESC",
    )?;
    let it = st.query_map([], |r| {
        let g = |i: usize| r.get::<_, Option<i64>>(i).map(Option::unwrap_or_default);
        let (human, approved, edited, rejected, usable, consented) = (g(2)?, g(3)?, g(4)?, g(5)?, g(7)?, g(8)?);
        let stage = if consented >= TRAIN_MIN { "enough to train on" } else if consented >= PILOT_MIN { "enough to test" }
            else if usable >= PILOT_MIN { "enough judged, waiting for consent" } else { "collecting" };
        let mut weak: Vec<&str> = Vec::new();
        if human >= 20 && (edited + rejected) * 20 < human {
            weak.push("over 95% approved unchanged: little to learn from, and possibly unread");
        }
        if human > 0 && g(6)? * 2 < edited + rejected {
            weak.push("most edits and rejections carry no reason");
        }
        Ok(json!({
            "workflow": r.get::<_, String>(0)?, "decisions": g(1)?, "by_a_person": human, "approved": approved, "edited": edited,
            "rejected": rejected, "with_a_reason": g(6)?, "with_content": usable, "consented": consented, "reviewers": g(9)?,
            "with_review_time": g(10)?, "by_a_rule": g(11)?, "with_an_outcome": g(12)?, "stage": stage,
            "needed_for_a_first_test": (PILOT_MIN - consented).max(0), "weak_points": weak,
        }))
    })?;
    let out: Vec<Value> = it.collect::<rusqlite::Result<_>>()?;
    let n = out.len();
    Ok(json!({"workflows": out, "measured": true, "n_considered": n,
        "where": "collected and kept on this machine; nothing leaves it unless you train a model with amux Concierge",
        "note": "Counts say when a test is worth running. Whether a model is better is shown only by a held-out benchmark for that workflow."}))
}

async fn readiness(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(r) = refuse_reader(&headers) {
        return r;
    }
    with_read(&state, readiness_in)
}

/// Decisions a person keeps making the same way. The most recent streak is
/// what counts: one edit or rejection ends it. A person makes the rule.
fn rules_in(conn: &Connection) -> rusqlite::Result<Value> {
    let mut st = conn.prepare(
        "SELECT workflow, worker, COALESCE(json_extract(context,'$.to'),''), action, id, decided_at
           FROM decision_records WHERE authority='person' ORDER BY decided_at DESC",
    )?;
    type Group = (String, i64, bool, Vec<String>, f64);
    let mut groups: BTreeMap<(String, String, String), Group> = BTreeMap::new();
    let mut n = 0usize;
    let it = st.query_map([], |r| {
        let to = match r.get_ref(2)? {
            rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
            _ => String::new(),
        };
        Ok(((r.get::<_, String>(0)?, r.get::<_, String>(1)?, to), r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, f64>(5)?))
    })?;
    for row in it {
        let (key, action, id, at) = row?;
        n += 1;
        let g = groups.entry(key).or_insert_with(|| (action.clone(), 0, false, vec![], at));
        if g.2 {
            continue;
        }
        if g.0 == action {
            g.1 += 1;
            if g.3.len() < 20 {
                g.3.push(id);
            }
        } else {
            g.2 = true;
        }
    }
    let mut out: Vec<Value> = groups
        .into_iter()
        .filter(|(_, g)| g.1 >= RULE_MIN && matches!(g.0.as_str(), "approved" | "rejected"))
        .map(|((workflow, worker, to), (action, count, _, ids, last))| {
            let who = if to.is_empty() { String::new() } else { format!(" to {to}") };
            let effect = if action == "approved" { "allow" } else { "refuse" };
            json!({"suggest": effect, "workflow": workflow, "worker": worker, "to": to, "streak": count, "last_at": last, "evidence": ids,
                "text": format!("{} {worker}'s {workflow}{who} the same way {count} times in a row. Make it a rule?",
                    if action == "approved" { "You approved" } else { "You rejected" })})
        })
        .collect();
    out.sort_by_key(|v| -v["streak"].as_i64().unwrap_or(0));
    Ok(json!({"suggestions": out, "measured": true, "n_considered": n, "streak_needed": RULE_MIN,
        "how": "Nothing here is in force. The owner makes one with \"Approve and remember\" or POST /api/approvals/standing."}))
}

async fn rules(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(r) = refuse_reader(&headers) {
        return r;
    }
    with_read(&state, rules_in)
}

// ── Leaving ──────────────────────────────────────────────────────────────────

#[derive(Deserialize, serde::Serialize, Default, Clone)]
struct ExportBody {
    workflow: String,
    /// `labels` (the decision and why, no text to imitate), `edits` (chosen and
    /// rejected text) or `judged` (one text with a good or bad mark).
    format: String,
    /// The models it is for: `own` or `shared`. A row needs consent at least as wide.
    #[serde(default)]
    r#use: String,
    /// Rows decided before consent was given: the owner includes them knowingly.
    #[serde(default)]
    include_earlier: bool,
    /// The owner has the model provider's permission to train on its text.
    #[serde(default)]
    provider_terms_cleared: bool,
}

fn covers(consent: &str, want: &str) -> bool {
    consent == "shared" || consent == "own" && want == "own"
}

/// One training example, or why the row is withheld.
fn example(v: &Value, b: &ExportBody, consent_now: &str) -> Result<Value, &'static str> {
    let s = |k: &str| v[k].as_str().unwrap_or("");
    if s("authority") != "person" {
        return Err("not decided by a proven person");
    }
    if !covers(consent_now, &b.r#use) {
        return Err("no consent in force");
    }
    if !covers(s("consent"), &b.r#use) && !b.include_earlier {
        return Err("decided before consent was given");
    }
    let base = json!({"id": v["id"], "workflow": v["workflow"], "decided_at": v["decided_at"], "context": v["context"],
        "source": {"provider": v["provider"], "model": v["model"], "conversation": v["conversation"], "task_attempt": v["task_attempt"]},
        "review": {"seconds": v["review"]["shown_ms"].as_f64().map(|m| m / 1000.0), "prior_1h": v["prior_reviews_1h"]},
        "split_key": v["content_sha"], "consent": v["consent"]});
    let with = |extra: Value| {
        let mut o = base.clone();
        if let (Some(o), Some(e)) = (o.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        o
    };
    if b.format == "labels" {
        return Ok(with(json!({"label": v["action"], "reason": v["reason"], "proposal_chars": s("proposal").chars().count()})));
    }
    if v["content_captured"] != json!(true) {
        return Err("its text was not captured");
    }
    // The text is a model's, or a person's edit of it: its provider's terms apply.
    if matches!(s("provider"), "anthropic" | "openai" | "google" | "") && !b.provider_terms_cleared {
        return Err("text by a model whose terms restrict training");
    }
    match (b.format.as_str(), s("action")) {
        ("edits", "edited") => Ok(with(json!({"chosen": v["final"], "rejected": v["proposal"], "reason": v["reason"]}))),
        ("edits", _) => Err("not an edit"),
        ("judged", "approved") => Ok(with(json!({"completion": v["final"], "label": true, "reason": v["reason"]}))),
        ("judged", "rejected" | "edited") => Ok(with(json!({"completion": v["proposal"], "label": false, "reason": v["reason"]}))),
        _ => Err("not a judgment"),
    }
}

async fn export(State(state): State<AppState>, headers: HeaderMap, Json(mut b): Json<ExportBody>) -> Response {
    if names_a_worker(&headers) || !matches!(super::human_proof::proven(&headers), Some(super::human_proof::Proven::Owner)) {
        return bad(StatusCode::FORBIDDEN, "owner_only", "only the owner exports training data");
    }
    if !matches!(b.format.as_str(), "labels" | "edits" | "judged") {
        return bad(StatusCode::BAD_REQUEST, "bad_format", "format is labels, edits or judged");
    }
    if b.r#use.is_empty() {
        b.r#use = "own".into();
    }
    if !matches!(b.r#use.as_str(), "own" | "shared") {
        return bad(StatusCode::BAD_REQUEST, "bad_use", "use is own (models for this organization) or shared");
    }
    let home = crate::config::amux_home();
    let all = match state.store.read().map_err(|e| e.to_string()).and_then(|c| rows(&c, Some(&b.workflow), None, 1_000_000).map_err(|e| e.to_string())) {
        Ok(r) => r,
        Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, "read_failed", e),
    };
    let (mut lines, mut ids) = (String::new(), Vec::new());
    let mut withheld: BTreeMap<&'static str, i64> = BTreeMap::new();
    let mut now_for: HashMap<String, String> = HashMap::new();
    for v in &all {
        let w = v["worker"].as_str().unwrap_or("").to_string();
        let now = now_for.entry(w.clone()).or_insert_with(|| consent(&home, &w).0).clone();
        match example(v, &b, &now) {
            Ok(x) => {
                lines.push_str(&x.to_string());
                lines.push('\n');
                ids.push(v["id"].as_str().unwrap_or("").to_string());
            }
            Err(why) => *withheld.entry(why).or_default() += 1,
        }
    }
    let considered = all.len();
    if ids.is_empty() {
        return (StatusCode::CONFLICT, Json(json!({"ok": false, "code": "nothing_to_export", "withheld": withheld, "measured": true,
            "n_considered": considered, "error": "no decision passed the checks; withheld says why",
            "how": format!("training is done with you through amux Concierge; to agree to it, the owner sets {CONSENT_KEY}=own or shared in the Scope tab")}))).into_response();
    }
    let id = format!("exp_{}", ulid::Ulid::new().to_string().to_lowercase());
    let dir = home.join("training").join("exports");
    let file = dir.join(format!("{id}.jsonl"));
    if let Err(e) = write_private(&dir, &file, &lines) {
        return bad(StatusCode::INTERNAL_SERVER_ERROR, "write_failed", e.to_string());
    }
    let (digest, n) = (sha(&lines), ids.len());
    let (id2, d2, f2, req) = (id.clone(), digest.clone(), file.display().to_string(), serde_json::to_string(&b).unwrap_or_default());
    let res = state
        .store
        .write_async(move |conn| {
            conn.execute("INSERT INTO decision_exports (id, at, by, request, file, sha256, rows) VALUES (?1,?2,'owner',?3,?4,?5,?6)",
                params![id2, crate::config::now_f64(), req, f2, d2, ids.len() as i64])?;
            for d in &ids {
                conn.execute("INSERT OR IGNORE INTO decision_export_items (export_id, decision_id) VALUES (?1,?2)", params![id2, d])?;
            }
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    if let Err(e) = res {
        // An export nobody can trace must not exist.
        let gone = match std::fs::remove_file(&file) {
            Ok(()) => "its file was removed".to_string(),
            Err(x) => {
                tracing::error!(file = %file.display(), error = %x, measured = true, n_considered = 1, verdict = "decision_export_left_behind",
                    "an export that was not recorded could not be deleted");
                format!("its file could NOT be removed ({x}); delete {}", file.display())
            }
        };
        return bad(StatusCode::INTERNAL_SERVER_ERROR, "not_recorded", format!("the export was not recorded, so {gone}: {e}"));
    }
    tracing::warn!(export = %id, workflow = %b.workflow, format = %b.format, rows = n, withheld = ?withheld, measured = true,
        n_considered = considered, verdict = "decisions_exported", "the owner exported decisions for training");
    Json(json!({"ok": true, "id": id, "file": file, "sha256": digest, "rows": n, "withheld": withheld, "measured": true, "n_considered": considered}))
        .into_response()
}

fn write_private(dir: &std::path::Path, file: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(file)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

/// Delete a decision's text everywhere amux holds it: the row and the export
/// files that carry it. A model already trained on it is named, not fixed.
async fn remove(State(state): State<AppState>, headers: HeaderMap, AxPath(id): AxPath<String>) -> Response {
    if names_a_worker(&headers) || !matches!(super::human_proof::proven(&headers), Some(super::human_proof::Proven::Owner)) {
        return bad(StatusCode::FORBIDDEN, "owner_only", "only the owner deletes a decision record");
    }
    let found = std::sync::Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let f2 = found.clone();
    let id2 = id.clone();
    let res = state
        .store
        .write_async(move |conn| {
            let copies: Vec<(String, String)> = {
                let mut st = conn.prepare("SELECT e.id, e.file FROM decision_export_items i JOIN decision_exports e ON e.id = i.export_id WHERE i.decision_id = ?1")?;
                let it = st.query_map([&id2], |r| Ok((r.get(0)?, r.get(1)?)))?;
                it.collect::<rusqlite::Result<_>>()?
            };
            let n = conn.execute("DELETE FROM decision_records WHERE id = ?1", [&id2])?;
            if let Ok(mut f) = f2.lock() {
                *f = copies;
            }
            Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
        })
        .await;
    match res {
        Ok(o) if !o.applied => return bad(StatusCode::NOT_FOUND, "not_found", format!("no decision {id}")),
        Ok(_) => {}
        Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, "write_failed", e.to_string()),
    }
    let copies = found.lock().map(|f| f.clone()).unwrap_or_default();
    let mut left = Vec::new();
    for (_, path) in &copies {
        if let Err(e) = drop_line(std::path::Path::new(path), &id) {
            left.push(json!({"file": path, "error": e.to_string()}));
        }
    }
    tracing::info!(decision = %id, exports = copies.len(), left = left.len(), measured = true, n_considered = copies.len(),
        verdict = "decision_deleted", "a decision record and its exported copies were deleted");
    Json(json!({"ok": left.is_empty(), "id": id, "exports": copies.iter().map(|c| &c.0).collect::<Vec<_>>(), "not_removed_from": left,
        "note": "a model already trained from one of these exports still carries it and has to be retrained without it"})).into_response()
}

fn drop_line(file: &std::path::Path, id: &str) -> std::io::Result<()> {
    let text = match std::fs::read_to_string(file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let kept: String = text
        .lines()
        .filter(|l| serde_json::from_str::<Value>(l).map_or(true, |v| v["id"].as_str() != Some(id)))
        .map(|l| format!("{l}\n"))
        .collect();
    let tmp = file.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    write_private(file.parent().unwrap_or(std::path::Path::new(".")), &tmp, &kept)?;
    std::fs::rename(tmp, file)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/decisions", get(list))
        .route("/api/decisions/readiness", get(readiness))
        .route("/api/decisions/rules", get(rules))
        .route("/api/decisions/export", post(export))
        .route("/api/decisions/{id}", axum::routing::delete(remove))
}

#[cfg(test)]
#[path = "decision_record_tests.rs"]
mod tests;
