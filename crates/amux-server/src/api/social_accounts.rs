//! Social accounts and each post's responsible worker (owner, 2026-12-21:
//! "make sure amux social supports any accounts as well as the responsible
//! worker").
//!
//! ACCOUNTS. `GET /api/social/accounts` lists every account amux can post as,
//! from every place one is named: the built-in ones, server.env (the
//! `AMUX_SOCIAL_<PLATFORM>_ACCOUNT` defaults, `AMUX_THREADS_PROFILE_<A>`,
//! `AMUX_TIKTOK_PROFILE_<A>`, `AMUX_X_<A>_HANDLE`/`_PROFILE`,
//! `AMUX_SOCIAL_LINKEDIN_PAGE_<A>`, and the NAMES of per-account API token
//! keys), connected YouTube brand channels, and the rows the owner adds in the
//! Social tab (`POST /api/social/accounts`, table `social_accounts`). Each one
//! carries its latest sign-in check (`social_account_checks`), or says it was
//! never checked. Only key names are read for token keys, never their values.
//!
//! A row added in the Social tab stands in for the env keys above
//! ([`with_registry`]), so every publisher resolves it exactly as it resolves
//! a server.env account; a key set in server.env wins over the row.
//!
//! `POST /api/social/accounts/check` opens the account the way its publisher
//! would (the API when it posts through one, else its browser profile, headed,
//! as a publish does) and reads who is signed in. [`gate`] refuses a post for
//! an account amux does not know, or one whose last check found it signed out,
//! when the post is queued rather than at its publish time.
//!
//! RESPONSIBLE WORKER. A queued post's `session` is the worker answerable for
//! it. The owner reassigns it (`POST /api/social/queue/{id}/assign`, recorded
//! in `social_queue_assignments`). [`notify_failures`] tells that worker once,
//! through amux's automated delivery path, when its post fails or may be live
//! (`notified_at` makes it once). Before this, a failure only emitted a
//! `social.post.failed` event, which reaches a worker only through a
//! subscription; queue row 159 (LinkedIn, 2026-12-21 08:30) failed and nobody
//! subscribed, so nobody was told.
//!
//! Verdicts: social_account_added, social_account_removed,
//! social_account_checked, social_account_unknown, social_account_signed_out,
//! social_queue_reassigned, social_failure_notified,
//! social_failure_notify_refused, social_failure_unowned.

use super::social::{self, SocialCtx};
use super::social_browser as sb;
use super::social_publish::Draft;
use super::AppState;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Platforms whose posts name an account. dev.to posts as the one API key.
pub const ACCOUNT_PLATFORMS: &[&str] = &["x", "linkedin", "instagram", "youtube", "tiktok", "threads"];

/// One account amux can post as, and every place that names it.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Account {
    pub platform: String,
    pub account: String,
    pub handle: String,
    pub profile: String,
    pub connector: String,
    pub page: String,
    /// "built in", "Social tab", or the server.env key that names it.
    pub sources: Vec<String>,
    /// Whether the owner added it in the Social tab (only those are removable).
    pub added: bool,
}

/// The latest sign-in check of one account.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Check {
    pub signed_in: Option<bool>,
    pub checked_at: i64,
    pub seen: String,
    pub detail: String,
    pub source: String,
}

/// How accounts compare: `credential()`'s slug, so `mixpeek-ai`, `MIXPEEK_AI`
/// and the env key suffix `MIXPEEK_AI` are one account.
pub fn slug(account: &str) -> String {
    account.trim().trim_start_matches('@').chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect()
}

/// The Threads and TikTok publishers' key suffix (`-` and `.` as `_`).
fn dotdash(account: &str) -> String {
    account.trim().trim_start_matches('@').to_ascii_uppercase().replace(['-', '.'], "_")
}

fn norm(s: &str) -> String {
    s.trim().trim_start_matches('@').to_ascii_lowercase()
}

fn registered(conn: &rusqlite::Connection) -> Vec<Account> {
    conn.prepare("SELECT platform, account, handle, profile, connector, page FROM social_accounts ORDER BY platform, account")
        .and_then(|mut st| {
            Ok(st
                .query_map([], |r| {
                    Ok(Account {
                        platform: r.get(0)?,
                        account: r.get(1)?,
                        handle: r.get(2)?,
                        profile: r.get(3)?,
                        connector: r.get(4)?,
                        page: r.get(5)?,
                        sources: vec!["Social tab".into()],
                        added: true,
                    })
                })?
                .flatten()
                .collect())
        })
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, measured = false, verdict = "social_accounts_unread", "Social-tab accounts could not be read; only server.env and built-in accounts are known");
            Vec::new()
        })
}

/// The config keys a Social-tab account stands in for.
pub fn overlay_keys(a: &Account) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut put = |k: String, v: &str| {
        if !v.trim().is_empty() {
            out.push((k, v.trim().to_string()));
        }
    };
    match a.platform.as_str() {
        "threads" | "tiktok" => {
            let p = a.platform.to_ascii_uppercase();
            put(format!("AMUX_{p}_PROFILE_{}", dotdash(&a.account)), &a.profile);
            put(format!("AMUX_{p}_HANDLE_{}", dotdash(&a.account)), &a.handle);
        }
        "x" => {
            put(format!("AMUX_X_{}_PROFILE", slug(&a.account)), &a.profile);
            put(format!("AMUX_X_{}_HANDLE", slug(&a.account)), &a.handle);
        }
        "linkedin" => put(format!("AMUX_SOCIAL_LINKEDIN_PAGE_{}", slug(&a.account)), &a.page),
        _ => {}
    }
    out
}

