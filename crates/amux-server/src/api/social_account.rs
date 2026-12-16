//! Account-level analytics, and `GET /api/social/{platform}/analytics`
//! (MSG-121175 phase 4: "account-level and per-post analytics on every
//! platform"; plan docs/design/social-connectors.md).
//!
//! An account's numbers (followers, following, posts, views, karma: whatever
//! the platform reports) are read through the platform's API when its
//! connector is set (the same credentials and bases as api/social_api.rs, an
//! account's own `<KEY>_<ACCOUNT>` first), YouTube through the
//! `google-youtube` connector, and otherwise from the account's public
//! profile page in the amux browser when `AMUX_SOCIAL_PROFILE_URL_<PLATFORM>`
//! (or `..._<PLATFORM>_<ACCOUNT>`) names it.
//!
//! The `social-metrics` job stores one snapshot per account per day in
//! `social_account_metrics`, like a post's windows: a failed read is stored
//! `measured = 0` with its error and tried again on a later pass, never read
//! as zero. The route reports the latest snapshot and the change over 24h,
//! 72h and 7d from the stored ones, beside the platform's per-post windows
//! (api/social_slots.rs `analytics`). `?live=1` reads the account now and
//! stores that snapshot too.
//!
//! Verdicts: social_account_snapshot (platform, account, source, measured),
//! social_account_snapshot_failed, social_analytics_read.

use super::social::{self, SocialCtx};
use super::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// How often each account is snapshotted, and how long a failed read waits
/// before the next try.
pub const SNAPSHOT_EVERY_S: i64 = 86_400;
pub const RETRY_AFTER_S: i64 = 3_600;

/// The windows an account's change is reported over, as for posts.
pub const WINDOWS: &[(&str, i64)] = &[("24h", 86_400), ("72h", 259_200), ("7d", 604_800)];

/// One platform's account read through its API: a path, its query (`{handle}`
/// is the account's handle from the connector), and where each figure is.
struct ApiRead {
    platform: &'static str,
    path: &'static str,
    query: &'static [(&'static str, &'static str)],
    fields: &'static [(&'static str, &'static str)],
}

const API_READS: &[ApiRead] = &[
    ApiRead {
        platform: "instagram",
        path: "/me",
        query: &[("fields", "username,followers_count,follows_count,media_count")],
        fields: &[("followers", "/followers_count"), ("following", "/follows_count"), ("posts", "/media_count")],
    },
    ApiRead {
        platform: "facebook",
        path: "/me",
        query: &[("fields", "name,followers_count,fan_count")],
        fields: &[("followers", "/followers_count"), ("fans", "/fan_count")],
    },
    ApiRead {
        platform: "threads",
        path: "/me/threads_insights",
        query: &[("metric", "followers_count")],
        fields: &[("followers", "/data/0/total_value/value")],
    },
    ApiRead {
        platform: "tiktok",
        path: "/user/info/",
        query: &[("fields", "follower_count,following_count,likes_count,video_count")],
        fields: &[
            ("followers", "/data/user/follower_count"),
            ("following", "/data/user/following_count"),
            ("likes", "/data/user/likes_count"),
            ("posts", "/data/user/video_count"),
        ],
    },
    ApiRead {
        platform: "x",
        path: "/users/me",
        query: &[("user.fields", "public_metrics")],
        fields: &[
            ("followers", "/data/public_metrics/followers_count"),
            ("following", "/data/public_metrics/following_count"),
            ("posts", "/data/public_metrics/tweet_count"),
            ("listed", "/data/public_metrics/listed_count"),
        ],
    },
    ApiRead {
        platform: "linkedin",
        path: "/rest/networkSizes/urn:li:organization:{org}",
        query: &[("edgeType", "COMPANY_FOLLOWED_BY_MEMBER")],
        fields: &[("followers", "/firstDegreeSize")],
    },
    ApiRead {
        platform: "bluesky",
        path: "/app.bsky.actor.getProfile",
        query: &[("actor", "{handle}")],
        fields: &[("followers", "/followersCount"), ("following", "/followsCount"), ("posts", "/postsCount")],
    },
    ApiRead {
        platform: "reddit",
        path: "/api/v1/me",
        query: &[],
        fields: &[
            ("followers", "/subreddit/subscribers"),
            ("karma", "/total_karma"),
            ("link_karma", "/link_karma"),
            ("comment_karma", "/comment_karma"),
        ],
    },
];

