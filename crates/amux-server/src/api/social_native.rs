//! Native-API social publishers: X (API v2), LinkedIn (Posts API) and
//! Instagram (Instagram API with Instagram Login). The scheduled-posting half
//! of Buffer, run by amux's own queue (api/social_publish.rs).
//!
//! The credential decides the backend. X and LinkedIn post through their API
//! when the connector credential is set (`X_ACCESS_TOKEN`,
//! `LINKEDIN_ACCESS_TOKEN`, or `<KEY>_<ACCOUNT>` for a second account, see
//! [`social::credential`]), and through the amux browser publishers in
//! api/social_browser.rs otherwise, which stay the fallback. `privacy: "draft"`
//! always runs the browser, the only backend that can compose a post and
//! discard it. Instagram is API-only. [`backend_for`] is the rule, and every
//! reply names the backend that ran (`backend` in the reply, and a note).
//!
//! None of these platforms has a private post, so each refuses a draft unless
//! the owner's `AMUX_SOCIAL_PUBLIC=1` is set, as the browser publishers do.
//!
//! Instagram fetches media from a public URL, so a file is first copied to
//! `AMUX_SOCIAL_MEDIA_BUCKET` (a gs:// bucket) and handed over as a 2 h signed
//! URL; see [`public_media_url`].
//!
//! Every publish logs `social_native_published` or `social_native_failed`
//! with the platform and the backend.

use super::social::{self, SocialCtx};
use super::social_browser;
use super::social_publish::{BoxFut, Draft, Failure, Published, Publisher};
use super::AppState;
use axum::http::{HeaderMap, StatusCode};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Api,
    Browser,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Api => "api",
            Backend::Browser => "browser",
        }
    }
}

/// The connector credential each native publisher posts with.
pub fn token_key(platform: &str) -> Option<&'static str> {
    match platform {
        "x" => Some("X_ACCESS_TOKEN"),
        "linkedin" => Some("LINKEDIN_ACCESS_TOKEN"),
        "instagram" => Some("INSTAGRAM_ACCESS_TOKEN"),
        _ => None,
    }
}

/// Which backend posts for this platform and account: the API when its
/// credential is set; else the browser for X and LinkedIn, and nothing for
/// Instagram (None), which has no browser publisher.
pub fn backend_for(ctx: &SocialCtx, platform: &str, account: &str) -> Option<Backend> {
    let key = token_key(platform)?;
    // A LinkedIn company page posts through the API only when the app holds
    // the page scopes (LinkedIn's Community Management approval). Without
    // them a member token posted on the member's own profile under the
    // page's account name (2026-12-15: "mixpeek" posts landed on the owner's
    // profile), so a page goes through the browser, which posts as the page.
    if platform == "linkedin" && social_browser::is_page(ctx, account) && social::env_val(ctx, "AMUX_LINKEDIN_ORG_SCOPES").as_deref() != Some("1") {
        return Some(Backend::Browser);
    }
    if social::credential(ctx, key, account).is_some() {
        return Some(Backend::Api);
    }
    matches!(platform, "x" | "linkedin").then_some(Backend::Browser)
}

fn is_draft(d: &Draft) -> bool {
    d.privacy.as_deref().map(str::trim) == Some("draft")
}

/// The backend for one draft: a `draft` composes in the browser, which is the
/// only backend that can show a post without posting it.
fn choose(ctx: &SocialCtx, platform: &str, d: &Draft) -> Backend {
    if is_draft(d) {
        return Backend::Browser;
    }
    backend_for(ctx, platform, &d.account).unwrap_or(Backend::Browser)
}

/// Every file a draft carries: `file`, then `files`.
pub fn media(d: &Draft) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for f in std::iter::once(&d.file).chain(d.files.iter()) {
        let f = f.trim();
        if !f.is_empty() && !out.iter().any(|x| x == f) {
            out.push(f.to_string());
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Image,
    Gif,
    Video,
}

fn ext(path: &str) -> String {
    std::path::Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

fn kind_of(path: &str) -> Option<Kind> {
    match ext(path).as_str() {
        "jpg" | "jpeg" | "png" | "webp" => Some(Kind::Image),
        "gif" => Some(Kind::Gif),
        "mp4" | "mov" | "m4v" => Some(Kind::Video),
        _ => None,
    }
}

fn mime_of(path: &str) -> &'static str {
    match ext(path).as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mov" => "video/quicktime",
        _ => "video/mp4",
    }
}

fn bad(msg: impl Into<String>) -> Failure {
    Failure::refused(StatusCode::BAD_REQUEST, msg)
}

fn files_exist(files: &[String]) -> Result<(), Failure> {
    match files.iter().find(|f| !std::path::Path::new(f.as_str()).is_file()) {
        Some(f) => Err(bad(format!("no such file: {f}"))),
        None => Ok(()),
    }
}

/// X and Instagram have no private post, and nothing goes public without the
/// owner's switch.
fn public_guard(ctx: &SocialCtx, d: &Draft, who: &str) -> Result<(), Failure> {
    if d.privacy.as_deref().map(str::trim) == Some("private") {
        return Err(bad(format!("{who} has no private post; privacy is public")));
    }
    if social::env_val(ctx, "AMUX_SOCIAL_PUBLIC").as_deref() != Some("1") {
        return Err(Failure::refused(
            StatusCode::FORBIDDEN,
            format!("a {who} post is public: set AMUX_SOCIAL_PUBLIC=1 (the owner's switch)"),
        ));
    }
    Ok(())
}

fn api_error(text: &str) -> String {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    [&v["detail"], &v["error"]["message"], &v["message"], &v["errors"][0]["message"], &v["title"], &v["error"]]
        .iter()
        .find_map(|x| x.as_str().map(String::from))
        .unwrap_or_else(|| text.chars().take(300).collect())
}

struct Reply {
    headers: reqwest::header::HeaderMap,
    json: Value,
}

/// Send one platform call. `creates` marks the call that makes the post
/// public: an unanswered one, or a server error on it, may have posted, so it
/// is uncertain and never retried. Uploads and containers are not public.
async fn call(what: &str, rb: reqwest::RequestBuilder, creates: bool) -> Result<Reply, Failure> {
    let res = rb.send().await.map_err(|e| {
        if creates {
            Failure::from_send(what, &e)
        } else {
            Failure::retry(format!("{what}: {e}"))
        }
    })?;
    let status = res.status();
    let headers = res.headers().clone();
    let text = res.text().await.unwrap_or_default();
    if status.is_success() {
        return Ok(Reply { headers, json: serde_json::from_str(&text).unwrap_or(Value::Null) });
    }
    let msg = format!("{what}: HTTP {status}: {}", api_error(&text));
    if status.as_u16() == 426 {
        // The platform retired the API version amux pins (LinkedIn's LI_VERSION).
        tracing::warn!(what, error = %msg, verdict = "social_api_version_retired", measured = true, n_considered = 1,
            "social: the platform no longer accepts the API version amux sends; bump it in social_native.rs");
    }
    Err(if status.as_u16() == 429 {
        Failure::retry(msg)
    } else if status.is_server_error() {
        if creates {
            Failure::uncertain(format!("{msg} (the platform may have made the post)"))
        } else {
            Failure::retry(msg)
        }
    } else {
        Failure::refused(StatusCode::BAD_GATEWAY, msg)
    })
}

/// A metrics read: the JSON body, or the error as text.
async fn get_json(rb: reqwest::RequestBuilder) -> Result<Value, String> {
    let res = rb.send().await.map_err(|e| e.to_string())?;
    let status = res.status();
    let text = res.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("HTTP {status}: {}", api_error(&text)));
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

async fn read_file(path: &str) -> Result<Vec<u8>, Failure> {
    tokio::fs::read(path).await.map_err(|e| bad(format!("read {path}: {e}")))
}

/// RFC 3986 percent-encoding of one path segment (a URN in a URL).
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

fn mark(mut p: Published, backend: Backend, note: String) -> Published {
    p.notes.push(note);
    if !p.extra.is_object() {
        p.extra = json!({});
    }
    p.extra["backend"] = json!(backend.as_str());
    p
}

fn logged(platform: &'static str, backend: Backend, account: &str, out: Result<Published, Failure>) -> Result<Published, Failure> {
    match &out {
        Ok(p) => tracing::info!(platform, backend = backend.as_str(), account, post_id = %p.post_id, url = %p.url,
            measured = true, n_considered = 1, verdict = "social_native_published", "social post published"),
        Err(f) => tracing::warn!(platform, backend = backend.as_str(), account, kind = ?f.kind, error = %f.error,
            measured = true, n_considered = 1, verdict = "social_native_failed", "social post not published"),
    }
    out
}

fn age(post: &Value) -> i64 {
    social::now() - post["posted_at"].as_i64().unwrap_or(0)
}

// ---------------------------------------------------------------- X ----

/// X's append size for a chunked media upload.
const X_CHUNK: usize = 4 * 1024 * 1024;
/// Polls of a media upload's processing state before giving up.
const MAX_POLLS: usize = 120;

pub struct XPublisher;

fn x_token(ctx: &SocialCtx, account: &str) -> Result<String, Failure> {
    social::credential(ctx, "X_ACCESS_TOKEN", account)
        .ok_or_else(|| bad("no X token: set the x connector's X_ACCESS_TOKEN (or X_ACCESS_TOKEN_<ACCOUNT>)"))
}

/// The handle an X account must be, when amux knows it: the token is checked
/// against it before anything is posted, so a shared X_ACCESS_TOKEN never
/// posts one account's draft as another.
fn x_expected_handle(ctx: &SocialCtx, account: &str) -> Option<String> {
    let slug: String = account.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    let handle = match account.trim() {
        "ethan" => Some("ethansteininger".to_string()),
        "" => None,
        _ => social::env_val(ctx, &format!("AMUX_X_{slug}_HANDLE")),
    };
    handle.map(|h| h.trim().trim_start_matches('@').to_lowercase()).filter(|h| !h.is_empty())
}

