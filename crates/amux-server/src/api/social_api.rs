//! Social connectors' API guides and the `api` pass-through (owner, 11-30,
//! MSG-121175: "Each connector in amux should also understand how to use the full
//! set of apis so I can do stuff like analytics"). Plan:
//! docs/design/social-connectors.md, phase 1.
//!
//! - `GET /api/connectors/{id}/guide`: what a worker needs to use the platform's
//!   API: base URL, endpoints, scopes, rate limits, analytics fields, and which
//!   calls reach people outside.
//! - `POST /api/connectors/{id}/api {method, path, query?, body?}`: one call to the
//!   platform with the connector's credential, attached here, so the worker never
//!   holds the token. A read (GET) runs for any worker. A write (any other method)
//!   reaches people outside, so it runs only for the owner; a worker's write is
//!   refused with the way through the approval flow (`POST /api/outbound`, the
//!   owner's rule of 2026-11-25 that all direct outbound waits for him).
//!
//! Verdicts: social_api_call (platform, method, status), social_api_write_refused,
//! social_api_no_credential.

use super::AppState;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{json, Value};

/// How a platform's credential is attached.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cred {
    /// `Authorization: Bearer <env>`.
    Bearer(&'static str),
    /// AT Protocol: a session from handle + app password, then its accessJwt.
    Bluesky { handle: &'static str, password: &'static str },
    /// Reddit script app: a password-grant token, then `Authorization: Bearer`.
    Reddit { client_id: &'static str, secret: &'static str, user: &'static str, password: &'static str },
}

pub struct Platform {
    pub id: &'static str,
    pub base: &'static str,
    pub cred: Cred,
    /// Extra headers every call needs (LinkedIn's version headers).
    pub headers: &'static [(&'static str, &'static str)],
    pub guide: &'static str,
}