/// Every platform this reads, in a stable order.
pub fn platforms() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = API_READS.iter().map(|r| r.platform).collect();
    v.push("youtube");
    v
}

/// A figure as an integer: platforms send counts as numbers or as strings
/// (YouTube's statistics are strings).
fn count(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().replace(',', "").parse().ok()))
}

/// The named figures out of a platform's answer. A figure the answer does not
/// carry is left out, never written as 0.
fn extract(data: &Value, fields: &[(&str, &str)]) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|(name, ptr)| data.pointer(ptr).and_then(count).map(|n| ((*name).to_string(), json!(n))))
        .collect()
}

/// A count as a page prints it: "1,234", "12.5K", "3M".
fn parse_shown(s: &str) -> Option<i64> {
    let t = s.trim().replace(',', "");
    let (num, mul) = match t.chars().last()? {
        'K' | 'k' => (&t[..t.len() - 1], 1_000.0),
        'M' | 'm' => (&t[..t.len() - 1], 1_000_000.0),
        'B' | 'b' => (&t[..t.len() - 1], 1_000_000_000.0),
        _ => (t.as_str(), 1.0),
    };
    num.trim().parse::<f64>().ok().map(|n| (n * mul).round() as i64)
}

/// Followers and following out of a profile page's text.
pub(crate) fn from_page_text(text: &str) -> Map<String, Value> {
    let mut out = Map::new();
    for (name, word) in [("followers", "followers"), ("following", "following")] {
        let Ok(re) = regex::Regex::new(&format!(r"(?i)([0-9][0-9.,]*\s?[KMB]?)\s+{word}\b")) else {
            continue;
        };
        if let Some(n) = re.captures(text).and_then(|c| parse_shown(&c[1])) {
            out.insert(name.into(), json!(n));
        }
    }
    out
}

fn slug(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect()
}

/// One account read: the figures, and where they came from.
pub struct Read {
    pub source: &'static str,
    pub metrics: Map<String, Value>,
}

/// Read an account through the platform's API. `Ok(None)` means the
/// connector is not set, so the caller may try the browser.
async fn api_read(ctx: &SocialCtx, state: &AppState, platform: &str, account: &str) -> Result<Option<Read>, String> {
    if platform == "youtube" {
        let headers = crate::api::org::policy_headers("job:social-metrics");
        let token = match (ctx.read_token)(state.clone(), headers, account.to_string()).await {
            Ok(t) => t,
            Err(_) => return Ok(None),
        };
        let r = ctx.http.get(format!("{}/channels", ctx.youtube_api)).bearer_auth(token)
            .query(&[("part", "statistics"), ("mine", "true")]).send().await.map_err(|e| e.to_string())?;
        let status = r.status();
        let v: Value = r.json().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("YouTube answered {status}: {}", v["error"]["message"].as_str().unwrap_or("")));
        }
        let m = extract(&v, &[("followers", "/items/0/statistics/subscriberCount"), ("views", "/items/0/statistics/viewCount"), ("posts", "/items/0/statistics/videoCount")]);
        return Ok(Some(Read { source: "api", metrics: m }));
    }
    let Some(spec) = API_READS.iter().find(|r| r.platform == platform) else {
        return Err(format!("no account read for {platform}"));
    };
    let Some(p) = super::social_api::platform(platform) else {
        return Err(format!("{platform} has no API connector"));
    };
    let lookup = |k: &str| social::credential(ctx, k, account);
    if super::social_api::cred_keys(&p.cred).iter().any(|k| lookup(k).is_none()) {
        return Ok(None);
    }
    let base = social::env_val(ctx, &format!("AMUX_SOCIAL_API_BASE_{}", platform.to_ascii_uppercase())).unwrap_or_else(|| p.base.to_string());
    let token = super::social_api::bearer_with(&ctx.http, p, &base, &lookup).await?;
    let handle = match p.cred {
        super::social_api::Cred::Bluesky { handle, .. } => lookup(handle).unwrap_or_default(),
        _ => account.to_string(),
    };
    let org = social::env_val(ctx, &format!("AMUX_SOCIAL_LINKEDIN_ORG_{}", slug(account)))
        .or_else(|| social::env_val(ctx, "AMUX_SOCIAL_LINKEDIN_ORG"))
        .unwrap_or_else(|| "146906104".into()); // the amux company page
    let fill = |s: &str| s.replace("{handle}", &handle).replace("{org}", &org);
    let mut req = ctx.http.get(format!("{base}{}", fill(spec.path))).bearer_auth(token);
    for (k, v) in p.headers {
        req = req.header(*k, *v);
    }
    let query: Vec<(String, String)> = spec.query.iter().map(|(k, v)| (k.to_string(), fill(v))).collect();
    let r = req.query(&query).send().await.map_err(|e| e.to_string())?;
    let status = r.status();
    let text = r.text().await.unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(format!("{platform} answered {status}: {}", text.chars().take(200).collect::<String>()));
    }
    Ok(Some(Read { source: "api", metrics: extract(&v, spec.fields) }))
}

