//! Who reviewed which exact version of a change, and what they decided
//! (docs/design/reviews.md; owner, 2026-12-25: "definitively see the status of
//! different reviews").
//!
//! - A version is a commit's `git patch-id --stable`, computed here from the
//!   repository, so an approval holds through a rebase and through nothing else.
//! - [`caller`] is the only way to become a requester or a decider. The stored
//!   name is the proven one; no field in a body names who decided.
//! - Only the named reviewer answers, and never on their own change.
//! - A request reaches a worker through the ordinary send path, as the
//!   requester, so message rules are not restated here.
//! - Automatic reviews are read from receipts by `reviews_import.rs`. No call
//!   can record one.
//!
//! NOTHING READS THIS TO LET SOMETHING HAPPEN. The owner's approval of an
//! owner-gated land is `land_approvals.rs`, unchanged, and is only linked here.

use super::reviews_git as rgit;
use super::session_verbs as sv;
use super::AppState;
use crate::db::{SharedStore, WriteOutcome};
use axum::extract::{ConnectInfo, Path as UrlPath, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use rusqlite::types::Value as Sql;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// A new version joins a change only this long after its last one.
const JOIN_WITHIN_S: f64 = 14.0 * 86400.0;
const MAX_TEXT: usize = 4000;
const MAX_BODY: usize = 256 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/reviews", axum::routing::get(list_route).post(request_route))
        .route("/api/reviews/{id}", axum::routing::get(show_route))
        .route("/api/reviews/{id}/decide", axum::routing::post(decide_route))
        .route("/api/reviews/{id}/withdraw", axum::routing::post(withdraw_route))
}

// ── Who ─────────────────────────────────────────────────────────────────────

/// Someone who takes part in a review. `kind` is `worker`, `person` or
/// `automatic`; a person is `owner` or an email.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Party {
    pub kind: String,
    pub name: String,
}

impl Party {
    pub fn new(kind: &str, name: &str) -> Self {
        Party { kind: kind.into(), name: name.into() }
    }
    pub fn worker(name: &str) -> Self {
        Self::new("worker", &worker_name(name))
    }
    fn json(&self) -> Value {
        if self.name.is_empty() { Value::Null } else { json!({"kind": self.kind, "name": self.name}) }
    }
}

/// The worker a name stands for: a sidecar's or a Chat tab's worker, under the
/// name it has today. Without this a worker could approve itself from its own
/// Chat tab, or after a rename.
fn worker_name(name: &str) -> String {
    let base = super::sidecars::parent(name).unwrap_or_else(|| name.to_string());
    sv::canonical_lane(super::chat_worker::lane_owner(&base))
}

/// A requester or decider the server has proven, and how.
#[derive(Debug, Clone)]
pub(crate) struct Caller {
    pub who: Party,
    pub proof: &'static str,
}

/// A refusal, ready to answer with.
#[derive(Debug, Clone)]
pub(crate) struct No(pub(crate) StatusCode, pub(crate) &'static str, pub(crate) String);

fn no<T>(code: StatusCode, verdict: &'static str, why: impl Into<String>) -> Result<T, No> {
    Err(No(code, verdict, why.into()))
}

impl IntoResponse for No {
    fn into_response(self) -> Response {
        tracing::warn!(code = self.1, status = self.0.as_u16(), why = %self.2, measured = true, n_considered = 1,
            verdict = "review_refused", "a review call was refused");
        (self.0, Json(json!({"ok": false, "code": self.1, "error": self.2}))).into_response()
    }
}

/// Prove who is calling. Stricter than the ledger's `principal`, because an
/// approval is only worth its proof:
/// - a worker's name always needs that worker's token, and the owner's
///   credential beside it does not turn the worker into the owner;
/// - the owner's credential alone, from this machine, is traced to the process
///   that sent it, since every worker here can read that credential.
pub(crate) async fn caller(headers: &HeaderMap, peer: Option<SocketAddr>) -> Result<Caller, No> {
    use super::human_proof::Proven;
    let proven = super::human_proof::proven(headers);
    if let Some(Proven::Member(m)) = &proven {
        let email = m.strip_prefix("member:").unwrap_or(m).trim().to_lowercase();
        return Ok(Caller { who: Party::new("person", &email), proof: "member_session" });
    }
    let mut names: Vec<&str> = ["x-amux-worker", "x-amux-session"].iter()
        .filter_map(|h| headers.get(*h).and_then(|v| v.to_str().ok()).map(str::trim)).filter(|v| !v.is_empty()).collect();
    names.dedup();
    if names.len() > 1 {
        return no(StatusCode::FORBIDDEN, "two_names", "the request names two workers");
    }
    if let Some(name) = names.first() {
        use super::worker_identity::{check_with, Check, Mode, TOKEN_HEADER};
        let home = crate::config::amux_home();
        let token = headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok());
        let base = worker_name(name);
        let ok = [*name, base.as_str()].iter().any(|n| check_with(&home, n, token, Mode::Enforce) == Check::Valid);
        if !ok || !sv::session_is_registered(&base) {
            return no(StatusCode::FORBIDDEN, "worker_unproven",
                format!("the request names {name} without that worker's token. Run `amux review` inside the worker; one started before it had a token gets one at its next start"));
        }
        return Ok(Caller { who: Party::new("worker", &base), proof: "worker_token" });
    }
    if !matches!(proven, Some(Proven::Owner)) {
        return no(StatusCode::FORBIDDEN, "unproven",
            "a review is asked for and answered by a worker with its token, a signed-in member, or the owner; this request proved none of them");
    }
    if let Some(port) = peer.filter(|p| p.ip().to_canonical().is_loopback()).map(|p| p.port()) {
        match super::request_log::worker_behind(port).await {
            Ok(None) => {}
            Ok(Some(w)) => {
                return no(StatusCode::FORBIDDEN, "worker_as_person",
                    format!("this came from {w}'s own process with its name left off; a worker cannot act for a person"));
            }
            Err(why) => {
                return no(StatusCode::SERVICE_UNAVAILABLE, "caller_untraced",
                    format!("the server could not tell which process sent this ({why}), so nothing was recorded; try again"));
            }
        }
    }
    Ok(Caller { who: Party::new("person", "owner"), proof: "owner_credential" })
}

/// Who a request names as its reviewer: a worker, `owner`, or a member's email.
fn reviewer_of(conn: &Connection, raw: &str) -> Result<Party, No> {
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("owner") {
        return Ok(Party::new("person", "owner"));
    }
    let email = raw.strip_prefix("member:").or_else(|| raw.strip_prefix("person:")).unwrap_or(raw).to_lowercase();
    if email.contains('@') && !raw.ends_with("@chat") {
        let known = conn.query_row("SELECT 1 FROM org_members WHERE lower(email)=?1", [&email], |_| Ok(())).optional().ok().flatten().is_some();
        return if known { Ok(Party::new("person", &email)) } else { no(StatusCode::NOT_FOUND, "no_such_reviewer", format!("{email} is not a member here")) };
    }
    let name = worker_name(raw);
    if !sv::session_is_registered(&name) {
        return no(StatusCode::NOT_FOUND, "no_such_reviewer", format!("there is no worker named {raw:?}; a person is `owner` or a member's email"));
    }
    Ok(Party::new("worker", &name))
}

/// Nobody reviews their own change: not its author, not whoever asked.
fn own_change(conn: &Connection, reviewer: &Party, authors: &[Party], requester: &Party) -> Result<(), No> {
    // The owner is `owner` here and an email in git.
    let owner = |n: &str| n == "owner" || is_owner_email(conn, n);
    let same = |p: &Party| {
        p.kind == reviewer.kind
            && if p.kind == "worker" { worker_name(&p.name) == reviewer.name } else { p.name.eq_ignore_ascii_case(&reviewer.name) || (owner(&p.name) && owner(&reviewer.name)) }
    };
    if authors.iter().any(same) {
        return no(StatusCode::UNPROCESSABLE_ENTITY, "own_change", format!("{} wrote this change, so someone else reviews it", reviewer.name));
    }
    if same(requester) {
        return no(StatusCode::UNPROCESSABLE_ENTITY, "own_request", format!("{} asked for this review, so someone else gives it", reviewer.name));
    }
    Ok(())
}

fn is_owner_email(conn: &Connection, email: &str) -> bool {
    std::env::var("AMUX_OWNER_EMAIL").is_ok_and(|o| !email.is_empty() && o.trim().eq_ignore_ascii_case(email))
        || conn.query_row("SELECT 1 FROM org_members WHERE role='owner' AND lower(email)=lower(?1)", [email], |_| Ok(())).optional().ok().flatten().is_some()
}

// ── Versions ────────────────────────────────────────────────────────────────

/// One version of a change, before it is stored.
#[derive(Debug, Clone)]
pub(crate) struct Version {
    pub repo: String,
    pub patch_id: String,
    /// Whitespace included; empty when only claimed.
    pub exact_id: String,
    pub commit: String,
    pub subject: String,
    pub authors: Vec<Party>,
    /// `git` or `claimed`.
    pub proof: &'static str,
    pub at: f64,
}

impl Version {
    pub fn of(repo: &str, c: &rgit::Commit) -> Self {
        let mut authors: Vec<Party> = Vec::new();
        for p in c.workers.iter().map(|w| Party::worker(w)) {
            if !authors.contains(&p) {
                authors.push(p);
            }
        }
        // A worker commits under whatever email its machine is set to, so the
        // email says who wrote it only where no worker did.
        if authors.is_empty() && !c.email.is_empty() {
            authors.push(Party::new("person", &c.email));
        }
        Version { repo: repo.into(), patch_id: c.patch_id.clone(), exact_id: c.exact_id.clone(), commit: c.sha.clone(), subject: c.subject.clone(), authors, proof: "git", at: c.at }
    }
    fn author(&self) -> Party {
        self.authors.first().cloned().unwrap_or_else(|| Party::new("", ""))
    }
}