pub const PLATFORMS: &[Platform] = &[
    Platform {
        id: "instagram",
        base: "https://graph.instagram.com/v21.0",
        cred: Cred::Bearer("INSTAGRAM_ACCESS_TOKEN"),
        headers: &[],
        guide: "Instagram API with Instagram Login (a Business or Creator account).\n\
- Profile: GET /me?fields=id,username,account_type,media_count,followers_count\n\
- Media: GET /me/media?fields=id,caption,media_type,permalink,timestamp,like_count,comments_count\n\
- Insights (read): GET /{media-id}/insights?metric=reach,likes,comments,shares,saved,total_interactions; account: GET /me/insights?metric=reach,follower_count,profile_views&period=day\n\
- Comments: GET /{media-id}/comments; reply (write): POST /{comment-id}/replies?message=...\n\
- Publish (write): POST /me/media (image_url or video_url, caption) then POST /me/media_publish?creation_id=...\n\
- DMs (write, needs instagram_business_manage_messages and app review): POST /me/messages {recipient:{id}, message:{text}}\n\
Scopes: instagram_business_basic, instagram_business_content_publish, instagram_business_manage_comments, instagram_business_manage_messages, instagram_business_manage_insights. Rate limit: about 200 calls per hour per user.",
    },
    Platform {
        id: "facebook",
        base: "https://graph.facebook.com/v21.0",
        cred: Cred::Bearer("FACEBOOK_PAGE_TOKEN"),
        headers: &[],
        guide: "Graph API with a Page access token.\n\
- Page: GET /me?fields=id,name,followers_count,fan_count\n\
- Posts: GET /me/posts?fields=id,message,created_time,permalink_url\n\
- Insights (read): GET /{post-id}/insights?metric=post_impressions,post_engaged_users,post_clicks; page: GET /me/insights?metric=page_impressions,page_post_engagements&period=day\n\
- Comments: GET /{post-id}/comments; reply (write): POST /{comment-id}/comments?message=...\n\
- Publish (write): POST /me/feed?message=...&link=...\n\
- Messenger (write, needs pages_messaging): POST /me/messages {recipient:{id}, message:{text}, messaging_type:RESPONSE}\n\
Scopes: pages_show_list, pages_read_engagement, pages_manage_posts, pages_read_user_content, pages_manage_engagement, read_insights, pages_messaging. Rate limit: Page tier, about 4800 calls per 24 h per engaged user.",
    },
    Platform {
        id: "threads",
        base: "https://graph.threads.net/v1.0",
        cred: Cred::Bearer("THREADS_ACCESS_TOKEN"),
        headers: &[],
        guide: "Threads API.\n\
- Profile: GET /me?fields=id,username,threads_biography\n\
- Threads: GET /me/threads?fields=id,text,permalink,timestamp\n\
- Insights (read): GET /{thread-id}/insights?metric=views,likes,replies,reposts,quotes; account: GET /me/threads_insights?metric=views,likes,replies,followers_count\n\
- Replies: GET /{thread-id}/replies; reply (write): POST /me/threads?media_type=TEXT&text=...&reply_to_id=... then POST /me/threads_publish?creation_id=...\n\
- Publish (write): the same two steps without reply_to_id.\n\
Scopes: threads_basic, threads_content_publish, threads_manage_replies, threads_read_replies, threads_manage_insights. Rate limit: 250 posts and 1000 replies per 24 h.",
    },
    Platform {
        id: "tiktok",
        base: "https://open.tiktokapis.com/v2",
        cred: Cred::Bearer("TIKTOK_ACCESS_TOKEN"),
        headers: &[],
        guide: "TikTok Display API and Content Posting API. No public comment or DM API: those are browser actions.\n\
- Profile: GET /user/info/?fields=open_id,display_name,follower_count,following_count,likes_count,video_count\n\
- Videos (read): POST /video/list/?fields=id,title,create_time,share_url,view_count,like_count,comment_count,share_count {max_count:20}\n\
- Video stats: POST /video/query/?fields=id,view_count,like_count,comment_count,share_count {filters:{video_ids:[...]}}\n\
- Publish (write): POST /post/publish/video/init/ then upload; posts stay private until TikTok audits the app.\n\
Scopes: user.info.basic, user.info.stats, video.list, video.publish. Rate limit: about 600 requests per minute per endpoint.",
    },
    Platform {
        id: "x",
        base: "https://api.x.com/2",
        cred: Cred::Bearer("X_ACCESS_TOKEN"),
        headers: &[],
        guide: "X API v2 (paid access, Basic or above), with a user-context OAuth 2.0 token.\n\
- Me: GET /users/me?user.fields=public_metrics\n\
- Posts: GET /users/{id}/tweets?tweet.fields=public_metrics,created_at; one: GET /tweets/{id}?tweet.fields=public_metrics,non_public_metrics,organic_metrics\n\
- Mentions: GET /users/{id}/mentions\n\
- Post or reply (write): POST /tweets {text, reply:{in_reply_to_tweet_id}}\n\
- DM (write): POST /dm_conversations/with/{participant_id}/messages {text}\n\
- Like (write): POST /users/{id}/likes {tweet_id}; follow (write): POST /users/{id}/following {target_user_id}\n\
Scopes: tweet.read, tweet.write, users.read, like.write, follows.write, dm.read, dm.write, offline.access. Rate limits are per endpoint and per tier (Basic: 100 posts per 24 h per user).",
    },
    Platform {
        id: "linkedin",
        base: "https://api.linkedin.com",
        cred: Cred::Bearer("LINKEDIN_ACCESS_TOKEN"),
        headers: &[("LinkedIn-Version", super::social_native::LI_VERSION), ("X-Restli-Protocol-Version", "2.0.0")],
        guide: "LinkedIn APIs. Posting as yourself is self-serve; page posts, comments and page analytics need the Community Management API (an application LinkedIn approves). There is no DM API: DMs are browser actions.\n\
- Me: GET /v2/userinfo\n\
- Post (write): POST /rest/posts {author:urn:li:person:<id>, commentary, visibility:PUBLIC, distribution:{feedDistribution:MAIN_FEED}, lifecycleState:PUBLISHED}\n\
- Comments (Community Management): GET /rest/socialActions/{post-urn}/comments; comment (write): POST /rest/socialActions/{post-urn}/comments {actor, message:{text}}\n\
- Page analytics (Community Management): GET /rest/organizationalEntityShareStatistics?q=organizationalEntity&organizationalEntity=urn:li:organization:<id>; followers: GET /rest/organizationalEntityFollowerStatistics?q=organizationalEntity&organizationalEntity=...\n\
Scopes: openid, profile, w_member_social; Community Management adds r_organization_social, w_organization_social, rw_organization_admin. Rate limit: per app and member, daily.",
    },
    Platform {
        id: "bluesky",
        base: "https://bsky.social/xrpc",
        cred: Cred::Bluesky { handle: "BLUESKY_HANDLE", password: "BLUESKY_APP_PASSWORD" },
        headers: &[],
        guide: "AT Protocol (free). The connector opens a session from the handle and app password.\n\
- Profile: GET /app.bsky.actor.getProfile?actor=<handle> (followersCount, postsCount)\n\
- Feed and stats: GET /app.bsky.feed.getAuthorFeed?actor=<handle> (likeCount, repostCount, replyCount per post)\n\
- Notifications (replies, mentions): GET /app.bsky.notification.listNotifications\n\
- Post or reply (write): POST /com.atproto.repo.createRecord {repo:<did>, collection:app.bsky.feed.post, record:{text, createdAt, reply?}}\n\
- Like or follow (write): createRecord with collection app.bsky.feed.like or app.bsky.graph.follow\n\
- DMs (write): chat.bsky.convo.* with the atproto-proxy header did:web:api.bsky.chat#bsky_chat\n\
Rate limit: 5000 points per hour per account (a create is 3).",
    },
    Platform {
        id: "reddit",
        base: "https://oauth.reddit.com",
        cred: Cred::Reddit { client_id: "REDDIT_CLIENT_ID", secret: "REDDIT_CLIENT_SECRET", user: "REDDIT_USERNAME", password: "REDDIT_PASSWORD" },
        headers: &[("User-Agent", "amux/1.0 (by amux connectors)")],
        guide: "Reddit API (free tier) with a script app.\n\
- Me: GET /api/v1/me\n\
- Your posts and comments: GET /user/<name>/submitted, /user/<name>/comments (score, num_comments)\n\
- Inbox: GET /message/inbox\n\
- Comment or reply (write): POST /api/comment (form: thing_id, text)\n\
- Post (write): POST /api/submit (form: sr, kind=self|link, title, text|url)\n\
- DM (write): POST /api/compose (form: to, subject, text)\n\
Scopes for a script app: everything the account can do. Rate limit: 100 queries per minute per client.",
    },
];

