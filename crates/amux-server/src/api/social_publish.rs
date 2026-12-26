//! Social publishers and the posting queue (routed by api/social.rs).
//!
//! A platform is one [`Publisher`]: it checks a draft without touching the
//! network, publishes it, and reads a post's results back. Adding a platform
//! is one implementation plus one line in [`publisher`]; the queue, the CLI
//! and the 24h/72h/7d metrics windows pick it up from there.
//!
//! The queue (`social_queue`) holds posts with a publish time. One request can
//! name several platforms: each gets its own row and they share a `group_id`.
//! The `social-publish` job claims a row when it falls due and moves it to
//! `posted`, `failed` (with the error, after [`MAX_ATTEMPTS`] tries for a
//! retryable failure), or `uncertain`.
//!
//! `uncertain` means the platform may have received the post: the request was
//! sent and no answer came back, or the server stopped while a row was being
//! published. Such a row is never sent again on its own, because a second send
//! is a duplicate public post. Check the platform, then cancel it or
//! reschedule it with `force`.
//!
//! Publishing publicly stays the owner's switch (`AMUX_SOCIAL_PUBLIC=1`) for
//! every platform; each publisher applies it.

use super::social::{self, SocialCtx};
use super::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Tries for a failure that reached nothing before a row is marked failed.
pub const MAX_ATTEMPTS: i64 = 3;

/// Every platform with a publisher, in the order `GET /api/social` lists them.
/// The metrics windows are read for exactly these.
/// The platforms whose publisher reads a post's metrics. The metrics windows
/// job polls only these: a browser publisher with no metrics read (TikTok,
/// Threads) would fail every window and retry it daily for nothing.
pub const MEASURED: &[&str] = &["youtube", "devto", "linkedin", "x", "instagram"];

pub const PUBLISHERS: &[&str] = &["youtube", "devto", "linkedin", "x", "instagram", "tiktok", "threads"];

/// What to post: the request, with the account already resolved.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Draft {
    pub platform: String,
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub file: String,
    /// More media for one post (an Instagram carousel, several X images).
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub caption: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub privacy: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Instagram only: post the Reel as a trial reel, shown to non-followers
    /// first, with this graduation strategy (`MANUAL` or `SS_PERFORMANCE`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial: Option<String>,
}

/// A post the platform accepted.
pub struct Published {
    pub post_id: String,
    pub url: String,
    /// The visibility the platform applied, which can differ from the one asked.
    pub visibility: String,
    pub title: String,
    pub notes: Vec<String>,
    /// Platform-specific reply fields, merged into the response.
    pub extra: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailKind {
    /// The draft or the account cannot be posted as it is. Not retried.
    Refused,
    /// Nothing reached the platform; safe to try again.
    Retry,
    /// The request may have reached the platform. Never sent again on its own.
    Uncertain,
}

#[derive(Debug)]
pub struct Failure {
    pub kind: FailKind,
    pub status: StatusCode,
    pub error: String,
    pub detail: Value,
}

impl Failure {
    pub fn refused(status: StatusCode, error: impl Into<String>) -> Self {
        Failure { kind: FailKind::Refused, status, error: error.into(), detail: Value::Null }
    }
    pub fn retry(error: impl Into<String>) -> Self {
        Failure { kind: FailKind::Retry, status: StatusCode::BAD_GATEWAY, error: error.into(), detail: Value::Null }
    }
    pub fn uncertain(error: impl Into<String>) -> Self {
        Failure { kind: FailKind::Uncertain, status: StatusCode::BAD_GATEWAY, error: error.into(), detail: Value::Null }
    }
    pub fn with(mut self, detail: Value) -> Self {
        self.detail = detail;
        self
    }
    /// A send that failed in reqwest: one that never connected reached nothing;
    /// any other may have been received.
    pub fn from_send(what: &str, e: &reqwest::Error) -> Self {
        if e.is_connect() || e.is_builder() {
            Failure::retry(format!("{what}: {e}"))
        } else {
            Failure::uncertain(format!("{what}: {e} (the platform may have received it)"))
        }
    }
    pub fn response(&self) -> Response {
        let mut body = json!({"ok": false, "error": self.error});
        if let Value::Object(extra) = &self.detail {
            for (k, v) in extra {
                body[k] = v.clone();
            }
        }
        if self.kind == FailKind::Uncertain {
            body["uncertain"] = json!(true);
        }
        (self.status, Json(body)).into_response()
    }
}

pub trait Publisher: Send + Sync {
    fn platform(&self) -> &'static str;
    /// Checks that need no network, run when a post is queued so a bad draft is
    /// refused then and not when it falls due.
    fn check(&self, ctx: &SocialCtx, d: &Draft) -> Result<(), Failure>;
    fn publish<'a>(&'a self, ctx: &'a SocialCtx, state: &'a AppState, headers: HeaderMap, d: &'a Draft)
        -> BoxFut<'a, Result<Published, Failure>>;
    /// Current reach and engagement for a stored post.
    fn metrics<'a>(&'a self, ctx: &'a SocialCtx, state: &'a AppState, headers: HeaderMap, post: &'a Value)
        -> BoxFut<'a, Result<Value, String>>;
}

pub fn publisher(platform: &str) -> Option<&'static dyn Publisher> {
    match platform {
        "youtube" => Some(&social::YouTube),
        "devto" => Some(&super::social_devto::DevTo),
        // The native API when the connector credential is set, the amux
        // browser otherwise (social_native::backend_for).
        "linkedin" => Some(&super::social_native::LinkedInPublisher),
        "x" => Some(&super::social_native::XPublisher),
        "instagram" => Some(&super::social_native::Instagram),
        // TikTok Studio's web uploader in the signed-in browser profile
        // (social_tiktok); the Content Posting API needs an audited app.
        "tiktok" => Some(&super::social_tiktok::TikTok),
        // threads.com's composer in the signed-in browser profile
        // (social_threads); the Threads API needs a Meta app token.
        "threads" => Some(&super::social_threads::Threads),
        _ => None,
    }
}