fn now() -> f64 {
    crate::config::now_f64()
}

/// The change a new version would join, and the commit it was last seen at.
pub(crate) fn earlier(conn: &Connection, v: &Version, now: f64) -> rusqlite::Result<Option<(i64, String)>> {
    let author = v.author().name;
    if author.is_empty() || v.subject.is_empty() {
        return Ok(None);
    }
    conn.query_row(
        "SELECT c.id, v.commit_sha FROM review_changes c JOIN review_versions v ON v.repo=c.repo AND v.patch_id=c.latest_patch_id
          WHERE c.repo=?1 AND c.author=?2 AND c.subject_key=?3 AND v.version_at > ?4 ORDER BY c.id DESC LIMIT 1",
        params![v.repo, author, v.subject.to_lowercase(), now - JOIN_WITHIN_S],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()
}

/// Store a version, join it to its change, and put reviews of any other
/// version out of date. Returns the change. The version a patch-id already
/// belongs to always wins over `join`. `moves` is false for someone who may
/// not say what the latest version of this change is: a version already known
/// is then left as it was.
pub(crate) fn put_version(conn: &Connection, v: &Version, join: Option<i64>, moves: bool, now: f64) -> rusqlite::Result<i64> {
    // A commit dated in the future would stay "latest" over every later one.
    let at = if v.at > 0.0 { v.at.min(now) } else { now };
    let known: Option<(i64, String)> = conn
        .query_row("SELECT change_id, proof FROM review_versions WHERE repo=?1 AND patch_id=?2", params![v.repo, v.patch_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let authors = serde_json::to_string(&v.authors).unwrap_or_else(|_| "[]".into());
    let change = match known {
        Some((change, _)) if !moves => return Ok(change),
        Some((change, proof)) => {
            // What git said is never replaced by what a caller claimed.
            if v.proof == "git" {
                let (subject, authors) = (&v.subject, &authors);
                conn.execute(
                    "UPDATE review_versions SET commit_sha=CASE WHEN ?3>=version_at OR proof='claimed' THEN ?4 ELSE commit_sha END, version_at=MAX(version_at, ?3), proof='git',
                            exact_id=CASE WHEN ?3>=version_at OR proof='claimed' THEN ?7 ELSE exact_id END,
                            subject=CASE WHEN proof='claimed' THEN ?5 ELSE subject END, authors=CASE WHEN proof='claimed' THEN ?6 ELSE authors END
                      WHERE repo=?1 AND patch_id=?2",
                    params![v.repo, v.patch_id, at, v.commit, subject, authors, v.exact_id],
                )?;
            } else if proof == "claimed" {
                conn.execute("UPDATE review_versions SET version_at=MAX(version_at, ?3) WHERE repo=?1 AND patch_id=?2", params![v.repo, v.patch_id, at])?;
            }
            change
        }
        None => {
            let change = match join {
                Some(c) => c,
                None => {
                    conn.execute("INSERT INTO review_changes (repo, subject, subject_key, author, created_at) VALUES (?1,?2,?3,?4,?5)",
                        params![v.repo, v.subject, v.subject.to_lowercase(), v.author().name, now])?;
                    conn.last_insert_rowid()
                }
            };
            conn.execute("INSERT INTO review_versions (repo, patch_id, change_id, commit_sha, subject, authors, proof, version_at, exact_id) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![v.repo, v.patch_id, change, v.commit, v.subject, authors, v.proof, at, v.exact_id])?;
            change
        }
    };
    set_latest(conn, change, now)?;
    Ok(change)
}

/// Point a change at its newest version, and mark every review that crosses
/// the line in either direction.
fn set_latest(conn: &Connection, change: i64, now: f64) -> rusqlite::Result<()> {
    let latest: String = conn.query_row(
        "SELECT patch_id FROM review_versions WHERE change_id=?1 ORDER BY version_at DESC, rowid DESC LIMIT 1", [change], |r| r.get(0))?;
    conn.execute(
        "UPDATE review_changes SET latest_patch_id=?2, subject=COALESCE((SELECT NULLIF(subject,'') FROM review_versions WHERE change_id=?1 AND patch_id=?2), subject)
          WHERE id=?1 AND latest_patch_id<>?2",
        params![change, latest])?;
    for (from, to, step) in [(1, 0, "out_of_date"), (0, 1, "current_again")] {
        // The same patch-id with other whitespace is another version.
        let same = "patch_id=?2 AND exact_id=(SELECT v.exact_id FROM review_versions v WHERE v.repo=reviews.repo AND v.patch_id=?2)";
        let cond = if to == 0 { format!("NOT ({same})") } else { same.to_string() };
        conn.execute(
            &format!("INSERT INTO review_events (review_id, step, actor_kind, actor, proof, patch_id, note, at)
                      SELECT id, ?4, 'automatic', 'versions', 'git', patch_id, 'the latest version is now ' || ?2, ?5
                        FROM reviews WHERE change_id=?1 AND current=?3 AND verdict<>'withdrawn' AND {cond}"),
            params![change, latest, from, step, now])?;
        conn.execute(&format!("UPDATE reviews SET current={to} WHERE change_id=?1 AND current={from} AND {cond}"), params![change, latest])?;
    }
    Ok(())
}

// ── Writing ─────────────────────────────────────────────────────────────────

/// Run `f` on the writer, in its transaction, and hand back what it made. A
/// refusal is decided before anything is written.
pub(crate) async fn write<T, F>(store: &SharedStore, f: F) -> Result<T, No>
where
    T: Send + 'static,
    F: FnOnce(&Connection) -> rusqlite::Result<Result<T, No>> + Send + 'static,
{
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let put = slot.clone();
    let wrote = store.write_async(move |conn| {
        let v = f(conn)?;
        let applied = v.is_ok();
        if let Ok(mut s) = put.lock() {
            *s = Some(v);
        }
        Ok(WriteOutcome { applied, events: vec![] })
    }).await;
    if let Err(e) = wrote {
        return no(StatusCode::INTERNAL_SERVER_ERROR, "not_recorded", format!("the review was not recorded: {e}"));
    }
    let got = slot.lock().ok().and_then(|mut s| s.take());
    got.unwrap_or_else(|| no(StatusCode::INTERNAL_SERVER_ERROR, "not_recorded", "the review was not recorded"))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn event(conn: &Connection, review: i64, step: &str, by: &Party, proof: &str, patch_id: &str, note: &str, at: f64) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO review_events (review_id, step, actor_kind, actor, proof, patch_id, note, at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![review, step, by.kind, by.name, proof, patch_id, note, at]).map(|_| ())
}

/// A request, ready to store.
pub(crate) struct Ask {
    pub by: Caller,
    pub version: Version,
    pub reviewer: Party,
    pub why: String,
    pub source: (String, String),
    pub join: Option<i64>,
    /// The asker wrote it or is a person, so this may become the latest version.
    pub moves: bool,
}

/// Store a request, or find the one already there: one review per version and
/// reviewer. Returns its id and whether it is new.
pub(crate) fn put_request(conn: &Connection, a: &Ask, now: f64) -> rusqlite::Result<Result<(i64, bool), No>> {
    if let Err(e) = own_change(conn, &a.reviewer, &a.version.authors, &a.by.who) {
        return Ok(Err(e));
    }
    let v = &a.version;
    // A caller's claim about a version git has already described: the authors
    // git found still may not review it.
    if let Err(e) = own_change(conn, &a.reviewer, &authors_of(conn, &v.repo, &v.patch_id)?, &a.by.who) {
        return Ok(Err(e));
    }
    let change = put_version(conn, v, a.join, a.moves, now)?;
    // What is recorded and shown to the reviewer is what git said, where it has.
    let (exact, commit): (String, String) = conn.query_row(
        "SELECT CASE WHEN ?3='git' THEN ?4 ELSE exact_id END, CASE WHEN ?3='git' THEN ?5 ELSE commit_sha END FROM review_versions WHERE repo=?1 AND patch_id=?2",
        params![v.repo, v.patch_id, v.proof, v.exact_id, v.commit], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let found: Option<i64> = conn.query_row(
        "SELECT id FROM reviews WHERE repo=?1 AND patch_id=?2 AND exact_id=?5 AND reviewer_kind=?3 AND reviewer=?4 AND verdict<>'withdrawn'",
        params![v.repo, v.patch_id, a.reviewer.kind, a.reviewer.name, exact], |r| r.get(0)).optional()?;
    if let Some(id) = found {
        return Ok(Ok((id, false)));
    }
    let author = v.author();
    let delivery = if a.reviewer.kind == "worker" { "pending" } else { "listed" };
    conn.execute(
        "INSERT INTO reviews (change_id, repo, patch_id, author_kind, author, requester_kind, requester, reviewer_kind, reviewer, verdict, current, why, source_kind, source_id, delivery, requested_at, exact_id, commit_sha)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'requested',
                 (SELECT c.latest_patch_id=?3 AND v.exact_id=?15 FROM review_changes c JOIN review_versions v ON v.repo=?2 AND v.patch_id=?3 WHERE c.id=?1),?10,?11,?12,?13,?14,?15,?16)",
        params![change, v.repo, v.patch_id, author.kind, author.name, a.by.who.kind, a.by.who.name, a.reviewer.kind, a.reviewer.name, a.why, a.source.0, a.source.1, delivery, now, exact, commit])?;
    let id = conn.last_insert_rowid();
    event(conn, id, "requested", &a.by.who, a.by.proof, &v.patch_id, &a.why, now)?;
    Ok(Ok((id, true)))
}

fn authors_of(conn: &Connection, repo: &str, patch_id: &str) -> rusqlite::Result<Vec<Party>> {
    let raw: Option<String> = conn.query_row("SELECT authors FROM review_versions WHERE repo=?1 AND patch_id=?2", params![repo, patch_id], |r| r.get(0)).optional()?;
    Ok(raw.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default())
}

/// The reviewer's answer. Returns the event it made, or None when it said
/// again what it had already said.
pub(crate) fn put_decision(conn: &Connection, id: i64, by: &Caller, verdict: &str, reason: &str, findings: Option<i64>, now: f64) -> rusqlite::Result<Result<Option<i64>, No>> {
    let Some(r) = load(conn, id)? else {
        return Ok(no(StatusCode::NOT_FOUND, "no_such_review", format!("there is no review REV-{id}")));
    };
    let reviewer = Party::new(&r.reviewer.kind, &if r.reviewer.kind == "worker" { worker_name(&r.reviewer.name) } else { r.reviewer.name.clone() });
    if reviewer.kind == "person" && by.who.kind == "worker" {
        return Ok(no(StatusCode::FORBIDDEN, "worker_as_person", format!("REV-{id} asks {}, and a worker cannot answer for a person", reviewer.name)));
    }
    if reviewer != by.who {
        return Ok(no(StatusCode::FORBIDDEN, "not_the_reviewer", format!("REV-{id} asks {}, and you are {}", reviewer.name, by.who.name)));
    }
    if let Err(e) = own_change(conn, &by.who, &authors_of(conn, &r.repo, &r.patch_id)?, &r.requester) {
        return Ok(Err(e));
    }
    if r.verdict == "withdrawn" {
        return Ok(no(StatusCode::CONFLICT, "withdrawn", format!("REV-{id} was withdrawn")));
    }
    if !r.current {
        return Ok(no(StatusCode::CONFLICT, "out_of_date",
            format!("REV-{id} is about version {}, and the change now has version {}. Its author can ask again for the new one", short(&r.patch_id), short(&r.latest))));
    }
    if r.verdict == verdict && r.reason == reason && r.findings == findings {
        return Ok(Ok(None));
    }
    conn.execute(
        "UPDATE reviews SET verdict=?2, reason=?3, findings=?4, proof=?5, decided_at=?6, first_response_at=COALESCE(first_response_at, ?6) WHERE id=?1",
        params![id, verdict, reason, findings, by.proof, now])?;
    event(conn, id, verdict, &by.who, by.proof, &r.patch_id, reason, now)?;
    Ok(Ok(Some(conn.last_insert_rowid())))
}

fn put_withdrawal(conn: &Connection, id: i64, by: &Caller, reason: &str, now: f64) -> rusqlite::Result<Result<(), No>> {
    let Some(r) = load(conn, id)? else {
        return Ok(no(StatusCode::NOT_FOUND, "no_such_review", format!("there is no review REV-{id}")));
    };
    let owner = by.who == Party::new("person", "owner");
    if by.who != r.requester && !owner {
        return Ok(no(StatusCode::FORBIDDEN, "not_the_requester", format!("{} asked for REV-{id}; they or the owner can withdraw it", if r.requester.name.is_empty() { "nobody" } else { &r.requester.name })));
    }
    if r.verdict != "requested" {
        return Ok(no(StatusCode::CONFLICT, "already_answered", format!("REV-{id} already reads {}", r.verdict)));
    }
    conn.execute("UPDATE reviews SET verdict='withdrawn', reason=?2, proof=?3, decided_at=?4 WHERE id=?1", params![id, reason, by.proof, now])?;
    event(conn, id, "withdrawn", &by.who, by.proof, &r.patch_id, reason, now)?;
    Ok(Ok(()))
}

// ── Reading ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub(crate) struct Review {
    pub id: i64,
    pub change: i64,
    pub repo: String,
    pub patch_id: String,
    pub exact_id: String,
    pub latest: String,
    pub commit: String,
    pub subject: String,
    pub version_proof: String,
    pub author: Party,
    pub requester: Party,
    pub reviewer: Party,
    pub verdict: String,
    pub current: bool,
    pub why: String,
    pub reason: String,
    pub findings: Option<i64>,
    pub proof: String,
    pub source: (String, String),
    pub delivery: String,
    pub delivery_note: String,
    pub requested_at: f64,
    pub first_response_at: Option<f64>,
    pub decided_at: Option<f64>,
}

const SELECT: &str = "SELECT r.id, r.change_id, r.repo, r.patch_id, c.latest_patch_id, r.commit_sha, v.subject, v.proof,
    r.author_kind, r.author, r.requester_kind, r.requester, r.reviewer_kind, r.reviewer, r.verdict, r.current, r.why, r.reason,
    r.findings, r.proof, r.source_kind, r.source_id, r.delivery, r.delivery_note, r.requested_at, r.first_response_at, r.decided_at, r.exact_id
    FROM reviews r JOIN review_changes c ON c.id=r.change_id JOIN review_versions v ON v.repo=r.repo AND v.patch_id=r.patch_id";

impl Review {
    fn read(r: &Row) -> rusqlite::Result<Self> {
        let party = |k: usize| -> rusqlite::Result<Party> { Ok(Party { kind: r.get(k)?, name: r.get(k + 1)? }) };
        Ok(Review {
            id: r.get(0)?, change: r.get(1)?, repo: r.get(2)?, patch_id: r.get(3)?, latest: r.get(4)?, commit: r.get(5)?, subject: r.get(6)?, version_proof: r.get(7)?,
            author: party(8)?, requester: party(10)?, reviewer: party(12)?, verdict: r.get(14)?, current: r.get::<_, i64>(15)? != 0, why: r.get(16)?, reason: r.get(17)?,
            findings: r.get(18)?, proof: r.get(19)?, source: (r.get(20)?, r.get(21)?), delivery: r.get(22)?, delivery_note: r.get(23)?,
            requested_at: r.get(24)?, first_response_at: r.get(25)?, decided_at: r.get(26)?, exact_id: r.get(27)?,
        })
    }
    pub fn state(&self) -> &str {
        if self.verdict != "withdrawn" && !self.current { "out_of_date" } else { &self.verdict }
    }
    pub fn json(&self) -> Value {
        let or_null = |s: &str| if s.is_empty() { Value::Null } else { json!(s) };
        json!({
            "id": format!("REV-{}", self.id), "change": format!("CHG-{}", self.change), "repo": self.repo, "subject": self.subject,
            "patch_id": self.patch_id, "exact_id": if self.exact_id.is_empty() { Value::Null } else { json!(self.exact_id) }, "commit": self.commit, "version_proof": self.version_proof, "current": self.current,
            "author": self.author.json(), "requester": self.requester.json(), "reviewer": self.reviewer.json(),
            "verdict": self.verdict, "state": self.state(),
            "counts": self.verdict == "approved" && self.current && self.version_proof == "git",
            "why": or_null(&self.why), "reason": or_null(&self.reason), "findings": self.findings, "proof": or_null(&self.proof),
            "source": if self.source.0.is_empty() { Value::Null } else { json!({"kind": self.source.0, "id": self.source.1}) },
            "delivery": or_null(&self.delivery), "delivery_note": or_null(&self.delivery_note),
            "requested_at": self.requested_at, "first_response_at": self.first_response_at, "decided_at": self.decided_at,
        })
    }
}

pub(crate) fn load(conn: &Connection, id: i64) -> rusqlite::Result<Option<Review>> {
    conn.query_row(&format!("{SELECT} WHERE r.id=?1"), [id], Review::read).optional()
}

/// Whose reviews a reader may see.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Sees {
    Everything,
    /// Reviews one of these takes part in: a scoped member's workers and
    /// themselves, or an isolated worker alone.
    Only(Vec<String>),
    /// Everything but the reviews of isolated workers, unless `me` is in them.
    Except { hidden: Vec<String>, me: String },
}

impl Sees {
    /// The same rule for a reader the caller has already worked out.
    pub(crate) fn of(scope: Option<&super::org::MemberScope>, worker: Option<&str>) -> Self {
        match (scope, worker) {
            (Some(s), _) => Sees::Only(super::org::scoped_worker_names(s)),
            (None, None) => Sees::Everything,
            (None, Some(me)) if sv::session_is_isolated(me) => Sees::Only(vec![me.to_string()]),
            (None, Some(me)) => Sees::Except { hidden: isolated_workers(), me: me.to_string() },
        }
    }
}

fn viewer(headers: &HeaderMap) -> Sees {
    if super::org::is_verified_local_member(headers) {
        let Some(scope) = super::org::local_member_scope(headers).filter(|s| !s.is_global()) else { return Sees::Everything };
        let mut names = super::org::scoped_worker_names(&scope);
        names.extend(super::org::local_member_actor(headers).map(|m| m.trim_start_matches("member:").to_lowercase()));
        return Sees::Only(names);
    }
    let me = sv::hdr_worker(headers);
    if me.is_empty() {
        return Sees::Everything;
    }
    let me = worker_name(&me);
    if sv::session_is_isolated(&me) { Sees::Only(vec![me]) } else { Sees::Except { hidden: isolated_workers(), me } }
}

/// Every isolated worker, read at most every 15 seconds.
fn isolated_workers() -> Vec<String> {
    type Held = Option<(std::time::Instant, Vec<String>)>;
    static HELD: std::sync::Mutex<Held> = std::sync::Mutex::new(None);
    if let Some((at, v)) = HELD.lock().ok().and_then(|h| h.clone()) {
        if at.elapsed().as_secs() < 15 {
            return v;
        }
    }
    let v: Vec<String> = std::fs::read_dir(sv::sessions_dir()).into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".env")).map(str::to_string))
        .filter(|n| sv::session_is_isolated(n)).collect();
    if let Ok(mut h) = HELD.lock() {
        *h = Some((std::time::Instant::now(), v.clone()));
    }
    v
}

