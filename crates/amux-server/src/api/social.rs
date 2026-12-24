//! /api/social — post to social platforms and read each post's results back.
//!
//! The closed GTM loop (amux-GTM `internal/gtm/amux/PLAN.md`) needs three
//! things from each platform: publish a video or image with a caption, get the
//! platform's post id back, and read reach and engagement for that id at 24h,
//! 72h and 7d. Before this, amux's posts went out through Buffer and nobody read
//! the results back, so the loop had nothing to learn from.
//!
//! - `GET  /api/social` — every platform, whether it is built, and what gates it.
//! - `POST /api/social/posts` — upload and publish. Returns the post id.
//!   YouTube also takes `thumbnail` (jpg/png, 2 MB) and `captions` (.srt),
//!   applied after the upload; either failing leaves the post up.
//! - `POST /api/social/posts/track` — register a post made elsewhere (the amux
//!   browser, the platform's app) so it is measured the same way.
//! - `GET  /api/social/posts` — the ledger, each post with its window snapshots.
//! - `GET  /api/social/posts/{id}` — one post.
//! - `GET  /api/social/posts/{id}/metrics` — a live read, not stored.
//! - `GET  /api/social/queue` — posts waiting for their publish time, and what
//!   became of them; `POST /api/social/queue/{id}/cancel` and `/reschedule`.
//! - `GET/PUT /api/social/slots/{platform}/{account}`: the account's weekly
//!   posting times; `scheduled_at: "next"` queues into the next free one.
//! - `GET  /api/social/analytics`: stored windows summed per account
//!   (api/social_slots.rs).
//! - `GET  /api/social/{platform}/analytics`: the platform's accounts (followers
//!   and the rest, with their change over 24h, 72h and 7d) beside its posts'
//!   windows (api/social_account.rs).
//!
//! `POST /api/social/posts` with `scheduled_at`, or with several `platforms`,
//! queues instead of publishing now (api/social_publish.rs). Each platform is a
//! [`Publisher`](super::social_publish::Publisher).
//!
//! The `social-metrics` runtime job stores one snapshot per post per window
//! once the window has passed. A failed read is stored with `measured: false`
//! and its error, and retried on the next pass until it succeeds.
//!
//! Auth reuses the connector broker: YouTube is the `google-youtube` connector,
//! minted for the posting account exactly as `/api/connectors/{id}/token` mints
//! it. The token is spent here and never returned.
//!
//! Publishing publicly is the owner's switch: `AMUX_SOCIAL_PUBLIC=1` in
//! server.env. Without it a post asking for `public` is uploaded `private` and
//! the reply says why. Separately, Google keeps every upload from an unaudited
//! API project private; the reply reports the privacy the platform applied, not
//! the one asked for.

use super::social_publish::{self, BoxFut, Draft, Failure, Publisher, Published};
use super::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Snapshot windows, in seconds after the post.
pub const WINDOWS: &[(&str, i64)] = &[("24h", 86_400), ("72h", 259_200), ("7d", 604_800)];

/// Largest file `POST /api/social/posts` reads into memory for one upload.
const MAX_UPLOAD_BYTES: u64 = 1 << 30;

/// What each platform needs before it can post, for `GET /api/social`. Every
/// platform listed here is built; a row marked not_built answers 501 with its
/// gate so a caller can tell "not built" from "broken".
const PLATFORMS: &[(&str, &str, &str)] = &[
    ("youtube", "built", "google-youtube connector. Uploads stay private until Google's YouTube API audit passes."),
    ("devto", "built", "devto connector (DEVTO_API_KEY). Articles are saved as drafts until AMUX_SOCIAL_PUBLIC=1."),
    ("instagram", "built", "native API only (Instagram API with Instagram Login): needs the instagram connector's INSTAGRAM_ACCESS_TOKEN, AMUX_SOCIAL_MEDIA_BUCKET (a gs:// bucket the media is served from by signed URL) and AMUX_SOCIAL_PUBLIC=1. One JPEG is an image post, one video a Reel, several files (`files`) a carousel. Metrics from the media insights (reach, likes, comments, shares, saved, total_interactions, views for Reels)."),
    ("tiktok", "built", "browser publisher: TikTok Studio's web uploader in the signed-in profile. Account \"mixpeek\" posts as @mixpeek from the `ethan` profile; add another account in the Social tab, or name its profile with AMUX_TIKTOK_PROFILE_<ACCOUNT>. One video per post. privacy public (Everyone) or friends needs AMUX_SOCIAL_PUBLIC=1; private (Only you) does not; draft uploads, fills and discards. No metrics yet."),
    ("threads", "built", "browser publisher: threads.com's composer in the signed-in profile. Account \"mixpeek\" posts as @mixpeekai from the `ethan` profile; add another account in the Social tab, or name its profile with AMUX_THREADS_PROFILE_<ACCOUNT>. Text up to 500 characters plus up to 10 images or videos. Every Threads post is public, so it needs AMUX_SOCIAL_PUBLIC=1; privacy draft fills the composer and cancels. No metrics yet."),
    ("x", "built", "native X API v2 when the x connector's X_ACCESS_TOKEN (or X_ACCESS_TOKEN_<ACCOUNT>) is set: text, up to 4 images or one video by chunked upload, metrics from public and owner-only tweet metrics. Otherwise the browser publisher: account \"ethan\" posts as @ethansteininger from the `ethan` profile; account \"amux\" posts as the company account from the `amux-x` profile (AMUX_X_AMUX_PROFILE) once AMUX_X_AMUX_HANDLE names its handle. A worker's post waits for the owner; needs AMUX_SOCIAL_PUBLIC=1 (privacy draft composes and discards). Browser posts have no metrics."),
    ("linkedin", "built", "native Posts API when the linkedin connector's LINKEDIN_ACCESS_TOKEN (or LINKEDIN_ACCESS_TOKEN_<ACCOUNT>) is set: account \"amux\" posts as the company page (AMUX_SOCIAL_LINKEDIN_ORG, or AMUX_SOCIAL_LINKEDIN_ORG_<ACCOUNT> for another page), any other as the token's member; one image or video; likes and comments from socialActions. Otherwise the browser publisher on the `ethan` profile: account \"amux\" posts as the amux company page, \"ethan\" on the owner's own profile; needs AMUX_SOCIAL_PUBLIC=1 (privacy draft composes and discards). Metrics come from the amux page's analytics table (page posts only, last 14 days)."),
];

/// Every platform call names amux. dev.to answers 403 to a request with no
/// User-Agent (amux-gtm measured it with the live key, 2026-10-28), so the
/// first queued dev.to post failed "refused the article: HTTP 403".
pub const USER_AGENT: &str = concat!("amux/", env!("CARGO_PKG_VERSION"));

type TokenFuture = Pin<Box<dyn Future<Output = Result<String, Value>> + Send>>;
/// Reading a post's numbers needs no upload right (amux-gtm, 2026-11-02: the
/// domain delegates these two and not youtube.upload, and asking for all three
/// failed the whole mint).
const YOUTUBE_READ_SCOPES: &str = "https://www.googleapis.com/auth/youtube.readonly https://www.googleapis.com/auth/yt-analytics.readonly";
/// captions.insert needs this one; it is minted on its own so a grant without
/// it still uploads and sets thumbnails.
const YOUTUBE_CAPTIONS_SCOPE: &str = "https://www.googleapis.com/auth/youtube.force-ssl";

type TokenSource = Arc<dyn Fn(AppState, HeaderMap, String) -> TokenFuture + Send + Sync>;
type EnvSource = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// Every config key NAME the env source can answer for. Names only: the
/// account list reads a value only for keys that hold no secret.
type EnvNames = Arc<dyn Fn() -> Vec<String> + Send + Sync>;
type NotifyFuture = Pin<Box<dyn Future<Output = (bool, String)> + Send>>;
/// Message a worker (worker, text, guard): true when delivered or queued.
type NotifySource = Arc<dyn Fn(AppState, String, String, String) -> NotifyFuture + Send + Sync>;
/// Why a name cannot be a post's responsible worker, or None when it can.
type WorkerCheck = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The platform endpoints plus how a bearer is obtained. Injected so the tests
/// run the real handlers against a local fake of the platform.
#[derive(Clone)]
pub struct SocialCtx {
    pub youtube_api: String,
    pub devto_api: String,
    pub youtube_upload: String,
    pub youtube_analytics: String,
    /// X API v2, and its media upload endpoint.
    pub x_api: String,
    pub x_upload: String,
    /// LinkedIn's API root (`/rest/...`, `/v2/userinfo`).
    pub linkedin_api: String,
    /// The Instagram API with Instagram Login (graph.instagram.com).
    pub instagram_api: String,
    /// How long a publisher waits between checks on media a platform is
    /// still processing.
    pub poll_interval: std::time::Duration,
    pub token: TokenSource,
    /// The token for reading a post's numbers, with no upload scope.
    pub read_token: TokenSource,
    /// The token for inserting YouTube captions (youtube.force-ssl only).
    pub caption_token: TokenSource,
    /// Owner settings (`AMUX_SOCIAL_*`): server.env, then the process env.
    pub env: EnvSource,
    pub env_names: EnvNames,
    /// How a failed post's responsible worker is told (api/social_accounts.rs).
    pub notify: NotifySource,
    /// What `notify` sent, in tests (live leaves it empty).
    pub notified: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    pub worker_check: WorkerCheck,
    pub http: reqwest::Client,
    /// The amux home whose server.env holds browser-granted social tokens,
    /// refreshed before use when close to expiry (api/social_oauth.rs).
    /// None in tests that fake the platform: nothing is refreshed.
    pub oauth_home: Option<std::path::PathBuf>,
}