/// The publish time a caller gave: epoch seconds, `now`, RFC 3339, or a local
/// `YYYY-MM-DDTHH:MM[:SS]` (also with a space).
pub fn parse_when(v: &Value) -> Result<i64, String> {
    if let Some(n) = v.as_i64() {
        return Ok(n);
    }
    let s = v.as_str().map(str::trim).ok_or("scheduled_at is epoch seconds or a time string")?;
    if s.eq_ignore_ascii_case("now") {
        return Ok(social::now());
    }
    if let Ok(n) = s.parse::<i64>() {
        return Ok(n);
    }
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(t.timestamp());
    }
    for fmt in ["%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            use chrono::TimeZone;
            if let Some(t) = chrono::Local.from_local_datetime(&naive).earliest() {
                return Ok(t.timestamp());
            }
        }
    }
    Err(format!("scheduled_at {s:?} is not epoch seconds, now, RFC 3339 or YYYY-MM-DDTHH:MM"))
}

fn group_id() -> String {
    let mut b = [0u8; 4];
    let _ = getrandom::fill(&mut b);
    format!("sg-{}-{}", social::now(), b.iter().map(|x| format!("{x:02x}")).collect::<String>())
}

/// With worker posts no longer held, a post that was held before the switch
/// goes to the queue at its own time, and its approval card closes saying so.
/// 12-13: twelve Mixpeek posts sat `held` after the owner said they need no
/// approval, one pair due that evening.
/// Only a post whose time is still ahead is released. One whose time passed
/// while it waited stays held for the owner: released now it would publish at
/// once, days late (rows 16-21 were due 12-10 and 12-11).
async fn release_held(state: &AppState, at: i64) {
    let (ids, stale): (Vec<i64>, i64) = state.store.read().ok().and_then(|c| {
        let mut st = c.prepare("SELECT id FROM social_queue WHERE status = 'held' AND scheduled_at >= ?1 ORDER BY id").ok()?;
        let v: Vec<i64> = st.query_map([at], |r| r.get(0)).ok()?.flatten().collect();
        let stale: i64 = c.query_row("SELECT COUNT(*) FROM social_queue WHERE status = 'held' AND scheduled_at < ?1", [at], |r| r.get(0)).ok()?;
        Some((v, stale))
    }).unwrap_or_default();
    if stale > 0 && STALE_HELD_LOGGED.swap(stale, std::sync::atomic::Ordering::Relaxed) != stale {
        tracing::warn!(job = "social-publish", stale, measured = true, n_considered = stale, verdict = "social_hold_stale_kept",
            "held social posts whose time has passed stay held: released they would publish at once; the owner approves or cancels them");
    }
    if ids.is_empty() {
        return;
    }
    let n = ids.len();
    let w = ids.clone();
    let released = state.store.write_async(move |conn| {
        let mut n = 0;
        for id in &w {
            n += conn.execute(
                "UPDATE social_queue SET status = 'queued', next_attempt_at = scheduled_at, updated_at = ?1 WHERE id = ?2 AND status = 'held'",
                rusqlite::params![at, id],
            )?;
        }
        Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
    }).await;
    if let Err(e) = released {
        tracing::warn!(job = "social-publish", error = %e, verdict = "social_hold_release_failed", "could not release held posts");
        return;
    }
    for id in &ids {
        crate::api::approval_cards::resolved("social", &id.to_string(), "approved", "policy",
            Some("worker posts are not held for approval (owner, 2026-12-13); queued for its scheduled time".into())).await;
    }
    tracing::info!(job = "social-publish", n, ids = ?ids, verdict = "social_hold_released", measured = true, n_considered = n,
        "held social posts released to the queue: worker posts are not held (AMUX_SOCIAL_HOLD_WORKER_POSTS off)");
}

/// Queue drafts to publish at `when`. Every draft is checked first, so a bad
/// one refuses the whole request and nothing is half-queued.
/// A worker's post that would be public, while worker posts are held
/// (`AMUX_SOCIAL_HOLD_WORKER_POSTS=1`): it waits for the owner. Off by
/// default since the owner's 2026-12-13 decision (MSG-149283, MSG-149291:
/// "social posts don't need explicit approval they go into schedule queue"),
/// so a worker's post is queued and shows in the social scheduler. With
/// AMUX_SOCIAL_PUBLIC off nothing goes public (a private upload or a draft),
/// and the owner's own posts carry no worker header.
pub fn needs_owner(ctx: &SocialCtx, headers: &HeaderMap, drafts: &[Draft]) -> bool {
    hold_worker_posts(ctx) && worker_public(ctx, headers, drafts)
}

/// The last stale-held count logged, so the warning fires when it changes
/// rather than every pass.
static STALE_HELD_LOGGED: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// A worker's post that would be public. It always goes through the queue,
/// so it shows in the social scheduler; it waits for the owner only while
/// worker posts are held.
pub fn worker_public(ctx: &SocialCtx, headers: &HeaderMap, drafts: &[Draft]) -> bool {
    !social::caller(headers).trim().is_empty()
        && social::env_val(ctx, "AMUX_SOCIAL_PUBLIC").as_deref() == Some("1")
        && drafts.iter().any(|d| d.privacy.as_deref() != Some("private"))
}

/// Whether a worker's public post waits for the owner (default no).
pub fn hold_worker_posts(ctx: &SocialCtx) -> bool {
    matches!(social::env_val(ctx, "AMUX_SOCIAL_HOLD_WORKER_POSTS").as_deref().map(str::trim), Some("1" | "true" | "on" | "yes"))
}

/// When queued rows publish: one time for every draft, or each draft in its
/// account's next free posting slot (api/social_slots.rs), read in the given
/// zone or else the schedule's own.
#[derive(Clone, Debug)]
pub enum When {
    At(i64),
    NextSlot(Option<String>),
}