/// The list's conditions, as SQL with numbered values.
#[derive(Default)]
struct Where {
    sql: Vec<String>,
    values: Vec<Sql>,
}

impl Where {
    fn value(&mut self, v: impl Into<Sql>) -> String {
        self.values.push(v.into());
        format!("?{}", self.values.len())
    }
    fn is(&mut self, column: &str, v: String) {
        let p = self.value(v);
        self.sql.push(format!("{column}={p}"));
    }
    fn names(&mut self, names: &[String]) -> String {
        let p = self.value(json!(names).to_string());
        format!("(SELECT value FROM json_each({p}))")
    }
    fn takes_part(&mut self, names: &[String]) -> String {
        let l = self.names(names);
        format!("(r.author IN {l} OR r.requester IN {l} OR r.reviewer IN {l})")
    }
    fn sees(&mut self, s: &Sees) {
        match s {
            Sees::Everything => {}
            Sees::Only(names) => {
                let c = self.takes_part(names);
                self.sql.push(c);
            }
            Sees::Except { hidden, .. } if hidden.is_empty() => {}
            Sees::Except { hidden, me } => {
                let (h, mine) = (self.takes_part(hidden), self.takes_part(std::slice::from_ref(me)));
                self.sql.push(format!("(NOT {h} OR {mine})"));
            }
        }
    }
    fn text(&self) -> String {
        if self.sql.is_empty() { String::new() } else { format!(" WHERE {}", self.sql.join(" AND ")) }
    }
}