impl SocialCtx {
    pub fn live() -> Self {
        SocialCtx {
            youtube_api: "https://www.googleapis.com/youtube/v3".into(),
            devto_api: "https://dev.to/api".into(),
            youtube_upload: "https://www.googleapis.com/upload/youtube/v3".into(),
            youtube_analytics: "https://youtubeanalytics.googleapis.com/v2".into(),
            x_api: "https://api.x.com/2".into(),
            x_upload: "https://api.x.com/2/media/upload".into(),
            linkedin_api: "https://api.linkedin.com".into(),
            instagram_api: "https://graph.instagram.com/v21.0".into(),
            poll_interval: std::time::Duration::from_secs(5),
            token: Arc::new(|state, headers, account| {
                Box::pin(async move {
                    super::connectors::bearer_for(state, headers, "google-youtube", &account).await
                })
            }),
            read_token: Arc::new(|state, headers, account| {
                Box::pin(async move {
                    super::connectors::bearer_for_scopes(state, headers, "google-youtube", &account, Some(YOUTUBE_READ_SCOPES)).await
                })
            }),
            caption_token: Arc::new(|state, headers, account| {
                Box::pin(async move {
                    super::connectors::bearer_for_scopes(state, headers, "google-youtube", &account, Some(YOUTUBE_CAPTIONS_SCOPE)).await
                })
            }),
            http: reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .timeout(std::time::Duration::from_secs(600))
                .build()
                .unwrap_or_default(),
            env: Arc::new(|key| {
                let env = crate::config::parse_env_file(&crate::config::amux_home().join("server.env"));
                env.get(key).cloned().or_else(|| std::env::var(key).ok())
            }),
            env_names: Arc::new(|| {
                let mut names: Vec<String> = crate::config::parse_env_file(&crate::config::amux_home().join("server.env")).keys().cloned().collect();
                names.extend(std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()));
                names.sort();
                names.dedup();
                names
            }),
            notify: Arc::new(|state, worker, text, guard| {
                Box::pin(async move {
                    let d = super::session_verbs::deliver_automated(&state, &worker, &text, &guard).await;
                    (!d.refused, d.message)
                })
            }),
            notified: Arc::default(),
            worker_check: Arc::new(|name| {
                use super::session_verbs::TargetRefusal as R;
                match super::session_verbs::schedule_target_refusal(name) {
                    None | Some(R::Isolated) | Some(R::Paused) => None,
                    Some(R::NoTarget) => Some("name a worker".into()),
                    Some(R::Unregistered) => Some(format!("{name:?} is not a worker here")),
                    Some(R::Archived) => Some(format!("{name:?} is archived")),
                }
            }),
            oauth_home: Some(crate::config::amux_home()),
        }
    }

    /// For tests: every platform URL under one fake origin, and a fixed bearer.
    pub fn fake(origin: &str, bearer: &str, env: &[(&str, &str)]) -> Self {
        let bearer = bearer.to_string();
        let read_bearer = bearer.clone();
        let caption_bearer = bearer.clone();
        let env: std::collections::HashMap<String, String> =
            env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let names: Vec<String> = env.keys().cloned().collect();
        let notified: Arc<std::sync::Mutex<Vec<(String, String)>>> = Arc::default();
        let sent = notified.clone();
        SocialCtx {
            youtube_api: format!("{origin}/youtube/v3"),
            devto_api: format!("{origin}/devto/api"),
            youtube_upload: format!("{origin}/upload/youtube/v3"),
            youtube_analytics: format!("{origin}/v2"),
            x_api: format!("{origin}/x/2"),
            x_upload: format!("{origin}/x/2/media/upload"),
            linkedin_api: format!("{origin}/linkedin"),
            instagram_api: format!("{origin}/instagram"),
            poll_interval: std::time::Duration::from_millis(5),
            token: Arc::new(move |_, _, _| {
                let b = bearer.clone();
                Box::pin(async move { Ok(b) })
            }),
            read_token: Arc::new(move |_, _, _| {
                let b = read_bearer.clone();
                Box::pin(async move { Ok(b) })
            }),
            caption_token: Arc::new(move |_, _, _| {
                let b = caption_bearer.clone();
                Box::pin(async move { Ok(b) })
            }),
            env: Arc::new(move |key| env.get(key).cloned()),
            env_names: Arc::new(move || names.clone()),
            notify: Arc::new(move |_, worker, text, _| {
                sent.lock().unwrap_or_else(|e| e.into_inner()).push((worker.clone(), text));
                Box::pin(async move { (worker != "gone", if worker == "gone" { "target 'gone' is not a registered session".to_string() } else { "delivered".to_string() }) })
            }),
            notified,
            worker_check: Arc::new(|name| match name.trim() {
                "" => Some("name a worker".into()),
                "ghost" => Some(format!("{name:?} is not a worker here")),
                _ => None,
            }),
            http: reqwest::Client::builder().user_agent(USER_AGENT).build().unwrap_or_default(),
            oauth_home: None,
        }
    }
}

pub fn routes() -> Router<AppState> {
    routes_with(SocialCtx::live())
}

pub fn routes_with(ctx: SocialCtx) -> Router<AppState> {
    Router::new()
        .route("/", axum::routing::get(discover))
        .route("/posts", axum::routing::get(list).post(publish))
        .route("/posts/track", axum::routing::post(track))
        .route("/posts/{id}", axum::routing::get(one))
        .route("/posts/{id}/metrics", axum::routing::get(live_metrics))
        .route("/queue", axum::routing::get(super::social_publish::list))
        .route("/queue/{id}/cancel", axum::routing::post(super::social_publish::cancel))
        .route("/queue/{id}/reschedule", axum::routing::post(super::social_publish::reschedule))
        .route("/queue/{id}/approve", axum::routing::post(super::social_publish::approve_route))
        .route("/queue/{id}/reject", axum::routing::post(super::social_publish::reject_route))
        .route("/queue/{id}/assign", axum::routing::post(super::social_accounts::assign_route))
        .route("/accounts", axum::routing::get(super::social_accounts::list_route).post(super::social_accounts::add_route))
        .route("/accounts/check", axum::routing::post(super::social_accounts::check_route))
        .route("/accounts/{platform}/{account}", axum::routing::delete(super::social_accounts::remove_route))
        .route("/slots", axum::routing::get(super::social_slots::list_slots))
        .route("/slots/{platform}/{account}", axum::routing::get(super::social_slots::get_slots).put(super::social_slots::put_slots))
        .route("/analytics", axum::routing::get(super::social_slots::analytics_route))
        .route("/tokens", axum::routing::get(tokens_list))
        .route("/tokens/refresh", axum::routing::post(tokens_refresh))
        .route("/{platform}/analytics", axum::routing::get(super::social_account::route))
        .route("/{platform}/{verb}", axum::routing::post(super::social_verbs::verb_route))
        .layer(Extension(Arc::new(ctx)))
}

/// `GET /api/social/tokens`: every browser-granted social token and when it
/// runs out. `POST /api/social/tokens/refresh` refreshes the due ones first;
/// a daily shell schedule runs it and fails when `warn` is not empty.
async fn tokens_list(Extension(ctx): Extension<Arc<SocialCtx>>) -> Response {
    tokens_sweep(&ctx, false).await
}

async fn tokens_refresh(Extension(ctx): Extension<Arc<SocialCtx>>) -> Response {
    tokens_sweep(&ctx, true).await
}