pub fn platform(id: &str) -> Option<&'static Platform> {
    PLATFORMS.iter().find(|p| p.id == id)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/connectors/{id}/guide", axum::routing::get(guide))
        .route("/api/connectors/{id}/api", axum::routing::post(api_call))
}

fn env(key: &str) -> Option<String> {
    let file = crate::config::parse_env_file(&crate::config::amux_home().join("server.env"));
    file.get(key).cloned().or_else(|| std::env::var(key).ok()).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// The base URL a platform's calls go to: AMUX_SOCIAL_API_BASE_<ID> overrides
/// (tests, and a self-hosted PDS for Bluesky).
fn base_of(p: &Platform) -> String {
    env(&format!("AMUX_SOCIAL_API_BASE_{}", p.id.to_ascii_uppercase())).unwrap_or_else(|| p.base.to_string())
}

pub(crate) fn cred_keys(c: &Cred) -> Vec<&'static str> {
    match c {
        Cred::Bearer(k) => vec![k],
        Cred::Bluesky { handle, password } => vec![handle, password],
        Cred::Reddit { client_id, secret, user, password } => vec![client_id, secret, user, password],
    }
}

async fn guide(Path(id): Path<String>) -> Response {
    let Some(p) = platform(&id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": format!("no API guide for {id}"), "platforms": PLATFORMS.iter().map(|p| p.id).collect::<Vec<_>>() }))).into_response();
    };
    let keys = cred_keys(&p.cred);
    let missing: Vec<&str> = keys.iter().copied().filter(|k| env(k).is_none()).collect();
    Json(json!({
        "id": p.id,
        "base": base_of(p),
        "credentials": keys,
        "connected": missing.is_empty(),
        "missing": missing,
        "guide": p.guide,
        "call": format!("POST /api/connectors/{}/api {{\"method\":\"GET\",\"path\":\"/...\",\"query\":{{}},\"body\":null}}", p.id),
        "writes": "a write (POST, PUT, PATCH, DELETE) reaches people outside: only the owner runs one here; a worker files it through POST /api/outbound and the owner approves",
    }))
    .into_response()
}