/// `ctx` with the Social-tab accounts answering for the env keys they stand
/// in for. A key set in server.env or the process environment wins.
pub(crate) fn with_registry(ctx: &SocialCtx, state: &AppState) -> SocialCtx {
    let rows = match state.store.read() {
        Ok(c) => registered(&c),
        Err(e) => {
            tracing::warn!(error = %e, measured = false, verdict = "social_accounts_unread", "social accounts could not be read; posting uses server.env only");
            return ctx.clone();
        }
    };
    let overlay: HashMap<String, String> = rows.iter().flat_map(overlay_keys).collect();
    if overlay.is_empty() {
        return ctx.clone();
    }
    let base = ctx.env.clone();
    SocialCtx {
        env: Arc::new(move |k| base(k).filter(|v| !v.trim().is_empty()).or_else(|| overlay.get(k).cloned())),
        ..ctx.clone()
    }
}

/// Every account amux can post as, merged by (platform, slug).
pub(crate) fn all_accounts(ctx: &SocialCtx, conn: &rusqlite::Connection) -> Vec<Account> {
    let mut m: BTreeMap<(String, String), Account> = BTreeMap::new();
    let mut add = |platform: &str, account: &str, source: String, set: &dyn Fn(&mut Account)| {
        if account.trim().is_empty() || !ACCOUNT_PLATFORMS.contains(&platform) {
            return;
        }
        let e = m.entry((platform.to_string(), slug(account))).or_insert_with(|| Account {
            platform: platform.to_string(),
            account: norm(account),
            ..Default::default()
        });
        if !e.sources.contains(&source) {
            e.sources.push(source);
        }
        set(e);
    };
    let built = "built in".to_string();
    add("linkedin", "ethan", built.clone(), &|a| a.profile = sb::PROFILE.into());
    add("linkedin", "amux", built.clone(), &|a| {
        a.profile = sb::PROFILE.into();
        a.page = "146906104|amux".into();
    });
    add("x", "ethan", built.clone(), &|a| {
        a.profile = sb::PROFILE.into();
        a.handle = "ethansteininger".into();
    });
    add("threads", "mixpeek", built.clone(), &|a| {
        a.profile = sb::PROFILE.into();
        a.handle = "mixpeekai".into();
    });
    add("tiktok", "mixpeek", built, &|a| {
        a.profile = sb::PROFILE.into();
        a.handle = "mixpeek".into();
    });
    let val = |k: &str| social::env_val(ctx, k).unwrap_or_default();
    for name in (ctx.env_names)() {
        let src = format!("server.env {name}");
        if let Some(p) = name.strip_prefix("AMUX_SOCIAL_").and_then(|r| r.strip_suffix("_ACCOUNT")) {
            let p = p.to_ascii_lowercase();
            let v = val(&name);
            let v = social::account_for(ctx, &p, Some(&v)).unwrap_or(v);
            add(&p, &v, src, &|_| {});
        } else if let Some(s) = name.strip_prefix("AMUX_THREADS_PROFILE_") {
            let v = val(&name);
            add("threads", s, src, &|a| a.profile = v.clone());
        } else if let Some(s) = name.strip_prefix("AMUX_TIKTOK_PROFILE_") {
            let v = val(&name);
            add("tiktok", s, src, &|a| a.profile = v.clone());
        } else if let Some(s) = name.strip_prefix("AMUX_X_").and_then(|r| r.strip_suffix("_HANDLE")) {
            let v = val(&name);
            add("x", s, src, &|a| a.handle = norm(&v));
        } else if let Some(s) = name.strip_prefix("AMUX_X_").and_then(|r| r.strip_suffix("_PROFILE")) {
            let v = val(&name);
            add("x", s, src, &|a| a.profile = v.clone());
        } else if let Some(s) = name.strip_prefix("AMUX_SOCIAL_LINKEDIN_PAGE_") {
            let v = val(&name);
            add("linkedin", s, src, &|a| a.page = v.clone());
        } else {
            // Per-account API tokens: the key NAME says the account; the value
            // is never read here.
            for (prefix, platform) in [("X_ACCESS_TOKEN_", "x"), ("LINKEDIN_ACCESS_TOKEN_", "linkedin"), ("INSTAGRAM_ACCESS_TOKEN_", "instagram")] {
                if let Some(s) = name.strip_prefix(prefix) {
                    let api = format!("{platform} API token");
                    add(platform, s, src.clone(), &|a| a.connector = api.clone());
                }
            }
        }
    }
    // Connected YouTube brand channels: the file names under the google
    // connector folder, never their contents.
    if let Some(home) = &ctx.oauth_home {
        if let Ok(rd) = std::fs::read_dir(home.join("connectors").join("google")) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if let Some(stem) = n.strip_suffix(".json") {
                    if crate::integrations::oauth_store::is_youtube_brand(stem) {
                        add("youtube", stem, "connected YouTube channel".into(), &|a| a.connector = "google-youtube".into());
                    }
                }
            }
        }
    }
    // The amux X account keeps its default profile.
    if let Some(a) = m.get_mut(&("x".to_string(), "AMUX".to_string())) {
        if a.profile.is_empty() {
            a.profile = "amux-x".into();
        }
    }
    for r in registered(conn) {
        let key = (r.platform.clone(), slug(&r.account));
        let e = m.entry(key).or_insert_with(|| Account { platform: r.platform.clone(), account: r.account.clone(), ..Default::default() });
        e.account = r.account.clone();
        e.added = true;
        e.sources.push("Social tab".into());
        for (dst, src) in [(&mut e.handle, &r.handle), (&mut e.profile, &r.profile), (&mut e.connector, &r.connector), (&mut e.page, &r.page)] {
            if dst.is_empty() {
                *dst = src.clone();
            }
        }
    }
    m.into_values().collect()
}