async fn tokens_sweep(ctx: &SocialCtx, refresh: bool) -> Response {
    match &ctx.oauth_home {
        Some(home) => Json(super::connectors::sweep_social_tokens(home, refresh).await).into_response(),
        None => Json(json!({"measured": false, "why_unmeasured": "no amux home with social tokens on this server", "n_considered": 0, "tokens": [], "warn": []})).into_response(),
    }
}

pub(crate) fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

pub(crate) fn err(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({"ok": false, "error": msg.into()}))).into_response()
}

pub(crate) fn env_val(ctx: &SocialCtx, key: &str) -> Option<String> {
    (ctx.env)(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// The longest X post an account may send. X counts 280 for an account
/// without Premium and 25,000 for one with it; amux cannot read which an
/// account has, so the owner names the Premium accounts in
/// `AMUX_SOCIAL_X_LONG_ACCOUNTS` (comma-separated amux account names, e.g.
/// `ethan`). Owner, 2026-12-14: "Why can't amux scheduler take that? I have a
/// Premium account" (a 1,221-character post for ethan was refused at 280).
pub(crate) const X_MAX_CHARS: usize = 280;
pub(crate) const X_PREMIUM_MAX_CHARS: usize = 25_000;
pub(crate) fn x_max_chars(ctx: &SocialCtx, account: &str) -> usize {
    let account = account.trim().to_ascii_lowercase();
    let long = env_val(ctx, "AMUX_SOCIAL_X_LONG_ACCOUNTS").unwrap_or_default();
    if !account.is_empty() && long.split(',').any(|a| a.trim().to_ascii_lowercase() == account) {
        X_PREMIUM_MAX_CHARS
    } else {
        X_MAX_CHARS
    }
}

/// The over-limit refusal, naming the switch when it is the 280 limit.
pub(crate) fn x_too_long(ctx: &SocialCtx, account: &str, n: usize) -> Option<String> {
    let max = x_max_chars(ctx, account);
    (n > max).then(|| {
        tracing::info!(target: "amux::social", account, n, max, verdict = "x_post_too_long", measured = true, n_considered = 1,
            "an X post is over its account's limit");
        if max == X_MAX_CHARS {
            format!("an X post is at most {max} characters; this one is {n}. If {account:?} has X Premium, add it to AMUX_SOCIAL_X_LONG_ACCOUNTS (server.env or the Scope tab) for up to {X_PREMIUM_MAX_CHARS}")
        } else {
            format!("an X post is at most {max} characters for a Premium account; this one is {n}")
        }
    })
}

/// The account a platform posts as: the request's, else
/// `AMUX_SOCIAL_<PLATFORM>_ACCOUNT` from server.env.
pub(crate) fn account_for(ctx: &SocialCtx, platform: &str, requested: Option<&str>) -> Option<String> {
    let account = requested
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(String::from)
        .or_else(|| env_val(ctx, &format!("AMUX_SOCIAL_{}_ACCOUNT", platform.to_ascii_uppercase())))?;
    Some(match (platform, &ctx.oauth_home) {
        ("youtube", Some(home)) => youtube_brand_alias(home, account),
        _ => account,
    })
}

/// `mixpeek` posts as `mixpeek@youtube.brand` when that channel is connected
/// and no Google account is stored under the bare name.
fn youtube_brand_alias(home: &std::path::Path, account: String) -> String {
    use crate::integrations::oauth_store;
    let brand = format!("{account}{}", oauth_store::YOUTUBE_BRAND_SUFFIX);
    let held = |name: &str| {
        oauth_store::family_path(home, "google", name).is_ok_and(|p| p.exists())
            || home.join("gmail-tokens").join(format!("{name}.json")).exists()
    };
    if account.contains('@') || !oauth_store::is_youtube_brand(&brand) || held(&account) || !held(&brand) {
        return account;
    }
    tracing::debug!(platform = "youtube", %account, %brand, verdict = "youtube_brand_alias_resolved", "a bare channel label resolved to its brand account");
    brand
}

/// A platform credential for an account, from the connector's env key: the
/// account's own `<KEY>_<ACCOUNT>` (non-alphanumerics as `_`, upper case),
/// else the connector's `<KEY>`. Values live in server.env, never a repo.
pub(crate) fn credential(ctx: &SocialCtx, key: &str, account: &str) -> Option<String> {
    let slug: String = account.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    (!slug.is_empty())
        .then(|| env_val(ctx, &format!("{key}_{slug}")))
        .flatten()
        .or_else(|| env_val(ctx, key))
}

/// Refresh a browser-granted token for `platform`/`account` when its stored
/// expiry is near, before a publisher reads it. A pasted token (no expiry
/// key) is left alone; a failed refresh is logged and the stored token is
/// still tried.
pub(crate) async fn refresh_oauth(ctx: &SocialCtx, platform: &str, account: &str) {
    if let Some(home) = &ctx.oauth_home {
        super::connectors::refresh_social_token(home, platform, account).await;
    }
}

pub(crate) fn caller(headers: &HeaderMap) -> String {
    headers
        .get("x-amux-session")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

async fn discover(Extension(ctx): Extension<Arc<SocialCtx>>) -> Response {
    let public = env_val(&ctx, "AMUX_SOCIAL_PUBLIC").as_deref() == Some("1");
    let platforms: Vec<Value> = PLATFORMS
        .iter()
        .map(|(id, status, gate)| {
            json!({
                "platform": id,
                "status": status,
                "gate": gate,
                "account": account_for(&ctx, id, None),
            })
        })
        .collect();
    Json(json!({
        "platforms": platforms,
        "public_posting": public,
        "public_posting_switch": "AMUX_SOCIAL_PUBLIC=1 in server.env (owner)",
        "windows": WINDOWS.iter().map(|(w, _)| *w).collect::<Vec<_>>(),
        "post": "POST /api/social/posts {platform, file, caption, title?, privacy?, tags?, account?}",
        "queue": "POST /api/social/posts {platforms: [...], scheduled_at: epoch|RFC 3339|YYYY-MM-DDTHH:MM|next, tz?, ...}; GET /api/social/queue?status=all&since=; POST /api/social/queue/{id}/cancel; POST /api/social/queue/{id}/reschedule {scheduled_at, force?}",
        "slots": "GET /api/social/slots; GET|PUT /api/social/slots/{platform}/{account} {times: [\"mon 09:00\"] or {days, times}, tz?} (account _ is none); scheduled_at \"next\" queues into the next free slot",
        "analytics": "GET /api/social/analytics?platform=&account=&days=30",
        "tokens": "GET /api/social/tokens (expiry per stored token); POST /api/social/tokens/refresh refreshes the due ones; `warn` lists tokens that need a reconnect",
        "verbs": "POST /api/social/{platform}/{comment|reply|dm|like|follow} {target, text?, subject?}: the API backend when the connector is connected (Bluesky, Reddit), the browser otherwise; `backend` says which ran; comment, reply and dm wait for the owner",
        "track": "POST /api/social/posts/track {platform, post_id, posted_at?, url?, caption?, account?}",
    }))
    .into_response()
}

#[derive(Deserialize)]
struct PublishBody {
    #[serde(default)]
    platform: String,
    /// Several platforms in one call: one queued row each, sharing a group_id.
    #[serde(default)]
    platforms: Vec<String>,
    /// Queue for this time instead of publishing now. `"next"` puts each
    /// platform's draft into its account's next free posting slot.
    #[serde(default)]
    scheduled_at: Option<Value>,
    /// Same as `scheduled_at: "next"`.
    #[serde(default)]
    slot: bool,
    /// The zone slots are read in for this request (default: the schedule's own).
    #[serde(default)]
    tz: Option<String>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    file: String,
    /// More media for one post: an Instagram carousel, X's up to four images.
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    caption: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    privacy: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    /// Why a worker posts this; shown on the owner's approval card.
    #[serde(default)]
    reason: Option<String>,
    /// Instagram trial reel: `true` (graduates when the owner says, MANUAL),
    /// `"MANUAL"` or `"SS_PERFORMANCE"`. Applies to the Instagram draft only.
    #[serde(default)]
    trial: Option<Value>,
    /// YouTube only: a JPEG or PNG (at most 2 MB) set as the thumbnail after upload.
    #[serde(default)]
    thumbnail: Option<String>,
    /// YouTube only: an .srt caption track inserted after upload.
    #[serde(default)]
    captions: Option<String>,
    /// The caption track's language, default "en".
    #[serde(default)]
    captions_language: Option<String>,
    /// The worker that answers for a queued post and is told if it fails. The
    /// owner's to name; a worker's own post is always its own.
    #[serde(default)]
    responsible: Option<String>,
}

/// The trial strategy a request asked for: `true` is MANUAL, a string is
/// passed upper-cased for the publisher to check, `false` or none is no trial.
fn trial_strategy(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Bool(true) => Some("MANUAL".into()),
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_ascii_uppercase()),
        _ => None,
    }
}

/// A YouTube title: the given one, else the caption's first line, cut to the
/// 100 characters YouTube allows. `<` and `>` are refused by the API, so they go.
fn youtube_title(title: Option<&str>, caption: &str) -> String {
    let raw = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| caption.lines().next().unwrap_or("").trim());
    raw.chars().filter(|c| *c != '<' && *c != '>').take(100).collect()
}

fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next().map(str::to_ascii_lowercase).as_deref() {
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        _ => "video/mp4",
    }
}

async fn publish(
    State(state): State<AppState>,
    Extension(ctx): Extension<Arc<SocialCtx>>,
    headers: HeaderMap,
    Json(body): Json<PublishBody>,
) -> Response {
    let mut targets = body.platforms.clone();
    if targets.is_empty() && !body.platform.is_empty() {
        targets.push(body.platform.clone());
    }
    if targets.is_empty() {
        return err(StatusCode::BAD_REQUEST, "name a platform (or platforms)");
    }
    let yt_extras = body.thumbnail.is_some() || body.captions.is_some() || body.captions_language.is_some();
    if yt_extras && !targets.iter().any(|p| p == "youtube") {
        tracing::info!(platforms = ?targets, verdict = "social_youtube_extras_refused", "thumbnail or captions asked for on a post with no YouTube target");
        return err(StatusCode::BAD_REQUEST, "thumbnail and captions apply to YouTube only; add youtube to the platforms or drop them");
    }
    // Accounts added in the Social tab answer for the env keys they stand in for.
    let ctx = super::social_accounts::with_registry(&ctx, &state);
    let drafts: Vec<Draft> = targets
        .iter()
        .map(|p| Draft {
            platform: p.clone(),
            account: account_for(&ctx, p, body.account.as_deref()).unwrap_or_default(),
            file: body.file.clone(),
            files: body.files.clone(),
            caption: body.caption.clone(),
            title: body.title.clone(),
            privacy: body.privacy.clone(),
            tags: body.tags.clone(),
            trial: if p == "instagram" { trial_strategy(body.trial.as_ref()) } else { None },
            thumbnail: if p == "youtube" { body.thumbnail.clone() } else { None },
            captions: if p == "youtube" { body.captions.clone() } else { None },
            captions_language: if p == "youtube" { body.captions_language.clone() } else { None },
        })
        .collect();
    // A worker's public post goes through the queue even when it was asked
    // for now, so it shows in the social scheduler; it waits for the owner
    // only while worker posts are held (social_publish::needs_owner).
    let next = body.scheduled_at.as_ref().and_then(Value::as_str).is_some_and(|s| s.trim().eq_ignore_ascii_case("next"));
    if body.slot && body.scheduled_at.is_some() && !next {
        return err(StatusCode::BAD_REQUEST, "slot: true picks the time; leave scheduled_at out (or set it to \"next\")");
    }
    let responsible = body.responsible.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(to) = responsible {
        if let Err(r) = super::social_accounts::person(&headers, "assign_social_posts") {
            return r;
        }
        if let Some(why) = (ctx.worker_check)(to) {
            return err(StatusCode::BAD_REQUEST, format!("not queued: {why}"));
        }
    }
    if responsible.is_some() || next || body.slot || body.scheduled_at.is_some() || body.platforms.len() > 1 || social_publish::worker_public(&ctx, &headers, &drafts) {
        let when = if next || body.slot {
            social_publish::When::NextSlot(body.tz.clone())
        } else {
            match body.scheduled_at.as_ref().map(social_publish::parse_when).unwrap_or_else(|| Ok(now())) {
                Ok(w) => social_publish::When::At(w),
                Err(e) => return err(StatusCode::BAD_REQUEST, e),
            }
        };
        return social_publish::enqueue(&state, &ctx, &headers, drafts, when, body.reason.as_deref().unwrap_or(""), responsible).await;
    }
    let draft = &drafts[0];
    let Some(publisher) = social_publish::publisher(&draft.platform) else {
        return not_built(&draft.platform);
    };
    if let Err(f) = publisher.check(&ctx, draft) {
        return f.response();
    }
    match state.store.read() {
        Ok(conn) => {
            if let Err(r) = super::social_accounts::gate(&ctx, &conn, std::slice::from_ref(draft)) {
                return r;
            }
        }
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    }
    let started = std::time::Instant::now();
    let posted = match publisher.publish(&ctx, &state, headers.clone(), draft).await {
        Ok(p) => p,
        Err(f) => {
            crate::api::amux_events::social_result(&draft.platform, &draft.account, &caller(&headers), "", "", "failed", &f.error, "api");
            return f.response();
        }
    };
    let row = PostRow {
        platform: draft.platform.clone(),
        account: draft.account.clone(),
        post_id: posted.post_id.clone(),
        url: posted.url.clone(),
        caption: draft.caption.clone(),
        title: posted.title.clone(),
        visibility: posted.visibility.clone(),
        file: draft.file.clone(),
        session: caller(&headers),
        origin: "api".into(),
        posted_at: now(),
    };
    let (post_id, url) = (posted.post_id.clone(), posted.url.clone());
    let id = match insert_post(&state, row).await {
        Ok(id) => id,
        Err(e) => {
            // The post exists; say so rather than letting a retry post it twice.
            tracing::error!(platform = %draft.platform, %post_id, verdict = "social_post_unrecorded", error = %e, "posted but not recorded");
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "posted": true, "post_id": post_id, "url": url, "error": format!("posted, but the ledger write failed: {e}")}))).into_response();
        }
    };
    tracing::info!(platform = %draft.platform, account = %draft.account, %post_id, visibility = %posted.visibility,
        elapsed_ms = started.elapsed().as_millis() as u64, session = %caller(&headers), verdict = "social_posted", "social post published");
    crate::api::amux_events::social_result(&draft.platform, &draft.account, &caller(&headers), &post_id, &url, "published", "", "api");
    let mut reply = json!({"ok": true, "id": id, "platform": draft.platform, "post_id": post_id, "url": url, "notes": posted.notes});
    if let Value::Object(extra) = posted.extra {
        for (k, v) in extra {
            reply[k] = v;
        }
    }
    (StatusCode::CREATED, Json(reply)).into_response()
}

/// YouTube: resumable upload through the `google-youtube` connector.
pub struct YouTube;