/// The browser session account reads drive, apart from the publishers'.
const SESSION: &str = "social-analytics";

/// Read an account's public profile page in the amux browser.
async fn browser_read(ctx: &SocialCtx, state: &AppState, platform: &str, account: &str) -> Result<Read, String> {
    let key = format!("AMUX_SOCIAL_PROFILE_URL_{}", platform.to_ascii_uppercase());
    let url = social::env_val(ctx, &format!("{key}_{}", slug(account))).or_else(|| social::env_val(ctx, &key)).ok_or_else(|| {
        format!("{platform}'s connector is not set and no profile page is named for a browser read: set the connector, or {key}_{} in server.env", slug(account))
    })?;
    let profile = social::env_val(ctx, &format!("AMUX_SOCIAL_BROWSER_PROFILE_{}", platform.to_ascii_uppercase())).unwrap_or_else(|| "ethan".into());
    super::browser::drive_status(state, SESSION, "start", json!({"profile": profile, "url": url, "session": SESSION, "join": true}))
        .await
        .map_err(|(_, e)| e)?;
    let mut text = String::new();
    for _ in 0..20 {
        let v = super::browser::drive(state, SESSION, "eval", json!({"script": "document.body ? document.body.innerText : ''"})).await;
        text = v.ok().and_then(|v| v.get("result").or_else(|| v.pointer("/data/result")).and_then(Value::as_str).map(String::from)).unwrap_or_default();
        if !from_page_text(&text).is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    if let Err(e) = super::browser::drive(state, SESSION, "stop", json!({"session": SESSION})).await {
        tracing::warn!(error = %e, verdict = "social_browser_stop_failed", "the account read could not close its browser");
    }
    let metrics = from_page_text(&text);
    if metrics.is_empty() {
        return Err(format!("no follower count on {url}"));
    }
    Ok(Read { source: "browser", metrics })
}

/// Read one account: its API when connected, else its profile page.
pub async fn read_account(ctx: &SocialCtx, state: &AppState, platform: &str, account: &str) -> Result<Read, String> {
    match api_read(ctx, state, platform, account).await? {
        Some(r) if r.metrics.is_empty() => Err(format!("{platform}'s API answered without any account figure")),
        Some(r) => Ok(r),
        None => browser_read(ctx, state, platform, account).await,
    }
}

/// Store a read (or its failure) as a snapshot.
async fn store(state: &AppState, platform: &str, account: &str, res: &Result<Read, String>, taken_at: i64) {
    let (source, metrics, measured, error) = match res {
        Ok(r) => (r.source, Value::Object(r.metrics.clone()).to_string(), 1, None),
        Err(e) => ("", "{}".to_string(), 0, Some(e.clone())),
    };
    match res {
        Ok(_) => tracing::info!(target: "amux::social", platform, account, source, measured = true, n_considered = 1,
            verdict = "social_account_snapshot", "account snapshot stored"),
        Err(e) => tracing::warn!(target: "amux::social", platform, account, measured = false, n_considered = 1, error = %e,
            verdict = "social_account_snapshot_failed", "account read failed; stored unmeasured and tried again later"),
    }
    let (p, a) = (platform.to_string(), account.to_string());
    let stored = state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO social_account_metrics (platform, account, taken_at, source, measured, metrics, error)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![p, a, taken_at, source, measured, metrics, error],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await;
    if let Err(e) = stored {
        tracing::warn!(target: "amux::social", platform, account, error = %e,
            verdict = "social_account_snapshot_store_failed", "account snapshot not stored");
    }
}

/// The accounts to snapshot: every (platform, account) that has posted, plus
/// each platform's default account (`AMUX_SOCIAL_<PLATFORM>_ACCOUNT`).
fn accounts(ctx: &SocialCtx, conn: &rusqlite::Connection) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = conn
        .prepare("SELECT DISTINCT platform, account FROM social_posts WHERE account != ''")
        .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
        .unwrap_or_default();
    for p in platforms() {
        if let Some(a) = social::account_for(ctx, p, None) {
            out.push((p.to_string(), a));
        }
    }
    out.retain(|(p, _)| platforms().contains(&p.as_str()));
    out.sort();
    out.dedup();
    out
}