fn checks(conn: &rusqlite::Connection) -> HashMap<(String, String), Check> {
    conn.prepare("SELECT platform, account, checked_at, signed_in, seen, detail, source FROM social_account_checks")
        .and_then(|mut st| {
            Ok(st
                .query_map([], |r| {
                    let signed: Option<i64> = r.get(3)?;
                    Ok((
                        (r.get::<_, String>(0)?, slug(&r.get::<_, String>(1)?)),
                        Check { signed_in: signed.map(|v| v != 0), checked_at: r.get(2)?, seen: r.get(4)?, detail: r.get(5)?, source: r.get(6)? },
                    ))
                })?
                .flatten()
                .collect())
        })
        .unwrap_or_default()
}

/// Store an account's latest sign-in check.
pub(crate) async fn record_check(state: &AppState, platform: &str, account: &str, c: &Check) {
    let (p, a, c2) = (platform.to_string(), slug(account), c.clone());
    let r = state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO social_account_checks (platform, account, checked_at, signed_in, seen, detail, source) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(platform, account) DO UPDATE SET checked_at = ?3, signed_in = ?4, seen = ?5, detail = ?6, source = ?7",
                rusqlite::params![p, a, c2.checked_at, c2.signed_in.map(i64::from), c2.seen, c2.detail, c2.source],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    if let Err(e) = r {
        tracing::warn!(platform, account, error = %e, verdict = "social_account_check_unrecorded", "an account check was not stored");
    }
    tracing::info!(platform, account, signed_in = ?c.signed_in, measured = c.signed_in.is_some(), n_considered = 1, source = %c.source,
        verdict = "social_account_checked", "{}", c.detail);
}

fn signin_json(c: Option<&Check>) -> Value {
    match c {
        None => json!({"state": "unchecked", "measured": false, "detail": "never checked"}),
        Some(c) => json!({
            "state": match c.signed_in { Some(true) => "signed_in", Some(false) => "signed_out", None => "unmeasured" },
            "measured": c.signed_in.is_some(), "checked_at": c.checked_at, "seen": c.seen, "detail": c.detail, "source": c.source,
        }),
    }
}

fn platform_label(p: &str) -> String {
    match p {
        "x" => "X".into(),
        "linkedin" => "LinkedIn".into(),
        "youtube" => "YouTube".into(),
        "tiktok" => "TikTok".into(),
        other => {
            let mut c = other.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        }
    }
}

/// Refuse, when a post is queued, a draft whose account amux does not know or
/// whose last check found it signed out. Runs after each publisher's own check.
pub(crate) fn gate(ctx: &SocialCtx, conn: &rusqlite::Connection, drafts: &[Draft]) -> Result<(), Response> {
    if !drafts.iter().any(|d| ACCOUNT_PLATFORMS.contains(&d.platform.as_str())) {
        return Ok(());
    }
    let known = all_accounts(ctx, conn);
    let seen = checks(conn);
    for d in drafts.iter().filter(|d| ACCOUNT_PLATFORMS.contains(&d.platform.as_str())) {
        let key = (d.platform.clone(), slug(&d.account));
        let label = platform_label(&d.platform);
        if !known.iter().any(|a| a.platform == d.platform && slug(&a.account) == key.1) {
            let names: Vec<String> = known.iter().filter(|a| a.platform == d.platform).map(|a| a.account.clone()).collect();
            tracing::warn!(platform = %d.platform, account = %d.account, measured = true, n_considered = known.len(), verdict = "social_account_unknown",
                "a post named an account amux does not know; refused when queued");
            let error = format!(
                "{label} account {:?} is not one amux knows. Add it in the Social tab (Add account: its handle, and the browser profile or connector it posts through), or use {}",
                d.account,
                if names.is_empty() { "an account added there".to_string() } else { format!("one of: {}", names.join(", ")) }
            );
            return Err((StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": error, "platform": d.platform, "account": d.account,
                "refusal": "unknown_account", "known": names, "fix": "Social tab: Add account"}))).into_response());
        }
        if let Some(c) = seen.get(&key).filter(|c| c.signed_in == Some(false)) {
            tracing::warn!(platform = %d.platform, account = %d.account, checked_at = c.checked_at, measured = true, n_considered = 1, verdict = "social_account_signed_out",
                "a post named an account its last check found signed out; refused when queued");
            let error = format!(
                "{label} account {:?} was signed out when last checked ({}): {}. Sign it in, then press Check on it in the Social tab",
                d.account, c.source, c.detail
            );
            return Err((StatusCode::CONFLICT, Json(json!({"ok": false, "error": error, "platform": d.platform, "account": d.account,
                "refusal": "signed_out", "checked_at": c.checked_at, "fix": "sign it in, then Social tab: Check"}))).into_response());
        }
    }
    Ok(())
}

// ── Routes ────────────────────────────────────────────────────────────────

/// Only a person changes who amux posts as or who answers for a post; the
/// result names who did it.
pub(crate) fn person(headers: &HeaderMap, what: &'static str) -> Result<String, Response> {
    if let Some(w) = crate::api::capabilities::acting_worker(&crate::config::amux_home(), headers) {
        return Err(social::err(StatusCode::FORBIDDEN, format!("{w} is a worker; only the owner can {}", what.replace('_', " "))));
    }
    match crate::api::human_proof::check(headers, what) {
        crate::api::human_proof::Verdict::Refused => Err(crate::api::human_proof::refusal(what)),
        crate::api::human_proof::Verdict::Proven(p) => Ok(p.actor()),
        crate::api::human_proof::Verdict::Unproven => Ok("owner (unproven)".to_string()),
    }
}