impl Publisher for YouTube {
    fn platform(&self) -> &'static str {
        "youtube"
    }

    fn check(&self, _ctx: &SocialCtx, d: &Draft) -> Result<(), Failure> {
        if d.account.is_empty() {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, "name an account, or set AMUX_SOCIAL_YOUTUBE_ACCOUNT in server.env"));
        }
        let meta = match std::fs::metadata(&d.file) {
            Ok(m) if m.is_file() => m,
            _ => return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("no such file: {}", d.file))),
        };
        if !mime_for(&d.file).starts_with("video/") {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, "YouTube's API uploads videos only; image posts are not in its API"));
        }
        if meta.len() > MAX_UPLOAD_BYTES {
            return Err(Failure::refused(StatusCode::PAYLOAD_TOO_LARGE, format!("{} bytes is over the {MAX_UPLOAD_BYTES}-byte upload cap", meta.len())));
        }
        if youtube_title(d.title.as_deref(), &d.caption).is_empty() {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, "a YouTube video needs a title or a caption"));
        }
        if !matches!(d.privacy.as_deref().unwrap_or("public"), "public" | "unlisted" | "private") {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, "privacy is public, unlisted or private"));
        }
        if let Some(t) = d.thumbnail.as_deref() {
            let m = match std::fs::metadata(t) {
                Ok(m) if m.is_file() => m,
                _ => return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("no such thumbnail: {t}"))),
            };
            if !matches!(mime_for(t), "image/jpeg" | "image/png") {
                return Err(Failure::refused(StatusCode::BAD_REQUEST, "a YouTube thumbnail is a .jpg, .jpeg or .png"));
            }
            if m.len() > MAX_THUMBNAIL_BYTES {
                return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("the thumbnail is {} bytes; YouTube takes at most 2 MB", m.len())));
            }
        }
        if let Some(c) = d.captions.as_deref() {
            if !c.to_ascii_lowercase().ends_with(".srt") {
                return Err(Failure::refused(StatusCode::BAD_REQUEST, "captions are an .srt file"));
            }
            if !std::path::Path::new(c).is_file() {
                return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("no such captions file: {c}")));
            }
        }
        Ok(())
    }

    fn publish<'a>(&'a self, ctx: &'a SocialCtx, state: &'a AppState, headers: HeaderMap, d: &'a Draft)
        -> BoxFut<'a, Result<Published, Failure>> {
        Box::pin(async move {
            let account = d.account.clone();
            let mime = mime_for(&d.file);
            let title = youtube_title(d.title.as_deref(), &d.caption);
            let requested = d.privacy.clone().unwrap_or_else(|| "public".into());
            let public_ok = env_val(ctx, "AMUX_SOCIAL_PUBLIC").as_deref() == Some("1");
            let sent_privacy = if requested == "private" || public_ok { requested.clone() } else { "private".to_string() };
            let caption_headers = headers.clone();
            let token = match (ctx.token)(state.clone(), headers, account.clone()).await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(platform = "youtube", %account, verdict = "social_token_unavailable", "no bearer for the posting account");
                    return Err(Failure::retry("no YouTube token for this account").with(json!({"token": e})));
                }
            };
            let bytes = tokio::fs::read(&d.file)
                .await
                .map_err(|e| Failure::refused(StatusCode::BAD_REQUEST, format!("read {}: {e}", d.file)))?;
            let len = bytes.len();
            let snippet = json!({
                "snippet": {"title": title, "description": d.caption.chars().take(5000).collect::<String>(), "tags": d.tags, "categoryId": "28"},
                "status": {"privacyStatus": sent_privacy, "selfDeclaredMadeForKids": false},
            });
            let video = youtube_upload(ctx, &token, &snippet, mime, bytes).await.inspect_err(|f| {
                tracing::warn!(platform = "youtube", %account, verdict = "social_upload_failed", error = %f.error, "upload failed");
            })?;
            let Some(post_id) = video["id"].as_str().map(String::from) else {
                return Err(Failure::uncertain("YouTube answered without a video id"));
            };
            let applied = video["status"]["privacyStatus"].as_str().unwrap_or(&sent_privacy).to_string();
            let mut notes = Vec::new();
            if sent_privacy != requested {
                notes.push("asked for public, sent private: AMUX_SOCIAL_PUBLIC is not 1".to_string());
            }
            if applied != sent_privacy {
                notes.push(format!("YouTube applied {applied} instead of {sent_privacy}; an unaudited API project's uploads are locked private until Google's audit passes"));
            }
            tracing::debug!(platform = "youtube", bytes = len, "youtube upload sent");
            let processing = youtube_processing(ctx, &token, &post_id).await;
            match processing.as_str() {
                "succeeded" => {}
                "failed" | "rejected" => notes.push(format!("YouTube {processing} the upload; the link will not play")),
                other => notes.push(format!("YouTube was still processing the video ({other}); the link plays once it finishes")),
            }
            let mut extra = json!({"privacy_requested": requested, "privacy_status": applied, "processing_status": processing});
            // The video is up: a thumbnail or caption failure is reported
            // beside it, never as a failed post.
            if let Some(t) = d.thumbnail.as_deref() {
                let r = youtube_thumbnail(ctx, &token, &post_id, t).await;
                match &r {
                    Ok(()) => tracing::info!(platform = "youtube", %account, video = %post_id, verdict = "social_youtube_thumbnail_set", "thumbnail set"),
                    Err(e) => {
                        tracing::warn!(platform = "youtube", %account, video = %post_id, error = %e, verdict = "social_youtube_thumbnail_failed", "thumbnail not set");
                        notes.push(format!("the video is up but its thumbnail was not set: {e}"));
                    }
                }
                extra["thumbnail"] = step_result(r);
            }
            if let Some(c) = d.captions.as_deref() {
                let lang = d.captions_language.as_deref().filter(|l| !l.trim().is_empty()).unwrap_or("en");
                let r = match (ctx.caption_token)(state.clone(), caption_headers.clone(), account.clone()).await {
                    Ok(ct) => youtube_captions(ctx, &ct, &post_id, c, lang).await,
                    Err(e) => {
                        tracing::warn!(platform = "youtube", %account, mint = %e, verdict = "social_youtube_captions_token_unavailable", "no youtube.force-ssl token");
                        Err("the account's YouTube grant lacks youtube.force-ssl (delegate it to the service account for a Workspace channel, or reconnect the account)".to_string())
                    }
                };
                match &r {
                    Ok(()) => tracing::info!(platform = "youtube", %account, video = %post_id, verdict = "social_youtube_captions_set", "captions inserted"),
                    Err(e) => {
                        tracing::warn!(platform = "youtube", %account, video = %post_id, error = %e, verdict = "social_youtube_captions_failed", "captions not inserted");
                        notes.push(format!("the video is up but its captions were not added: {e}"));
                    }
                }
                extra["captions"] = step_result(r);
            }
            Ok(Published {
                url: format!("https://www.youtube.com/watch?v={post_id}"),
                post_id,
                visibility: applied.clone(),
                title,
                notes,
                extra,
            })
        })
    }

    fn metrics<'a>(&'a self, ctx: &'a SocialCtx, state: &'a AppState, headers: HeaderMap, post: &'a Value)
        -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async move {
            let account = post["account"].as_str().filter(|a| !a.is_empty()).map(String::from)
                .or_else(|| account_for(ctx, "youtube", None))
                .ok_or("the post has no account and AMUX_SOCIAL_YOUTUBE_ACCOUNT is unset")?;
            let token = (ctx.read_token)(state.clone(), headers, account)
                .await
                .map_err(|e| format!("no YouTube token: {e}"))?;
            youtube_metrics(ctx, &token, post["post_id"].as_str().unwrap_or(""), post["posted_at"].as_i64().unwrap_or(0)).await
        })
    }
}

/// YouTube's resumable upload: open a session with the metadata, then send the
/// bytes to the URL it returns. Returns the video resource. Opening a session
/// creates no video, so its failures are retryable; once the bytes are sent,
/// an unanswered request may have created one.
async fn youtube_upload(ctx: &SocialCtx, token: &str, meta: &Value, mime: &str, bytes: Vec<u8>) -> Result<Value, Failure> {
    let open = ctx
        .http
        .post(format!("{}/videos?uploadType=resumable&part=snippet,status", ctx.youtube_upload))
        .bearer_auth(token)
        .header("X-Upload-Content-Type", mime)
        .header("X-Upload-Content-Length", bytes.len().to_string())
        .json(meta)
        .send()
        .await
        .map_err(|e| Failure::retry(format!("open upload session: {e}")))?;
    let status = open.status();
    let location = open.headers().get("location").and_then(|v| v.to_str().ok()).map(String::from);
    if !status.is_success() {
        let msg = format!("open upload session: HTTP {status}: {}", google_error(open.text().await.unwrap_or_default()));
        return Err(if status.is_client_error() && status.as_u16() != 429 && status.as_u16() != 401 {
            Failure::refused(StatusCode::BAD_GATEWAY, msg)
        } else {
            Failure::retry(msg)
        });
    }
    let location = location.ok_or_else(|| Failure::retry("upload session opened without a Location header"))?;
    let sent = ctx
        .http
        .put(&location)
        .bearer_auth(token)
        .header("Content-Type", mime)
        .body(bytes)
        .send()
        .await
        .map_err(|e| Failure::from_send("send video bytes", &e))?;
    let status = sent.status();
    let text = sent.text().await.unwrap_or_default();
    if !status.is_success() {
        let msg = format!("send video bytes: HTTP {status}: {}", google_error(text));
        return Err(if status.is_server_error() || status.as_u16() == 429 { Failure::retry(msg) } else { Failure::refused(StatusCode::BAD_GATEWAY, msg) });
    }
    serde_json::from_str(&text).map_err(|e| Failure::uncertain(format!("upload reply was not JSON: {e}")))
}

/// YouTube's custom thumbnail limit.
const MAX_THUMBNAIL_BYTES: u64 = 2 * 1024 * 1024;

fn step_result(r: Result<(), String>) -> Value {
    match r {
        Ok(()) => json!({"status": "ok"}),
        Err(e) => json!({"status": "failed", "error": e}),
    }
}

/// A 403 that means the grant is missing a scope, in words the caller can act on.
fn scope_error(status: reqwest::StatusCode, body: &str, scope: &str) -> Option<String> {
    let insufficient = body.contains("insufficientPermissions") || body.contains("ACCESS_TOKEN_SCOPE_INSUFFICIENT")
        || body.to_ascii_lowercase().contains("insufficient authentication scopes");
    (status.as_u16() == 403 && insufficient).then(|| format!("the account's YouTube grant lacks {scope}; reconnect the account to add it"))
}