/// Which accounts are due: none measured within a day, and no failed try
/// within the retry gap.
pub fn due(conn: &rusqlite::Connection, all: &[(String, String)], now: i64) -> Vec<(String, String)> {
    all.iter()
        .filter(|(p, a)| {
            let last = |measured: i64| -> i64 {
                conn.query_row(
                    "SELECT COALESCE(MAX(taken_at), 0) FROM social_account_metrics WHERE platform = ?1 AND account = ?2 AND measured = ?3",
                    rusqlite::params![p, a, measured],
                    |r| r.get(0),
                )
                .unwrap_or(0)
            };
            let ok = last(1);
            now - ok >= SNAPSHOT_EVERY_S && now - last(0).max(ok) >= RETRY_AFTER_S.min(SNAPSHOT_EVERY_S)
        })
        .cloned()
        .collect()
}

/// One pass of the account half of the `social-metrics` job.
pub async fn account_pass(ctx: &SocialCtx, state: &AppState) -> Value {
    let due_now = match state.store.read() {
        Ok(c) => due(&c, &accounts(ctx, &c), social::now()),
        Err(e) => return json!({"measured": false, "why_unmeasured": e.to_string()}),
    };
    let (mut ok, mut failed) = (0, 0);
    for (p, a) in &due_now {
        let res = read_account(ctx, state, p, a).await;
        if res.is_ok() { ok += 1 } else { failed += 1 }
        store(state, p, a, &res, social::now()).await;
    }
    if !due_now.is_empty() {
        tracing::info!(job = "social-metrics", measured = true, n_considered = due_now.len(), ok, failed, "social account snapshots taken");
    }
    json!({"measured": true, "n_considered": due_now.len(), "ok": ok, "failed": failed})
}