/// Copy every draft's media into `dir` and point the drafts at the copies, so
/// a queued post owns its files. A file already in `dir` is kept as is, and
/// one path used by several drafts of the group is copied once.
fn keep_media(dir: &std::path::Path, mut drafts: Vec<Draft>) -> Result<Vec<Draft>, String> {
    let mut kept: std::collections::HashMap<String, String> = Default::default();
    let mut keep = |src: &str| -> Result<String, String> {
        if src.is_empty() || std::path::Path::new(src).starts_with(dir) {
            return Ok(src.to_string());
        }
        if let Some(k) = kept.get(src) {
            return Ok(k.clone());
        }
        let from = std::path::Path::new(src);
        let name = from.file_name().ok_or_else(|| format!("the media path {src} names no file"))?;
        let mut to = dir.join(name);
        // Two different files with one name in one group keep both.
        if kept.values().any(|v| std::path::Path::new(v) == to) {
            to = dir.join(format!("{}-{}", kept.len(), name.to_string_lossy()));
        }
        std::fs::create_dir_all(dir).map_err(|e| format!("could not make {}: {e}", dir.display()))?;
        std::fs::copy(from, &to).map_err(|e| format!("could not keep the media {src}: {e}"))?;
        let out = to.to_string_lossy().into_owned();
        tracing::info!(from = %src, to = %out, measured = true, n_considered = 1, verdict = "social_media_kept",
            "a queued post's media was copied into amux's social-media folder");
        kept.insert(src.to_string(), out.clone());
        Ok(out)
    };
    for d in &mut drafts {
        d.file = keep(&d.file)?;
        for f in &mut d.files {
            *f = keep(f)?;
        }
    }
    Ok(drafts)
}

/// Links to our own sites in a caption say which post they were in (analytics/links.rs).
/// A caption the longer link would push past the platform's limit goes out as written.
pub(crate) async fn track(state: &AppState, ctx: &SocialCtx, d: &mut Draft, by: &str) {
    let was = d.caption.clone();
    d.caption = crate::api::analytics::links::tag_post(state, &was, &d.platform, &d.account, by).await;
    if d.caption != was && publisher(&d.platform).is_some_and(|p| p.check(ctx, d).is_err()) {
        tracing::info!(platform = %d.platform, account = %d.account, measured = true, n_considered = 1, verdict = "social_link_untracked_too_long", "a post's link is not tracked: the longer link would not fit");
        d.caption = was;
    }
}

