//! Threads through the amux browser: threads.com's own composer, opened by its
//! web intent (`/intent/post?text=`), in the saved profile signed in to the
//! account. Same shape as the TikTok, LinkedIn and X browser publishers
//! (api/social_browser.rs). The Threads API needs a Meta app and a long-lived
//! token amux does not hold; the web composer posts as the signed-in account.
//!
//! Accounts: "mixpeek" (or "mixpeekai") is @mixpeekai in the `ethan` profile,
//! which the login sync mirrors from the owner's Chrome (threads.com is on its
//! site list since 2026-12-20). Another account names its profile with
//! `AMUX_THREADS_PROFILE_<ACCOUNT>`, and its username is the account name. The
//! page must show a link to the account's own profile before anything is posted.
//!
//! Threads has no private post, so every post is public and needs the owner's
//! `AMUX_SOCIAL_PUBLIC=1`. "private" is refused with that reason. "draft"
//! fills the composer (text and media) and cancels it, which tests the whole
//! flow with nothing published.
//!
//! Read from the live page on 2026-12-20: the intent opens one `[role=dialog]`
//! holding a contenteditable prefilled with the text, an
//! `input[type=file]` (images and mp4/mov/webm) and a "Post" `[role=button]`.
//! After Post the post is found on the profile page as a `/@user/post/<code>`
//! link whose post carries the text. Anything after Post is clicked is
//! `uncertain`, never retried.

use super::social::{self, SocialCtx};
use super::social_browser::{self as sb, SESSION};
use super::social_publish::{BoxFut, Draft, Failure, Published, Publisher};
use super::AppState;
use axum::http::{HeaderMap, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;

pub struct Threads;

const HOME: &str = "https://www.threads.com/";
const MAX_CHARS: usize = 500;
const MAX_MEDIA: usize = 10;
const DIALOG_POST: &str = "(()=>{const d=[...document.querySelectorAll('[role=dialog]')].find(d=>d.querySelector('[contenteditable=true]'));const b=d&&[...d.querySelectorAll('[role=button]')].find(b=>(b.innerText||'').trim()==='Post');return b&&b.getAttribute('aria-disabled')!=='true'?b:null})()";

#[derive(Debug, PartialEq)]
struct Account {
    account: String,
    profile: String,
    username: String,
}

/// The browser profile and username an account posts as (the account check
/// reads who is signed in through the same answer).
pub(crate) fn browser_account(ctx: &SocialCtx, account: &str) -> Result<(String, String), Failure> {
    account_of(ctx, account).map(|a| (a.profile, a.username))
}

fn account_of(ctx: &SocialCtx, account: &str) -> Result<Account, Failure> {
    let name = account.trim().trim_start_matches('@').to_ascii_lowercase();
    if name.is_empty() {
        return Err(Failure::refused(StatusCode::BAD_REQUEST, "name the Threads account: \"mixpeek\" posts as @mixpeekai"));
    }
    let key = format!("AMUX_THREADS_PROFILE_{}", name.to_ascii_uppercase().replace(['-', '.'], "_"));
    let profile = social::env_val(ctx, &key).map(|p| p.trim().to_string()).filter(|p| !p.is_empty());
    // The username it must be signed in as, when it differs from the account
    // name (an account added in the Social tab with its handle).
    let handle = social::env_val(ctx, &format!("AMUX_THREADS_HANDLE_{}", name.to_ascii_uppercase().replace(['-', '.'], "_")))
        .map(|h| h.trim().trim_start_matches('@').to_ascii_lowercase())
        .filter(|h| !h.is_empty());
    match (name.as_str(), profile) {
        (_, Some(profile)) => Ok(Account { account: name.clone(), profile, username: handle.unwrap_or(name) }),
        ("mixpeek" | "mixpeekai", None) => Ok(Account { account: name, profile: sb::PROFILE.into(), username: "mixpeekai".into() }),
        (_, None) => Err(Failure::refused(
            StatusCode::BAD_REQUEST,
            format!("Threads account {name:?} has no browser profile: add it in the Social tab with its handle and the profile it is signed in to (or set {key} to that profile's name)"),
        )),
    }
}

fn is_media(path: &str) -> bool {
    let ext = std::path::Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp" | "avif" | "mp4" | "mov" | "webm")
}

/// The media of a draft: `file` then `files`, empty for a text post.
fn media(d: &Draft) -> Vec<String> {
    std::iter::once(d.file.clone()).chain(d.files.iter().cloned()).map(|f| f.trim().to_string()).filter(|f| !f.is_empty()).collect()
}

/// The intent URL that opens the composer holding `text`.
fn intent_url(text: &str) -> String {
    let enc: String = text
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("{HOME}intent/post?text={enc}")
}

/// Text compared the way the page renders it: whitespace runs collapsed.
fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The post code in a Threads post link (`/@user/post/<code>`).
fn post_code(url: &str) -> Option<String> {
    let code: String = url.split("/post/").nth(1)?.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
    (!code.is_empty()).then_some(code)
}

async fn eval(state: &AppState, js: &str) -> Result<Value, String> {
    sb::eval_in(state, SESSION, js).await
}

async fn until(state: &AppState, js: &str, secs: u64) -> Result<bool, String> {
    sb::until_in(state, SESSION, js, secs).await
}

/// A best-effort step whose failure is logged with a verdict.
async fn try_eval(state: &AppState, step: &'static str, js: &str) {
    if let Err(e) = eval(state, js).await {
        tracing::warn!(platform = "threads", step, error = %e, verdict = "social_threads_step_failed", "a Threads browser step did not run");
    }
}

/// Close the composer without posting: Cancel, then Discard if Threads asks.
async fn cancel(state: &AppState) {
    let click = |label: &'static str| {
        format!("(()=>{{const b=[...document.querySelectorAll('[role=dialog] [role=button],[role=dialog] button')].find(b=>(b.innerText||'').trim()==={l});if(b){{b.click();return true}}return false}})()", l = json!(label))
    };
    try_eval(state, "cancel", &click("Cancel")).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    try_eval(state, "discard", &click("Discard")).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
}