pub async fn list_route(State(state): State<AppState>, Extension(ctx): Extension<Arc<SocialCtx>>) -> Response {
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"measured": false, "why_unmeasured": e.to_string()}))).into_response(),
    };
    let ctx = with_registry(&ctx, &state);
    let all = all_accounts(&ctx, &conn);
    let seen = checks(&conn);
    let rows: Vec<Value> = all
        .iter()
        .map(|a| {
            let mut v = serde_json::to_value(a).unwrap_or_default();
            v["signin"] = signin_json(seen.get(&(a.platform.clone(), slug(&a.account))));
            v
        })
        .collect();
    let checked = rows.iter().filter(|r| r["signin"]["measured"] == json!(true)).count();
    Json(json!({"measured": true, "n_considered": rows.len(), "n_checked": checked, "accounts": rows,
        "platforms": ACCOUNT_PLATFORMS})).into_response()
}

#[derive(Deserialize)]
pub struct AddBody {
    platform: String,
    account: String,
    #[serde(default)]
    handle: String,
    #[serde(default)]
    profile: String,
    #[serde(default)]
    connector: String,
    #[serde(default)]
    page: String,
}

fn bad(msg: impl Into<String>) -> Response {
    social::err(StatusCode::BAD_REQUEST, msg)
}

/// What an added account must carry for its platform's publisher to post as it.
fn validate(ctx: &SocialCtx, b: &AddBody) -> Result<Account, Response> {
    let platform = b.platform.trim().to_ascii_lowercase();
    if !ACCOUNT_PLATFORMS.contains(&platform.as_str()) {
        return Err(bad(format!("platform is one of {}", ACCOUNT_PLATFORMS.join(", "))));
    }
    let account = norm(&b.account);
    if account.is_empty() || account.len() > 80 || !account.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '@')) {
        return Err(bad("account is the name posts use for it: letters, digits, . - _ @, at most 80"));
    }
    let handle = norm(&b.handle);
    if !handle.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err(bad("handle is the platform username, without the @"));
    }
    let profile = b.profile.trim().to_string();
    let connector = b.connector.trim().to_string();
    let page = b.page.trim().to_string();
    let browser = matches!(platform.as_str(), "x" | "threads" | "tiktok");
    if browser && handle.is_empty() {
        return Err(bad(format!("a {} account needs the handle it must be signed in as", platform_label(&platform))));
    }
    if matches!(platform.as_str(), "threads" | "tiktok") && profile.is_empty() {
        return Err(bad(format!("{} posts through a signed-in browser profile: pick one", platform_label(&platform))));
    }
    if platform == "x" && profile.is_empty() && connector.is_empty() {
        return Err(bad("an X account posts through a signed-in browser profile or the X API token: pick one"));
    }
    if platform == "linkedin" {
        if sb::page_spec(&page).is_none() {
            return Err(bad("a LinkedIn account is a company page: page is <page id>|<the page name its composer shows>, like 12345|Acme"));
        }
        if !profile.is_empty() && profile != sb::PROFILE {
            return Err(bad(format!("LinkedIn pages post through the `{}` profile, which administers them; leave profile empty", sb::PROFILE)));
        }
    }
    if matches!(platform.as_str(), "youtube" | "instagram") && connector.is_empty() {
        return Err(bad(format!("{} posts through its connector: name it (google-youtube or instagram)", platform_label(&platform))));
    }
    if !profile.is_empty() {
        if let Some(home) = &ctx.oauth_home {
            let names: Vec<String> = crate::integrations::browser::list_profiles(home, false).into_iter().map(|p| p.name).collect();
            if !names.iter().any(|n| n == &profile) {
                return Err(bad(format!("no saved browser profile named {profile:?}; saved: {}", names.join(", "))));
            }
        }
    }
    Ok(Account { platform, account, handle, profile, connector, page, sources: vec!["Social tab".into()], added: true })
}

pub async fn add_route(State(state): State<AppState>, Extension(ctx): Extension<Arc<SocialCtx>>, headers: HeaderMap, Json(b): Json<AddBody>) -> Response {
    let by = match person(&headers, "add_social_accounts") {
        Ok(p) => p,
        Err(r) => return r,
    };
    let a = match validate(&ctx, &b) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let (w, by2, at) = (a.clone(), by.clone(), social::now());
    let r = state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO social_accounts (platform, account, handle, profile, connector, page, added_by, added_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
                 ON CONFLICT(platform, account) DO UPDATE SET handle = ?3, profile = ?4, connector = ?5, page = ?6, added_by = ?7, updated_at = ?8",
                rusqlite::params![w.platform, w.account, w.handle, w.profile, w.connector, w.page, by2, at],
            )?;
            // What was checked was the account's old setup.
            conn.execute("DELETE FROM social_account_checks WHERE platform = ?1 AND account = ?2", rusqlite::params![w.platform, slug(&w.account)])?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    if let Err(e) = r {
        return social::err(StatusCode::INTERNAL_SERVER_ERROR, format!("account not saved: {e}"));
    }
    tracing::info!(platform = %a.platform, account = %a.account, handle = %a.handle, profile = %a.profile, connector = %a.connector, by = %by,
        measured = true, n_considered = 1, verdict = "social_account_added", "a social account was added in the Social tab");
    (StatusCode::CREATED, Json(json!({"ok": true, "account": a, "next": "press Check to see that it is signed in as its handle"}))).into_response()
}