pub async fn enqueue(state: &AppState, ctx: &SocialCtx, headers: &HeaderMap, drafts: Vec<Draft>, when: When, reason: &str) -> Response {
    let at = social::now();
    if let When::At(w) = when {
        if w < at - 60 {
            return social::err(StatusCode::BAD_REQUEST, format!("scheduled_at {w} is in the past (now {at})"));
        }
    }
    let slot_tz = match &when {
        When::NextSlot(tz) => Some(tz.clone()),
        When::At(_) => None,
    };
    let mut drafts = drafts;
    for d in &mut drafts {
        let Some(p) = publisher(&d.platform) else {
            return social::not_built(&d.platform);
        };
        if let Err(mut f) = p.check(ctx, d) {
            f.detail = json!({"platform": d.platform});
            return f.response();
        }
        track(state, ctx, d, &social::caller(headers)).await;
    }
    // Refuse before anything is written when an account cannot take a slotted
    // post. The pick itself is redone inside the write, where it is atomic.
    if let Some(tz) = &slot_tz {
        let conn = match state.store.read() {
            Ok(c) => c,
            Err(e) => return social::err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
        };
        for d in &drafts {
            if let Err(r) = super::social_slots::pick(&conn, &d.platform, &d.account, tz.as_deref(), at) {
                let msg = r.message(&d.platform, &d.account);
                tracing::warn!(platform = %d.platform, account = %d.account, measured = true, n_considered = 1, verdict = "social_slot_refused", "{msg}");
                let code = if matches!(r, super::social_slots::Refusal::BadZone(_)) { StatusCode::BAD_REQUEST } else { StatusCode::CONFLICT };
                return (code, Json(json!({"ok": false, "error": msg, "platform": d.platform, "account": d.account,
                    "refusal": r.kind()}))).into_response();
            }
        }
    }
    let group = group_id();
    // The media goes into amux's own folder before the row is written: a held
    // post can wait days for the owner, and the caller's file may be gone by
    // then (12-04: two posts' video sat in a /var/folders temp dir that was
    // cleared while they waited, and both failed with no file to upload).
    let drafts = match keep_media(&crate::config::amux_home().join("social-media").join(&group), drafts) {
        Ok(d) => d,
        Err(e) => return social::err(StatusCode::BAD_REQUEST, e),
    };
    let session = social::caller(headers);
    let held = needs_owner(ctx, headers, &drafts);
    let rows: Vec<(String, String, String)> = drafts
        .iter()
        .map(|d| (d.platform.clone(), d.account.clone(), serde_json::to_string(d).unwrap_or_default()))
        .collect();
    let (g, s) = (group.clone(), session.clone());
    let ids = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(i64, i64)>::new()));
    let idw = ids.clone();
    let fixed = match when {
        When::At(w) => Some(w),
        When::NextSlot(_) => None,
    };
    let tzw = slot_tz.clone().flatten();
    let written = state
        .store
        .write_async(move |conn| {
            for (platform, account, draft) in &rows {
                // A slot is picked here, after the rows this request already
                // wrote, so two drafts for one account take different slots.
                let when = match fixed {
                    Some(w) => w,
                    None => super::social_slots::pick(conn, platform, account, tzw.as_deref(), at)
                        .map(|(t, _, _)| t)
                        .map_err(|r| rusqlite::Error::ToSqlConversionFailure(r.message(platform, account).into()))?,
                };
                conn.execute(
                    "INSERT INTO social_queue (group_id, platform, account, draft, scheduled_at, next_attempt_at, session, created_at, updated_at, status)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?7, ?8)",
                    rusqlite::params![g, platform, account, draft, when, s, at, if held { "held" } else { "queued" }],
                )?;
                idw.lock().unwrap_or_else(|e| e.into_inner()).push((conn.last_insert_rowid(), when));
            }
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    if let Err(e) = written {
        return social::err(StatusCode::INTERNAL_SERVER_ERROR, format!("queue write failed: {e}"));
    }
    let placed = ids.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let when = placed.iter().map(|(_, t)| *t).min().unwrap_or(at);
    let slots: Vec<Value> = if let Some(tz) = &slot_tz {
        placed
            .iter()
            .zip(drafts.iter())
            .map(|((id, t), d)| {
                let zone_name = tz.clone().or_else(|| state.store.read().ok().and_then(|c| super::social_slots::load(&c, &d.platform, &d.account)).map(|(_, z)| z)).unwrap_or_default();
                let local = super::social_slots::zone(&zone_name).map(|z| super::social_slots::local_text(*t, &z)).unwrap_or_default();
                tracing::info!(id, platform = %d.platform, account = %d.account, scheduled_at = t, local = %local, measured = true, n_considered = 1,
                    verdict = "social_slot_assigned", "social post put in the account's next free slot");
                json!({"id": id, "platform": d.platform, "account": d.account, "scheduled_at": t, "local": local})
            })
            .collect()
    } else {
        vec![]
    };
    if held {
        for ((id, _), d) in placed.iter().zip(drafts.iter()) {
            let c = crate::api::outbound::context(&d.platform, "post", &d.account, "", "", d.title.as_deref().unwrap_or(""), &d.caption, &session,
                &json!({"reason": reason, "notes": if d.file.is_empty() { String::new() } else { format!("attached file: {}", d.file) }}));
            crate::api::approval_cards::file(crate::api::approval_cards::Ask {
                kind: "social",
                item_id: id.to_string(),
                requester: session.clone(),
                title: format!("{session}: {} post as {}: {}", d.platform, d.account, d.caption.chars().take(70).collect::<String>().replace('\n', " ")),
                question: format!("Publish {session}'s {} post as {}?", d.platform, d.account),
                unblocks: "The post is published at its scheduled time exactly as written. Rejecting cancels it; nothing is posted.".into(),
                desc: crate::api::outbound::context_desc(&c),
                ask_type: "customer_outbound",
                expires_at: None,
                meta: json!({"outbound": c, "group": group}),
            })
            .await;
        }
        tracing::info!(group = %group, n = drafts.len(), session = %session, measured = true, n_considered = drafts.len(),
            verdict = "social_held", "social: a worker's public post waits for the owner's approval");
    }
    let queued = match state.store.read() {
        Ok(conn) => queue_rows(&conn, &QueueQuery { group: Some(group.clone()), ..Default::default() }),
        Err(e) => return social::err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    };
    tracing::info!(group = %group, n = drafts.len(), scheduled_at = when, session = %session, verdict = "social_queued", "social post queued");
    (StatusCode::ACCEPTED, Json(json!({
        // The press put it in the queue, and that is done: as "running" its receipt never ended.
        "ok": true, "phase": "applied", "group_id": group, "scheduled_at": when, "queued": queued, "held_for_owner": held,
        "slots": if slot_tz.is_some() { json!(slots) } else { Value::Null },
        "published_by": if held { "the social-publish job, once the owner approves it and scheduled_at has come" }
            else { "the social-publish job, within a minute of scheduled_at" },
    }))).into_response()
}

/// The owner's decision on a held post: approve queues it for its time,
/// reject cancels it. A worker never decides.
pub async fn decide(state: &AppState, headers: &HeaderMap, id: i64, approve: bool, note: Option<String>) -> Response {
    if let Some(w) = crate::api::capabilities::acting_worker(&crate::config::amux_home(), headers) {
        return social::err(StatusCode::FORBIDDEN, format!("{w} is a worker; only a person decides a held post"));
    }
    if let Some(r) = crate::api::approval_cards::duties("social", &id.to_string(), headers) {
        return r;
    }
    let by = match crate::api::human_proof::check(headers, "social_decide") {
        crate::api::human_proof::Verdict::Refused => return crate::api::human_proof::refusal("social_decide"),
        crate::api::human_proof::Verdict::Proven(p) => p.actor(),
        crate::api::human_proof::Verdict::Unproven => "owner (unproven)".to_string(),
    };
    let resp = if approve {
        transition(state, id,
            "UPDATE social_queue SET status = 'queued', next_attempt_at = MAX(scheduled_at, ?2), updated_at = ?2 WHERE id = ?1 AND status = 'held'",
            vec![id.into(), social::now().into()], "approve").await
    } else {
        transition(state, id, "UPDATE social_queue SET status = 'cancelled', updated_at = ?2 WHERE id = ?1 AND status = 'held'",
            vec![id.into(), social::now().into()], "reject").await
    };
    if resp.status().is_success() {
        let decision = if approve { "approved" } else { "rejected" };
        crate::api::approval_cards::resolved("social", &id.to_string(), decision, &by, note).await;
        tracing::info!(id, decision, by = %by, measured = true, n_considered = 1, verdict = "social_decided",
            "social: the owner decided a held post");
    }
    resp
}

#[derive(Deserialize, Default)]
pub struct DecideBody {
    #[serde(default)]
    reason: Option<String>,
}

pub async fn approve_route(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<i64>, b: Option<Json<DecideBody>>) -> Response {
    decide(&state, &headers, id, true, b.and_then(|Json(b)| b.reason)).await
}

pub async fn reject_route(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<i64>, b: Option<Json<DecideBody>>) -> Response {
    decide(&state, &headers, id, false, b.and_then(|Json(b)| b.reason)).await
}

#[derive(Deserialize, Default)]
pub struct QueueQuery {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    /// Only rows scheduled at or after this epoch second (the dashboard's
    /// recent-and-upcoming window).
    #[serde(default)]
    pub since: Option<i64>,
}

const QUEUE_COLS: &str = "id, group_id, platform, account, draft, scheduled_at, status, attempts, next_attempt_at, error, post_row, post_id, url, session, created_at, updated_at, notes";

fn queue_json(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    let draft: Draft = serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default();
    Ok(json!({
        "id": r.get::<_, i64>(0)?, "group_id": r.get::<_, String>(1)?, "platform": r.get::<_, String>(2)?,
        "account": r.get::<_, String>(3)?, "file": draft.file, "title": draft.title, "caption": draft.caption, "trial": draft.trial, "files": draft.files.len(),
        "scheduled_at": r.get::<_, i64>(5)?, "status": r.get::<_, String>(6)?, "attempts": r.get::<_, i64>(7)?,
        "next_attempt_at": r.get::<_, i64>(8)?, "error": r.get::<_, Option<String>>(9)?,
        "post_row": r.get::<_, Option<i64>>(10)?, "post_id": r.get::<_, String>(11)?, "url": r.get::<_, String>(12)?,
        "session": r.get::<_, String>(13)?, "created_at": r.get::<_, i64>(14)?, "updated_at": r.get::<_, i64>(15)?,
        "notes": r.get::<_, Option<String>>(16)?,
    }))
}

fn queue_rows(conn: &rusqlite::Connection, q: &QueueQuery) -> Vec<Value> {
    let sql = format!(
        "SELECT {QUEUE_COLS} FROM social_queue WHERE (?1 IS NULL OR status = ?1) AND (?2 IS NULL OR group_id = ?2) AND (?4 IS NULL OR scheduled_at >= ?4)
         ORDER BY scheduled_at, id LIMIT ?3"
    );
    let limit = q.limit.unwrap_or(200).clamp(1, 2000);
    let status = q.status.clone().filter(|s| s != "all");
    conn.prepare(&sql)
        .and_then(|mut st| Ok(st.query_map(rusqlite::params![status, q.group, limit, q.since], queue_json)?.flatten().collect()))
        .unwrap_or_default()
}

pub async fn list(State(state): State<AppState>, Query(q): Query<QueueQuery>) -> Response {
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return social::err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    };
    let rows = queue_rows(&conn, &q);
    Json(json!({"measured": true, "n_considered": rows.len(), "queue": rows})).into_response()
}