fn x_check(ctx: &SocialCtx, d: &Draft) -> Result<(), Failure> {
    x_token(ctx, &d.account)?;
    if d.account.trim().is_empty() {
        return Err(bad("name the X account the post is for"));
    }
    let n = d.caption.trim().chars().count();
    if n == 0 {
        return Err(bad("an X post needs a caption"));
    }
    if let Some(why) = social::x_too_long(ctx, &d.account, n) {
        return Err(bad(why));
    }
    let files = media(d);
    files_exist(&files)?;
    let kinds: Vec<Kind> = files
        .iter()
        .map(|f| kind_of(f).ok_or_else(|| bad(format!("X takes jpg, png, webp, gif, mp4 or mov; not {f}"))))
        .collect::<Result<_, _>>()?;
    let moving = kinds.iter().filter(|k| **k != Kind::Image).count();
    if (moving > 0 && kinds.len() > 1) || kinds.len() > 4 {
        return Err(bad("an X post carries up to 4 images, or one video or gif"));
    }
    public_guard(ctx, d, "X")
}

fn x_media_id(v: &Value) -> Option<String> {
    [&v["data"]["id"], &v["media_id_string"], &v["data"]["media_id_string"]]
        .iter()
        .find_map(|x| x.as_str().map(String::from))
        .or_else(|| v["media_id"].as_i64().map(|n| n.to_string()))
}

/// The processing state of an upload, and how long X asks to wait; None when
/// it needs no processing.
fn x_processing(v: &Value) -> Option<(String, u64, String)> {
    let p = if v["data"]["processing_info"].is_object() { &v["data"]["processing_info"] } else { &v["processing_info"] };
    p.as_object()?;
    Some((
        p["state"].as_str().unwrap_or("").to_string(),
        p["check_after_secs"].as_u64().unwrap_or(0),
        p["error"]["message"].as_str().unwrap_or("").to_string(),
    ))
}

/// A multipart/form-data body with text fields and one binary part.
fn multipart(fields: &[(&str, &str)], file_field: &str, bytes: &[u8]) -> (String, Vec<u8>) {
    let mut r = [0u8; 8];
    if getrandom::fill(&mut r).is_err() {
        r = social::now().to_le_bytes();
    }
    let boundary = format!("amux-social-{}", r.iter().map(|x| format!("{x:02x}")).collect::<String>());
    let mut body = Vec::with_capacity(bytes.len() + 512);
    for (k, v) in fields {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; filename=\"blob\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

/// X's chunked media upload: INIT, APPEND in 4 MB segments, FINALIZE, then
/// STATUS while X processes it. Returns the media id. Nothing is public yet,
/// so every failure here is retryable or refused, never uncertain.
async fn x_upload(ctx: &SocialCtx, token: &str, path: &str) -> Result<String, Failure> {
    let bytes = read_file(path).await?;
    let mime = mime_of(path);
    let category = match kind_of(path) {
        Some(Kind::Video) => "tweet_video",
        Some(Kind::Gif) => "tweet_gif",
        _ => "tweet_image",
    };
    let init = call(
        "X media INIT",
        // The v2 paths, not command=INIT on /2/media/upload, which v2 refuses
        // (docs.x.com media-upload-chunked); only STATUS keeps its command.
        ctx.http.post(format!("{}/initialize", ctx.x_upload)).bearer_auth(token).json(&json!({
            "total_bytes": bytes.len(),
            "media_type": mime,
            "media_category": category,
        })),
        false,
    )
    .await?;
    let id = x_media_id(&init.json).ok_or_else(|| Failure::retry("X media INIT answered without a media id"))?;
    for (i, chunk) in bytes.chunks(X_CHUNK).enumerate() {
        let seg = i.to_string();
        let (ct, body) = multipart(&[("segment_index", &seg)], "media", chunk);
        call(&format!("X media APPEND {i}"), ctx.http.post(format!("{}/{id}/append", ctx.x_upload)).bearer_auth(token).header("content-type", ct).body(body), false)
            .await?;
    }
    let fin = call(
        "X media FINALIZE",
        ctx.http.post(format!("{}/{id}/finalize", ctx.x_upload)).bearer_auth(token),
        false,
    )
    .await?;
    let mut info = x_processing(&fin.json);
    let mut polls = 0;
    while let Some((state, after, error)) = info {
        match state.as_str() {
            "succeeded" | "" => break,
            "failed" => return Err(Failure::refused(StatusCode::BAD_GATEWAY, format!("X could not process {path}: {error}"))),
            _ => {}
        }
        if polls >= MAX_POLLS {
            return Err(Failure::retry(format!("X was still processing {path} after {polls} checks")));
        }
        polls += 1;
        tokio::time::sleep(if after > 0 { Duration::from_secs(after.min(30)) } else { ctx.poll_interval }).await;
        let st = call(
            "X media STATUS",
            ctx.http.get(&ctx.x_upload).bearer_auth(token).query(&[("command", "STATUS"), ("media_id", id.as_str())]),
            false,
        )
        .await?;
        info = x_processing(&st.json);
    }
    Ok(id)
}

async fn x_publish(ctx: &SocialCtx, d: &Draft) -> Result<Published, Failure> {
    x_check(ctx, d)?;
    social::refresh_oauth(ctx, "x", &d.account).await;
    let token = x_token(ctx, &d.account)?;
    let mut handle = String::new();
    if let Some(want) = x_expected_handle(ctx, &d.account) {
        let me = call("X users/me", ctx.http.get(format!("{}/users/me", ctx.x_api)).bearer_auth(&token), false).await?;
        handle = me.json["data"]["username"].as_str().unwrap_or("").to_lowercase();
        if handle != want {
            return Err(Failure::refused(
                StatusCode::CONFLICT,
                format!("the X token for account {:?} is @{handle}, not @{want}; nothing was posted", d.account),
            ));
        }
    }
    let mut ids = Vec::new();
    for f in media(d) {
        ids.push(x_upload(ctx, &token, &f).await?);
    }
    let mut body = json!({"text": d.caption.trim()});
    if !ids.is_empty() {
        body["media"] = json!({"media_ids": ids});
    }
    let r = call("X post", ctx.http.post(format!("{}/tweets", ctx.x_api)).bearer_auth(&token).json(&body), true).await?;
    let Some(id) = r.json["data"]["id"].as_str().map(String::from) else {
        return Err(Failure::uncertain("X answered the post without an id: check the account before resending"));
    };
    let mut notes = vec!["posted through the X API (X_ACCESS_TOKEN)".to_string()];
    if !handle.is_empty() {
        notes.push(format!("as @{handle}"));
    }
    Ok(Published {
        url: format!("https://x.com/i/status/{id}"),
        post_id: id,
        visibility: "public".into(),
        title: String::new(),
        notes,
        extra: json!({"backend": "api", "media_ids": ids}),
    })
}

/// A post's numbers from `GET /tweets/{id}`. Impressions are the owner-only
/// count when X gives it, else the public one.
fn x_metrics_from(data: &Value) -> Result<Value, String> {
    let p = &data["public_metrics"];
    if !p.is_object() {
        return Err("X returned no public_metrics for this post".into());
    }
    let np = &data["non_public_metrics"];
    let n = |v: &Value, k: &str| v[k].as_i64();
    let views = n(np, "impression_count").or_else(|| n(p, "impression_count"));
    let (likes, replies, retweets, quotes, bookmarks) =
        (n(p, "like_count"), n(p, "reply_count"), n(p, "retweet_count"), n(p, "quote_count"), n(p, "bookmark_count"));
    let engagement: i64 = [likes, replies, retweets, quotes, bookmarks].iter().flatten().sum();
    Ok(json!({
        "views": views, "impressions": views, "likes": likes, "replies": replies, "comments": replies,
        "retweets": retweets, "shares": retweets, "quotes": quotes, "bookmarks": bookmarks, "engagement": engagement,
        "url_link_clicks": n(np, "url_link_clicks"), "profile_clicks": n(np, "user_profile_clicks"),
        "sources": {"x_api": {"measured": true, "non_public": np.is_object()}},
    }))
}

async fn x_metrics(ctx: &SocialCtx, post: &Value) -> Result<Value, String> {
    social::refresh_oauth(ctx, "x", post["account"].as_str().unwrap_or("")).await;
    let token = x_token(ctx, post["account"].as_str().unwrap_or("")).map_err(|f| f.error)?;
    let id = post["post_id"].as_str().unwrap_or("");
    let url = |fields: &str| format!("{}/tweets/{}?tweet.fields={fields}", ctx.x_api, enc(id));
    // Owner-only counts exist for 30 days; after that the read with them
    // fails, and the public counts are still there.
    let v = match get_json(ctx.http.get(url("public_metrics,non_public_metrics")).bearer_auth(&token)).await {
        Ok(v) if v["data"].is_object() => v,
        _ => get_json(ctx.http.get(url("public_metrics")).bearer_auth(&token)).await?,
    };
    let mut m = x_metrics_from(&v["data"])?;
    m["age_secs"] = json!(age(post));
    Ok(m)
}

impl Publisher for XPublisher {
    fn platform(&self) -> &'static str {
        "x"
    }

    fn check(&self, ctx: &SocialCtx, d: &Draft) -> Result<(), Failure> {
        match choose(ctx, "x", d) {
            Backend::Api => x_check(ctx, d),
            Backend::Browser => social_browser::X.check(ctx, d),
        }
    }

    fn publish<'a>(&'a self, ctx: &'a SocialCtx, state: &'a AppState, headers: HeaderMap, d: &'a Draft)
        -> BoxFut<'a, Result<Published, Failure>> {
        Box::pin(async move {
            let b = choose(ctx, "x", d);
            let out = match b {
                Backend::Api => x_publish(ctx, d).await,
                Backend::Browser => social_browser::X.publish(ctx, state, headers, d).await.map(|p| {
                    mark(p, b, "backend: the amux browser (X_ACCESS_TOKEN is not set, or privacy is draft)".into())
                }),
            };
            logged("x", b, &d.account, out)
        })
    }

    fn metrics<'a>(&'a self, ctx: &'a SocialCtx, state: &'a AppState, headers: HeaderMap, post: &'a Value)
        -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async move {
            match backend_for(ctx, "x", post["account"].as_str().unwrap_or("")) {
                Some(Backend::Api) => x_metrics(ctx, post).await,
                _ => social_browser::X
                    .metrics(ctx, state, headers, post)
                    .await
                    .map_err(|e| format!("{e}; set X_ACCESS_TOKEN to read X metrics through the API")),
            }
        })
    }
}