/// thumbnails.set: the image bytes as the body, the video id in the query.
async fn youtube_thumbnail(ctx: &SocialCtx, token: &str, video: &str, path: &str) -> Result<(), String> {
    let bytes = tokio::fs::read(path).await.map_err(|e| format!("read {path}: {e}"))?;
    let res = ctx
        .http
        .post(format!("{}/thumbnails/set", ctx.youtube_upload))
        .query(&[("videoId", video)])
        .bearer_auth(token)
        .header("Content-Type", mime_for(path))
        .body(bytes)
        .send()
        .await
        .map_err(|e| format!("thumbnails.set: {e}"))?;
    let status = res.status();
    if status.is_success() {
        return Ok(());
    }
    let body = res.text().await.unwrap_or_default();
    Err(scope_error(status, &body, "youtube.upload").unwrap_or_else(|| format!("thumbnails.set: HTTP {status}: {}", google_error(body))))
}

/// captions.insert: a multipart/related body of the snippet and the .srt.
async fn youtube_captions(ctx: &SocialCtx, token: &str, video: &str, path: &str, lang: &str) -> Result<(), String> {
    let srt = tokio::fs::read(path).await.map_err(|e| format!("read {path}: {e}"))?;
    let name = std::path::Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("captions");
    let meta = json!({"snippet": {"videoId": video, "language": lang, "name": name, "isDraft": false}});
    let boundary = "amux-captions-boundary";
    let mut body = format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta}\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
    body.extend_from_slice(&srt);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let res = ctx
        .http
        .post(format!("{}/captions", ctx.youtube_upload))
        .query(&[("uploadType", "multipart"), ("part", "snippet")])
        .bearer_auth(token)
        .header("Content-Type", format!("multipart/related; boundary={boundary}"))
        .body(body)
        .send()
        .await
        .map_err(|e| format!("captions.insert: {e}"))?;
    let status = res.status();
    if status.is_success() {
        return Ok(());
    }
    let body = res.text().await.unwrap_or_default();
    Err(scope_error(status, &body, "youtube.force-ssl").unwrap_or_else(|| format!("captions.insert: HTTP {status}: {}", google_error(body))))
}

/// Google's error message out of an error body, or the body cut short.
fn google_error(body: String) -> String {
    serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(String::from))
        .unwrap_or_else(|| body.chars().take(300).collect())
}

pub(crate) fn not_built(platform: &str) -> Response {
    match PLATFORMS.iter().find(|(id, _, _)| *id == platform) {
        Some((_, _, gate)) => (StatusCode::NOT_IMPLEMENTED, Json(json!({"ok": false, "error": format!("{platform} posting is not built yet"), "gate": gate}))).into_response(),
        None => err(StatusCode::BAD_REQUEST, format!("unknown platform {platform:?}; one of {}", PLATFORMS.iter().map(|p| p.0).collect::<Vec<_>>().join(", "))),
    }
}

pub(crate) struct PostRow {
    pub platform: String,
    pub account: String,
    pub post_id: String,
    pub url: String,
    pub caption: String,
    pub title: String,
    pub visibility: String,
    pub file: String,
    pub session: String,
    pub origin: String,
    pub posted_at: i64,
}

pub(crate) async fn insert_post(state: &AppState, r: PostRow) -> anyhow::Result<i64> {
    let (platform, post_id) = (r.platform.clone(), r.post_id.clone());
    state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO social_posts (platform, account, post_id, url, caption, title, visibility, file, session, origin, posted_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(platform, post_id) DO NOTHING",
                rusqlite::params![r.platform, r.account, r.post_id, r.url, r.caption, r.title, r.visibility, r.file, r.session, r.origin, r.posted_at],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        })
        .await?;
    let conn = state.store.read()?;
    Ok(conn.query_row(
        "SELECT id FROM social_posts WHERE platform = ?1 AND post_id = ?2",
        rusqlite::params![platform, post_id],
        |row| row.get(0),
    )?)
}

#[derive(Deserialize)]
struct TrackBody {
    platform: String,
    post_id: String,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    posted_at: Option<i64>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    caption: String,
    #[serde(default)]
    title: String,
}

async fn track(
    State(state): State<AppState>,
    Extension(ctx): Extension<Arc<SocialCtx>>,
    headers: HeaderMap,
    Json(b): Json<TrackBody>,
) -> Response {
    if !PLATFORMS.iter().any(|(id, _, _)| *id == b.platform) {
        return not_built(&b.platform);
    }
    let post_id = b.post_id.trim().to_string();
    if post_id.is_empty() {
        return err(StatusCode::BAD_REQUEST, "post_id is required");
    }
    let account = account_for(&ctx, &b.platform, b.account.as_deref()).unwrap_or_default();
    let named = b.account.as_deref().map(str::trim).filter(|a| !a.is_empty()).map(|_| account.clone());
    let url = b.url.unwrap_or_else(|| if b.platform == "youtube" { format!("https://www.youtube.com/watch?v={post_id}") } else { String::new() });
    let row = PostRow {
        platform: b.platform.clone(),
        account,
        post_id: post_id.clone(),
        url,
        caption: b.caption,
        title: b.title,
        visibility: String::new(),
        file: String::new(),
        session: caller(&headers),
        origin: "tracked".into(),
        posted_at: b.posted_at.unwrap_or_else(now),
    };
    let (platform, pid) = (b.platform.clone(), post_id.clone());
    let inserted = insert_post(&state, row).await;
    if let (Ok(_), Some(account)) = (&inserted, named) {
        // Tracking a post again with an account corrects the stored one; the insert
        // alone keeps the first, so a wrong name failed every metrics window.
        let fixed = state
            .store
            .write_async(move |conn| {
                let n = retrack_account(conn, &platform, &pid, &account)?;
                Ok(crate::db::WriteOutcome { applied: n > 0, events: vec![] })
            })
            .await;
        if let Err(e) = fixed {
            return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    }
    match inserted {
        Ok(id) => (StatusCode::CREATED, Json(json!({"ok": true, "id": id, "platform": b.platform, "post_id": post_id,
            "measured_by": if social_publish::publisher(&b.platform).is_some() { "social-metrics job at 24h, 72h, 7d" } else { "nothing yet: this platform's connector is not built" }}))).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Sets a tracked post's account; returns the rows changed (0 when it already matched).
pub(crate) fn retrack_account(conn: &rusqlite::Connection, platform: &str, post_id: &str, account: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE social_posts SET account = ?3 WHERE platform = ?1 AND post_id = ?2 AND account <> ?3",
        rusqlite::params![platform, post_id, account],
    )
}

#[derive(Deserialize, Default)]
struct ListQuery {
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

const POST_COLS: &str = "id, platform, account, post_id, url, caption, title, visibility, file, session, origin, posted_at";

fn post_json(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, i64>(0)?, "platform": r.get::<_, String>(1)?, "account": r.get::<_, String>(2)?,
        "post_id": r.get::<_, String>(3)?, "url": r.get::<_, String>(4)?, "caption": r.get::<_, String>(5)?,
        "title": r.get::<_, String>(6)?, "visibility": r.get::<_, String>(7)?, "file": r.get::<_, String>(8)?,
        "session": r.get::<_, String>(9)?, "origin": r.get::<_, String>(10)?, "posted_at": r.get::<_, i64>(11)?,
    }))
}

/// Every window for a post: its stored snapshot, or when it falls due.
fn windows_for(conn: &rusqlite::Connection, id: i64, posted_at: i64) -> Value {
    let mut out = serde_json::Map::new();
    for (w, secs) in WINDOWS {
        let snap = conn
            .query_row(
                "SELECT fetched_at, metrics, measured, error, attempts FROM social_post_metrics WHERE post_row = ?1 AND win = ?2",
                rusqlite::params![id, w],
                |r| Ok(json!({
                    "fetched_at": r.get::<_, i64>(0)?,
                    "metrics": serde_json::from_str::<Value>(&r.get::<_, String>(1)?).unwrap_or(Value::Null),
                    "measured": r.get::<_, i64>(2)? == 1,
                    "error": r.get::<_, Option<String>>(3)?,
                    "attempts": r.get::<_, i64>(4)?,
                })),
            )
            .ok();
        out.insert((*w).into(), snap.unwrap_or_else(|| json!({"measured": false, "due_at": posted_at + secs})));
    }
    Value::Object(out)
}