pub async fn remove_route(State(state): State<AppState>, headers: HeaderMap, Path((platform, account)): Path<(String, String)>) -> Response {
    let by = match person(&headers, "remove_social_accounts") {
        Ok(p) => p,
        Err(r) => return r,
    };
    let (p, a) = (platform.clone(), norm(&account));
    let r = state
        .store
        .write_async(move |conn| {
            let n = conn.execute("DELETE FROM social_accounts WHERE platform = ?1 AND account = ?2", rusqlite::params![p, a])?;
            if n > 0 {
                conn.execute("DELETE FROM social_account_checks WHERE platform = ?1 AND account = ?2", rusqlite::params![p, slug(&a)])?;
            }
            Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
        })
        .await;
    match r {
        Ok(o) if o.applied => {
            tracing::info!(%platform, %account, by = %by, measured = true, n_considered = 1, verdict = "social_account_removed", "a Social-tab account was removed");
            Json(json!({"ok": true})).into_response()
        }
        Ok(_) => social::err(StatusCode::NOT_FOUND, "no account added in the Social tab by that name; server.env and built-in accounts are changed there"),
        Err(e) => social::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
pub struct CheckBody {
    platform: String,
    account: String,
}

pub async fn check_route(State(state): State<AppState>, Extension(ctx): Extension<Arc<SocialCtx>>, headers: HeaderMap, Json(b): Json<CheckBody>) -> Response {
    let ctx = with_registry(&ctx, &state);
    let found = match state.store.read() {
        Ok(c) => all_accounts(&ctx, &c).into_iter().find(|a| a.platform == b.platform.trim() && slug(&a.account) == slug(&b.account)),
        Err(e) => return social::err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    };
    let Some(a) = found else {
        return social::err(StatusCode::NOT_FOUND, format!("{} account {:?} is not one amux knows; add it first", platform_label(&b.platform), b.account));
    };
    let c = probe(&ctx, &state, headers, &a).await;
    record_check(&state, &a.platform, &a.account, &c).await;
    Json(json!({"ok": true, "platform": a.platform, "account": a.account, "signin": signin_json(Some(&c))})).into_response()
}

fn checked(signed_in: Option<bool>, seen: &str, detail: impl Into<String>) -> Check {
    Check { signed_in, checked_at: social::now(), seen: seen.to_string(), detail: detail.into(), source: "check".into() }
}

/// Compare who a platform says is signed in with who must be.
fn compare(platform: &str, want: &str, who: &str) -> Check {
    let (want, who) = (norm(want), norm(who));
    if who.is_empty() {
        return checked(Some(false), "", format!("{} showed no one signed in as @{want}: signed out, or signed in as someone else", platform_label(platform)));
    }
    if who == want {
        checked(Some(true), &who, format!("signed in as @{who}"))
    } else {
        checked(Some(false), &who, format!("signed in as @{who}, not @{want}"))
    }
}

async fn http_json(req: reqwest::RequestBuilder) -> Result<(u16, Value), String> {
    let r = req.send().await.map_err(|e| e.to_string())?;
    let status = r.status().as_u16();
    Ok((status, r.json().await.unwrap_or_default()))
}

/// A refused token is a sign-out; anything else that went wrong is unmeasured.
/// A 403 is a missing scope or a spent quota, and calling that signed out
/// would refuse the account's next posts.
fn api_refused(platform: &str, status: u16, what: &str) -> Check {
    if status == 401 {
        checked(Some(false), "", format!("{} refused the account's token for {what} (HTTP {status}): reconnect it", platform_label(platform)))
    } else {
        checked(None, "", format!("{} answered HTTP {status} to {what}; could not tell who is signed in", platform_label(platform)))
    }
}

/// Who an API token belongs to, against the account's handle. An account named
/// only in server.env has a nickname and no handle ("amux" posts as @amux_io),
/// so it is signed in as whoever the token says, and the check says that no
/// handle was compared.
fn token_owner(platform: &str, handle: &str, who: &str) -> Check {
    if handle.is_empty() && !who.is_empty() {
        let who = norm(who);
        return checked(Some(true), &who, format!("signed in as @{who}; no handle is set to compare it with"));
    }
    if who.is_empty() {
        return checked(None, "", format!("{} did not say who the token belongs to", platform_label(platform)));
    }
    compare(platform, handle, who)
}

/// See who an account is signed in as, the way its publisher would post.
async fn probe(ctx: &SocialCtx, state: &AppState, headers: HeaderMap, a: &Account) -> Check {
    let want = if a.handle.is_empty() { a.account.clone() } else { a.handle.clone() };
    let api = matches!(super::social_native::backend_for(ctx, &a.platform, &a.account), Some(super::social_native::Backend::Api));
    match a.platform.as_str() {
        "youtube" => match (ctx.read_token)(state.clone(), headers, a.account.clone()).await {
            Err(e) => {
                let why = e["mint"]["detail"].as_str().or(e["mint"]["error"].as_str()).unwrap_or("the connector refused");
                let refused = matches!(e["http_status"].as_u64(), Some(400 | 401 | 403 | 404 | 409));
                checked(refused.then_some(false), "", format!("no YouTube token for this account: {why}"))
            }
            Ok(t) => match http_json(ctx.http.get(format!("{}/channels?part=snippet&mine=true", ctx.youtube_api)).bearer_auth(t)).await {
                Err(e) => checked(None, "", format!("YouTube did not answer: {e}")),
                Ok((200, v)) => match v["items"][0]["snippet"].as_object() {
                    Some(s) => {
                        let seen = s.get("customUrl").or(s.get("title")).and_then(Value::as_str).unwrap_or("");
                        token_owner("youtube", &a.handle, seen)
                    }
                    None => checked(Some(false), "", "the account's token has no YouTube channel"),
                },
                Ok((s, _)) => api_refused("youtube", s, "its channel"),
            },
        },
        "instagram" => match social::credential(ctx, "INSTAGRAM_ACCESS_TOKEN", &a.account) {
            None => checked(Some(false), "", "no Instagram token for this account (connect it in the instagram connector)"),
            Some(t) => match http_json(ctx.http.get(format!("{}/me?fields=username", ctx.instagram_api)).bearer_auth(t)).await {
                Err(e) => checked(None, "", format!("Instagram did not answer: {e}")),
                Ok((200, v)) => token_owner("instagram", &a.handle, v["username"].as_str().unwrap_or("")),
                Ok((s, _)) => api_refused("instagram", s, "its profile"),
            },
        },
        "x" if api => match social::credential(ctx, "X_ACCESS_TOKEN", &a.account) {
            None => checked(Some(false), "", "no X token for this account"),
            Some(t) => match http_json(ctx.http.get(format!("{}/users/me", ctx.x_api)).bearer_auth(t)).await {
                Err(e) => checked(None, "", format!("X did not answer: {e}")),
                Ok((200, v)) => token_owner("x", &a.handle, v["data"]["username"].as_str().unwrap_or("")),
                Ok((s, _)) => api_refused("x", s, "users/me"),
            },
        },
        "linkedin" if api => match social::credential(ctx, "LINKEDIN_ACCESS_TOKEN", &a.account) {
            None => checked(Some(false), "", "no LinkedIn token for this account"),
            Some(t) => match http_json(ctx.http.get(format!("{}/v2/userinfo", ctx.linkedin_api)).bearer_auth(t)).await {
                Err(e) => checked(None, "", format!("LinkedIn did not answer: {e}")),
                Ok((200, v)) => {
                    let who = v["name"].as_str().unwrap_or("");
                    checked(Some(true), who, format!("the token is signed in as {who}; LinkedIn gives a name, so no handle was compared"))
                }
                Ok((s, _)) => api_refused("linkedin", s, "userinfo"),
            },
        },
        "x" => match sb::x_account(ctx, &a.account) {
            Err(f) => checked(Some(false), "", f.error),
            Ok(x) => browser_probe(state, "x", &x.profile, &x.handle, "https://x.com/home",
                "!!document.querySelector('a[data-testid=AppTabBar_Profile_Link]')",
                "(document.querySelector('a[data-testid=AppTabBar_Profile_Link]')?.getAttribute('href')||'').replace(/^\\//,'').toLowerCase()".into(), false).await,
        },
        "threads" => match super::social_threads::browser_account(ctx, &a.account) {
            Err(f) => checked(Some(false), "", f.error),
            Ok((profile, user)) => {
                let js = format!("document.querySelector('a[href=\"/@{user}\"]')?{}:''", json!(user));
                browser_probe(state, "threads", &profile, &user, "https://www.threads.com/", "!!document.querySelector('a[href^=\"/@\"]')", js, false).await
            }
        },
        "tiktok" => match super::social_tiktok::browser_account(ctx, &a.account) {
            Err(f) => checked(Some(false), "", f.error),
            Ok((profile, user)) => browser_probe(state, "tiktok", &profile, &user, "https://www.tiktok.com/", "document.readyState==='complete'",
                "fetch('/passport/web/account/info/?aid=1988',{credentials:'include'}).then(r=>r.json()).then(j=>((j&&j.data&&j.data.username)||'').toLowerCase())".into(), false).await,
        },
        "linkedin" => match sb::linkedin_probe(ctx, &a.account) {
            None => checked(Some(false), "", "not a LinkedIn page amux knows"),
            Some((url, ready, identity)) => {
                let js = format!("({identity})?{}:''", json!(want));
                browser_probe(state, "linkedin", sb::PROFILE, &want, &url, &ready, js, true).await
            }
        },
        other => checked(None, "", format!("amux has no sign-in check for {other} yet")),
    }
}

/// Open `url` in `profile` as a publish would (headed, joining a browser the
/// profile already has open), wait for `ready`, and read who is signed in.
/// Nothing is typed. `composer` closes the composer the page opened.
#[allow(clippy::too_many_arguments)]
async fn browser_probe(state: &AppState, platform: &str, profile: &str, want: &str, url: &str, ready: &str, who_js: String, composer: bool) -> Check {
    let _one = sb::PUBLISHING.lock().await;
    if let Err((status, e)) = super::browser::drive_status(state, sb::SESSION, "start", sb::start_body(profile, url)).await {
        return checked(None, "", format!("could not open the `{profile}` browser profile (HTTP {status}): {e}"));
    }
    let result = async {
        super::browser::drive(state, sb::SESSION, "navigate", json!({"url": url})).await?;
        let ok = sb::until_in(state, sb::SESSION, ready, 30).await?;
        let at = sb::landed(state).await;
        if sb::signin_wall(&at) {
            return Ok(checked(Some(false), "", format!("{} sent the `{profile}` profile to its sign-in page ({at})", platform_label(platform))));
        }
        if !ok {
            return Ok(checked(None, "", format!("the page did not show who is signed in within 30 s (it was at {at})")));
        }
        let who = sb::eval_in(state, sb::SESSION, &who_js).await?;
        Ok::<Check, String>(compare(platform, want, who.as_str().unwrap_or("")))
    }
    .await;
    if composer {
        sb::discard(state).await;
    }
    sb::release(state).await;
    let mut c = result.unwrap_or_else(|e| checked(None, "", format!("the browser stopped answering: {e}")));
    c.detail = format!("{} (profile `{profile}`)", c.detail);
    c
}

// ── Responsible worker ──────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct AssignBody {
    session: String,
    #[serde(default)]
    reason: Option<String>,
}

pub async fn assign_route(State(state): State<AppState>, Extension(ctx): Extension<Arc<SocialCtx>>, headers: HeaderMap, Path(id): Path<i64>, Json(b): Json<AssignBody>) -> Response {
    let by = match person(&headers, "reassign_social_posts") {
        Ok(p) => p,
        Err(r) => return r,
    };
    let to = b.session.trim().to_string();
    if let Some(why) = (ctx.worker_check)(&to) {
        return bad(format!("not reassigned: {why}"));
    }
    let reason = b.reason.unwrap_or_default();
    let (t, by2, at) = (to.clone(), by.clone(), social::now());
    let from = Arc::new(std::sync::Mutex::new(None::<String>));
    let fw = from.clone();
    let r = state
        .store
        .write_async(move |conn| {
            let cur: Option<String> = conn
                .query_row("SELECT session FROM social_queue WHERE id = ?1", [id], |r| r.get(0))
                .map(Some)
                .or_else(|e| if matches!(e, rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })?;
            let Some(cur) = cur else {
                return Ok(crate::db::WriteOutcome { applied: false, events: vec![] });
            };
            *fw.lock().unwrap_or_else(|e| e.into_inner()) = Some(cur.clone());
            if cur == t {
                return Ok(crate::db::WriteOutcome { applied: true, events: vec![] });
            }
            // A failed post the new worker has not heard about is told to it.
            conn.execute(
                "UPDATE social_queue SET session = ?2, updated_at = ?3,
                   notified_at = CASE WHEN status IN ('failed', 'uncertain') THEN NULL ELSE notified_at END,
                   notify_note = CASE WHEN status IN ('failed', 'uncertain') THEN NULL ELSE notify_note END
                 WHERE id = ?1",
                rusqlite::params![id, t, at],
            )?;
            conn.execute(
                "INSERT INTO social_queue_assignments (queue_id, from_session, to_session, by, reason, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![id, cur, t, by2, reason, at],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    match r {
        Err(e) => return social::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Ok(o) if !o.applied => return social::err(StatusCode::NOT_FOUND, format!("no queued post {id}")),
        Ok(_) => {}
    }
    let from = from.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default();
    tracing::info!(id, from = %from, to = %to, by = %by, measured = true, n_considered = 1, verdict = "social_queue_reassigned",
        "the owner reassigned a social post's responsible worker");
    let row = state.store.read().ok().and_then(|c| super::social_publish::queue_row(&c, id));
    Json(json!({"ok": true, "from": from, "to": to, "by": by, "row": row})).into_response()
}

/// Tell each failed or uncertain post's responsible worker, once. Rows are
/// claimed (`notified_at`) before the send, so a crash between them loses a
/// message rather than repeating it; the row's `notify_note` says which. A
/// refused delivery (the worker sat on a permission dialog) is tried again
/// every 10 minutes for a day, and so is one a stopped server claimed and never
/// noted (at worst that worker hears twice, rather than never).
pub(crate) async fn notify_failures(ctx: &SocialCtx, state: &AppState) -> Value {
    let at = social::now();
    let claimed = Arc::new(std::sync::Mutex::new(Vec::<(i64, String, String, String, String, String)>::new()));
    let cw = claimed.clone();
    let r = state
        .store
        .write_async(move |conn| {
            let rows: Vec<(i64, String, String, String, String, String)> = conn
                .prepare(
                    "SELECT id, platform, account, session, status, COALESCE(error, '') FROM social_queue
                     WHERE status IN ('failed', 'uncertain')
                       AND (notified_at IS NULL
                            OR (notified_at BETWEEN 1 AND ?1 - 600 AND updated_at > ?1 - 86400
                                AND (notify_note IS NULL OR notify_note LIKE 'not delivered%')))
                     ORDER BY id LIMIT 100",
                )?
                .query_map([at], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
                .flatten()
                .collect();
            for row in &rows {
                conn.execute("UPDATE social_queue SET notified_at = ?2 WHERE id = ?1", rusqlite::params![row.0, at])?;
            }
            let n = rows.len();
            *cw.lock().unwrap_or_else(|e| e.into_inner()) = rows;
            Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
        })
        .await;
    if let Err(e) = r {
        tracing::warn!(error = %e, measured = false, verdict = "social_failure_notify_unread", "failed posts could not be read to tell their workers");
        return json!({"measured": false, "why_unmeasured": e.to_string()});
    }
    let rows = claimed.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut by_worker: BTreeMap<String, Vec<(i64, String, String, String, String)>> = BTreeMap::new();
    for (id, platform, account, session, status, error) in rows.iter().cloned() {
        by_worker.entry(session).or_default().push((id, platform, account, status, error));
    }
    let (mut told, mut refused, mut unowned) = (0usize, 0usize, 0usize);
    for (worker, posts) in by_worker {
        let ids: Vec<i64> = posts.iter().map(|p| p.0).collect();
        let note = if worker.trim().is_empty() {
            unowned += posts.len();
            tracing::info!(ids = ?ids, measured = true, n_considered = posts.len(), verdict = "social_failure_unowned",
                "a failed social post has no responsible worker; it shows in the Social tab only");
            "no responsible worker: shown in the Social tab only".to_string()
        } else {
            let text = failure_text(&posts);
            let guard = format!("social-failure:{}", ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(","));
            let (ok, msg) = (ctx.notify)(state.clone(), worker.clone(), text, guard).await;
            let msg: String = msg.chars().take(200).collect();
            if ok {
                told += posts.len();
                tracing::info!(worker = %worker, ids = ?ids, measured = true, n_considered = posts.len(), verdict = "social_failure_notified",
                    "told the responsible worker its social post did not publish");
                format!("told {worker}: {msg}")
            } else {
                refused += posts.len();
                tracing::warn!(worker = %worker, ids = ?ids, reason = %msg, measured = true, n_considered = posts.len(), verdict = "social_failure_notify_refused",
                    "the responsible worker could not be told its social post did not publish");
                format!("not delivered to {worker}: {msg}")
            }
        };
        let w = state
            .store
            .write_async(move |conn| {
                for id in &ids {
                    conn.execute("UPDATE social_queue SET notify_note = ?2 WHERE id = ?1", rusqlite::params![id, note])?;
                }
                Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
            })
            .await;
        if let Err(e) = w {
            tracing::warn!(error = %e, verdict = "social_failure_note_unrecorded", "whether a worker was told of a failed post was not stored");
        }
    }
    json!({"measured": true, "n_considered": rows.len(), "told": told, "refused": refused, "unowned": unowned})
}

fn failure_text(posts: &[(i64, String, String, String, String)]) -> String {
    let mut t = String::from(if posts.len() == 1 { "A social post you queued did not publish:\n" } else { "Social posts you queued did not publish:\n" });
    for (id, platform, account, status, error) in posts {
        let what = if status == "uncertain" { "may be live, unconfirmed" } else { "failed" };
        let who = if account.is_empty() { String::new() } else { format!(" as {account}") };
        t.push_str(&format!("- Queue post {id}, {}{who}: {what}. {}\n", platform_label(platform), error.trim()));
    }
    t.push_str(
        "Fix the cause, then POST /api/social/queue/<id>/reschedule {\"scheduled_at\":\"now\"}, or /cancel it. \
         An uncertain post may already be live: check the platform before resending. GET /api/social/queue?status=failed lists them.",
    );
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_social_tab_account_stands_in_for_the_keys_its_publisher_reads() {
        let a = Account { platform: "threads".into(), account: "acme-co".into(), handle: "acmehq".into(), profile: "acme-th".into(), ..Default::default() };
        assert_eq!(overlay_keys(&a), [
            ("AMUX_THREADS_PROFILE_ACME_CO".to_string(), "acme-th".to_string()),
            ("AMUX_THREADS_HANDLE_ACME_CO".to_string(), "acmehq".to_string()),
        ]);
        let a = Account { platform: "linkedin".into(), account: "acme".into(), page: "5|Acme".into(), ..Default::default() };
        assert_eq!(overlay_keys(&a), [("AMUX_SOCIAL_LINKEDIN_PAGE_ACME".to_string(), "5|Acme".to_string())]);
        assert_eq!(slug("@mixpeek-ai"), slug("MIXPEEK_AI"));
    }

    /// Only a measured sign-out refuses posts, so nothing else may read as one.
    #[test]
    fn a_nickname_a_quota_and_an_outage_are_not_sign_outs() {
        let c = token_owner("instagram", "", "amux_io");
        assert_eq!((c.signed_in, c.seen.as_str()), (Some(true), "amux_io"), "\"amux\" is a nickname: {}", c.detail);
        assert_eq!(token_owner("instagram", "amux_io", "other").signed_in, Some(false));
        assert_eq!(token_owner("youtube", "amuxhq", "@AmuxHQ").signed_in, Some(true));
        assert_eq!(token_owner("x", "amuxhq", "").signed_in, None);
        assert_eq!(api_refused("x", 401, "users/me").signed_in, Some(false));
        for s in [403, 429, 500] {
            assert_eq!(api_refused("x", s, "users/me").signed_in, None, "HTTP {s}");
        }
    }

    /// The accounts queued posts named on 2026-12-21 stay accepted with the
    /// server.env key names that machine had.
    #[test]
    fn every_account_in_use_before_the_gate_is_known() {
        let home = tempfile::tempdir().unwrap();
        let google = home.path().join("connectors").join("google");
        std::fs::create_dir_all(&google).unwrap();
        std::fs::write(google.join("mixpeek@youtube.brand.json"), "{}").unwrap();
        let mut ctx = SocialCtx::fake("http://127.0.0.1:9", "t", &[
            ("AMUX_SOCIAL_YOUTUBE_ACCOUNT", "hello@amux.io"), ("AMUX_X_AMUX_HANDLE", "amuxhq"), ("X_ACCESS_TOKEN_MIXPEEK", "t"),
            ("AMUX_SOCIAL_LINKEDIN_PAGE_MIXPEEK", "1|Mixpeek"), ("INSTAGRAM_ACCESS_TOKEN_MIXPEEK", "t"), ("INSTAGRAM_ACCESS_TOKEN_AMUX", "t"),
            ("AMUX_THREADS_PROFILE_AMUXHQ", "amux-th"),
        ]);
        ctx.oauth_home = Some(home.path().to_path_buf());
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let known = all_accounts(&ctx, &conn);
        for (p, a) in [
            ("instagram", "amux"), ("instagram", "mixpeek"), ("linkedin", "amux"), ("linkedin", "mixpeek"), ("threads", "amuxhq"), ("tiktok", "mixpeek"),
            ("x", "amux"), ("x", "ethan"), ("x", "mixpeek"), ("youtube", "hello@amux.io"), ("youtube", "mixpeek@youtube.brand"),
        ] {
            assert!(known.iter().any(|k| k.platform == p && slug(&k.account) == slug(a)), "{p}/{a} is not known");
        }
    }
}