// --------------------------------------------------------- LinkedIn ----

/// LinkedIn's API version (YYYYMM). LinkedIn retires each version after about
/// a year and then answers 426 NONEXISTENT_VERSION: 202411 stopped working by
/// 2026-12-13 and failed every queued LinkedIn post. Measured that day with
/// the stored token: 202601 to 202611 active, 202512 and older and 202612
/// not. Expect to bump this again by about 2027-11; a 426 logs
/// verdict=social_api_version_retired. social_api.rs sends the same value.
pub(crate) const LI_VERSION: &str = "202611";
const LI_MAX_CHARS: usize = 3000;
/// The amux company page, which the browser publisher's `amux` account posts as.
const AMUX_PAGE: &str = "146906104";

pub struct LinkedInPublisher;

fn li_token(ctx: &SocialCtx, account: &str) -> Result<String, Failure> {
    social::credential(ctx, "LINKEDIN_ACCESS_TOKEN", account)
        .ok_or_else(|| bad("no LinkedIn token: set the linkedin connector's LINKEDIN_ACCESS_TOKEN (or LINKEDIN_ACCESS_TOKEN_<ACCOUNT>)"))
}

fn li(rb: reqwest::RequestBuilder, token: &str) -> reqwest::RequestBuilder {
    rb.bearer_auth(token).header("LinkedIn-Version", LI_VERSION).header("X-Restli-Protocol-Version", "2.0.0")
}

/// The organization an account posts as, when it is a company page:
/// `AMUX_SOCIAL_LINKEDIN_ORG_<ACCOUNT>`, or for the `amux` account
/// `AMUX_SOCIAL_LINKEDIN_ORG` (default the amux page). Any other account posts
/// as the person the token belongs to.
fn li_org(ctx: &SocialCtx, account: &str) -> Option<String> {
    let slug: String = account.trim().chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    let id = if slug.is_empty() { None } else { social::env_val(ctx, &format!("AMUX_SOCIAL_LINKEDIN_ORG_{slug}")) }.or_else(|| {
        (account.trim() == "amux").then(|| social::env_val(ctx, "AMUX_SOCIAL_LINKEDIN_ORG").unwrap_or_else(|| AMUX_PAGE.to_string()))
    })?;
    Some(id.trim().trim_start_matches("urn:li:organization:").to_string())
}

fn li_check(ctx: &SocialCtx, d: &Draft) -> Result<(), Failure> {
    li_token(ctx, &d.account)?;
    if d.account.trim().is_empty() {
        return Err(bad("name the LinkedIn account: \"amux\" posts as the amux company page, any other as the token's own profile"));
    }
    let n = d.caption.trim().chars().count();
    if n == 0 {
        return Err(bad("a LinkedIn post needs a caption"));
    }
    if n > LI_MAX_CHARS {
        return Err(bad(format!("a LinkedIn post is at most {LI_MAX_CHARS} characters; this one is {n}")));
    }
    let files = media(d);
    files_exist(&files)?;
    if files.len() > 1 {
        return Err(bad("a LinkedIn post through the API carries one image or one video"));
    }
    if let Some(f) = files.first() {
        if kind_of(f).is_none() {
            return Err(bad(format!("LinkedIn takes jpg, png, gif, mp4 or mov; not {f}")));
        }
    }
    public_guard(ctx, d, "LinkedIn")
}

async fn li_author(ctx: &SocialCtx, token: &str, account: &str) -> Result<String, Failure> {
    if let Some(org) = li_org(ctx, account) {
        return Ok(format!("urn:li:organization:{org}"));
    }
    let me = call("LinkedIn userinfo", ctx.http.get(format!("{}/v2/userinfo", ctx.linkedin_api)).bearer_auth(token), false).await?;
    let sub = me.json["sub"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
        Failure::refused(StatusCode::BAD_GATEWAY, "LinkedIn's userinfo named no member: the token needs the openid and profile scopes")
    })?;
    Ok(format!("urn:li:person:{sub}"))
}

async fn li_image(ctx: &SocialCtx, token: &str, owner: &str, path: &str) -> Result<String, Failure> {
    let bytes = read_file(path).await?;
    let init = call(
        "LinkedIn image initializeUpload",
        li(ctx.http.post(format!("{}/rest/images?action=initializeUpload", ctx.linkedin_api)), token)
            .json(&json!({"initializeUploadRequest": {"owner": owner}})),
        false,
    )
    .await?;
    let v = &init.json["value"];
    let (Some(url), Some(urn)) = (v["uploadUrl"].as_str(), v["image"].as_str()) else {
        return Err(Failure::retry("LinkedIn's image initializeUpload gave no uploadUrl or image urn"));
    };
    call("LinkedIn image upload", ctx.http.put(url).bearer_auth(token).header("content-type", mime_of(path)).body(bytes), false).await?;
    Ok(urn.to_string())
}

async fn li_video(ctx: &SocialCtx, token: &str, owner: &str, path: &str) -> Result<String, Failure> {
    let bytes = read_file(path).await?;
    let init = call(
        "LinkedIn video initializeUpload",
        li(ctx.http.post(format!("{}/rest/videos?action=initializeUpload", ctx.linkedin_api)), token).json(&json!({
            "initializeUploadRequest": {"owner": owner, "fileSizeBytes": bytes.len(), "uploadCaptions": false, "uploadThumbnail": false}
        })),
        false,
    )
    .await?;
    let v = &init.json["value"];
    let urn = v["video"].as_str().ok_or_else(|| Failure::retry("LinkedIn's video initializeUpload gave no video urn"))?.to_string();
    let parts = v["uploadInstructions"].as_array().cloned().unwrap_or_default();
    if parts.is_empty() {
        return Err(Failure::retry("LinkedIn's video initializeUpload gave no upload instructions"));
    }
    let mut etags = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        let (first, last) = (p["firstByte"].as_u64().unwrap_or(0) as usize, p["lastByte"].as_u64().unwrap_or(0) as usize);
        let url = p["uploadUrl"].as_str().unwrap_or("");
        if url.is_empty() || first > last || last >= bytes.len() {
            return Err(Failure::retry(format!("LinkedIn's upload part {i} is out of range ({first}..={last} of {})", bytes.len())));
        }
        let r = call(
            &format!("LinkedIn video part {i}"),
            ctx.http.put(url).bearer_auth(token).header("content-type", "application/octet-stream").body(bytes[first..=last].to_vec()),
            false,
        )
        .await?;
        let etag = r.headers.get("etag").and_then(|e| e.to_str().ok()).unwrap_or("").to_string();
        if etag.is_empty() {
            return Err(Failure::retry(format!("LinkedIn's upload part {i} answered without an ETag")));
        }
        etags.push(etag);
    }
    call(
        "LinkedIn video finalizeUpload",
        li(ctx.http.post(format!("{}/rest/videos?action=finalizeUpload", ctx.linkedin_api)), token).json(&json!({
            "finalizeUploadRequest": {"video": urn, "uploadToken": v["uploadToken"].as_str().unwrap_or(""), "uploadedPartIds": etags}
        })),
        false,
    )
    .await?;
    // Wait for the video to be AVAILABLE; a status that cannot be read leaves
    // the post to LinkedIn, which accepts a video still processing.
    for _ in 0..MAX_POLLS {
        let Ok(s) = get_json(li(ctx.http.get(format!("{}/rest/videos/{}", ctx.linkedin_api, enc(&urn))), token)).await else {
            break;
        };
        match s["status"].as_str().unwrap_or("") {
            "AVAILABLE" | "" => break,
            "PROCESSING_FAILED" => {
                return Err(Failure::refused(StatusCode::BAD_GATEWAY, format!("LinkedIn could not process {path}: {}", s["processingFailureReason"])));
            }
            _ => tokio::time::sleep(ctx.poll_interval).await,
        }
    }
    Ok(urn)
}