/// [`bearer`] with the credential lookup supplied, so a caller can read an
/// account's own `<KEY>_<ACCOUNT>` first (api/social_account.rs).
pub(crate) async fn bearer_with(http: &reqwest::Client, p: &Platform, base: &str, env: &(dyn Fn(&str) -> Option<String> + Sync)) -> Result<String, String> {
    match p.cred {
        Cred::Bearer(k) => env(k).ok_or_else(|| format!("{k} is not set")),
        Cred::Bluesky { handle, password } => {
            let (h, pw) = (env(handle).ok_or(format!("{handle} is not set"))?, env(password).ok_or(format!("{password} is not set"))?);
            let r = http.post(format!("{base}/com.atproto.server.createSession")).json(&json!({ "identifier": h, "password": pw })).send().await.map_err(|e| e.to_string())?;
            let v: Value = r.json().await.map_err(|e| e.to_string())?;
            v["accessJwt"].as_str().map(str::to_string).ok_or_else(|| format!("no session: {}", v["message"].as_str().unwrap_or("createSession refused")))
        }
        Cred::Reddit { client_id, secret, user, password } => {
            let (id, sec, u, pw) = (
                env(client_id).ok_or(format!("{client_id} is not set"))?,
                env(secret).ok_or(format!("{secret} is not set"))?,
                env(user).ok_or(format!("{user} is not set"))?,
                env(password).ok_or(format!("{password} is not set"))?,
            );
            let token_url = env("AMUX_SOCIAL_API_TOKEN_REDDIT").unwrap_or_else(|| "https://www.reddit.com/api/v1/access_token".into());
            let r = http.post(token_url).basic_auth(id, Some(sec)).header("User-Agent", "amux/1.0 (by amux connectors)")
                .form(&[("grant_type", "password"), ("username", u.as_str()), ("password", pw.as_str())]).send().await.map_err(|e| e.to_string())?;
            let v: Value = r.json().await.map_err(|e| e.to_string())?;
            v["access_token"].as_str().map(str::to_string).ok_or_else(|| "no Reddit token".to_string())
        }
    }
}