const STATES: [&str; 6] = ["requested", "approved", "changes_requested", "declined", "withdrawn", "out_of_date"];

/// One page: the rows, the next cursor, and how many reviews this reader
/// could see before any filter.
type Page = (Vec<Review>, Option<String>, i64);

/// One page of reviews, newest first.
pub(crate) fn page(conn: &Connection, sees: &Sees, q: &HashMap<String, String>) -> anyhow::Result<Result<Page, No>> {
    let get = |k: &str| q.get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let mut w = Where::default();
    w.sees(sees);
    let total: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM reviews r{}", w.text()), rusqlite::params_from_iter(w.values.iter()), |r| r.get(0))?;
    if let Some(ids) = get("patch_ids").or_else(|| get("patch_id")) {
        let ids: Vec<String> = ids.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        if ids.len() > 500 {
            return Ok(no(StatusCode::BAD_REQUEST, "bad_filter", "at most 500 patch_ids in one call"));
        }
        let l = w.names(&ids);
        w.sql.push(format!("r.patch_id IN {l}"));
    }
    if let Some(c) = get("commit").map(|c| c.to_lowercase()) {
        if c.len() < 7 || !c.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(no(StatusCode::BAD_REQUEST, "bad_filter", "commit is 7 or more hex characters"));
        }
        let (a, b) = (w.value(c.clone()), w.value(format!("{c}g")));
        w.sql.push(format!("(r.repo, r.patch_id) IN (SELECT repo, patch_id FROM review_versions WHERE commit_sha>={a} AND commit_sha<{b})"));
    }
    if let Some(c) = get("change") {
        let Ok(n) = c.trim_start_matches("CHG-").parse::<i64>() else { return Ok(no(StatusCode::BAD_REQUEST, "bad_filter", "change is CHG-<n>")) };
        let p = w.value(n);
        w.sql.push(format!("r.change_id={p}"));
    }
    for (k, column) in [("repo", "r.repo"), ("reviewer", "r.reviewer"), ("requester", "r.requester"), ("author", "r.author"), ("kind", "r.reviewer_kind")] {
        if let Some(v) = get(k) {
            w.is(column, v.strip_prefix("member:").map(str::to_string).unwrap_or(v));
        }
    }
    if let Some(v) = get("worker") {
        let c = w.takes_part(&[v]);
        w.sql.push(c);
    }
    if let Some(g) = get("group") {
        let c = w.takes_part(&super::org::scoped_worker_names(&super::org::MemberScope::Group(g.to_lowercase())));
        w.sql.push(c);
    }
    match get("state").as_deref() {
        None => {}
        Some("out_of_date") => w.sql.push("r.current=0 AND r.verdict IN ('requested','approved','changes_requested','declined')".into()),
        Some("withdrawn") => w.sql.push("r.verdict='withdrawn'".into()),
        Some(s) if STATES.contains(&s) => {
            w.is("r.verdict", s.to_string());
            w.sql.push("r.current=1".into());
        }
        Some(s) => return Ok(no(StatusCode::BAD_REQUEST, "bad_filter", format!("state is one of {}; got {s:?}", STATES.join(", ")))),
    }
    if let Some(c) = get("cursor") {
        let Some((t, id)) = c.split_once(':').and_then(|(t, id)| Some((f64::from_bits(u64::from_str_radix(t, 16).ok()?), id.parse::<i64>().ok()?))) else {
            return Ok(no(StatusCode::BAD_REQUEST, "bad_filter", "cursor is the `next` of an earlier answer"));
        };
        let (a, b) = (w.value(t), w.value(id));
        w.sql.push(format!("(r.requested_at, r.id) < ({a}, {b})"));
    }
    let limit = get("limit").and_then(|n| n.parse::<i64>().ok()).unwrap_or(50).clamp(1, 500);
    // The rows are chosen from `reviews` alone, then joined, so a page costs its own size.
    let sql = format!("{SELECT} WHERE r.id IN (SELECT r.id FROM reviews r{} ORDER BY r.requested_at DESC, r.id DESC LIMIT {}) ORDER BY r.requested_at DESC, r.id DESC", w.text(), limit + 1);
    let mut st = conn.prepare(&sql)?;
    let mut rows = st.query_map(rusqlite::params_from_iter(w.values.iter()), Review::read)?.collect::<rusqlite::Result<Vec<_>>>()?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next = rows.last().filter(|_| more).map(|r| format!("{:x}:{}", r.requested_at.to_bits(), r.id));
    Ok(Ok((rows, next, total)))
}

// ── For the Pipelines page, which reads this record and never writes it ─────

/// The change a patch-id or a commit belongs to, and which version of it that is.
#[derive(Debug, Clone)]
pub(crate) struct InChange {
    pub repo: String,
    pub change: i64,
    pub patch_id: String,
}

#[derive(Debug, Default)]
pub(crate) struct Found {
    /// By each patch-id or commit that was asked about.
    pub changes: HashMap<String, Vec<InChange>>,
    /// Every review of those changes, oldest first.
    pub reviews: Vec<Review>,
}

/// The land gate's review is left out: the page reads it from the receipt, with what it cost.
const NOT_THE_GATES: &str = "NOT (r.reviewer_kind='automatic' AND r.reviewer='land-review') AND r.verdict<>'withdrawn'";

fn select(conn: &Connection, w: &Where) -> anyhow::Result<Vec<Review>> {
    let mut st = conn.prepare(&format!("{SELECT}{} ORDER BY r.requested_at, r.id", w.text()))?;
    let rows = st.query_map(rusqlite::params_from_iter(w.values.iter()), Review::read)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn of_changes(conn: &Connection, sees: &Sees, keys: &[String]) -> anyhow::Result<Found> {
    let mut out = Found::default();
    let mut st = conn.prepare("SELECT a.value, v.repo, v.change_id, v.patch_id FROM json_each(?1) a JOIN review_versions v ON v.patch_id=a.value
        UNION SELECT a.value, v.repo, v.change_id, v.patch_id FROM json_each(?1) a JOIN review_versions v ON v.commit_sha=a.value")?;
    let rows = st.query_map([json!(keys).to_string()], |r| Ok((r.get::<_, String>(0)?, InChange { repo: r.get(1)?, change: r.get(2)?, patch_id: r.get(3)? })))?;
    for row in rows {
        let (key, at) = row?;
        out.changes.entry(key).or_default().push(at);
    }
    let ids: std::collections::BTreeSet<i64> = out.changes.values().flatten().map(|c| c.change).collect();
    let mut w = Where::default();
    w.sees(sees);
    let p = w.value(json!(ids).to_string());
    w.sql.push(format!("r.change_id IN (SELECT value FROM json_each({p}))"));
    w.sql.push(NOT_THE_GATES.into());
    out.reviews = select(conn, &w)?;
    Ok(out)
}

/// Whether anybody was ever asked for a review.
pub(crate) fn any_asked(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM reviews WHERE reviewer_kind<>'automatic')", [], |r| r.get(0))
}

/// Every review by a worker or a person that was not withdrawn.
pub(crate) fn by_somebody(conn: &Connection, sees: &Sees) -> anyhow::Result<Vec<Review>> {
    let mut w = Where::default();
    w.sees(sees);
    w.sql.push("r.reviewer_kind<>'automatic' AND r.verdict<>'withdrawn'".into());
    select(conn, &w)
}

/// What a view every reader shares may hold: nothing an isolated worker takes part in.
pub(crate) fn shared() -> Sees {
    Sees::Except { hidden: isolated_workers(), me: String::new() }
}

fn sources(conn: &Connection) -> Value {
    let mut out = json!({"github": {"measured": false, "why_unmeasured": "GitHub pull request reviews are not read yet"}});
    for s in ["land_gate", "vision_review"] {
        let row = conn.query_row("SELECT read_at, n, note FROM review_imports WHERE source=?1 OR source LIKE ?1 || ':%' ORDER BY read_at DESC LIMIT 1", [s],
            |r| Ok((r.get::<_, f64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))).optional().ok().flatten();
        out[s] = match row {
            Some((at, n, note)) => json!({"measured": true, "read_at": at, "n_considered": n, "note": if note.is_empty() { Value::Null } else { json!(note) }}),
            None => json!({"measured": false, "why_unmeasured": "not read since this server first ran"}),
        };
    }
    out
}

// ── Routes ──────────────────────────────────────────────────────────────────

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

fn review_id(raw: &str) -> Result<i64, No> {
    let n = raw.trim();
    n.strip_prefix("REV-").or_else(|| n.strip_prefix("rev-")).unwrap_or(n).parse()
        .or_else(|_| no(StatusCode::BAD_REQUEST, "bad_id", "a review is REV-<n>"))
}

/// The caller and the JSON body of a write.
async fn open(req: Request) -> Result<(Caller, HeaderMap, Value), No> {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_BODY).await.or_else(|_| no(StatusCode::PAYLOAD_TOO_LARGE, "too_long", "the body is over 256 KB"))?;
    let v: Value = if bytes.is_empty() { json!({}) } else { serde_json::from_slice(&bytes).or_else(|e| no(StatusCode::BAD_REQUEST, "bad_json", e.to_string()))? };
    let who = caller(&parts.headers, peer).await?;
    Ok((who, parts.headers, v))
}