async fn li_publish(ctx: &SocialCtx, d: &Draft) -> Result<Published, Failure> {
    li_check(ctx, d)?;
    social::refresh_oauth(ctx, "linkedin", &d.account).await;
    let token = li_token(ctx, &d.account)?;
    let author = li_author(ctx, &token, &d.account).await?;
    let mut media_urn = None;
    if let Some(f) = media(d).first() {
        media_urn = Some(match kind_of(f) {
            Some(Kind::Video) => li_video(ctx, &token, &author, f).await?,
            _ => li_image(ctx, &token, &author, f).await?,
        });
    }
    let mut body = json!({
        "author": author,
        "commentary": d.caption.trim(),
        "visibility": "PUBLIC",
        "distribution": {"feedDistribution": "MAIN_FEED", "targetEntities": [], "thirdPartyDistributionChannels": []},
        "lifecycleState": "PUBLISHED",
        "isReshareDisabledByAuthor": false,
    });
    if let Some(m) = &media_urn {
        body["content"] = json!({"media": {"id": m}});
    }
    let r = call("LinkedIn post", li(ctx.http.post(format!("{}/rest/posts", ctx.linkedin_api)), &token).json(&body), true).await?;
    let urn = r
        .headers
        .get("x-restli-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .or_else(|| r.json["id"].as_str().map(String::from))
        .filter(|s| !s.is_empty());
    let Some(urn) = urn else {
        return Err(Failure::uncertain("LinkedIn accepted the post without an x-restli-id: check the feed before resending"));
    };
    Ok(Published {
        url: format!("https://www.linkedin.com/feed/update/{urn}"),
        post_id: urn,
        visibility: "public".into(),
        title: String::new(),
        notes: vec![format!("posted through the LinkedIn Posts API as {author}")],
        extra: json!({"backend": "api", "author": author, "media": media_urn}),
    })
}

fn li_metrics_from(v: &Value) -> Result<Value, String> {
    let likes = v["likesSummary"]["totalLikes"].as_i64();
    let comments = v["commentsSummary"]["aggregatedTotalComments"].as_i64().or_else(|| v["commentsSummary"]["totalFirstLevelComments"].as_i64());
    if likes.is_none() && comments.is_none() {
        return Err("LinkedIn's socialActions read had no likes or comments summary".into());
    }
    let engagement: i64 = [likes, comments].iter().flatten().sum();
    Ok(json!({
        "likes": likes, "reactions": likes, "comments": comments,
        "engagement": engagement,
        "sources": {"social_actions": {"measured": true}},
    }))
}

async fn li_metrics(ctx: &SocialCtx, post: &Value) -> Result<Value, String> {
    social::refresh_oauth(ctx, "linkedin", post["account"].as_str().unwrap_or("")).await;
    let token = li_token(ctx, post["account"].as_str().unwrap_or("")).map_err(|f| f.error)?;
    let urn = post["post_id"].as_str().unwrap_or("");
    let v = get_json(li(ctx.http.get(format!("{}/rest/socialActions/{}", ctx.linkedin_api, enc(urn))), &token))
        .await
        .map_err(|e| format!("LinkedIn's socialActions read failed ({e}); it needs the r_member_social or r_organization_social scope"))?;
    let mut m = li_metrics_from(&v)?;
    m["age_secs"] = json!(age(post));
    Ok(m)
}

impl Publisher for LinkedInPublisher {
    fn platform(&self) -> &'static str {
        "linkedin"
    }

    fn check(&self, ctx: &SocialCtx, d: &Draft) -> Result<(), Failure> {
        match choose(ctx, "linkedin", d) {
            Backend::Api => li_check(ctx, d),
            Backend::Browser => social_browser::LinkedIn.check(ctx, d),
        }
    }

    fn publish<'a>(&'a self, ctx: &'a SocialCtx, state: &'a AppState, headers: HeaderMap, d: &'a Draft)
        -> BoxFut<'a, Result<Published, Failure>> {
        Box::pin(async move {
            let b = choose(ctx, "linkedin", d);
            let out = match b {
                Backend::Api => li_publish(ctx, d).await,
                Backend::Browser => social_browser::LinkedIn.publish(ctx, state, headers, d).await.map(|p| {
                    mark(p, b, "backend: the amux browser (LINKEDIN_ACCESS_TOKEN is not set, or privacy is draft)".into())
                }),
            };
            logged("linkedin", b, &d.account, out)
        })
    }

    fn metrics<'a>(&'a self, ctx: &'a SocialCtx, state: &'a AppState, headers: HeaderMap, post: &'a Value)
        -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async move {
            match backend_for(ctx, "linkedin", post["account"].as_str().unwrap_or("")) {
                Some(Backend::Api) => li_metrics(ctx, post).await,
                _ => social_browser::LinkedIn.metrics(ctx, state, headers, post).await,
            }
        })
    }
}

// -------------------------------------------------------- Instagram ----

const IG_MAX_CHARS: usize = 2200;
const IG_MAX_ITEMS: usize = 10;
/// The gcloud account the Instagram media upload runs as, from
/// `AMUX_SOCIAL_GCLOUD_ACCOUNT`. Unset or blank means no `--account` flag, so
/// gcloud uses its own active account. Kept out of the source because this
/// repo is public and an account address names the operator's cloud project.
fn gcloud_account() -> Option<String> {
    std::env::var("AMUX_SOCIAL_GCLOUD_ACCOUNT").ok().map(|a| a.trim().to_string()).filter(|a| !a.is_empty())
}

pub struct Instagram;

fn ig_token(ctx: &SocialCtx, account: &str) -> Result<String, Failure> {
    social::credential(ctx, "INSTAGRAM_ACCESS_TOKEN", account).ok_or_else(|| {
        bad("Instagram posts through its API only: set the instagram connector's INSTAGRAM_ACCESS_TOKEN (or INSTAGRAM_ACCESS_TOKEN_<ACCOUNT>)")
    })
}

fn media_host_set(ctx: &SocialCtx) -> bool {
    social::env_val(ctx, "AMUX_SOCIAL_MEDIA_URL_PREFIX").is_some() || social::env_val(ctx, "AMUX_SOCIAL_MEDIA_BUCKET").is_some()
}

fn ig_check(ctx: &SocialCtx, d: &Draft) -> Result<(), Failure> {
    ig_token(ctx, &d.account)?;
    let n = d.caption.chars().count();
    if n > IG_MAX_CHARS {
        return Err(bad(format!("an Instagram caption is at most {IG_MAX_CHARS} characters; this one is {n}")));
    }
    let files = media(d);
    if files.is_empty() {
        return Err(bad("an Instagram post needs media: a jpg image, a video (a Reel), or several files (a carousel)"));
    }
    if files.len() > IG_MAX_ITEMS {
        return Err(bad(format!("an Instagram carousel holds at most {IG_MAX_ITEMS} items; this one has {}", files.len())));
    }
    files_exist(&files)?;
    if let Some(t) = d.trial.as_deref() {
        if !matches!(t, "MANUAL" | "SS_PERFORMANCE") {
            return Err(bad(format!("an Instagram trial reel graduates MANUAL or SS_PERFORMANCE; not {t}")));
        }
        if files.len() != 1 || kind_of(&files[0]) != Some(Kind::Video) {
            return Err(bad("an Instagram trial reel is one video"));
        }
    }
    for f in &files {
        match (kind_of(f), ext(f).as_str()) {
            (Some(Kind::Video), _) | (Some(Kind::Image), "jpg" | "jpeg") => {}
            _ => return Err(bad(format!("Instagram takes JPEG images and mp4 or mov video; not {f}"))),
        }
    }
    if !media_host_set(ctx) {
        return Err(Failure::refused(
            StatusCode::FAILED_DEPENDENCY,
            "Instagram fetches media from a public URL: set AMUX_SOCIAL_MEDIA_BUCKET to a gs:// bucket amux-ops can write",
        ));
    }
    public_guard(ctx, d, "Instagram")
}

/// The service-account key that signs media URLs: `AMUX_SOCIAL_MEDIA_SIGNER_KEY_FILE`,
/// else the key gcloud itself holds for `AMUX_SOCIAL_GCLOUD_ACCOUNT` (the
/// account that uploaded the object). Returns (path, client_email, private_key).
fn media_signer_key(ctx: &SocialCtx) -> Option<(String, String, String)> {
    let home = std::env::var("HOME").unwrap_or_default();
    let explicit = social::env_val(ctx, "AMUX_SOCIAL_MEDIA_SIGNER_KEY_FILE").map(|p| p.replacen('~', &home, 1));
    let gcloud = gcloud_account().map(|a| format!("{home}/.config/gcloud/legacy_credentials/{a}/adc.json"));
    for path in explicit.into_iter().chain(gcloud) {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
        if let (Some(email), Some(pem)) = (v["client_email"].as_str(), v["private_key"].as_str()) {
            return Some((path, email.to_string(), pem.to_string()));
        }
    }
    None
}

fn pct(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The V4 canonical query and string to sign for a GET of `object` in
/// `bucket`, valid `expires` seconds from `at` (cloud.google.com/storage/docs/access-control/signing-urls-manually).
fn v4_parts(email: &str, bucket: &str, object: &str, at: chrono::DateTime<chrono::Utc>, expires: u32) -> (String, String, String) {
    let ts = at.format("%Y%m%dT%H%M%SZ").to_string();
    let scope = format!("{}/auto/storage/goog4_request", at.format("%Y%m%d"));
    let mut q = [
        ("X-Goog-Algorithm", "GOOG4-RSA-SHA256".to_string()),
        ("X-Goog-Credential", format!("{email}/{scope}")),
        ("X-Goog-Date", ts.clone()),
        ("X-Goog-Expires", expires.to_string()),
        ("X-Goog-SignedHeaders", "host".to_string()),
    ];
    q.sort_by(|a, b| a.0.cmp(b.0));
    let query = q.iter().map(|(k, v)| format!("{}={}", pct(k, false), pct(v, false))).collect::<Vec<_>>().join("&");
    let path = format!("/{bucket}/{}", pct(object, true));
    let canonical = format!("GET\n{path}\n{query}\nhost:storage.googleapis.com\n\nhost\nUNSIGNED-PAYLOAD");
    let digest = hex::encode(Sha256::digest(canonical.as_bytes()));
    (path, query, format!("GOOG4-RSA-SHA256\n{ts}\n{scope}\n{digest}"))
}

fn v4_signed_url(email: &str, pem: &str, bucket: &str, object: &str, at: chrono::DateTime<chrono::Utc>, expires: u32) -> Result<String, String> {
    use base64::Engine as _;
    let (path, query, to_sign) = v4_parts(email, bucket, object, at, expires);
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).map_err(|e| format!("service-account key: {e}"))?;
    let b64 = jsonwebtoken::crypto::sign(to_sign.as_bytes(), &key, jsonwebtoken::Algorithm::RS256).map_err(|e| format!("sign: {e}"))?;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b64.trim_end_matches('=')).map_err(|e| format!("signature: {e}"))?;
    Ok(format!("https://storage.googleapis.com{path}?{query}&X-Goog-Signature={}", hex::encode(raw)))
}