async fn list(State(state): State<AppState>, Query(q): Query<ListQuery>) -> Response {
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    };
    let limit = q.limit.unwrap_or(200).clamp(1, 2000);
    let sql = format!("SELECT {POST_COLS} FROM social_posts WHERE (?1 IS NULL OR platform = ?1) ORDER BY posted_at DESC LIMIT ?2");
    let rows: Vec<Value> = match conn.prepare(&sql) {
        Ok(mut st) => st
            .query_map(rusqlite::params![q.platform, limit], post_json)
            .map(|it| it.flatten().collect())
            .unwrap_or_default(),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let posts: Vec<Value> = rows
        .into_iter()
        .map(|mut p| {
            let w = windows_for(&conn, p["id"].as_i64().unwrap_or(0), p["posted_at"].as_i64().unwrap_or(0));
            p["windows"] = w;
            p
        })
        .collect();
    Json(json!({"measured": true, "n_considered": posts.len(), "posts": posts})).into_response()
}

fn load_post(state: &AppState, id: i64) -> Result<Value, Box<Response>> {
    let conn = state.store.read().map_err(|e| Box::new(err(StatusCode::SERVICE_UNAVAILABLE, e.to_string())))?;
    let mut p = conn
        .query_row(&format!("SELECT {POST_COLS} FROM social_posts WHERE id = ?1"), [id], post_json)
        .map_err(|_| Box::new(err(StatusCode::NOT_FOUND, format!("no social post {id}"))))?;
    p["windows"] = windows_for(&conn, id, p["posted_at"].as_i64().unwrap_or(0));
    Ok(p)
}

async fn one(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match load_post(&state, id) {
        Ok(p) => Json(p).into_response(),
        Err(r) => *r,
    }
}

async fn live_metrics(
    State(state): State<AppState>,
    Extension(ctx): Extension<Arc<SocialCtx>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let post = match load_post(&state, id) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    match fetch_metrics(&ctx, &state, headers, &post).await {
        Ok(m) => Json(json!({"ok": true, "measured": true, "post": id, "metrics": m})).into_response(),
        Err(e) => (metrics_failure_status(&e), Json(json!({"ok": false, "measured": false, "post": id, "error": e}))).into_response(),
    }
}

/// A platform declining is not a platform failing (AF-1152). A token it refuses
/// is amux's credential to fix, and a post with no numbers yet is an answer
/// (`measured: false` says so); only the rest is a bad gateway.
fn metrics_failure_status(error: &str) -> StatusCode {
    if error.contains("shows no numbers") {
        StatusCode::OK
    } else if error.starts_with("HTTP 401") || error.starts_with("HTTP 403") {
        StatusCode::FORBIDDEN
    } else {
        StatusCode::BAD_GATEWAY
    }
}

/// Current reach and engagement for a stored post, read from the platform.
pub async fn fetch_metrics(ctx: &SocialCtx, state: &AppState, headers: HeaderMap, post: &Value) -> Result<Value, String> {
    let platform = post["platform"].as_str().unwrap_or("");
    match social_publish::publisher(platform) {
        Some(p) => p.metrics(ctx, state, headers, post).await,
        None => Err(format!("{platform} metrics are not built yet")),
    }
}

async fn get_json(ctx: &SocialCtx, token: &str, url: &str) -> Result<Value, String> {
    let r = ctx.http.get(url).bearer_auth(token).send().await.map_err(|e| e.to_string())?;
    let status = r.status();
    let text = r.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("HTTP {status}: {}", google_error(text)));
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// Poll the video's processing until YouTube says it succeeded or failed, so
/// the post record carries a link that plays. Gives up after about two
/// minutes at the live interval and returns the last status it read
/// (`unreadable` when it could not read one).
async fn youtube_processing(ctx: &SocialCtx, token: &str, video: &str) -> String {
    let mut last = "unreadable".to_string();
    for i in 0..24 {
        if i > 0 {
            tokio::time::sleep(ctx.poll_interval).await;
        }
        let Ok(v) = get_json(ctx, token, &format!("{}/videos?part=processingDetails,status&id={video}", ctx.youtube_api)).await else {
            break;
        };
        let item = &v["items"][0];
        let upload = item["status"]["uploadStatus"].as_str().unwrap_or("");
        let processing = item["processingDetails"]["processingStatus"].as_str().unwrap_or("");
        last = match (upload, processing) {
            ("processed", _) | (_, "succeeded") => return "succeeded".into(),
            ("failed", _) | (_, "failed") | (_, "terminated") => return "failed".into(),
            ("rejected", _) => return "rejected".into(),
            (u, "") if !u.is_empty() => u.to_string(),
            (_, p) if !p.is_empty() => p.to_string(),
            _ => last,
        };
    }
    last
}

/// Data API counters (live) plus Analytics totals (which lag one to three days).
/// YouTube's APIs do not expose thumbnail impressions, so `impressions` is null
/// and says so; views are the reach figure.
async fn youtube_metrics(ctx: &SocialCtx, token: &str, video: &str, posted_at: i64) -> Result<Value, String> {
    let v = get_json(ctx, token, &format!("{}/videos?part=statistics,status&id={video}", ctx.youtube_api)).await?;
    let item = v["items"].get(0).ok_or_else(|| format!("YouTube returned no video {video} for this account"))?;
    let stat = |k: &str| item["statistics"][k].as_str().and_then(|s| s.parse::<i64>().ok());
    let start = chrono::DateTime::from_timestamp(posted_at, 0).unwrap_or_default().format("%Y-%m-%d");
    let end = chrono::Utc::now().format("%Y-%m-%d");
    let metrics = "views,likes,comments,shares,estimatedMinutesWatched,averageViewDuration,subscribersGained";
    let analytics = get_json(ctx, token, &format!(
        "{}/reports?ids=channel==MINE&startDate={start}&endDate={end}&metrics={metrics}&filters=video=={video}",
        ctx.youtube_analytics
    )).await;
    let (a, a_status) = match &analytics {
        Ok(rep) => match rep["rows"].get(0).and_then(Value::as_array) {
            Some(row) => {
                let names: Vec<&str> = rep["columnHeaders"].as_array().map(|h| h.iter().filter_map(|c| c["name"].as_str()).collect()).unwrap_or_default();
                let m: serde_json::Map<String, Value> = names.iter().zip(row).map(|(n, v)| (n.to_string(), v.clone())).collect();
                (Value::Object(m), json!({"measured": true}))
            }
            None => (Value::Null, json!({"measured": false, "why_unmeasured": "no Analytics rows yet; YouTube Analytics lags one to three days"})),
        },
        Err(e) => (Value::Null, json!({"measured": false, "why_unmeasured": e})),
    };
    let views = stat("viewCount");
    let likes = stat("likeCount");
    let comments = stat("commentCount");
    let shares = a["shares"].as_i64();
    let engagement = match (likes, comments) {
        (Some(l), Some(c)) => Some(l + c + shares.unwrap_or(0)),
        _ => None,
    };
    Ok(json!({
        "views": views, "likes": likes, "comments": comments, "shares": shares,
        "engagement": engagement,
        "watch_minutes": a["estimatedMinutesWatched"], "avg_view_seconds": a["averageViewDuration"],
        "subscribers_gained": a["subscribersGained"],
        "impressions": Value::Null,
        "impressions_note": "YouTube's APIs do not expose thumbnail impressions; views is the reach figure",
        "privacy_status": item["status"]["privacyStatus"],
        "age_secs": now() - posted_at,
        "sources": {"data_api": {"measured": true}, "analytics": a_status},
    }))
}