fn row_status(state: &AppState, id: i64) -> Option<String> {
    state.store.read().ok()?.query_row("SELECT status FROM social_queue WHERE id = ?1", [id], |r| r.get(0)).ok()
}

/// Apply a guarded transition; on a miss, say what state the row is in.
async fn transition(state: &AppState, id: i64, sql: &'static str, params: Vec<rusqlite::types::Value>, verb: &str) -> Response {
    let res = state
        .store
        .write_async(move |conn| {
            let n = conn.execute(sql, rusqlite::params_from_iter(params))?;
            Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
        })
        .await;
    match res {
        Ok(r) if r.applied => {
            let row = state.store.read().ok().and_then(|c| {
                c.query_row(&format!("SELECT {QUEUE_COLS} FROM social_queue WHERE id = ?1"), [id], queue_json).ok()
            });
            tracing::info!(id, verb, verdict = "social_queue_changed", "social queue row changed");
            Json(json!({"ok": true, "row": row})).into_response()
        }
        Ok(_) => match row_status(state, id) {
            None => social::err(StatusCode::NOT_FOUND, format!("no queued social post {id}")),
            Some(s) => social::err(StatusCode::CONFLICT, format!("cannot {verb} a post that is {s}")),
        },
        Err(e) => social::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub async fn cancel(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let resp = transition(
        &state,
        id,
        "UPDATE social_queue SET status = 'cancelled', updated_at = ?2 WHERE id = ?1 AND status IN ('queued', 'held', 'failed', 'uncertain')",
        vec![id.into(), social::now().into()],
        "cancel",
    )
    .await;
    // A held post cancelled before the owner decided: its card closes with it.
    if resp.status().is_success() {
        crate::api::approval_cards::resolved("social", &id.to_string(), "rejected", "cancelled", Some("the post was cancelled".into())).await;
    }
    resp
}

#[derive(Deserialize)]
pub struct RescheduleBody {
    scheduled_at: Value,
    /// Required to re-send an `uncertain` post, which may already be live.
    #[serde(default)]
    force: bool,
}

pub async fn reschedule(State(state): State<AppState>, Path(id): Path<i64>, Json(b): Json<RescheduleBody>) -> Response {
    let when = match parse_when(&b.scheduled_at) {
        Ok(w) => w,
        Err(e) => return social::err(StatusCode::BAD_REQUEST, e),
    };
    if row_status(&state, id).as_deref() == Some("uncertain") && !b.force {
        return social::err(StatusCode::CONFLICT, "this post may already be live (its last send got no answer); check the platform, then reschedule with force to send it again");
    }
    let states: &'static str = if b.force {
        "UPDATE social_queue SET status = 'queued', scheduled_at = ?2, next_attempt_at = ?2, attempts = 0, error = NULL, updated_at = ?3
         WHERE id = ?1 AND status IN ('queued', 'failed', 'uncertain')"
    } else {
        "UPDATE social_queue SET status = 'queued', scheduled_at = ?2, next_attempt_at = ?2, attempts = 0, error = NULL, updated_at = ?3
         WHERE id = ?1 AND status IN ('queued', 'failed')"
    };
    transition(&state, id, states, vec![id.into(), when.into(), social::now().into()], "reschedule").await
}

#[derive(Deserialize)]
pub struct EditBody {
    #[serde(default)]
    caption: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    file: Option<String>,
}

/// `POST /api/social/queue/{id}/edit`: change a queued or failed post's
/// caption, title or media before it publishes (owner, 2026-12-24: "I should
/// be able to edit them too"). A held post is refused: the owner's approval
/// card shows its words, and an approve made on those must not publish others.
pub async fn edit(State(state): State<AppState>, axum::extract::Extension(ctx): axum::extract::Extension<std::sync::Arc<SocialCtx>>, Path(id): Path<i64>, Json(b): Json<EditBody>) -> Response {
    let cur = state.store.read().ok().and_then(|c| {
        c.query_row("SELECT status, draft FROM social_queue WHERE id = ?1", [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).ok()
    });
    let Some((status, raw)) = cur else {
        return social::err(StatusCode::NOT_FOUND, format!("no queued social post {id}"));
    };
    if !matches!(status.as_str(), "queued" | "failed") {
        let why = if status == "held" { "approve or reject it first: its approval shows the words as written" } else { "only a queued or failed post can be edited" };
        return social::err(StatusCode::CONFLICT, format!("cannot edit a post that is {status}; {why}"));
    }
    let mut d: Draft = serde_json::from_str(&raw).unwrap_or_default();
    let mut changed: Vec<&str> = Vec::new();
    if let Some(c) = b.caption {
        if c != d.caption {
            d.caption = c;
            track(&state, &ctx, &mut d, "").await;
            changed.push("caption");
        }
    }
    if let Some(t) = b.title {
        let t = t.trim().to_string();
        let t = if t.is_empty() { None } else { Some(t) };
        if t != d.title {
            d.title = t;
            changed.push("title");
        }
    }
    if let Some(f) = b.file {
        let f = f.trim().to_string();
        if !f.is_empty() && !std::path::Path::new(&f).is_file() {
            return social::err(StatusCode::BAD_REQUEST, format!("no file at {f}"));
        }
        if f != d.file {
            d.file = f;
            changed.push("file");
        }
    }
    if d.caption.trim().is_empty() && d.file.is_empty() && d.files.is_empty() {
        return social::err(StatusCode::BAD_REQUEST, "a post needs a caption or media");
    }
    if changed.is_empty() {
        tracing::info!(id, measured = true, n_considered = 0, verdict = "social_queue_edit_noop", "social post edit changed nothing");
    }
    let draft = match serde_json::to_string(&d) {
        Ok(s) => s,
        Err(e) => return social::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    tracing::info!(id, fields = %changed.join(","), measured = true, n_considered = changed.len(), verdict = "social_queue_edited", "social post edited before publishing");
    transition(
        &state,
        id,
        "UPDATE social_queue SET draft = ?2, updated_at = ?3 WHERE id = ?1 AND status IN ('queued', 'failed')",
        vec![id.into(), draft.into(), social::now().into()],
        "edit",
    )
    .await
}

/// This process, so a row it claimed can be told from one a dead process left.
fn boot_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| format!("{}-{}", std::process::id(), social::now()))
}

/// Seconds to wait after failed try number `attempts + 1`: 1, 4, then 16 minutes.
fn backoff(attempts: i64) -> i64 {
    60 * 4_i64.pow(attempts.clamp(0, 2) as u32)
}

struct Claimed {
    id: i64,
    draft: Draft,
    attempts: i64,
    session: String,
}

tokio::task_local! {
    /// The queue row being published, so a publisher can say how far it got.
    static QUEUE_ROW: i64;
}

/// The mark on a row whose publisher has not sent anything yet.
const UNSENT: &str = "composing; nothing sent yet";
/// A post interrupted before it was sent is tried again this long after its
/// time, then left for a person.
const RESUME_WITHIN_S: i64 = 6 * 3600;

/// Say whether the row being published is still unsent. A browser publisher
/// calls it with `true` before it opens the composer and with `false` right
/// before it presses Post, and must not press Post when that fails: a restart
/// in between then sends the post again instead of asking the owner to go and
/// look (rows 230, 261 and 262 on 2026-12-24, none of which was sent).
pub(crate) async fn mark_unsent(state: &AppState, unsent: bool) -> Result<(), Failure> {
    let Ok(id) = QUEUE_ROW.try_with(|id| *id) else { return Ok(()) };
    state
        .store
        .write_async(move |conn| {
            let n = conn.execute(
                "UPDATE social_queue SET notes = ?2 WHERE id = ?1 AND status = 'publishing' AND claimed_by = ?3",
                rusqlite::params![id, unsent.then_some(UNSENT), boot_id()],
            )?;
            Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
        })
        .await
        .map_err(|e| Failure::retry(format!("could not record how far the post got: {e}")))
        .and_then(|r| if r.applied { Ok(()) } else { Err(Failure::retry("this post is no longer this publisher's to send")) })
}

/// A publish still running after this long is reported uncertain.
const PUBLISH_HUNG_S: i64 = 1800;

/// One pass of the `social-publish` job: mark rows a dead process left mid-post
/// as uncertain, then publish every due row. Returns a summary for the log.
pub async fn publish_pass(ctx: &SocialCtx, state: &AppState) -> Value {
    let at = social::now();
    if !hold_worker_posts(ctx) {
        release_held(state, at).await;
    }
    let me = boot_id().to_string();
    let orphaned = state
        .store
        .write_async({
            let me = me.clone();
            move |conn| {
                let again = conn.execute(
                    "UPDATE social_queue SET status = 'queued', next_attempt_at = ?2, updated_at = ?2, notes = NULL, claimed_by = NULL
                     WHERE status = 'publishing' AND COALESCE(claimed_by, '') != ?1 AND notes = ?3 AND scheduled_at > ?2 - ?4",
                    rusqlite::params![me, at, UNSENT, RESUME_WITHIN_S],
                )?;
                if again > 0 {
                    tracing::warn!(job = "social-publish", verdict = "social_queue_resumed", measured = true, n_considered = again,
                        "the server stopped before a post was sent; it is tried again now");
                }
                let n = conn.execute(
                    "UPDATE social_queue SET status = 'uncertain', updated_at = ?2,
                       error = 'the server stopped while this post was being published, so it may be live; check the platform, then cancel it or reschedule it with force'
                     WHERE status = 'publishing' AND COALESCE(claimed_by, '') != ?1",
                    rusqlite::params![me, at],
                )?;
                // A publish this process started and never finished (a hung
                // browser drive) stayed `publishing` forever: the sweep above
                // only takes other processes' claims (implicit state machines
                // inventory 2026-10-31, #17).
                let hung = conn.execute(
                    "UPDATE social_queue SET status = 'uncertain', updated_at = ?2,
                       error = 'publishing did not finish within 30 minutes, so it may be live; check the platform, then cancel it or reschedule it with force'
                     WHERE status = 'publishing' AND COALESCE(claimed_by, '') = ?1 AND COALESCE(claimed_at, 0) < ?2 - ?3",
                    rusqlite::params![me, at, PUBLISH_HUNG_S],
                )?;
                if hung > 0 {
                    tracing::warn!(job = "social-publish", verdict = "social_queue_uncertain", reason = "hung_publish", n = hung,
                        "a post this server started publishing never finished; marked uncertain, not re-sent");
                }
                let n = n + hung;
                Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
            }
        })
        .await
        .map(|r| r.applied)
        .unwrap_or(false);
    if orphaned {
        tracing::warn!(job = "social-publish", verdict = "social_queue_uncertain", reason = "orphaned_claim", "a post left mid-publish by a stopped server was marked uncertain, not re-sent");
    }
    // The owner's kill switch (governance PR 19): posts stay queued until it lifts.
    if crate::api::governance::kill_enabled() && crate::api::governance::kill_state(&crate::config::amux_home()).is_some() {
        tracing::warn!(job = "social-publish", verdict = "kill_switch_held", measured = true, n_considered = 0,
            "the kill switch is engaged; queued posts wait");
        return json!({"measured": true, "n_considered": 0, "held_by_kill_switch": true});
    }
    let due: Vec<(i64, String, String)> = match state.store.read().map_err(|e| e.to_string()).and_then(|c| {
        c.prepare("SELECT id, platform, account FROM social_queue WHERE status = 'queued' AND next_attempt_at <= ?1 ORDER BY next_attempt_at, id LIMIT 20")
            .and_then(|mut st| Ok(st.query_map([at], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.flatten().collect()))
            .map_err(|e| e.to_string())
    }) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(job = "social-publish", measured = false, why_unmeasured = %e, "could not list due posts");
            return json!({"measured": false, "why_unmeasured": e});
        }
    };
    let (mut posted, mut retried, mut failed, mut uncertain) = (0, 0, 0, 0);
    let mut paced = 0;
    for (id, platform, account) in &due {
        // Pacing (api/outbound_pace.rs): one account posts at most its day's
        // share on a platform, spaced out, so a backlog does not go out in
        // one pass. A held post moves to its slot; it is not an attempt.
        if crate::api::outbound_pace::enabled() {
            let held = state.store.read().ok().and_then(|c| {
                let times = crate::api::outbound_pace::social_times(&c, platform, account, at, *id).ok()?;
                let ch = crate::api::outbound_pace::channel_of(platform);
                let p = crate::api::outbound_pace::judge(&times, crate::api::outbound_pace::rule(&ch, "post"), at, *id);
                (!p.allowed).then_some((ch, p))
            });
            if let Some((ch, p)) = held {
                paced += 1;
                crate::api::outbound_pace::log_held("social_publish", &id.to_string(), &ch, "post", &p);
                let (rid, next, note) = (*id, p.next_at, p.explain(&ch, "post"));
                if let Err(e) = state.store.write_async(move |conn| {
                    let n = conn.execute("UPDATE social_queue SET next_attempt_at = ?2, notes = ?3 WHERE id = ?1 AND status = 'queued'",
                        rusqlite::params![rid, next, note])?;
                    Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
                }).await {
                    tracing::warn!(job = "social-publish", id = rid, error = %e, measured = true, n_considered = 1, verdict = "social_pace_not_recorded",
                        "a paced post's next slot was not saved; it is judged again next pass");
                }
                continue;
            }
        }
        let Some(c) = claim(state, *id, &me).await else { continue };
        // The job acts for the worker that queued the post: the worker's
        // connector scope applies, and the job's policy mark proves the call
        // came from inside the server (governance PR 4, connector_scope.rs).
        let mut headers = crate::api::org::policy_headers("job:social-publish");
        if let Ok(v) = HeaderValue::from_str(&c.session) {
            headers.insert("x-amux-session", v);
        }
        let result = match publisher(&c.draft.platform) {
            Some(p) => match p.check(ctx, &c.draft) {
                Ok(()) => QUEUE_ROW.scope(c.id, p.publish(ctx, state, headers.clone(), &c.draft)).await,
                Err(f) => Err(f),
            },
            None => Err(Failure::refused(StatusCode::NOT_IMPLEMENTED, format!("{} has no publisher", c.draft.platform))),
        };
        match result {
            Ok(p) => {
                posted += 1;
                if c.attempts > 0 {
                    // Only a post that was shown as failing has a row to end.
                    super::ops::report_soon(&state.store, "social.publish", &c.id.to_string(), &format!("Publish to {}", c.draft.platform), "", super::ops::Now::Done("")).await;
                }
                record_posted(state, &c, p).await;
            }
            Err(f) => {
                let attempts = c.attempts + 1;
                let (status, next) = match f.kind {
                    FailKind::Retry if attempts < MAX_ATTEMPTS => ("queued", at + backoff(c.attempts)),
                    FailKind::Uncertain => ("uncertain", at),
                    _ => ("failed", at),
                };
                match status {
                    "queued" => retried += 1,
                    "uncertain" => uncertain += 1,
                    _ => failed += 1,
                }
                let verdict = match status { "queued" => "social_queue_retry", "uncertain" => "social_queue_uncertain", _ => "social_queue_failed" };
                tracing::warn!(job = "social-publish", id = c.id, platform = %c.draft.platform, attempts, verdict, error = %f.error, "queued social post not published");
                let again = format!("Will be tried again. {}", f.error);
                let unsure = format!("It may have been posted: check {} before you post it again. {}", c.draft.platform, f.error);
                super::ops::report_soon(&state.store, "social.publish", &c.id.to_string(), &format!("Publish to {}", c.draft.platform), "", match status {
                    "queued" => super::ops::Now::Running { done: None, total: None, note: &again },
                    "uncertain" => super::ops::Now::Failed(&unsure),
                    _ => super::ops::Now::Failed(&f.error),
                }).await;
                let (id, err, me) = (c.id, f.error.clone(), me.clone());
                let _ = state.store.write_async(move |conn| {
                    // Only while this pass still holds the claim: a row the
                    // sweep already called uncertain must not go back to
                    // queued, which would resend a post that may be live.
                    let n = conn.execute(
                        "UPDATE social_queue SET status = ?2, attempts = ?3, next_attempt_at = ?4, error = ?5, updated_at = ?6
                         WHERE id = ?1 AND status = 'publishing' AND COALESCE(claimed_by, '') = ?7",
                        rusqlite::params![id, status, attempts, next, err, social::now(), me],
                    )?;
                    if n == 0 {
                        tracing::warn!(job = "social-publish", id, verdict = "social_queue_finish_lost_claim", to = status,
                            "a publish attempt finished after its claim was taken; the row keeps the newer state");
                    }
                    Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
                }).await;
            }
        }
    }
    if !due.is_empty() {
        tracing::info!(job = "social-publish", measured = true, n_considered = due.len(), posted, retried, failed, uncertain, paced, "social queue pass");
    }
    json!({"measured": true, "n_considered": due.len(), "posted": posted, "retried": retried, "failed": failed, "uncertain": uncertain, "paced": paced})
}