async fn api_call(State(_state): State<AppState>, headers: HeaderMap, Path(id): Path<String>, Json(body): Json<Value>) -> Response {
    let Some(p) = platform(&id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": format!("{id} has no API pass-through") }))).into_response();
    };
    let method = body.get("method").and_then(Value::as_str).unwrap_or("GET").to_ascii_uppercase();
    let path = body.get("path").and_then(Value::as_str).unwrap_or("").to_string();
    if !path.starts_with('/') || path.contains("://") || path.contains("..") {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "path is the platform path, starting with / (no host, no ..)" }))).into_response();
    }
    let who = super::social::caller(&headers);
    let owner = super::standing_approvals::is_owner_request(&headers);
    if method != "GET" && !owner {
        tracing::warn!(target: "amux::social", platform = p.id, method = %method, path = %path, caller = %who, measured = true, n_considered = 1,
            verdict = "social_api_write_refused", "a worker's write through the social API pass-through needs the owner's approval");
        return (StatusCode::FORBIDDEN, Json(json!({
            "error": "a write reaches people outside, so it waits for the owner",
            "code": "outbound_needs_approval",
            "next": "POST /api/outbound with the exact text, where it goes and why; the owner approves it, then it is sent",
        }))).into_response();
    }
    let base = base_of(p);
    let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(60)).build().unwrap_or_default();
    // `account` reads that account's own `<KEY>_<ACCOUNT>` (refreshed first
    // when due), as the publishers do; with none given and no default key, the
    // one named account there is (2026-12-10: X @mixpeek read as "not set").
    let file_env = crate::config::parse_env_file(&crate::config::amux_home().join("server.env"));
    let mut account = body.get("account").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if account.is_empty() {
        if let Cred::Bearer(k) = p.cred {
            let named = super::connectors::named_accounts(&file_env, k);
            if env(k).is_none() && named.len() == 1 {
                account = named[0].clone();
            }
        }
    }
    if !account.is_empty() {
        if let super::connectors::Refresh::Failed(why) =
            super::connectors::refresh_social_token(&crate::config::amux_home(), p.id, &account).await
        {
            tracing::warn!(target: "amux::social", verdict = "api_call_refresh_failed", platform = p.id, %account, %why);
        }
    }
    let slug: String = account.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    let lookup = |k: &str| -> Option<String> {
        let own = (!slug.is_empty()).then(|| env(&format!("{k}_{slug}"))).flatten();
        own.or_else(|| env(k))
    };
    let token = match bearer_with(&http, p, &base, &lookup).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(target: "amux::social", platform = p.id, measured = false, n_considered = 1, verdict = "social_api_no_credential", "{e}");
            return (StatusCode::PRECONDITION_FAILED, Json(json!({ "error": e, "code": "no_credential", "set": format!("POST /api/connectors/{}/credentials", p.id) }))).into_response();
        }
    };
    let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET);
    let mut req = http.request(m, format!("{base}{path}")).bearer_auth(token);
    for (k, v) in p.headers {
        req = req.header(*k, *v);
    }
    if let Some(q) = body.get("query").and_then(Value::as_object) {
        let pairs: Vec<(String, String)> = q.iter().map(|(k, v)| (k.clone(), v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))).collect();
        req = req.query(&pairs);
    }
    if let Some(b) = body.get("body").filter(|b| !b.is_null()) {
        req = req.json(b);
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": e.to_string() }))).into_response(),
    };
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    tracing::info!(target: "amux::social", platform = p.id, method = %method, path = %path, status, caller = %who, measured = true, n_considered = 1,
        verdict = "social_api_call", "a call through the social API pass-through");
    let data: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    Json(json!({ "platform": p.id, "status": status, "data": data })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_platform_has_a_guide_and_a_credential() {
        for id in ["instagram", "facebook", "threads", "tiktok", "x", "linkedin", "bluesky", "reddit"] {
            let p = platform(id).unwrap_or_else(|| panic!("{id} missing"));
            assert!(p.guide.len() > 200, "{id}: a real guide");
            assert!(p.base.starts_with("https://"), "{id}");
            assert!(!cred_keys(&p.cred).is_empty(), "{id}");
        }
    }

    // A worker's write is refused before any credential is read or any call made;
    // the owner's GET goes out with the bearer and the platform's headers.
    #[tokio::test]
    async fn a_worker_write_is_refused_and_a_read_carries_the_credential() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String, String)>::new()));
        let s2 = seen.clone();
        let fake = Router::new().fallback(move |req: Request<Body>| {
            let s = s2.clone();
            async move {
                let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                let ver = req.headers().get("linkedin-version").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                s.lock().unwrap().push((req.uri().to_string(), auth, ver));
                Json(json!({"id": "me"}))
            }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, fake).await.unwrap() });
        std::env::set_var("AMUX_SOCIAL_API_BASE_LINKEDIN", format!("http://{addr}"));
        std::env::set_var("LINKEDIN_ACCESS_TOKEN", "tok-123");
        let app = routes().with_state(crate::api::standing_approvals::tests::test_state());

        let req = |m: &str, b: Value, h: &[(&str, &str)]| {
            let mut r = Request::builder().method("POST").uri("/api/connectors/linkedin/api").header("content-type", "application/json");
            for (k, v) in h {
                r = r.header(*k, *v);
            }
            let _ = m;
            r.body(Body::from(b.to_string())).unwrap()
        };
        let r = app.clone().oneshot(req("POST", json!({"method": "POST", "path": "/rest/posts", "body": {"commentary": "hi"}}), &[("x-amux-session", "social-media")])).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert!(seen.lock().unwrap().is_empty(), "nothing reached the platform");

        let r = app.clone().oneshot(req("GET", json!({"method": "GET", "path": "/v2/userinfo", "query": {"a": "1"}}), &[("x-amux-session", "social-media")])).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls, vec![("/v2/userinfo?a=1".to_string(), "Bearer tok-123".to_string(), super::super::social_native::LI_VERSION.to_string())]);

        let r = app.clone().oneshot(req("GET", json!({"method": "GET", "path": "https://evil.example/x"}), &[])).await.unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "only a platform path");
        std::env::remove_var("AMUX_SOCIAL_API_BASE_LINKEDIN");
        std::env::remove_var("LINKEDIN_ACCESS_TOKEN");

        let g = app.oneshot(Request::builder().uri("/api/connectors/tiktok/guide").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(g.status(), StatusCode::OK);
        let b = axum::body::to_bytes(g.into_body(), 1 << 20).await.unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["credentials"], json!(["TIKTOK_ACCESS_TOKEN"]));
        assert!(v["guide"].as_str().unwrap().contains("No public comment or DM API"));
    }
}