/// Open the composer with the text and attach the media. Nothing is posted.
async fn compose(state: &AppState, d: &Draft, acct: &Account) -> Result<(), Failure> {
    let url = intent_url(&d.caption);
    super::browser::drive_status(state, SESSION, "start", sb::start_body(&acct.profile, HOME)).await.map_err(sb::start_failure)?;
    super::browser::drive(state, SESSION, "navigate", json!({"url": url})).await.map_err(Failure::retry)?;
    let ready = "!!document.querySelector('[role=dialog] [contenteditable=true]')";
    if !until(state, ready, 30).await.map_err(Failure::retry)? {
        return Err(sb::no_composer("Threads", &format!("@{}", acct.username), &acct.profile, HOME, &sb::landed(state).await));
    }
    let me = format!("!!document.querySelector('a[href=\"/@{}\"]')", acct.username);
    if eval(state, &me).await.map_err(Failure::retry)? != json!(true) {
        cancel(state).await;
        return Err(Failure::refused(
            StatusCode::CONFLICT,
            format!("Threads in the `{}` profile shows no link to @{}: it is signed in as someone else, or signed out; nothing was posted", acct.profile, acct.username),
        ));
    }
    let shown = eval(state, "(document.querySelector('[role=dialog] [contenteditable=true]')||{}).innerText||''").await.map_err(Failure::retry)?;
    if norm(shown.as_str().unwrap_or("")) != norm(&d.caption) {
        cancel(state).await;
        tracing::warn!(platform = "threads", account = %acct.account, verdict = "social_threads_text_mismatch", "the Threads composer did not take the text");
        return Err(Failure::retry("the Threads composer does not hold the post's text; nothing was posted"));
    }
    let files = media(d);
    if !files.is_empty() {
        super::browser::drive(state, SESSION, "files", json!({"selector": "[role=dialog] input[type=file]", "files": files}))
            .await
            .map_err(Failure::retry)?;
        let n = files.len();
        let shown = format!("(document.querySelector('[role=dialog]')||document).querySelectorAll('img[src^=\"blob:\"],video').length>={n}");
        if !until(state, &shown, 180).await.map_err(Failure::retry)? {
            cancel(state).await;
            return Err(Failure::retry(format!("Threads did not show the {n} attached file(s) within 3 minutes; nothing was posted")));
        }
    }
    if !until(state, &format!("!!{DIALOG_POST}"), 120).await.map_err(Failure::retry)? {
        cancel(state).await;
        return Err(Failure::retry("Threads' Post button did not enable; nothing was posted"));
    }
    Ok(())
}