/// The windows that have passed for posts without a measured snapshot:
/// `(post row, window)`. Unmeasured rows are retried up to `max_attempts`.
pub fn due_windows(conn: &rusqlite::Connection, at: i64, max_attempts: i64) -> rusqlite::Result<Vec<(i64, &'static str)>> {
    let mut out = Vec::new();
    let marks = vec!["?"; social_publish::MEASURED.len()].join(", ");
    let mut st = conn.prepare(&format!("SELECT id, posted_at FROM social_posts WHERE platform IN ({marks})"))?;
    let posts: Vec<(i64, i64)> = st
        .query_map(rusqlite::params_from_iter(social_publish::MEASURED), |r| Ok((r.get(0)?, r.get(1)?)))?
        .flatten()
        .collect();
    for (id, posted_at) in posts {
        for (w, secs) in WINDOWS {
            if at < posted_at + secs {
                continue;
            }
            let prior: Option<(i64, i64, i64)> = conn
                .query_row(
                    "SELECT measured, attempts, fetched_at FROM social_post_metrics WHERE post_row = ?1 AND win = ?2",
                    rusqlite::params![id, w],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .ok();
            match prior {
                Some((1, _, _)) => {}
                // Spent, then once a day: a missing token scope burned all 12
                // attempts in a day, and granting it later fixed nothing.
                Some((_, n, fetched)) if n >= max_attempts && at - fetched < 86_400 => {}
                _ => out.push((id, *w)),
            }
        }
    }
    Ok(out)
}

/// One pass of the `social-metrics` job: snapshot every due window. Returns a
/// summary for the log line.
pub async fn snapshot_pass(ctx: &SocialCtx, state: &AppState) -> Value {
    let due = match state.store.read().map_err(|e| e.to_string()).and_then(|c| due_windows(&c, now(), 12).map_err(|e| e.to_string())) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(job = "social-metrics", measured = false, why_unmeasured = %e, "could not list due windows");
            return json!({"measured": false, "why_unmeasured": e});
        }
    };
    let (mut ok, mut failed) = (0, 0);
    for (id, window) in &due {
        let post = match load_post(state, *id) {
            Ok(p) => p,
            Err(_) => continue,
        };
        // The server itself reads its own posts' numbers: named as a job, so
        // the connector mint records who it was for (governance PR 4).
        let res = fetch_metrics(ctx, state, crate::api::org::policy_headers("job:social-metrics"), &post).await;
        let (metrics, measured, error) = match res {
            Ok(m) => (m, 1, None),
            Err(e) => (Value::Null, 0, Some(e)),
        };
        if measured == 1 { ok += 1 } else { failed += 1 }
        if let Some(e) = &error {
            tracing::warn!(job = "social-metrics", post = id, window, verdict = "social_snapshot_failed", error = %e, "window snapshot failed; retried next pass");
        }
        let (id, window, m) = (*id, window.to_string(), metrics.to_string());
        let _ = state.store.write_async(move |conn| {
            conn.execute(
                "INSERT INTO social_post_metrics (post_row, win, fetched_at, metrics, measured, error, attempts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)
                 ON CONFLICT(post_row, win) DO UPDATE SET fetched_at = ?3, metrics = ?4, measured = ?5, error = ?6, attempts = attempts + 1",
                rusqlite::params![id, window, now(), m, measured, error],
            )?;
            Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
        }).await;
    }
    if !due.is_empty() {
        tracing::info!(job = "social-metrics", measured = true, n_considered = due.len(), ok, failed, "social window snapshots taken");
    }
    json!({"measured": true, "n_considered": due.len(), "ok": ok, "failed": failed})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_numbers_asks_for_no_upload_scope() {
        assert!(!super::YOUTUBE_READ_SCOPES.contains("upload"));
        assert!(super::YOUTUBE_READ_SCOPES.contains("youtube.readonly"));
        assert!(super::YOUTUBE_READ_SCOPES.contains("yt-analytics.readonly"));
    }

    #[test]
    fn a_title_comes_from_the_caption_and_fits_youtube() {
        assert_eq!(youtube_title(None, "Eight agents, one board\nmore text"), "Eight agents, one board");
        assert_eq!(youtube_title(Some("  "), "cap"), "cap");
        assert_eq!(youtube_title(Some("a <b> c"), ""), "a b c");
        assert_eq!(youtube_title(Some(&"x".repeat(150)), "").chars().count(), 100);
    }

    #[test]
    fn tracking_again_with_an_account_corrects_it() {
        // amux-gtm tracked a Short as "amux_io" (the channel handle); the token
        // mint needs the Google account, and every 24h attempt failed (2026-11-06).
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../migrations/0134_social_posts.sql")).unwrap();
        conn.execute("INSERT INTO social_posts (platform, account, post_id, posted_at) VALUES ('youtube', 'amux_io', 'v1', 1000)", []).unwrap();
        assert_eq!(retrack_account(&conn, "youtube", "v1", "hello@amux.io").unwrap(), 1);
        assert_eq!(retrack_account(&conn, "youtube", "v1", "hello@amux.io").unwrap(), 0);
        let a: String = conn.query_row("SELECT account FROM social_posts WHERE post_id = 'v1'", [], |r| r.get(0)).unwrap();
        assert_eq!(a, "hello@amux.io");
    }

    #[test]
    fn linkedin_page_posts_are_measured() {
        // e39611d5c built LinkedIn's metrics read, but the windows job never
        // polled it: five page posts had no snapshot (amux-gtm, 2026-11-03).
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../migrations/0134_social_posts.sql")).unwrap();
        conn.execute("INSERT INTO social_posts (platform, account, post_id, posted_at) VALUES ('linkedin', 'amux', 'urn:li:ugcPost:1', 1000)", []).unwrap();
        assert_eq!(due_windows(&conn, 1000 + 86_400, 3).unwrap(), vec![(1, "24h")]);
    }

    #[test]
    fn a_window_is_due_once_it_passes_and_stops_once_measured_or_exhausted() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../migrations/0134_social_posts.sql")).unwrap();
        conn.execute("INSERT INTO social_posts (platform, account, post_id, posted_at) VALUES ('youtube', 'a', 'v1', 1000)", []).unwrap();
        conn.execute("INSERT INTO social_posts (platform, account, post_id, posted_at) VALUES ('tiktok', 'a', 't1', 1000)", []).unwrap();
        assert!(due_windows(&conn, 1000 + 86_399, 3).unwrap().is_empty());
        assert_eq!(due_windows(&conn, 1000 + 86_400, 3).unwrap(), vec![(1, "24h")], "platforms with no metrics read are not polled");
        assert_eq!(due_windows(&conn, 1000 + 700_000, 3).unwrap().len(), 3);
        conn.execute("INSERT INTO social_post_metrics (post_row, win, fetched_at, metrics, measured, attempts) VALUES (1, '24h', 1, '{}', 1, 1)", []).unwrap();
        conn.execute("INSERT INTO social_post_metrics (post_row, win, fetched_at, metrics, measured, attempts) VALUES (1, '72h', 1, 'null', 0, 1)", []).unwrap();
        conn.execute("INSERT INTO social_post_metrics (post_row, win, fetched_at, metrics, measured, attempts) VALUES (1, '7d', 650000, 'null', 0, 3)", []).unwrap();
        assert_eq!(due_windows(&conn, 1000 + 700_000, 3).unwrap(), vec![(1, "72h")], "measured and exhausted windows are skipped, a failed one retried");
        assert_eq!(due_windows(&conn, 650_000 + 86_400, 3).unwrap(), vec![(1, "72h"), (1, "7d")], "a spent window is tried again a day on");
    }
}

#[cfg(test)]
mod metrics_status_tests {
    use super::*;

    #[test]
    fn a_platform_declining_is_not_a_bad_gateway() {
        let scopes = "HTTP 403 Forbidden: Request had insufficient authentication scopes.";
        assert_eq!(metrics_failure_status(scopes), StatusCode::FORBIDDEN);
        assert_eq!(metrics_failure_status("HTTP 401 Unauthorized: x"), StatusCode::FORBIDDEN);
        let none_yet = "LinkedIn shows no numbers for this post yet";
        assert_eq!(metrics_failure_status(none_yet), StatusCode::OK);
        assert_eq!(metrics_failure_status("HTTP 500 Internal: x"), StatusCode::BAD_GATEWAY);
        assert_eq!(metrics_failure_status("connection reset"), StatusCode::BAD_GATEWAY);
    }
}

#[cfg(test)]
mod youtube_brand_alias_tests {
    use super::youtube_brand_alias;

    #[test]
    fn a_bare_label_posts_as_its_brand_channel_unless_an_account_holds_the_name() {
        let home = tempfile::tempdir().unwrap();
        let google = home.path().join("connectors").join("google");
        std::fs::create_dir_all(&google).unwrap();
        let alias = |a: &str| youtube_brand_alias(home.path(), a.to_string());
        assert_eq!(alias("mixpeek"), "mixpeek", "no channel connected: the name is left alone");
        std::fs::write(google.join("mixpeek@youtube.brand.json"), "{}").unwrap();
        assert_eq!(alias("mixpeek"), "mixpeek@youtube.brand");
        assert_eq!(alias("mixpeek@youtube.brand"), "mixpeek@youtube.brand");
        assert_eq!(alias("hello@amux.io"), "hello@amux.io", "an email is never aliased");
        std::fs::write(google.join("mixpeek.json"), "{}").unwrap();
        assert_eq!(alias("mixpeek"), "mixpeek", "a stored account of that exact name wins");
    }
}