fn text(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").trim().chars().take(MAX_TEXT).collect()
}

async fn list_route(State(state): State<AppState>, Query(q): Query<HashMap<String, String>>, headers: HeaderMap) -> Response {
    let got = state.store.read_async(move |conn| Ok(page(conn, &viewer(&headers), &q)?.map(|p| (p, sources(conn))))).await;
    match got {
        Ok(Ok(((rows, next, total), sources))) => Json(json!({
            "reviews": rows.iter().map(Review::json).collect::<Vec<_>>(), "next": next, "measured": true, "n_considered": total, "sources": sources,
        })).into_response(),
        Ok(Err(e)) => e.into_response(),
        Err(e) => unread(&e),
    }
}

fn unread(e: &anyhow::Error) -> Response {
    tracing::warn!(error = %e, measured = false, verdict = "reviews_unread", "the review record could not be read");
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "code": "unread", "error": e.to_string(), "measured": false, "why_unmeasured": e.to_string()}))).into_response()
}

async fn show_route(State(state): State<AppState>, UrlPath(id): UrlPath<String>, headers: HeaderMap) -> Response {
    let id = match review_id(&id) {
        Ok(n) => n,
        Err(e) => return e.into_response(),
    };
    let got = state.store.read_async(move |conn| {
        let Some(r) = load(conn, id)? else { return Ok(None) };
        let mut w = Where::default();
        let p = w.value(id);
        w.sql.push(format!("r.id={p}"));
        w.sees(&viewer(&headers));
        let seen: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM reviews r{}", w.text()), rusqlite::params_from_iter(w.values.iter()), |x| x.get(0))?;
        if seen == 0 {
            return Ok(None);
        }
        let mut out = r.json();
        let mut st = conn.prepare("SELECT step, actor_kind, actor, proof, patch_id, note, at FROM review_events WHERE review_id=?1 ORDER BY id")?;
        out["history"] = st.query_map([id], |e| Ok(json!({"step": e.get::<_, String>(0)?, "by": {"kind": e.get::<_, String>(1)?, "name": e.get::<_, String>(2)?},
            "proof": e.get::<_, String>(3)?, "patch_id": e.get::<_, String>(4)?, "note": e.get::<_, String>(5)?, "at": e.get::<_, f64>(6)?})))?
            .collect::<rusqlite::Result<Vec<_>>>()?.into();
        let mut st = conn.prepare("SELECT patch_id, commit_sha, proof, version_at FROM review_versions WHERE change_id=?1 ORDER BY version_at DESC, rowid DESC LIMIT 100")?;
        out["versions"] = st.query_map([r.change], |e| {
            let p: String = e.get(0)?;
            Ok(json!({"latest": p == r.latest, "patch_id": p, "commit": e.get::<_, String>(1)?, "version_proof": e.get::<_, String>(2)?, "at": e.get::<_, f64>(3)?}))
        })?.collect::<rusqlite::Result<Vec<_>>>()?.into();
        // Linked, never copied: land-approvals.json stays the one record of these.
        out["owner_land_approvals"] = super::land_approvals::load(&crate::config::amux_home()).values()
            .filter(|a| a["head"].as_str().is_some_and(|h| h == r.commit))
            .map(|a| json!({"patch_id": a["patch_id"], "files": a["files"], "requested_at": a["requested_at"], "approved_at": a["approved_at"], "by": a["approved_by"], "card": a["card"]}))
            .collect::<Vec<_>>().into();
        Ok(Some(out))
    }).await;
    match got {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => No(StatusCode::NOT_FOUND, "no_such_review", format!("there is no review REV-{id} that you can see")).into_response(),
        Err(e) => unread(&e),
    }
}

/// What a request is about, from git here or from the caller's word.
fn version_from(b: &Value) -> Result<(Version, Option<PathBuf>), No> {
    let (commit, dir) = (text(b, "commit"), text(b, "dir"));
    let bad = |why: String| No(StatusCode::BAD_REQUEST, "no_such_commit", why);
    if !dir.is_empty() {
        let dir = PathBuf::from(dir);
        if !dir.is_absolute() || !dir.is_dir() {
            return Err(bad(format!("{} is not a folder here", dir.display())));
        }
        let sha = rgit::resolve(&dir, &commit).map_err(bad)?;
        let repo = rgit::repo_name(&dir).map_err(bad)?;
        let c = rgit::commits(&dir, &[sha]).map_err(bad)?.pop().ok_or_else(|| bad(format!("{commit} could not be read")))?;
        return Ok((Version::of(&repo, &c), Some(dir)));
    }
    let (repo, patch_id) = (text(b, "repo"), text(b, "patch_id").to_lowercase());
    let hex = |s: &str| s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit());
    if repo.is_empty() || !hex(&patch_id) || !hex(&commit) {
        return Err(bad("send `dir` and `commit`; for a repository this machine does not hold, send `repo`, the full `commit` and its 40-character `patch_id`".into()));
    }
    let author = text(b, "author");
    let authors = if author.is_empty() { vec![] } else if author.contains('@') { vec![Party::new("person", &author.to_lowercase())] } else { vec![Party::worker(&author)] };
    Ok((Version { repo, patch_id, exact_id: String::new(), commit: commit.to_lowercase(), subject: text(b, "subject").chars().take(300).collect(), authors, proof: "claimed", at: 0.0 }, None))
}