async fn publish(state: &AppState, d: &Draft, acct: &Account) -> Result<Published, Failure> {
    match compose(state, d, acct).await {
        Err(f) if sb::hit_signin_wall(&f) && sb::refresh_login(state, SESSION, "Threads", &acct.profile, HOME).await => compose(state, d, acct).await?,
        done => done?,
    }
    if d.privacy.as_deref().map(str::trim) == Some("draft") {
        cancel(state).await;
        tracing::info!(platform = "threads", account = %acct.account, chars = d.caption.chars().count(), media = media(d).len(),
            verdict = "social_browser_draft_composed", "Threads post composed and cancelled (privacy draft)");
        return Err(Failure::refused(StatusCode::OK, "filled the Threads composer, then cancelled it: privacy was draft, nothing was posted")
            .with(json!({"draft": true, "composed": true})));
    }
    let clicked = eval(state, &format!("(()=>{{const b={DIALOG_POST};if(!b)return false;b.click();return true}})()"))
        .await
        .map_err(|e| Failure::uncertain(format!("clicking Post: {e}")))?;
    if clicked != json!(true) {
        cancel(state).await;
        return Err(Failure::retry("Threads' Post button was not enabled"));
    }
    if !until(state, "!document.querySelector('[role=dialog] [contenteditable=true]')", 180).await.unwrap_or(false) {
        return Err(Failure::uncertain(format!("clicked Post, but the Threads composer did not close within 3 minutes: check @{} before resending", acct.username)));
    }
    // Find it on the profile: the newest post link whose post holds the text.
    let profile_url = format!("{HOME}@{}", acct.username);
    let head: String = norm(&d.caption).chars().take(60).collect();
    let find = format!(
        "(()=>{{const n=s=>(s||'').replace(/\\s+/g,' ').trim();const h={h};for(const a of document.querySelectorAll('a[href*=\"/post/\"]')){{if(!a.getAttribute('href').startsWith('/@{u}/post/'))continue;let r=a;for(let i=0;i<10&&r&&!(h&&n(r.innerText).includes(h));i++)r=r.parentElement;if(!h||(r&&n(r.innerText).includes(h)))return a.href}}return ''}})()",
        h = json!(head),
        u = acct.username
    );
    let mut url = String::new();
    for attempt in 0..6 {
        if attempt % 2 == 0 {
            try_eval(state, "open_profile", &format!("location.href={}", json!(profile_url))).await;
            tokio::time::sleep(Duration::from_millis(4000)).await;
        }
        if let Ok(Value::String(h)) = eval(state, &find).await {
            if !h.is_empty() {
                url = h.split('?').next().unwrap_or(&h).to_string();
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(3000)).await;
    }
    let Some(code) = post_code(&url) else {
        return Err(Failure::uncertain(format!("clicked Post and the composer closed, but @{}'s profile showed no post with its text: check before resending", acct.username)));
    };
    tracing::info!(platform = "threads", account = %acct.account, post_id = %code, verdict = "social_browser_posted", "Threads post published through the browser");
    Ok(Published {
        post_id: code,
        url,
        visibility: "public".into(),
        title: String::new(),
        notes: vec![format!("posted through the amux browser as @{}", acct.username)],
        extra: json!({"via": "browser", "backend": "browser", "profile": acct.profile, "account": acct.account}),
    })
}

impl Publisher for Threads {
    fn platform(&self) -> &'static str {
        "threads"
    }

    fn check(&self, ctx: &SocialCtx, d: &Draft) -> Result<(), Failure> {
        account_of(ctx, &d.account)?;
        let privacy = d.privacy.as_deref().map(|p| p.trim().to_ascii_lowercase());
        match privacy.as_deref() {
            None | Some("") | Some("public") | Some("draft") => {}
            Some("private") => {
                return Err(Failure::refused(StatusCode::BAD_REQUEST, "Threads has no private post: every post is public. Use privacy \"draft\" to test without publishing"));
            }
            Some(other) => return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("Threads privacy is public or draft; {other:?} is not one"))),
        }
        let files = media(d);
        if d.caption.trim().is_empty() && files.is_empty() {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, "a Threads post needs text or media"));
        }
        if d.caption.chars().count() > MAX_CHARS {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("a Threads post is at most {MAX_CHARS} characters")));
        }
        if files.len() > MAX_MEDIA {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("a Threads post takes at most {MAX_MEDIA} images or videos")));
        }
        for f in &files {
            if !is_media(f) {
                return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("Threads takes images (jpg, png, webp, avif) and videos (mp4, mov, webm); {f} is neither")));
            }
            if !std::path::Path::new(f).is_file() {
                return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("no such file: {f}")));
            }
        }
        if privacy.as_deref() != Some("draft") && social::env_val(ctx, "AMUX_SOCIAL_PUBLIC").as_deref() != Some("1") {
            return Err(Failure::refused(
                StatusCode::FORBIDDEN,
                "every Threads post is public: set AMUX_SOCIAL_PUBLIC=1 (the owner's switch), or privacy \"draft\" to test without publishing",
            ));
        }
        Ok(())
    }

    fn publish<'a>(&'a self, ctx: &'a SocialCtx, state: &'a AppState, _headers: HeaderMap, d: &'a Draft)
        -> BoxFut<'a, Result<Published, Failure>> {
        Box::pin(async move {
            self.check(ctx, d)?;
            let _one = sb::PUBLISHING.lock().await;
            let acct = account_of(ctx, &d.account)?;
            let out = publish(state, d, &acct).await;
            // A draft returns Err with status 200 after logging
            // social_browser_draft_composed; it is not a failure.
            if let Some(f) = out.as_ref().err().filter(|f| f.status != StatusCode::OK) {
                tracing::warn!(platform = "threads", account = %acct.account, error = %f.error, kind = ?f.kind,
                    verdict = "social_threads_failed", "Threads browser publish did not post");
            }
            sb::release(state).await;
            out
        })
    }

    fn metrics<'a>(&'a self, _ctx: &'a SocialCtx, _state: &'a AppState, _headers: HeaderMap, _post: &'a Value)
        -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async move { Err("Threads metrics are not built for the browser publisher".to_string()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(pairs: &'static [(&'static str, &'static str)]) -> SocialCtx {
        SocialCtx {
            env: std::sync::Arc::new(move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())),
            oauth_home: None,
            ..SocialCtx::live()
        }
    }

    fn draft(privacy: Option<&str>, file: &str) -> Draft {
        Draft { platform: "threads".into(), account: "mixpeek".into(), file: file.into(), caption: "hello #mixpeek".into(),
            privacy: privacy.map(String::from), ..Default::default() }
    }

    #[test]
    fn mixpeek_is_mixpeekai_in_the_ethan_profile() {
        let none = ctx(&[]);
        assert_eq!(account_of(&none, "mixpeek").ok().unwrap(),
            Account { account: "mixpeek".into(), profile: "ethan".into(), username: "mixpeekai".into() });
        assert_eq!(account_of(&none, "@MixpeekAI").ok().unwrap().username, "mixpeekai");
        assert!(account_of(&none, "").is_err(), "no default account");
        assert!(account_of(&none, "amux").unwrap_err().error.contains("AMUX_THREADS_PROFILE_AMUX"));
        assert_eq!(account_of(&ctx(&[("AMUX_THREADS_PROFILE_AMUX", "amux-th")]), "amux").ok().unwrap().profile, "amux-th");
    }

    #[test]
    fn every_post_is_public_so_it_needs_the_switch_and_draft_does_not() {
        let shut = ctx(&[]);
        let open = ctx(&[("AMUX_SOCIAL_PUBLIC", "1")]);
        assert!(Threads.check(&shut, &draft(None, "")).unwrap_err().error.contains("AMUX_SOCIAL_PUBLIC"));
        assert!(Threads.check(&shut, &draft(Some("draft"), "")).is_ok());
        assert!(Threads.check(&open, &draft(None, "")).is_ok(), "a text post");
        assert!(Threads.check(&open, &draft(Some("private"), "")).unwrap_err().error.contains("no private post"));
        let mut long = draft(None, "");
        long.caption = "x".repeat(MAX_CHARS + 1);
        assert!(Threads.check(&open, &long).is_err());
        let mut empty = draft(None, "");
        empty.caption.clear();
        assert!(Threads.check(&open, &empty).is_err());
    }

    #[test]
    fn media_must_exist_and_be_an_image_or_video() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("a.mp4");
        let pdf = dir.path().join("a.pdf");
        std::fs::write(&mp4, b"x").unwrap();
        std::fs::write(&pdf, b"x").unwrap();
        let open = ctx(&[("AMUX_SOCIAL_PUBLIC", "1")]);
        assert!(Threads.check(&open, &draft(None, mp4.to_str().unwrap())).is_ok());
        assert!(Threads.check(&open, &draft(None, pdf.to_str().unwrap())).is_err());
        assert!(Threads.check(&open, &draft(None, "/nope/a.png")).unwrap_err().error.contains("no such file"));
        let mut many = draft(None, mp4.to_str().unwrap());
        many.files = vec![mp4.to_str().unwrap().to_string(); MAX_MEDIA];
        assert!(Threads.check(&open, &many).is_err(), "eleven files");
    }

    #[test]
    fn the_intent_url_carries_the_text_exactly() {
        assert_eq!(intent_url("amux intent check #mixpeek"), "https://www.threads.com/intent/post?text=amux%20intent%20check%20%23mixpeek");
        assert!(intent_url("a&b=c\né").ends_with("a%26b%3Dc%0A%C3%A9"));
    }

    #[test]
    fn the_post_code_comes_from_the_link() {
        assert_eq!(post_code("https://www.threads.com/@mixpeekai/post/DhIvVdrkoaa").as_deref(), Some("DhIvVdrkoaa"));
        assert_eq!(post_code("https://www.threads.com/@mixpeekai"), None);
    }

    #[test]
    fn the_publisher_is_registered_and_listed() {
        assert_eq!(super::super::social_publish::publisher("threads").map(|p| p.platform()), Some("threads"));
        assert!(super::super::social_publish::PUBLISHERS.contains(&"threads"));
    }
}