/// Take one due row for this process. A row another pass already took is skipped.
async fn claim(state: &AppState, id: i64, me: &str) -> Option<Claimed> {
    let me = me.to_string();
    let at = social::now();
    let took = state
        .store
        .write_async(move |conn| {
            let n = conn.execute(
                "UPDATE social_queue SET status = 'publishing', claimed_at = ?2, claimed_by = ?3, updated_at = ?2 WHERE id = ?1 AND status = 'queued'",
                rusqlite::params![id, at, me],
            )?;
            Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
        })
        .await
        .ok()?;
    if !took.applied {
        return None;
    }
    let conn = state.store.read().ok()?;
    conn.query_row("SELECT draft, attempts, session FROM social_queue WHERE id = ?1", [id], |r| {
        Ok(Claimed {
            id,
            draft: serde_json::from_str(&r.get::<_, String>(0)?).unwrap_or_default(),
            attempts: r.get(1)?,
            session: r.get(2)?,
        })
    })
    .ok()
}

async fn record_posted(state: &AppState, c: &Claimed, p: Published) {
    let row = social::PostRow {
        platform: c.draft.platform.clone(),
        account: c.draft.account.clone(),
        post_id: p.post_id.clone(),
        url: p.url.clone(),
        caption: c.draft.caption.clone(),
        title: p.title.clone(),
        visibility: p.visibility.clone(),
        file: c.draft.file.clone(),
        session: c.session.clone(),
        origin: "queue".into(),
        posted_at: social::now(),
    };
    let ledger = social::insert_post(state, row).await;
    let (post_row, ledger_err) = match &ledger {
        Ok(id) => (Some(*id), None),
        Err(e) => {
            tracing::error!(job = "social-publish", id = c.id, post_id = %p.post_id, verdict = "social_post_unrecorded", error = %e, "posted but not recorded in the ledger");
            (None, Some(format!("posted, but the ledger write failed: {e}")))
        }
    };
    let notes = p.notes.join("; ");
    tracing::info!(job = "social-publish", id = c.id, platform = %c.draft.platform, post_id = %p.post_id, verdict = "social_queue_posted", "queued social post published");
    let (id, post_id, url) = (c.id, p.post_id, p.url);
    let notes = (!notes.is_empty()).then_some(notes);
    let _ = state.store.write_async(move |conn| {
        conn.execute(
            // Posted is the truth, so it also settles a row the sweep marked
            // uncertain; it never revives a cancelled or already-posted one.
            "UPDATE social_queue SET status = 'posted', post_row = ?2, post_id = ?3, url = ?4, error = ?5, notes = ?6, attempts = attempts + 1, updated_at = ?7
             WHERE id = ?1 AND status IN ('publishing', 'uncertain')",
            rusqlite::params![id, post_row, post_id, url, ledger_err, notes, social::now()],
        )?;
        Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
    }).await;
}