fn object_name(path: &str) -> String {
    let base = std::path::Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or("media");
    base.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '-' }).collect()
}

fn gcloud_bin() -> String {
    if let Ok(g) = std::env::var("AMUX_GCLOUD") {
        if !g.trim().is_empty() {
            return g;
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    for c in ["/opt/homebrew/bin/gcloud".to_string(), "/usr/local/bin/gcloud".to_string(), format!("{home}/google-cloud-sdk/bin/gcloud")] {
        if std::path::Path::new(&c).is_file() {
            return c;
        }
    }
    "gcloud".into()
}

async fn gcloud(args: &[&str], secs: u64) -> Result<String, Failure> {
    let mut cmd = tokio::process::Command::new(gcloud_bin());
    cmd.args(args);
    if let Some(account) = gcloud_account() {
        cmd.arg(format!("--account={account}"));
    }
    let run = cmd.kill_on_drop(true).output();
    let out = tokio::time::timeout(Duration::from_secs(secs), run)
        .await
        .map_err(|_| Failure::retry(format!("gcloud {} timed out after {secs} s", args.join(" "))))?
        .map_err(|e| Failure::retry(format!("gcloud: {e}")))?;
    if !out.status.success() {
        return Err(Failure::retry(format!(
            "gcloud {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).chars().take(400).collect::<String>()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A public URL Instagram can fetch `path` from. With
/// `AMUX_SOCIAL_MEDIA_URL_PREFIX` the file is assumed already served there
/// (prefix + file name, nothing uploaded: tests, or a host the owner runs).
/// Otherwise the file is copied to `AMUX_SOCIAL_MEDIA_BUCKET` as amux-ops and
/// handed over as a URL signed for 2 h, or the object's plain https URL when
/// `AMUX_SOCIAL_MEDIA_BUCKET_PUBLIC=1` says the bucket is public.
pub async fn public_media_url(ctx: &SocialCtx, path: &str) -> Result<String, Failure> {
    if let Some(prefix) = social::env_val(ctx, "AMUX_SOCIAL_MEDIA_URL_PREFIX") {
        let sep = if prefix.ends_with('/') { "" } else { "/" };
        return Ok(format!("{prefix}{sep}{}", object_name(path)));
    }
    let Some(bucket) = social::env_val(ctx, "AMUX_SOCIAL_MEDIA_BUCKET") else {
        return Err(Failure::refused(
            StatusCode::FAILED_DEPENDENCY,
            "no public media host: set AMUX_SOCIAL_MEDIA_BUCKET to a gs:// bucket amux-ops can write",
        ));
    };
    let bucket = bucket.trim_end_matches('/');
    let Some(name) = bucket.strip_prefix("gs://").filter(|b| !b.is_empty()) else {
        return Err(bad(format!("AMUX_SOCIAL_MEDIA_BUCKET must be a gs:// bucket, not {bucket:?}")));
    };
    let key = format!("amux-social/{}-{}", social::now(), object_name(path));
    let object = format!("{bucket}/{key}");
    gcloud(&["storage", "cp", path, &object], 1800).await?;
    if social::env_val(ctx, "AMUX_SOCIAL_MEDIA_BUCKET_PUBLIC").as_deref() == Some("1") {
        return Ok(format!("https://storage.googleapis.com/{name}/{key}"));
    }
    // Sign in-process with a service-account key when one is at hand. gcloud's
    // own `sign-url` needs pyOpenSSL in gcloud's Python and crashed on this Mac
    // (2026-12-15: missing module, then `OpenSSL.crypto` has no `sign`), which
    // failed every Instagram post at this step.
    if let Some((path, email, pem)) = media_signer_key(ctx) {
        match v4_signed_url(&email, &pem, name, &key, chrono::Utc::now(), 7200) {
            Ok(url) => {
                tracing::info!(signer = %path, verdict = "social_media_url_signed_in_process", measured = true, n_considered = 1, "social: media URL signed with the service-account key");
                return Ok(url);
            }
            Err(e) => tracing::warn!(signer = %path, error = %e, verdict = "social_media_sign_failed", measured = true, n_considered = 1, "social: in-process signing failed; trying gcloud sign-url"),
        }
    }
    let signed = gcloud(&["storage", "sign-url", &object, "--duration=2h"], 120).await?;
    signed
        .lines()
        .find_map(|l| l.trim().strip_prefix("signed_url:").map(|u| u.trim().to_string()))
        .filter(|u| u.starts_with("https://"))
        .ok_or_else(|| Failure::retry(format!("gcloud sign-url printed no signed_url for {object}")))
}

async fn ig_container(ctx: &SocialCtx, token: &str, params: &[(&str, String)]) -> Result<String, Failure> {
    let r = call("Instagram media container", ctx.http.post(format!("{}/me/media", ctx.instagram_api)).bearer_auth(token).form(params), false).await?;
    r.json["id"].as_str().map(String::from).ok_or_else(|| Failure::retry("Instagram made a container without an id"))
}

/// Wait for a container to finish processing. ERROR or EXPIRED refuses; a
/// container still not finished when the wait runs out is uncertain.
async fn ig_wait(ctx: &SocialCtx, token: &str, id: &str) -> Result<(), Failure> {
    let mut last = String::new();
    for _ in 0..MAX_POLLS {
        match get_json(ctx.http.get(format!("{}/{id}?fields=status_code,status", ctx.instagram_api)).bearer_auth(token)).await {
            Ok(v) => {
                last = v["status_code"].as_str().unwrap_or("").to_string();
                match last.as_str() {
                    "FINISHED" => return Ok(()),
                    "ERROR" | "EXPIRED" => {
                        return Err(Failure::refused(
                            StatusCode::BAD_GATEWAY,
                            format!("Instagram could not process the media ({last}): {}", v["status"].as_str().unwrap_or("")),
                        ))
                    }
                    _ => {}
                }
            }
            Err(e) => last = e,
        }
        tokio::time::sleep(ctx.poll_interval).await;
    }
    Err(Failure::uncertain(format!("Instagram's container {id} was not ready after {MAX_POLLS} checks (last: {last})")))
}

async fn ig_publish(ctx: &SocialCtx, d: &Draft) -> Result<Published, Failure> {
    ig_check(ctx, d)?;
    social::refresh_oauth(ctx, "instagram", &d.account).await;
    let token = ig_token(ctx, &d.account)?;
    let files = media(d);
    let mut urls = Vec::new();
    for f in &files {
        urls.push(public_media_url(ctx, f).await?);
    }
    let caption = d.caption.trim().to_string();
    let video = |f: &str| kind_of(f) == Some(Kind::Video);
    let (kind, params): (&str, Vec<(&str, String)>) = if files.len() == 1 {
        if let (true, Some(t)) = (video(&files[0]), d.trial.as_deref()) {
            // A trial reel goes to non-followers first; it is not shared to
            // the feed until it graduates (the Graph API's trial_params).
            ("trial_reel", vec![("media_type", "REELS".into()), ("video_url", urls[0].clone()), ("caption", caption),
                ("trial_params", json!({"graduation_strategy": t}).to_string())])
        } else if video(&files[0]) {
            ("reel", vec![("media_type", "REELS".into()), ("video_url", urls[0].clone()), ("caption", caption), ("share_to_feed", "true".into())])
        } else {
            ("image", vec![("image_url", urls[0].clone()), ("caption", caption)])
        }
    } else {
        let mut children = Vec::new();
        for (f, u) in files.iter().zip(&urls) {
            let p: Vec<(&str, String)> = if video(f) {
                vec![("media_type", "VIDEO".into()), ("video_url", u.clone()), ("is_carousel_item", "true".into())]
            } else {
                vec![("image_url", u.clone()), ("is_carousel_item", "true".into())]
            };
            let id = ig_container(ctx, &token, &p).await?;
            ig_wait(ctx, &token, &id).await?;
            children.push(id);
        }
        ("carousel", vec![("media_type", "CAROUSEL".into()), ("children", children.join(",")), ("caption", caption)])
    };
    let container = ig_container(ctx, &token, &params).await?;
    ig_wait(ctx, &token, &container).await?;
    let r = call(
        "Instagram publish",
        ctx.http.post(format!("{}/me/media_publish", ctx.instagram_api)).bearer_auth(&token).form(&[("creation_id", container.as_str())]),
        true,
    )
    .await?;
    let Some(id) = r.json["id"].as_str().map(String::from) else {
        return Err(Failure::uncertain("Instagram answered the publish without a media id: check the account before resending"));
    };
    let mut notes = vec![format!("posted through the Instagram API as a {kind}")];
    let url = match get_json(ctx.http.get(format!("{}/{id}?fields=permalink", ctx.instagram_api)).bearer_auth(&token)).await {
        Ok(v) => v["permalink"].as_str().unwrap_or("").to_string(),
        Err(e) => {
            notes.push(format!("published, but its permalink could not be read: {e}"));
            String::new()
        }
    };
    Ok(Published {
        post_id: id,
        url,
        visibility: "public".into(),
        title: String::new(),
        notes,
        extra: json!({"backend": "api", "media_kind": kind, "container": container}),
    })
}

/// One insight's value: `values[0].value` or `total_value.value`.
fn insight(data: &Value, name: &str) -> Option<i64> {
    data.as_array()?
        .iter()
        .find(|m| m["name"] == name)
        .and_then(|m| m["values"][0]["value"].as_i64().or_else(|| m["total_value"]["value"].as_i64()))
}

async fn ig_metrics(ctx: &SocialCtx, post: &Value) -> Result<Value, String> {
    social::refresh_oauth(ctx, "instagram", post["account"].as_str().unwrap_or("")).await;
    let token = ig_token(ctx, post["account"].as_str().unwrap_or("")).map_err(|f| f.error)?;
    let id = post["post_id"].as_str().unwrap_or("");
    let kind = get_json(ctx.http.get(format!("{}/{id}?fields=media_product_type,media_type", ctx.instagram_api)).bearer_auth(&token))
        .await
        .unwrap_or(Value::Null);
    let reel = kind["media_product_type"] == "REELS";
    let metrics = if reel { "reach,likes,comments,shares,saved,total_interactions,views" } else { "reach,likes,comments,shares,saved,total_interactions" };
    let v = get_json(ctx.http.get(format!("{}/{id}/insights?metric={metrics}", ctx.instagram_api)).bearer_auth(&token)).await?;
    let d = &v["data"];
    let (reach, likes, comments) = (insight(d, "reach"), insight(d, "likes"), insight(d, "comments"));
    if reach.is_none() && likes.is_none() && comments.is_none() {
        return Err("Instagram returned no insights for this post yet".into());
    }
    Ok(json!({
        "reach": reach, "views": insight(d, "views"), "likes": likes, "comments": comments,
        "shares": insight(d, "shares"), "saves": insight(d, "saved"), "engagement": insight(d, "total_interactions"),
        "reel": reel, "age_secs": age(post), "sources": {"instagram_insights": {"measured": true}},
    }))
}

impl Publisher for Instagram {
    fn platform(&self) -> &'static str {
        "instagram"
    }

    fn check(&self, ctx: &SocialCtx, d: &Draft) -> Result<(), Failure> {
        ig_check(ctx, d)
    }

    fn publish<'a>(&'a self, ctx: &'a SocialCtx, _state: &'a AppState, _headers: HeaderMap, d: &'a Draft)
        -> BoxFut<'a, Result<Published, Failure>> {
        Box::pin(async move { logged("instagram", Backend::Api, &d.account, ig_publish(ctx, d).await) })
    }

    fn metrics<'a>(&'a self, ctx: &'a SocialCtx, _state: &'a AppState, _headers: HeaderMap, post: &'a Value)
        -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async move { ig_metrics(ctx, post).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::social_publish::FailKind;
    use axum::body::Body;
    use axum::http::Request;
    use axum::response::{IntoResponse, Response};
    use axum::Router;
    use std::sync::{Arc, Mutex};

    /// One call the fake platform saw: method, path with query, body text.
    #[derive(Clone, Debug)]
    struct Seen {
        method: String,
        uri: String,
        body: String,
        headers: axum::http::HeaderMap,
    }

    type Log = Arc<Mutex<Vec<Seen>>>;

    fn form(body: &str) -> std::collections::HashMap<String, String> {
        let dec = |s: &str| {
            let s = s.replace('+', " ");
            let b = s.as_bytes();
            let mut out = Vec::new();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'%' && i + 2 < b.len() {
                    out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
                    i += 3;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            String::from_utf8(out).unwrap()
        };
        body.split('&').filter(|p| !p.is_empty()).map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (dec(k), dec(v))
        }).collect()
    }

    /// The X media step a request is: the v2 path for INIT, APPEND and
    /// FINALIZE, the query command for STATUS.
    fn x_command(s: &Seen) -> String {
        let path = s.uri.split('?').next().unwrap_or("");
        if let Some(q) = s.uri.split_once('?').map(|(_, q)| q) {
            if let Some(c) = form(q).get("command") {
                return c.clone();
            }
        }
        match path.rsplit('/').next().unwrap_or("") {
            "initialize" => "INIT".into(),
            "append" => "APPEND".into(),
            "finalize" => "FINALIZE".into(),
            _ => String::new(),
        }
    }

    fn reply(status: u16, body: Value) -> Response {
        (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
    }

    async fn fake() -> (String, Log) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let (lg, org) = (log.clone(), origin.clone());
        let polls = Arc::new(Mutex::new(std::collections::HashMap::<String, usize>::new()));
        let app = Router::new().fallback(move |req: Request<Body>| {
            let (lg, org, polls) = (lg.clone(), org.clone(), polls.clone());
            async move {
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, 64 << 20).await.unwrap();
                let seen = Seen {
                    method: parts.method.to_string(),
                    uri: parts.uri.to_string(),
                    body: String::from_utf8_lossy(&bytes).into_owned(),
                    headers: parts.headers.clone(),
                };
                lg.lock().unwrap().push(seen.clone());
                let path = parts.uri.path().to_string();
                let tick = |k: &str| {
                    let mut p = polls.lock().unwrap();
                    let n = p.entry(k.to_string()).or_insert(0);
                    *n += 1;
                    *n
                };
                match (seen.method.as_str(), path.as_str()) {
                    ("POST", "/x/2/media/upload/initialize") => reply(200, json!({"data": {"id": "m1", "media_key": "7_m1"}})),
                    ("POST", "/x/2/media/upload/m1/append") => reply(204, Value::Null),
                    ("POST", "/x/2/media/upload/m1/finalize") => {
                        reply(200, json!({"data": {"id": "m1", "processing_info": {"state": "pending", "check_after_secs": 0}}}))
                    }
                    ("POST", "/x/2/media/upload") => reply(400, json!({"detail": "command-style upload is not supported on v2"})),
                    ("GET", "/x/2/media/upload") => {
                        let state = if tick("x-status") < 2 { "in_progress" } else { "succeeded" };
                        reply(200, json!({"data": {"id": "m1", "processing_info": {"state": state, "check_after_secs": 0}}}))
                    }
                    ("GET", "/x/2/users/me") => reply(200, json!({"data": {"id": "u1", "username": "EthanSteininger"}})),
                    ("POST", "/x/2/tweets") => reply(201, json!({"data": {"id": "1890", "text": "hi"}})),
                    ("GET", "/x/2/tweets/1890") => reply(200, json!({"data": {"id": "1890",
                        "public_metrics": {"retweet_count": 3, "reply_count": 2, "like_count": 10, "quote_count": 1, "bookmark_count": 4, "impression_count": 500},
                        "non_public_metrics": {"impression_count": 512, "url_link_clicks": 7, "user_profile_clicks": 5}}})),
                    ("GET", "/linkedin/v2/userinfo") => reply(200, json!({"sub": "abc123", "name": "Owner"})),
                    ("POST", "/linkedin/rest/images") => reply(200, json!({"value": {"uploadUrl": format!("{org}/li-upload/img1"), "image": "urn:li:image:I1"}})),
                    ("PUT", "/li-upload/img1") => reply(201, Value::Null),
                    ("POST", "/linkedin/rest/posts") => {
                        let mut r = reply(201, Value::Null);
                        r.headers_mut().insert("x-restli-id", "urn:li:share:999".parse().unwrap());
                        r
                    }
                    ("POST", "/instagram/me/media") => {
                        let f = form(&seen.body);
                        let id = match (f.get("media_type").map(String::as_str), f.contains_key("is_carousel_item")) {
                            (Some("REELS"), _) => "c-reel".to_string(),
                            (Some("CAROUSEL"), _) => "c-car".to_string(),
                            (_, true) => format!("child-{}", tick("child")),
                            _ => "c-img".to_string(),
                        };
                        reply(200, json!({"id": id}))
                    }
                    ("POST", "/instagram/me/media_publish") => reply(200, json!({"id": "ig-9"})),
                    ("GET", p) if p.starts_with("/instagram/") => {
                        let id = p.trim_start_matches("/instagram/").to_string();
                        if id == "ig-9" {
                            return reply(200, json!({"id": "ig-9", "permalink": "https://www.instagram.com/reel/abc/"}));
                        }
                        let code = if tick(&id) < 2 { "IN_PROGRESS" } else { "FINISHED" };
                        reply(200, json!({"id": id, "status_code": code}))
                    }
                    _ => reply(404, json!({"detail": format!("fake has no {} {}", seen.method, path)})),
                }
            }
        });
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (origin, log)
    }

    fn draft(platform: &str, account: &str, caption: &str) -> Draft {
        Draft { platform: platform.into(), account: account.into(), caption: caption.into(), ..Default::default() }
    }

    fn state() -> AppState {
        crate::api::standing_approvals::tests::test_state()
    }

    fn calls(log: &Log) -> Vec<Seen> {
        log.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn x_posts_text_through_the_api_and_checks_the_tokens_handle() {
        let (origin, log) = fake().await;
        let ctx = SocialCtx::fake(&origin, "t", &[("AMUX_SOCIAL_PUBLIC", "1"), ("X_ACCESS_TOKEN", "xt-1")]);
        let d = draft("x", "ethan", "hello from the API");
        let p = XPublisher.publish(&ctx, &state(), HeaderMap::new(), &d).await.unwrap();
        assert_eq!(p.post_id, "1890");
        assert_eq!(p.url, "https://x.com/i/status/1890");
        assert_eq!(p.extra["backend"], "api");
        let c = calls(&log);
        assert_eq!(c.iter().map(|s| s.uri.as_str()).collect::<Vec<_>>(), ["/x/2/users/me", "/x/2/tweets"]);
        let body: Value = serde_json::from_str(&c[1].body).unwrap();
        assert_eq!(body, json!({"text": "hello from the API"}), "no media key on a text post");
        assert_eq!(c[1].headers["authorization"], "Bearer xt-1");

        // A token that is not the account's handle posts nothing.
        let other = SocialCtx::fake(&origin, "t", &[("AMUX_SOCIAL_PUBLIC", "1"), ("X_ACCESS_TOKEN", "xt-1"), ("AMUX_X_AMUX_HANDLE", "amuxhq")]);
        let before = calls(&log).len();
        let e = XPublisher.publish(&other, &state(), HeaderMap::new(), &draft("x", "amux", "hi")).await.err().unwrap();
        assert_eq!(e.status, StatusCode::CONFLICT, "{}", e.error);
        assert!(!calls(&log)[before..].iter().any(|s| s.uri == "/x/2/tweets"), "nothing was posted");
    }

    #[tokio::test]
    async fn x_uploads_a_video_in_chunks_then_posts_it() {
        let (origin, log) = fake().await;
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("clip.mp4");
        std::fs::write(&clip, vec![7u8; 2 * X_CHUNK + 1000]).unwrap();
        let ctx = SocialCtx::fake(&origin, "t", &[("AMUX_SOCIAL_PUBLIC", "1"), ("X_ACCESS_TOKEN_TESTER", "xt-2")]);
        let mut d = draft("x", "tester", "a demo");
        d.file = clip.to_str().unwrap().into();
        let p = XPublisher.publish(&ctx, &state(), HeaderMap::new(), &d).await.unwrap();
        assert_eq!(p.post_id, "1890");
        let c = calls(&log);
        let steps: Vec<String> = c
            .iter()
            .map(|s| if s.uri.starts_with("/x/2/media/upload") { x_command(s) } else { s.uri.clone() })
            .collect();
        assert_eq!(steps, ["INIT", "APPEND", "APPEND", "APPEND", "FINALIZE", "STATUS", "STATUS", "/x/2/tweets"]);
        let init: Value = serde_json::from_str(&c[0].body).unwrap();
        assert_eq!(init["total_bytes"], json!(2 * X_CHUNK + 1000));
        assert_eq!(init["media_type"], "video/mp4");
        assert_eq!(init["media_category"], "tweet_video");
        for (i, s) in c[1..4].iter().enumerate() {
            assert!(s.body.contains(&format!("name=\"segment_index\"\r\n\r\n{i}\r\n")), "segment {i} in order");
            assert!(s.headers["content-type"].to_str().unwrap().starts_with("multipart/form-data; boundary="));
        }
        assert!(c[1].body.len() > X_CHUNK && c[3].body.len() < 2000, "4 MB chunks, the remainder last");
        let tweet: Value = serde_json::from_str(&c[7].body).unwrap();
        assert_eq!(tweet["media"]["media_ids"], json!(["m1"]));
    }

    #[tokio::test]
    async fn x_metrics_map_public_and_owner_counts() {
        let (origin, log) = fake().await;
        let ctx = SocialCtx::fake(&origin, "t", &[("X_ACCESS_TOKEN", "xt-1")]);
        let post = json!({"platform": "x", "account": "ethan", "post_id": "1890", "posted_at": social::now() - 100});
        let m = XPublisher.metrics(&ctx, &state(), HeaderMap::new(), &post).await.unwrap();
        assert_eq!(m["views"], 512, "the owner-only impression count wins");
        assert_eq!((m["likes"].clone(), m["replies"].clone(), m["retweets"].clone(), m["quotes"].clone(), m["bookmarks"].clone()),
            (json!(10), json!(2), json!(3), json!(1), json!(4)));
        assert_eq!(m["engagement"], 20);
        assert_eq!(m["url_link_clicks"], 7);
        assert!(calls(&log)[0].uri.contains("tweet.fields=public_metrics,non_public_metrics"));
        assert!(x_metrics_from(&json!({})).is_err(), "no numbers is not a zero");
    }

    #[tokio::test]
    async fn linkedin_posts_an_image_as_the_tokens_member() {
        let (origin, log) = fake().await;
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("card.png");
        std::fs::write(&img, b"\x89PNG fake").unwrap();
        let ctx = SocialCtx::fake(&origin, "t", &[("AMUX_SOCIAL_PUBLIC", "1"), ("LINKEDIN_ACCESS_TOKEN", "lt-1")]);
        let mut d = draft("linkedin", "ethan", "shipped native publishers");
        d.file = img.to_str().unwrap().into();
        let p = LinkedInPublisher.publish(&ctx, &state(), HeaderMap::new(), &d).await.unwrap();
        assert_eq!(p.post_id, "urn:li:share:999", "the id is the x-restli-id header");
        assert_eq!(p.url, "https://www.linkedin.com/feed/update/urn:li:share:999");
        let c = calls(&log);
        assert_eq!(c.iter().map(|s| format!("{} {}", s.method, s.uri)).collect::<Vec<_>>(), [
            "GET /linkedin/v2/userinfo",
            "POST /linkedin/rest/images?action=initializeUpload",
            "PUT /li-upload/img1",
            "POST /linkedin/rest/posts",
        ]);
        let init: Value = serde_json::from_str(&c[1].body).unwrap();
        assert_eq!(init["initializeUploadRequest"]["owner"], "urn:li:person:abc123");
        assert_eq!(c[2].body, "\u{fffd}PNG fake", "the bytes went to the upload URL");
        assert_eq!(c[3].headers["linkedin-version"], LI_VERSION);
        assert_eq!(c[3].headers["x-restli-protocol-version"], "2.0.0");
        let post: Value = serde_json::from_str(&c[3].body).unwrap();
        assert_eq!(post["author"], "urn:li:person:abc123");
        assert_eq!(post["content"]["media"]["id"], "urn:li:image:I1");
        assert_eq!(post["visibility"], "PUBLIC");
        assert_eq!(post["lifecycleState"], "PUBLISHED");
        assert_eq!(post["distribution"]["feedDistribution"], "MAIN_FEED");

        // The amux account is the company page, with no member lookup.
        assert_eq!(li_org(&ctx, "amux").as_deref(), Some(AMUX_PAGE));
        let page = SocialCtx::fake(&origin, "t", &[("AMUX_SOCIAL_LINKEDIN_ORG_ACME", "urn:li:organization:42")]);
        assert_eq!(li_org(&page, "acme").as_deref(), Some("42"));
        assert_eq!(li_org(&page, "ethan"), None, "a person's account never becomes a page");
    }

    #[tokio::test]
    async fn instagram_publishes_a_reel_after_the_container_finishes() {
        let (origin, log) = fake().await;
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("my reel.mp4");
        std::fs::write(&clip, b"video").unwrap();
        let ctx = SocialCtx::fake(&origin, "t", &[
            ("AMUX_SOCIAL_PUBLIC", "1"), ("INSTAGRAM_ACCESS_TOKEN", "it-1"), ("AMUX_SOCIAL_MEDIA_URL_PREFIX", "https://cdn.test/m"),
        ]);
        let mut d = draft("instagram", "amux_io", "a reel");
        d.file = clip.to_str().unwrap().into();
        let p = Instagram.publish(&ctx, &state(), HeaderMap::new(), &d).await.unwrap();
        assert_eq!(p.post_id, "ig-9");
        assert_eq!(p.url, "https://www.instagram.com/reel/abc/");
        assert_eq!(p.extra["media_kind"], "reel");
        let c = calls(&log);
        let steps: Vec<String> = c.iter().map(|s| format!("{} {}", s.method, s.uri)).collect();
        assert_eq!(steps, [
            "POST /instagram/me/media",
            "GET /instagram/c-reel?fields=status_code,status",
            "GET /instagram/c-reel?fields=status_code,status",
            "POST /instagram/me/media_publish",
            "GET /instagram/ig-9?fields=permalink",
        ]);
        let f = form(&c[0].body);
        assert_eq!(f["media_type"], "REELS");
        assert_eq!(f["video_url"], "https://cdn.test/m/my-reel.mp4");
        assert_eq!(f["caption"], "a reel");
        assert_eq!(form(&c[3].body)["creation_id"], "c-reel");
        assert_eq!(c[0].headers["authorization"], "Bearer it-1");
    }

    /// short-form-videos, 12-13: Mixpeek reels post as trial reels, as
    /// gtm/videos/playbooks/scripts/ig-trial-publish.py does with the Graph API.
    #[tokio::test]
    async fn instagram_posts_a_trial_reel_with_its_graduation_strategy() {
        let (origin, log) = fake().await;
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("trial.mp4");
        std::fs::write(&clip, b"video").unwrap();
        let ctx = SocialCtx::fake(&origin, "t", &[
            ("AMUX_SOCIAL_PUBLIC", "1"), ("INSTAGRAM_ACCESS_TOKEN", "it-1"), ("AMUX_SOCIAL_MEDIA_URL_PREFIX", "https://cdn.test/m"),
        ]);
        let mut d = draft("instagram", "mixpeek", "a trial");
        d.file = clip.to_str().unwrap().into();
        d.trial = Some("MANUAL".into());
        let p = Instagram.publish(&ctx, &state(), HeaderMap::new(), &d).await.unwrap();
        assert_eq!(p.extra["media_kind"], "trial_reel");
        let c = calls(&log);
        let f = form(&c[0].body);
        assert_eq!(f["media_type"], "REELS");
        assert_eq!(f["trial_params"], r#"{"graduation_strategy":"MANUAL"}"#);
        assert!(!f.contains_key("share_to_feed"), "a trial reel is not shared to the feed: {f:?}");

        let img = dir.path().join("still.jpg");
        std::fs::write(&img, b"jpg").unwrap();
        let mut still = draft("instagram", "mixpeek", "a still");
        still.file = img.to_str().unwrap().into();
        still.trial = Some("MANUAL".into());
        assert!(Instagram.check(&ctx, &still).is_err(), "a trial reel is one video");
        d.trial = Some("SOON".into());
        assert!(Instagram.check(&ctx, &d).is_err(), "an unknown graduation strategy is refused");
    }

    #[tokio::test]
    async fn instagram_builds_a_carousel_from_its_children() {
        let (origin, log) = fake().await;
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.jpg"), dir.path().join("b.jpeg"));
        std::fs::write(&a, b"jpg").unwrap();
        std::fs::write(&b, b"jpg").unwrap();
        let ctx = SocialCtx::fake(&origin, "t", &[
            ("AMUX_SOCIAL_PUBLIC", "1"), ("INSTAGRAM_ACCESS_TOKEN", "it-1"), ("AMUX_SOCIAL_MEDIA_URL_PREFIX", "https://cdn.test/m/"),
        ]);
        let mut d = draft("instagram", "amux_io", "two cards");
        d.files = vec![a.to_str().unwrap().into(), b.to_str().unwrap().into()];
        let p = Instagram.publish(&ctx, &state(), HeaderMap::new(), &d).await.unwrap();
        assert_eq!(p.extra["media_kind"], "carousel");
        let posts: Vec<_> = calls(&log).into_iter().filter(|s| s.uri == "/instagram/me/media").map(|s| form(&s.body)).collect();
        assert_eq!(posts.len(), 3);
        assert_eq!(posts[0]["image_url"], "https://cdn.test/m/a.jpg");
        assert_eq!(posts[0]["is_carousel_item"], "true");
        assert_eq!(posts[1]["image_url"], "https://cdn.test/m/b.jpeg");
        assert_eq!(posts[2]["media_type"], "CAROUSEL");
        assert_eq!(posts[2]["children"], "child-1,child-2");
        assert_eq!(posts[2]["caption"], "two cards");
    }

    #[test]
    fn v4_signing_matches_the_documented_canonical_request() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-15T16:30:00Z").unwrap().with_timezone(&chrono::Utc);
        let (path, query, to_sign) = v4_parts("signer@example.iam.gserviceaccount.com", "media-bucket", "amux-social/1797350000-reel.mp4", at, 7200);
        assert_eq!(path, "/media-bucket/amux-social/1797350000-reel.mp4");
        // Expected values computed independently (Python, the documented algorithm).
        assert_eq!(query, "X-Goog-Algorithm=GOOG4-RSA-SHA256&X-Goog-Credential=signer%40example.iam.gserviceaccount.com%2F20261215%2Fauto%2Fstorage%2Fgoog4_request&X-Goog-Date=20261215T163000Z&X-Goog-Expires=7200&X-Goog-SignedHeaders=host");
        assert_eq!(to_sign, "GOOG4-RSA-SHA256\n20261215T163000Z\n20261215/auto/storage/goog4_request\n837d58b39e24dee273f44b4660b00ad2aaf7efd460cbac52f938a0f1ea8b8421");
    }

    #[test]
    fn v4_signed_url_carries_a_verifiable_rsa_signature() {
        // A throwaway key made for this test; skipped where openssl is absent.
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("k.pem");
        let ok = std::process::Command::new("openssl").args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out"]).arg(&key).output().map(|o| o.status.success()).unwrap_or(false);
        if !ok {
            eprintln!("openssl unavailable: skipped");
            return;
        }
        let pubk = std::process::Command::new("openssl").args(["pkey", "-pubout", "-in"]).arg(&key).output().unwrap().stdout;
        let pem = std::fs::read_to_string(&key).unwrap();
        let at = chrono::Utc::now();
        let url = v4_signed_url("s@example.com", &pem, "b", "amux-social/x.jpg", at, 7200).unwrap();
        let (_, _, to_sign) = v4_parts("s@example.com", "b", "amux-social/x.jpg", at, 7200);
        let sig_hex = url.rsplit_once("X-Goog-Signature=").unwrap().1;
        use base64::Engine as _;
        let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hex::decode(sig_hex).unwrap());
        let dk = jsonwebtoken::DecodingKey::from_rsa_pem(&pubk).unwrap();
        assert!(jsonwebtoken::crypto::verify(&sig, to_sign.as_bytes(), &dk, jsonwebtoken::Algorithm::RS256).unwrap());
        assert!(url.starts_with("https://storage.googleapis.com/b/amux-social/x.jpg?X-Goog-Algorithm=GOOG4-RSA-SHA256&"));
    }

    #[test]
    fn the_credential_picks_the_backend() {
        let none = SocialCtx::fake("http://127.0.0.1:9", "t", &[("AMUX_SOCIAL_PUBLIC", "1")]);
        assert_eq!(backend_for(&none, "x", "ethan"), Some(Backend::Browser));
        assert_eq!(backend_for(&none, "linkedin", "amux"), Some(Backend::Browser));
        assert_eq!(backend_for(&none, "instagram", "amux_io"), None, "Instagram has no browser publisher");
        let li = SocialCtx::fake("http://x", "t", &[("LINKEDIN_ACCESS_TOKEN_AMUX", "member"), ("LINKEDIN_ACCESS_TOKEN_ETHAN", "member")]);
        assert_eq!(backend_for(&li, "linkedin", "amux"), Some(Backend::Browser), "a member token never posts for a page");
        assert_eq!(backend_for(&li, "linkedin", "ethan"), Some(Backend::Api), "a person posts with their own token");
        let li_org = SocialCtx::fake("http://x", "t", &[("LINKEDIN_ACCESS_TOKEN_AMUX", "org"), ("AMUX_LINKEDIN_ORG_SCOPES", "1")]);
        assert_eq!(backend_for(&li_org, "linkedin", "amux"), Some(Backend::Api), "with the page scopes the API posts as the page");
        let x = SocialCtx::fake("http://127.0.0.1:9", "t", &[("AMUX_SOCIAL_PUBLIC", "1"), ("X_ACCESS_TOKEN_AMUX", "k")]);
        assert_eq!(backend_for(&x, "x", "amux"), Some(Backend::Api));
        assert_eq!(backend_for(&x, "x", "ethan"), Some(Backend::Browser), "a second account's key is that account's only");
        // A draft composes in the browser even with a token.
        let mut d = draft("x", "amux", "hello");
        d.privacy = Some("draft".into());
        assert_eq!(choose(&x, "x", &d), Backend::Browser);
        d.privacy = None;
        assert_eq!(choose(&x, "x", &d), Backend::Api);
        // Without the token, X's check is the browser publisher's (it names
        // its accounts); with it, the API's.
        let e = XPublisher.check(&none, &draft("x", "someone", "hi")).unwrap_err();
        assert!(e.error.contains("\"someone\" is not set up") && e.error.contains("Social tab"), "{}", e.error);
        assert!(XPublisher.check(&x, &draft("x", "amux", "hi")).is_ok());
        let e = Instagram.check(&none, &draft("instagram", "amux_io", "hi")).unwrap_err();
        assert!(e.error.contains("INSTAGRAM_ACCESS_TOKEN"), "{}", e.error);
    }

    #[test]
    fn nothing_goes_public_without_the_owners_switch() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("a.jpg");
        std::fs::write(&img, b"jpg").unwrap();
        let shut = SocialCtx::fake("http://127.0.0.1:9", "t", &[
            ("X_ACCESS_TOKEN", "k"), ("LINKEDIN_ACCESS_TOKEN", "k"), ("INSTAGRAM_ACCESS_TOKEN", "k"), ("AMUX_SOCIAL_MEDIA_URL_PREFIX", "https://cdn.test/"),
        ]);
        let mut ig = draft("instagram", "amux_io", "hi");
        ig.file = img.to_str().unwrap().into();
        for (p, d) in [
            (&XPublisher as &dyn Publisher, draft("x", "ethan", "hi")),
            (&LinkedInPublisher as &dyn Publisher, draft("linkedin", "amux", "hi")),
            (&Instagram as &dyn Publisher, ig.clone()),
        ] {
            let e = p.check(&shut, &d).unwrap_err();
            assert_eq!(e.status, StatusCode::FORBIDDEN, "{}: {}", p.platform(), e.error);
            assert!(e.error.contains("AMUX_SOCIAL_PUBLIC"), "{}", e.error);
            assert_eq!(e.kind, FailKind::Refused);
        }
        let open = SocialCtx::fake("http://127.0.0.1:9", "t", &[
            ("AMUX_SOCIAL_PUBLIC", "1"), ("X_ACCESS_TOKEN", "k"), ("INSTAGRAM_ACCESS_TOKEN", "k"),
        ]);
        let mut private = draft("x", "ethan", "hi");
        private.privacy = Some("private".into());
        assert!(XPublisher.check(&open, &private).unwrap_err().error.contains("no private post"));
        let e = Instagram.check(&open, &ig).unwrap_err();
        assert!(e.error.contains("AMUX_SOCIAL_MEDIA_BUCKET"), "no media host is refused at queue time: {}", e.error);
        let mut png = ig.clone();
        png.file = "/nope.png".into();
        assert!(Instagram.check(&open, &png).is_err());
    }

    #[test]
    fn media_lists_file_then_files_once() {
        let mut d = draft("x", "a", "c");
        d.file = "/a.jpg".into();
        d.files = vec!["/b.jpg".into(), "/a.jpg".into(), " ".into()];
        assert_eq!(media(&d), ["/a.jpg", "/b.jpg"]);
        assert_eq!(enc("urn:li:share:1"), "urn%3Ali%3Ashare%3A1");
        assert_eq!(object_name("/x/my file (1).mp4"), "my-file--1-.mp4");
    }
}