async fn request_route(State(state): State<AppState>, req: Request) -> Response {
    match request(&state, req).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn request(state: &AppState, req: Request) -> Result<Response, No> {
    let (by, headers, b) = open(req).await?;
    let why = text(&b, "why");
    if why.is_empty() {
        return no(StatusCode::BAD_REQUEST, "no_why", "say what you want looked at (`why`)");
    }
    let scope = super::org::local_member_scope(&headers).filter(|s| !s.is_global());
    if scope.is_some() && !text(&b, "dir").is_empty() {
        return no(StatusCode::FORBIDDEN, "outside_scope", "a member with part of the workspace cannot point the server at a folder; ask the change's worker to request the review");
    }
    let body = b.clone();
    let (mut version, dir) = tokio::task::spawn_blocking(move || version_from(&body)).await
        .unwrap_or_else(|e| no(StatusCode::INTERNAL_SERVER_ERROR, "git_failed", e.to_string()))?;
    if version.authors.is_empty() && by.who.kind == "worker" {
        version.authors.push(by.who.clone());
    }
    let raw = text(&b, "reviewer");
    let replaces = text(&b, "replaces");
    let (v, me) = (version.clone(), by.who.clone());
    let found = state.store.read_async(move |conn| {
        let reviewer = match reviewer_of(conn, &raw) {
            Ok(r) => r,
            Err(e) => return Ok(Err(e)),
        };
        // Only the author or a person moves a change to a new version, so a
        // third worker cannot put someone's approval out of date.
        let mine = me.kind == "person" || v.authors.contains(&me);
        let join = if !mine { None } else if replaces.is_empty() { earlier(conn, &v, now())? } else {
            let Ok(id) = review_id(&replaces) else { return Ok(no(StatusCode::BAD_REQUEST, "bad_id", "replaces is REV-<n>")) };
            match load(conn, id)? {
                Some(r) if r.repo == v.repo && (me.kind == "person" || r.author == me) => Some((r.change, String::new())),
                _ => return Ok(no(StatusCode::BAD_REQUEST, "bad_replaces", format!("REV-{id} is not a review of a change of yours in {}", v.repo))),
            }
        };
        Ok(Ok((reviewer, join, mine)))
    }).await;
    let (reviewer, join, moves) = found.or_else(|e| no(StatusCode::INTERNAL_SERVER_ERROR, "unread", e.to_string()))??;
    if let Some(s) = &scope {
        if reviewer.kind == "worker" && !s.allows_worker(&reviewer.name) {
            return no(StatusCode::FORBIDDEN, "outside_scope", format!("{} is not one of your workers", reviewer.name));
        }
    }
    if by.who.kind == "worker" && reviewer.kind == "worker" && by.who != reviewer {
        // The send path's own rules, asked first so a refused request leaves no record.
        let (from, to) = (by.who.name.as_str(), reviewer.name.as_str());
        let alone = sv::session_is_isolated(from) && !sv::bilateral_peers(from, to) && !sv::speaks_for_owner(from);
        let why_not = if alone { Some(format!("{from} is isolated, so it asks a person (`owner`) for a review and no other worker")) } else { sv::cross_group_policy_ok(from, to).err() };
        if let Some(why_not) = why_not {
            return no(StatusCode::FORBIDDEN, "cannot_message_reviewer", why_not);
        }
    }
    let join = match (join, dir) {
        (Some((id, old)), Some(dir)) if !old.is_empty() => {
            let new = version.commit.clone();
            let two = old != new && tokio::task::spawn_blocking(move || rgit::is_ancestor(&dir, &old, &new)).await.unwrap_or(false);
            (!two).then_some(id)
        }
        (j, _) => j.map(|(id, _)| id),
    };
    let source = text(&b, "source");
    let ask = Ask { by: by.clone(), version, reviewer, why, join, moves,
        source: if source.is_empty() { Default::default() } else { ("message".to_string(), source.chars().take(120).collect()) } };
    let (id, new) = write(&state.store, move |conn| put_request(conn, &ask, now())).await?;
    if new {
        super::attribution::note(&state.store, "review", &format!("REV-{id}"), "requested", &by.who.name, None).await;
    }
    let sent = deliver_request(state, id, &headers).await;
    let r = read_one(state, id).await?;
    tracing::info!(review = id, repo = %r.repo, patch_id = %short(&r.patch_id), requester = %by.who.name, reviewer = %r.reviewer.name, new, delivery = %r.delivery,
        measured = true, n_considered = 1, verdict = "review_requested", "a review was asked for");
    Ok((if new { StatusCode::CREATED } else { StatusCode::OK }, Json(json!({"ok": true, "already_requested": !new, "delivered_now": sent, "review": r.json()}))).into_response())
}

async fn read_one(state: &AppState, id: i64) -> Result<Review, No> {
    state.store.read_async(move |conn| Ok(load(conn, id)?)).await.ok().flatten()
        .ok_or_else(|| No(StatusCode::INTERNAL_SERVER_ERROR, "unread", format!("REV-{id} was recorded and could not be read back")))
}

/// Type `text` to `worker` as the caller, by the ordinary send path. The
/// message id makes a second try the same message.
async fn tell(state: &AppState, worker: &str, headers: &HeaderMap, text: &str, msg_id: &str) -> (&'static str, String) {
    let resp = Box::pin(sv::send_post(state, worker, headers, &json!({"text": text, "msg_id": msg_id}))).await;
    let status = resp.status();
    let v: Value = axum::body::to_bytes(resp.into_body(), MAX_BODY).await.ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    if !status.is_success() || v["ok"] == json!(false) {
        let why = v["error"].as_str().unwrap_or("the send path gave no reason").chars().take(300).collect::<String>();
        return ("failed", format!("{}: {why}", status.as_u16()));
    }
    let queued = v["submission"] == json!("deferred") || v["submission"] == json!("queued") || v["held_for_resume"] == json!(true);
    (if queued { "queued" } else { "sent" }, v["id"].as_str().map(str::to_string).unwrap_or_default())
}

/// Send a request to its worker unless it went already.
async fn deliver_request(state: &AppState, id: i64, headers: &HeaderMap) -> bool {
    let Ok(r) = read_one(state, id).await else { return false };
    if r.reviewer.kind != "worker" || !matches!(r.delivery.as_str(), "pending" | "failed") || r.state() != "requested" {
        return false;
    }
    let msg = format!(
        "REV-{id}: {} asks you to review {} {} in {}, by {}.\n\nSubject: {}\nWhy: {}\n\nAnswer with `amux review approve REV-{id} \"<what you checked>\"` or `amux review changes REV-{id} \"<what must change>\"` (or `decline`). Your answer covers this exact version, {}.",
        r.requester.name, if r.version_proof == "git" { "commit" } else { "a commit whose contents this server has not checked," }, short(&r.commit), r.repo,
        if r.author.name.is_empty() { "an unrecorded author" } else { &r.author.name }, r.subject, r.why, short(&r.patch_id));
    let (delivery, note) = tell(state, &r.reviewer.name, headers, &msg, &format!("review-REV-{id}")).await;
    let (by, patch) = (r.requester.clone(), r.patch_id.clone());
    if delivery == "failed" {
        tracing::warn!(review = id, reviewer = %r.reviewer.name, why = %note, measured = true, n_considered = 1, verdict = "review_not_delivered",
            "a review request is recorded and its message was not delivered; asking again retries it");
    }
    let kept = write(&state.store, move |conn| {
        conn.execute("UPDATE reviews SET delivery=?2, delivery_note=?3 WHERE id=?1", params![id, delivery, note])?;
        event(conn, id, if delivery == "failed" { "delivery_failed" } else { "delivered" }, &by, "", &patch, &note, now())?;
        Ok(Ok(()))
    }).await;
    kept.is_ok() && delivery != "failed"
}

async fn decide_route(State(state): State<AppState>, UrlPath(id): UrlPath<String>, req: Request) -> Response {
    match decide(&state, &id, req).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn decide(state: &AppState, id: &str, req: Request) -> Result<Response, No> {
    let (by, headers, b) = open(req).await?;
    let id = review_id(id)?;
    let (verdict, reason) = (text(&b, "verdict"), text(&b, "reason"));
    if !["approved", "changes_requested", "declined"].contains(&verdict.as_str()) {
        return no(StatusCode::BAD_REQUEST, "bad_verdict", "verdict is approved, changes_requested or declined");
    }
    if reason.is_empty() {
        return no(StatusCode::BAD_REQUEST, "no_reason", "say what you checked or what must change (`reason`)");
    }
    let findings = b.get("findings").and_then(Value::as_i64).filter(|n| *n >= 0);
    let (c, v, why) = (by.clone(), verdict.clone(), reason.clone());
    let made = write(&state.store, move |conn| put_decision(conn, id, &c, &v, &why, findings, now())).await?;
    let r = read_one(state, id).await?;
    if let Some(ev) = made {
        super::attribution::note(&state.store, "review", &format!("REV-{id}"), &verdict, &by.who.name, Some(reason.clone())).await;
        tracing::info!(review = id, repo = %r.repo, patch_id = %short(&r.patch_id), by = %by.who.name, kind = %by.who.kind, proof = by.proof, decision = %verdict,
            measured = true, n_considered = 1, verdict = "review_decided", "a review was answered");
        if r.requester.kind == "worker" {
            let said = match verdict.as_str() { "approved" => "approved", "declined" => "declined to review", _ => "asks for changes to" };
            let msg = format!("REV-{id}: {} {said} {} in {} ({}).\n\n{reason}", by.who.name, short(&r.commit), r.repo, r.subject);
            let (how, note) = tell(state, &r.requester.name, &headers, &msg, &format!("review-REV-{id}-{ev}")).await;
            tracing::info!(review = id, to = %r.requester.name, delivery = how, note = %note, measured = true, n_considered = 1, verdict = "review_answer_told", "the worker that asked was told the answer");
        }
    }
    Ok(Json(json!({"ok": true, "changed": made.is_some(), "review": r.json()})).into_response())
}

async fn withdraw_route(State(state): State<AppState>, UrlPath(id): UrlPath<String>, req: Request) -> Response {
    let done = async {
        let (by, _, b) = open(req).await?;
        let id = review_id(&id)?;
        let (c, reason) = (by.clone(), text(&b, "reason"));
        write(&state.store, move |conn| put_withdrawal(conn, id, &c, &reason, now())).await?;
        super::attribution::note(&state.store, "review", &format!("REV-{id}"), "withdrawn", &by.who.name, None).await;
        read_one(&state, id).await
    };
    match done.await {
        Ok(r) => Json(json!({"ok": true, "review": r.json()})).into_response(),
        Err(e) => e.into_response(),
    }
}

/// The folders workers run in, for finding a repository by name or commit.
pub(crate) fn worker_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(home.join("sessions")).into_iter().flatten().flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "env"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|t| t.lines().find_map(|l| l.strip_prefix("CC_DIR=")).map(|d| PathBuf::from(d.trim().trim_matches(['"', '\'']))))
        .filter(|d| d.join(".git").exists()).collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

// The rules an approval stands on, against the shipped functions and schema.
// The HTTP half, with real worker tokens and repositories, is
// tests/reviews_api.rs.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::human_proof::OWNER_PROOF_HEADER;

    fn db() -> Connection {
        crate::db::migrate::test_memdb_pub()
    }

    fn ver(patch: &str, author: &str, at: f64) -> Version {
        Version { repo: "acme/shop".into(), patch_id: patch.into(), exact_id: format!("x{patch}"), commit: format!("c{patch}"), subject: "fix: the till".into(),
            authors: vec![Party::new("worker", author)], proof: "git", at }
    }

    fn by(kind: &str, name: &str) -> Caller {
        Caller { who: Party::new(kind, name), proof: "worker_token" }
    }

    fn ask(v: Version, from: &str, reviewer: Party, join: Option<i64>) -> Ask {
        let v_moves = v.authors.iter().any(|a| a.name == from);
        Ask { by: by("worker", from), version: v, reviewer, why: "look at the totals".into(), source: Default::default(), join, moves: v_moves }
    }

    const T: f64 = 1_800_000_000.0;

    fn requested(c: &Connection, v: Version, from: &str, reviewer: Party) -> i64 {
        put_request(c, &ask(v, from, reviewer, None), T).unwrap().unwrap().0
    }

    fn state(c: &Connection, id: i64) -> String {
        load(c, id).unwrap().unwrap().state().to_string()
    }

    fn code<X: std::fmt::Debug>(r: rusqlite::Result<Result<X, No>>) -> &'static str {
        r.unwrap().unwrap_err().1
    }

    #[test]
    fn only_the_named_reviewer_answers_and_never_on_their_own_change() {
        let c = db();
        let id = requested(&c, ver("a", "ann", T), "ann", Party::new("worker", "sec"));
        assert_eq!(code(put_decision(&c, id, &by("worker", "bob"), "approved", "ok", None, T)), "not_the_reviewer");
        assert_eq!(code(put_decision(&c, id, &by("person", "owner"), "approved", "ok", None, T)), "not_the_reviewer", "not even the owner answers as sec");
        assert_eq!(state(&c, id), "requested", "a refused answer changes nothing");
        assert_eq!(code(put_request(&c, &ask(ver("a", "ann", T), "ann", Party::new("worker", "ann"), None), T)), "own_change");
        assert_eq!(code(put_request(&c, &ask(ver("a", "ann", T), "bob", Party::new("worker", "ann"), None), T)), "own_change", "asking through someone else is no way round");
        assert_eq!(code(put_request(&c, &ask(ver("b", "ann", T), "bob", Party::new("worker", "bob"), None), T)), "own_request", "nor is naming someone else as the author");
        assert!(put_decision(&c, id, &by("worker", "sec"), "approved", "totals add up", None, T + 60.0).unwrap().unwrap().is_some());
        let r = load(&c, id).unwrap().unwrap();
        assert_eq!((r.state(), r.json()["counts"].clone(), r.first_response_at, r.decided_at), ("approved", json!(true), Some(T + 60.0), Some(T + 60.0)));
    }

    #[test]
    fn a_change_is_found_by_patch_or_commit_with_every_version_s_reviews() {
        let c = db();
        let first = requested(&c, ver("a", "ann", T), "ann", Party::new("worker", "sec"));
        put_decision(&c, first, &by("worker", "sec"), "approved", "ok", None, T + 1.0).unwrap().unwrap();
        let second = requested(&c, ver("b", "ann", T + 9.0), "ann", Party::new("person", "owner"));
        let other = ask(Version { subject: "feat: another".into(), ..ver("z", "bob", T) }, "bob", Party::new("worker", "sec"), None);
        put_request(&c, &other, T).unwrap().unwrap();
        for key in ["b", "cb"] {
            let f = of_changes(&c, &Sees::Everything, &[key.to_string(), "nobody".into()]).unwrap();
            assert_eq!(f.changes[key].iter().map(|x| x.patch_id.as_str()).collect::<Vec<_>>(), ["b"], "{key}");
            assert_eq!(f.reviews.iter().map(|r| (r.id, r.current)).collect::<Vec<_>>(), [(first, false), (second, true)], "{key}: the older version's review comes with it");
        }
        let hidden = Sees::Except { hidden: vec!["sec".into()], me: String::new() };
        assert_eq!(of_changes(&c, &hidden, &["b".into()]).unwrap().reviews.iter().map(|r| r.id).collect::<Vec<_>>(), [second]);
        assert_eq!((any_asked(&c).unwrap(), by_somebody(&c, &hidden).unwrap().len(), by_somebody(&c, &Sees::Everything).unwrap().len()), (true, 1, 3));
        assert!(!any_asked(&db()).unwrap());
    }

    #[test]
    fn a_worker_cannot_answer_for_a_person() {
        let c = db();
        let id = requested(&c, ver("a", "ann", T), "ann", Party::new("person", "owner"));
        assert_eq!(code(put_decision(&c, id, &by("worker", "bob"), "approved", "the owner said yes", None, T)), "worker_as_person");
        // A worker that happens to be called what the person is called.
        assert_eq!(code(put_decision(&c, id, &by("worker", "owner"), "approved", "ok", None, T)), "worker_as_person");
        assert_eq!(state(&c, id), "requested");
    }

    #[test]
    fn a_rebase_keeps_an_approval_and_a_new_version_ends_it() {
        let c = db();
        let sec = by("worker", "sec");
        let id = requested(&c, ver("a", "ann", T), "ann", sec.who.clone());
        put_decision(&c, id, &sec, "approved", "ok", None, T).unwrap().unwrap();
        let rebased = Version { commit: "rebased".into(), ..ver("a", "ann", T + 10.0) };
        put_version(&c, &rebased, None, true, T + 10.0).unwrap();
        assert_eq!(state(&c, id), "approved", "the same patch at another commit is the same version");

        let next = ver("b", "ann", T + 20.0);
        let join = earlier(&c, &next, T + 20.0).unwrap().map(|(i, _)| i);
        assert!(join.is_some());
        let (id2, new) = put_request(&c, &ask(next, "ann", sec.who.clone(), join), T + 20.0).unwrap().unwrap();
        assert!(new && id2 != id);
        let old = load(&c, id).unwrap().unwrap();
        assert_eq!((old.state(), old.verdict.as_str(), old.json()["counts"].clone()), ("out_of_date", "approved", json!(false)));
        assert_eq!(state(&c, id2), "requested", "the new version starts with no approval");
        assert_eq!(code(put_decision(&c, id, &sec, "approved", "still ok", None, T + 30.0)), "out_of_date");

        // Back to the approved lines: that approval is about them.
        put_version(&c, &ver("a", "ann", T + 40.0), None, true, T + 40.0).unwrap();
        assert_eq!((state(&c, id).as_str(), state(&c, id2).as_str()), ("approved", "out_of_date"));
        let steps: Vec<String> = c.prepare("SELECT step FROM review_events WHERE review_id=?1 ORDER BY id").unwrap().query_map([id], |r| r.get(0)).unwrap().flatten().collect();
        assert_eq!(steps, ["requested", "approved", "out_of_date", "current_again"]);
    }

    /// `git patch-id --stable` ignores whitespace, and whitespace is meaning in
    /// Python and YAML.
    #[test]
    fn a_change_of_whitespace_alone_ends_an_approval() {
        let c = db();
        let sec = by("worker", "sec");
        let id = requested(&c, ver("a", "ann", T), "ann", sec.who.clone());
        put_decision(&c, id, &sec, "approved", "ok", None, T).unwrap().unwrap();
        let indented = Version { exact_id: "other".into(), ..ver("a", "ann", T + 5.0) };
        let (id2, new) = put_request(&c, &ask(indented, "ann", sec.who, None), T + 5.0).unwrap().unwrap();
        assert!(new && id2 != id);
        assert_eq!((state(&c, id).as_str(), state(&c, id2).as_str()), ("out_of_date", "requested"));
    }

    /// A caller says commit C is patch P. The reviewer approves what they saw in
    /// C. If git later finds that P is something else, that approval is not of P.
    #[test]
    fn an_approval_of_a_claimed_version_never_becomes_one_of_the_real_version() {
        let c = db();
        let sec = by("worker", "sec");
        let claimed = Version { proof: "claimed", exact_id: String::new(), commit: "benign".into(), ..ver("p", "ann", T) };
        let id = requested(&c, claimed.clone(), "ann", sec.who.clone());
        put_decision(&c, id, &sec, "approved", "ok", None, T).unwrap().unwrap();
        assert_eq!(load(&c, id).unwrap().unwrap().json()["counts"], json!(false), "a claim is shown and does not count");
        put_version(&c, &ver("p", "ann", T), None, true, T + 1.0).unwrap();
        let r = load(&c, id).unwrap().unwrap();
        assert_eq!((r.state(), r.json()["counts"].clone()), ("out_of_date", json!(false)));
        // And a claim about a version git knows shows the reviewer git's commit.
        let id2 = requested(&c, claimed, "ann", sec.who);
        assert_eq!(load(&c, id2).unwrap().unwrap().commit, "cp");
    }

    /// `bob` shows an old version of ann's change again, or a variant of it.
    #[test]
    fn a_third_worker_cannot_move_someone_elses_change() {
        let c = db();
        let sec = by("worker", "sec");
        requested(&c, ver("a", "ann", T), "ann", sec.who.clone());
        let next = ver("b", "ann", T + 20.0);
        let join = earlier(&c, &next, T + 20.0).unwrap().map(|(i, _)| i);
        let id = put_request(&c, &ask(next, "ann", sec.who.clone(), join), T + 20.0).unwrap().unwrap().0;
        put_decision(&c, id, &sec, "approved", "ok", None, T + 21.0).unwrap().unwrap();
        for v in [ver("a", "ann", T + 90.0), Version { exact_id: "variant".into(), ..ver("b", "ann", T + 91.0) }] {
            let got = put_request(&c, &ask(v, "bob", Party::new("person", "owner"), None), T + 95.0).unwrap().unwrap().0;
            assert_eq!((state(&c, id).as_str(), state(&c, got).as_str()), ("approved", "out_of_date"));
        }
    }

    #[test]
    fn the_owner_does_not_review_the_owners_own_commit() {
        let c = db();
        c.execute("INSERT INTO org_members (id, email, name, role, joined_at) VALUES ('m1', 'own@acme.test', 'O', 'owner', 0)", []).unwrap();
        let commit = |workers: &[&str]| rgit::Commit { sha: "s".into(), patch_id: "p".into(), exact_id: "x".into(), subject: "s".into(), email: "own@acme.test".into(), workers: workers.iter().map(|w| w.to_string()).collect(), at: T };
        let owner = Party::new("person", "owner");
        let own = Version::of("acme/shop", &commit(&[]));
        assert_eq!(code(put_request(&c, &ask(own, "ann", owner.clone(), None), T)), "own_change");
        // A worker's commit under the same machine email is the worker's.
        let workers = Version::of("acme/shop", &commit(&["ann"]));
        assert_eq!(workers.authors, [Party::new("worker", "ann")]);
        assert!(put_request(&c, &ask(workers, "ann", owner, None), T).unwrap().is_ok());
    }

    #[test]
    fn asking_twice_is_one_review_and_a_withdrawn_one_can_be_asked_again() {
        let c = db();
        let sec = Party::new("worker", "sec");
        let id = requested(&c, ver("a", "ann", T), "ann", sec.clone());
        assert_eq!(put_request(&c, &ask(ver("a", "ann", T), "ann", sec.clone(), None), T + 1.0).unwrap().unwrap(), (id, false));
        assert_eq!(code(put_withdrawal(&c, id, &by("worker", "bob"), "", T)), "not_the_requester");
        put_withdrawal(&c, id, &by("worker", "ann"), "no longer needed", T).unwrap().unwrap();
        assert_eq!(code(put_decision(&c, id, &Caller { who: sec.clone(), proof: "worker_token" }, "approved", "ok", None, T)), "withdrawn");
        let (again, new) = put_request(&c, &ask(ver("a", "ann", T), "ann", sec, None), T + 2.0).unwrap().unwrap();
        assert!(new && again != id);
    }

    #[test]
    fn a_commit_dated_in_the_future_does_not_stay_the_latest() {
        let c = db();
        put_version(&c, &ver("a", "ann", T + 1e9), None, true, T).unwrap();
        let next = ver("b", "ann", T + 60.0);
        let join = earlier(&c, &next, T + 60.0).unwrap().map(|(i, _)| i);
        let change = put_version(&c, &next, join, true, T + 60.0).unwrap();
        let latest: String = c.query_row("SELECT latest_patch_id FROM review_changes WHERE id=?1", [change], |r| r.get(0)).unwrap();
        assert_eq!(latest, "b");
    }

    #[test]
    fn history_cannot_be_rewritten_and_a_review_keeps_its_version() {
        let c = db();
        let id = requested(&c, ver("a", "ann", T), "ann", Party::new("worker", "sec"));
        for sql in ["UPDATE review_events SET actor='owner'", "DELETE FROM review_events", "UPDATE reviews SET patch_id='b'", "UPDATE reviews SET reviewer_kind='person'"] {
            assert!(c.execute(sql, []).is_err(), "{sql}");
        }
        assert_eq!(load(&c, id).unwrap().unwrap().patch_id, "a");
    }

    #[test]
    fn who_sees_what() {
        let c = db();
        let sec = Party::new("worker", "sec");
        requested(&c, ver("a", "ann", T), "ann", sec.clone());
        requested(&c, ver("b", "iso", T), "iso", Party::new("person", "owner"));
        requested(&c, ver("d", "cat", T), "cat", Party::new("person", "dee@acme.test"));
        let see = |s: Sees| {
            let (rows, _, n) = page(&c, &s, &HashMap::new()).unwrap().unwrap();
            assert_eq!(rows.len() as i64, n, "the count is of what this reader may see");
            let mut v: Vec<String> = rows.into_iter().map(|r| r.author.name).collect();
            v.sort();
            v
        };
        let only = |n: &str| Sees::Only(vec![n.to_string()]);
        assert_eq!(see(Sees::Everything), ["ann", "cat", "iso"]);
        assert_eq!(see(only("iso")), ["iso"], "an isolated worker sees its own");
        assert_eq!(see(only("dee@acme.test")), ["cat"], "a scoped member sees what they are asked");
        assert_eq!(see(Sees::Except { hidden: vec!["iso".into()], me: "ann".into() }), ["ann", "cat"], "a worker does not see an isolated one's");
        assert_eq!(see(Sees::Except { hidden: vec!["iso".into()], me: "iso".into() }), ["ann", "cat", "iso"]);
    }

    #[test]
    fn an_automatic_verdict_is_read_from_the_receipt_and_never_invented() {
        use crate::api::reviews_import::gate_verdict;
        let v = |s: &str| gate_verdict(&json!({"verdict": s, "blocking": [{"title": "drops the lock"}], "summaries": ["fine"]}));
        assert_eq!(v("review_pass").unwrap().0, "approved");
        assert_eq!(v("review_blocking").unwrap(), ("changes_requested", "drops the lock".to_string(), Some(1)));
        assert_eq!(v("review_capped").unwrap().0, "declined");
        for none in ["review_skipped", "review_unmeasured", "something_new"] {
            assert!(v(none).is_none(), "{none} is not a review");
        }
        assert!(gate_verdict(&Value::Null).is_none());
    }

    #[tokio::test]
    async fn a_name_or_an_absence_proves_nobody() {
        let refused = |r: Result<Caller, No>| r.unwrap_err().1;
        let h = |pairs: &[(&'static str, &str)]| {
            let mut m = HeaderMap::new();
            for (k, v) in pairs {
                m.insert(*k, v.parse().unwrap());
            }
            m
        };
        assert_eq!(refused(caller(&h(&[]), None).await), "unproven");
        assert_eq!(refused(caller(&h(&[("x-amux-session", "sec-nobody")]), None).await), "worker_unproven");
        assert_eq!(refused(caller(&h(&[("x-amux-session", "sec-nobody"), (OWNER_PROOF_HEADER, "1")]), None).await), "worker_unproven", "the owner's credential beside a worker's name is that worker");
        assert_eq!(refused(caller(&h(&[("x-amux-session", "a"), ("x-amux-worker", "b")]), None).await), "two_names");
        assert_eq!(refused(caller(&super::super::org::policy_headers("policy:auto"), None).await), "unproven", "a rule is not a reviewer");
        assert_eq!(caller(&h(&[(OWNER_PROOF_HEADER, "1")]), None).await.unwrap().who, Party::new("person", "owner"));
        let mut m = HeaderMap::new();
        super::super::org::stamp_member_headers(&mut m, "Dee@acme.test", &super::super::org::MemberScope::Global);
        assert_eq!(caller(&m, None).await.unwrap().who, Party::new("person", "dee@acme.test"));
    }

    /// 50,000 reviews, the size the owner asked for. Prints what it measured; the
    /// bound is loose because a CI machine is shared.
    #[test]
    fn a_page_of_fifty_thousand_reviews_is_quick() {
        let c = db();
        c.execute_batch("BEGIN").unwrap();
        c.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<50000)
             INSERT INTO review_changes (id, repo, subject, subject_key, author, latest_patch_id, created_at) SELECT i, 'r'||(i%12), 's'||i, 's'||i, 'w'||(i%400), printf('%040x', i), 1.0*i FROM n;
             INSERT INTO review_versions (repo, patch_id, change_id, commit_sha, exact_id, subject, proof, version_at) SELECT repo, latest_patch_id, id, printf('%040x', id*7), 'x', subject, 'git', created_at FROM review_changes;
             INSERT INTO reviews (change_id, repo, patch_id, exact_id, commit_sha, author_kind, author, requester_kind, requester, reviewer_kind, reviewer, verdict, current, requested_at)
               SELECT id, repo, latest_patch_id, 'x', printf('%040x', id*7), 'worker', author, 'worker', author, CASE WHEN id%3=0 THEN 'automatic' ELSE 'worker' END,
                      CASE WHEN id%3=0 THEN 'land-review' ELSE 'w'||((id*7)%400) END, CASE id%5 WHEN 0 THEN 'requested' WHEN 1 THEN 'changes_requested' ELSE 'approved' END, id%4<>0, created_at FROM review_changes;
             COMMIT;",
        ).unwrap();
        let some: Vec<String> = (0..500).map(|i| format!("{:040x}", i * 97 + 1)).collect();
        let (ids, names) = (some.join(","), (0..60).map(|i| format!("w{i}")).collect::<Vec<_>>());
        let q = |p: &[(&str, &str)]| p.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>();
        let first = page(&c, &Sees::Everything, &q(&[])).unwrap().unwrap();
        let cursor = first.1.clone().unwrap();
        let cases: Vec<(&str, Sees, HashMap<String, String>, usize)> = vec![
            ("newest 50", Sees::Everything, q(&[]), 50),
            ("next page", Sees::Everything, q(&[("cursor", &cursor)]), 50),
            ("waiting on one reviewer", Sees::Everything, q(&[("reviewer", "w35"), ("state", "requested")]), 1),
            ("out of date", Sees::Everything, q(&[("state", "out_of_date")]), 50),
            ("one repository", Sees::Everything, q(&[("repo", "r3"), ("limit", "500")]), 500),
            ("500 patch-ids", Sees::Everything, q(&[("patch_ids", &ids), ("limit", "500")]), 500),
            ("one commit", Sees::Everything, q(&[("commit", &format!("{:040x}", 7 * 777))]), 1),
            ("a scoped member's 60 workers", Sees::Only(names.clone()), q(&[]), 50),
            ("a scoped member with no reviews", Sees::Only(vec!["nobody".into()]), q(&[]), 0),
            ("a worker, 60 hidden", Sees::Except { hidden: names, me: "w100".into() }, q(&[]), 50),
        ];
        for (what, sees, q, at_least) in cases {
            let mut ms: Vec<f64> = (0..9).map(|_| {
                let t = std::time::Instant::now();
                let (rows, _, _) = page(&c, &sees, &q).unwrap().unwrap();
                assert!(rows.len() >= at_least, "{what}: {} rows", rows.len());
                t.elapsed().as_secs_f64() * 1000.0
            }).collect();
            ms.sort_by(f64::total_cmp);
            eprintln!("reviews_timing rows=50000 {what}: p50 {:.1} ms, max {:.1} ms", ms[4], ms[8]);
            assert!(ms[4] < 1500.0, "{what} took {:.0} ms", ms[4]);
        }
        // Paging visits every row once.
        let (mut seen, mut next) = (std::collections::HashSet::new(), None::<String>);
        loop {
            let mut p = q(&[("limit", "500"), ("repo", "r3")]);
            p.extend(next.map(|n| ("cursor".to_string(), n)));
            let (rows, n, _) = page(&c, &Sees::Everything, &p).unwrap().unwrap();
            assert!(rows.iter().all(|r| seen.insert(r.id)), "a row came twice");
            next = n;
            if next.is_none() {
                break;
            }
        }
        let want: i64 = c.query_row("SELECT COUNT(*) FROM reviews WHERE repo='r3'", [], |r| r.get(0)).unwrap();
        assert_eq!(seen.len() as i64, want);
    }
}