#[cfg(test)]
mod hold_tests {

    #[test]
    fn a_queued_post_keeps_its_own_copy_of_its_media() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("caller-temp");
        std::fs::create_dir_all(&src).unwrap();
        let (video, image) = (src.join("clip.mp4"), src.join("a.png"));
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(&image, b"image").unwrap();
        let dir = tmp.path().join("social-media").join("sg-1");
        let v = video.to_string_lossy().to_string();
        let drafts = vec![
            Draft { platform: "linkedin".into(), file: v.clone(), ..Default::default() },
            Draft { platform: "x".into(), file: v.clone(), files: vec![image.to_string_lossy().into()], ..Default::default() },
            Draft { platform: "devto".into(), ..Default::default() },
        ];
        let out = keep_media(&dir, drafts).unwrap();
        // The caller's folder is cleared, as a temp dir is while a post waits.
        std::fs::remove_dir_all(&src).unwrap();
        assert!(out[0].file.starts_with(dir.to_str().unwrap()), "{}", out[0].file);
        assert_eq!(out[0].file, out[1].file, "one source is kept once for the group");
        assert_eq!(std::fs::read(&out[0].file).unwrap(), b"video");
        assert_eq!(std::fs::read(&out[1].files[0]).unwrap(), b"image");
        assert_eq!(out[2].file, "", "a post with no media stays without");
        // Already kept: queued again from its copy, nothing moves.
        let again = keep_media(&dir, out.clone()).unwrap();
        assert_eq!(again[0].file, out[0].file);
        // A missing file is refused before anything is queued.
        let gone = vec![Draft { platform: "x".into(), file: v, ..Default::default() }];
        assert!(keep_media(&dir, gone).unwrap_err().contains("could not keep the media"));
    }

    use super::*;

    fn ctx(pairs: &'static [(&'static str, &'static str)]) -> SocialCtx {
        SocialCtx {
            env: std::sync::Arc::new(move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())),
            oauth_home: None,
            ..SocialCtx::live()
        }
    }

    fn draft(privacy: Option<&str>) -> Draft {
        Draft { platform: "x".into(), account: "ethan".into(), caption: "hello".into(), privacy: privacy.map(String::from), ..Default::default() }
    }

    /// Owner, 2026-12-13: a worker's post is queued, not held. With holding
    /// turned back on (AMUX_SOCIAL_HOLD_WORKER_POSTS=1), the 2026-11-25 rule
    /// applies: a worker's public post waits; the owner's own post, a private
    /// one, and anything while posting is private do not.
    #[test]
    fn only_a_workers_public_post_waits_for_the_owner() {
        let mut worker0 = HeaderMap::new();
        worker0.insert("x-amux-session", HeaderValue::from_static("gtm"));
        assert!(!needs_owner(&ctx(&[("AMUX_SOCIAL_PUBLIC", "1")]), &worker0, &[draft(None)]), "by default a worker's post is not held");
        let public = ctx(&[("AMUX_SOCIAL_PUBLIC", "1"), ("AMUX_SOCIAL_HOLD_WORKER_POSTS", "1")]);
        let mut worker = HeaderMap::new();
        worker.insert("x-amux-session", HeaderValue::from_static("gtm"));
        assert!(needs_owner(&public, &worker, &[draft(None)]));
        assert!(needs_owner(&public, &worker, &[draft(Some("private")), draft(Some("public"))]), "one public draft is enough");
        assert!(!needs_owner(&public, &worker, &[draft(Some("private"))]));
        assert!(!needs_owner(&public, &HeaderMap::new(), &[draft(None)]), "the owner's own post is not held");
        assert!(!needs_owner(&ctx(&[("AMUX_SOCIAL_HOLD_WORKER_POSTS", "1")]), &worker, &[draft(None)]), "with posting private nothing goes public");
    }
}