/// One account's stored snapshots, newest first, and its change per window.
pub fn account_view(conn: &rusqlite::Connection, platform: &str, account: &str, now: i64) -> rusqlite::Result<Value> {
    let mut st = conn.prepare(
        "SELECT taken_at, source, measured, metrics, error FROM social_account_metrics
         WHERE platform = ?1 AND account = ?2 ORDER BY taken_at DESC, id DESC LIMIT 400",
    )?;
    let rows: Vec<(i64, String, i64, String, Option<String>)> = st
        .query_map(rusqlite::params![platform, account], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .flatten()
        .collect();
    let parsed = |m: &str| serde_json::from_str::<Map<String, Value>>(m).unwrap_or_default();
    let measured: Vec<(i64, &str, Map<String, Value>)> = rows.iter().filter(|r| r.2 == 1).map(|r| (r.0, r.1.as_str(), parsed(&r.3))).collect();
    let last_error = rows.iter().find(|r| r.2 == 0).map(|r| json!({"taken_at": r.0, "error": r.4}));
    let Some((at, source, latest)) = measured.first() else {
        return Ok(json!({"account": account, "measured": false, "snapshots": rows.len(),
            "why_unmeasured": last_error.as_ref().and_then(|e| e["error"].as_str()).unwrap_or("no snapshot yet: the social-metrics job takes one a day, or ask ?live=1"),
            "latest": null, "windows": {}}));
    };
    let mut windows = Map::new();
    for (w, secs) in WINDOWS {
        // The newest snapshot at least this old: the change since then.
        let base = measured.iter().find(|(t, _, _)| *t <= at - secs);
        windows.insert(
            (*w).into(),
            match base {
                None => json!({"measured": false, "why_unmeasured": format!("no snapshot {w} before the latest yet")}),
                Some((t, _, old)) => {
                    let change: Map<String, Value> = latest
                        .iter()
                        .filter_map(|(k, v)| Some((k.clone(), json!(v.as_i64()? - old.get(k)?.as_i64()?))))
                        .collect();
                    json!({"measured": true, "since": t, "change": change})
                }
            },
        );
    }
    Ok(json!({"account": account, "measured": true, "snapshots": rows.len(), "age_s": now - at,
        "latest": {"taken_at": at, "source": source, "metrics": latest}, "windows": windows, "last_error": last_error}))
}

#[derive(Deserialize, Default)]
pub struct AnalyticsQuery {
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub days: Option<i64>,
    #[serde(default)]
    pub live: Option<String>,
}

/// `GET /api/social/{platform}/analytics`.
pub async fn route(
    State(state): State<AppState>,
    Extension(ctx): Extension<Arc<SocialCtx>>,
    Path(platform): Path<String>,
    Query(q): Query<AnalyticsQuery>,
) -> Response {
    if !platforms().contains(&platform.as_str()) {
        return social::err(StatusCode::NOT_FOUND, format!("no analytics for {platform}; these have them: {}", platforms().join(", ")));
    }
    let requested = q.account.clone().filter(|a| !a.trim().is_empty());
    if matches!(q.live.as_deref(), Some("1" | "true" | "yes")) {
        let Some(a) = requested.clone().or_else(|| social::account_for(&ctx, &platform, None)) else {
            return social::err(StatusCode::BAD_REQUEST, format!("live=1 needs ?account= (or AMUX_SOCIAL_{}_ACCOUNT)", platform.to_ascii_uppercase()));
        };
        let res = read_account(&ctx, &state, &platform, &a).await;
        store(&state, &platform, &a, &res, social::now()).await;
    }
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return social::err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    };
    let now = social::now();
    let mut names: Vec<String> = match &requested {
        Some(a) => vec![a.clone()],
        None => accounts(&ctx, &conn).into_iter().filter(|(p, _)| *p == platform).map(|(_, a)| a).collect(),
    };
    if names.is_empty() {
        names = conn
            .prepare("SELECT DISTINCT account FROM social_account_metrics WHERE platform = ?1")
            .and_then(|mut st| st.query_map([&platform], |r| r.get(0))?.collect())
            .unwrap_or_default();
    }
    let mut accts = Vec::new();
    for a in &names {
        match account_view(&conn, &platform, a, now) {
            Ok(v) => accts.push(v),
            Err(e) => return social::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    }
    let posts = super::social_slots::analytics(
        &conn,
        &super::social_slots::AnalyticsQuery { platform: Some(platform.clone()), account: requested.clone(), days: q.days },
        now,
    );
    let posts = match posts {
        Ok(p) => p,
        Err(e) => return social::err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    tracing::info!(target: "amux::social", platform = %platform, accounts = accts.len(), posts = posts["n_considered"].as_u64().unwrap_or(0),
        measured = true, n_considered = accts.len(), verdict = "social_analytics_read", "social analytics read");
    Json(json!({
        "measured": true,
        "platform": platform,
        "n_considered": accts.len(),
        "accounts": accts,
        "account_windows": WINDOWS.iter().map(|(w, _)| *w).collect::<Vec<_>>(),
        "posts": posts,
        "how": "account figures from the platform's API when its connector is set, else its profile page in the amux browser; one snapshot a day (social-metrics job), ?live=1 for one now",
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn figures_are_read_from_numbers_and_strings_and_never_invented() {
        let v = json!({"data": {"public_metrics": {"followers_count": 1200, "tweet_count": "88"}}});
        let x = API_READS.iter().find(|r| r.platform == "x").unwrap();
        let m = extract(&v, x.fields);
        assert_eq!(m["followers"], 1200);
        assert_eq!(m["posts"], 88);
        assert!(!m.contains_key("following"), "a missing figure is left out, not 0");
    }

    #[test]
    fn a_profile_page_gives_its_follower_counts() {
        let m = from_page_text("The owner\n1,234 Following\n12.5K Followers\nPosts");
        assert_eq!(m["followers"], 12_500);
        assert_eq!(m["following"], 1_234);
        assert!(from_page_text("no counts here").is_empty());
        assert_eq!(parse_shown("3M"), Some(3_000_000));
    }

    fn db() -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../migrations/0195_social_account_metrics.sql")).unwrap();
        c
    }

    #[test]
    fn an_account_is_due_once_a_day_and_a_failure_waits_its_gap() {
        let c = db();
        let all = vec![("x".to_string(), "amux".to_string())];
        assert_eq!(due(&c, &all, 1_000_000).len(), 1, "never read");
        c.execute("INSERT INTO social_account_metrics (platform, account, taken_at, source, measured, metrics) VALUES ('x','amux',1000000,'',0,'{}')", []).unwrap();
        assert!(due(&c, &all, 1_000_000 + 60).is_empty(), "a failure waits");
        assert_eq!(due(&c, &all, 1_000_000 + RETRY_AFTER_S).len(), 1, "then it is tried again");
        c.execute("INSERT INTO social_account_metrics (platform, account, taken_at, source, measured, metrics) VALUES ('x','amux',1003600,'api',1,'{}')", []).unwrap();
        assert!(due(&c, &all, 1_003_600 + 3_600 * 5).is_empty(), "measured today");
        assert_eq!(due(&c, &all, 1_003_600 + SNAPSHOT_EVERY_S).len(), 1);
    }

    #[test]
    fn the_view_reports_change_per_window_and_says_when_it_cannot() {
        let c = db();
        let now = 10_000_000;
        for (t, f) in [(now - 8 * 86_400, 100), (now - 3 * 86_400, 130), (now - 86_400, 150), (now, 160)] {
            c.execute(
                "INSERT INTO social_account_metrics (platform, account, taken_at, source, measured, metrics) VALUES ('x','amux',?1,'api',1,?2)",
                rusqlite::params![t, json!({"followers": f}).to_string()],
            )
            .unwrap();
        }
        c.execute("INSERT INTO social_account_metrics (platform, account, taken_at, source, measured, metrics, error) VALUES ('x','amux',?1,'',0,'{}','429')", [now - 10]).unwrap();
        let v = account_view(&c, "x", "amux", now).unwrap();
        assert_eq!(v["latest"]["metrics"]["followers"], 160);
        assert_eq!(v["windows"]["24h"]["change"]["followers"], 10);
        assert_eq!(v["windows"]["72h"]["change"]["followers"], 30);
        assert_eq!(v["windows"]["7d"]["change"]["followers"], 60);
        assert_eq!(v["last_error"]["error"], "429");

        let none = account_view(&c, "x", "nobody", now).unwrap();
        assert_eq!(none["measured"], false);
        assert!(none["why_unmeasured"].as_str().unwrap().contains("no snapshot"));
    }

    /// The route reads an account through its API with the account's own
    /// credential, stores it, and reports it beside the platform's posts.
    #[tokio::test]
    async fn the_route_reads_an_account_live_through_its_api_and_stores_it() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let s2 = seen.clone();
        let fake = axum::Router::new().fallback(move |req: Request<Body>| {
            let s = s2.clone();
            async move {
                let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                s.lock().unwrap().push((req.uri().to_string(), auth));
                Json(json!({"data": {"public_metrics": {"followers_count": 4321, "following_count": 12, "tweet_count": 99}}}))
            }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, fake).await.unwrap() });
        let ctx = SocialCtx::fake(&format!("http://{addr}"), "unused", &[
            ("AMUX_SOCIAL_API_BASE_X", &format!("http://{addr}/2")),
            ("X_ACCESS_TOKEN_AMUX", "tok-amux"),
            ("X_ACCESS_TOKEN", "tok-default"),
        ]);
        let state = crate::api::standing_approvals::tests::test_state();
        let app = super::super::social::routes_with(ctx).with_state(state);
        let get = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();
        let r = app.clone().oneshot(get("/x/analytics?account=amux&live=1")).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        let a = &v["accounts"][0];
        assert_eq!(a["latest"]["metrics"]["followers"], 4321, "{v}");
        assert_eq!(a["latest"]["source"], "api");
        assert_eq!(a["windows"]["24h"]["measured"], false, "one snapshot has no change yet");
        assert_eq!(v["posts"]["measured"], true);
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls, vec![("/2/users/me?user.fields=public_metrics".to_string(), "Bearer tok-amux".to_string())]);

        // Stored: a second read without live=1 still has it.
        let r = app.clone().oneshot(get("/x/analytics?account=amux")).await.unwrap();
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(v["accounts"][0]["snapshots"], 1);
        assert_eq!(seen.lock().unwrap().len(), 1, "no second call without live=1");

        let r = app.oneshot(get("/myspace/analytics")).await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }
}
