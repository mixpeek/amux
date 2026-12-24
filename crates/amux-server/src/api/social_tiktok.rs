//! TikTok through the amux browser: TikTok Studio's web uploader
//! (tiktok.com/tiktokstudio/upload), driven in the saved profile signed in to
//! the account, the same way the LinkedIn and X browser publishers work
//! (api/social_browser.rs). TikTok's Content Posting API needs an audited
//! developer app before a post can be public; the web uploader posts as the
//! signed-in account today.
//!
//! Accounts: "mixpeek" is the Mixpeek account (username `mixpeek`) in the
//! `ethan` profile, which the login sync mirrors from the owner's Chrome. Any
//! other account names its profile with `AMUX_TIKTOK_PROFILE_<ACCOUNT>`, and its
//! username is the account name. The signed-in username is read from TikTok
//! (`/passport/web/account/info/`) before anything is uploaded.
//!
//! Visibility is `privacy`: unset or "public" posts to Everyone, "friends" to
//! Friends, "private" to Only you. Everyone and Friends need the owner's
//! `AMUX_SOCIAL_PUBLIC=1`; Only you does not, which makes it the way to test the
//! whole flow for real. "draft" uploads, fills the form and discards it.
//!
//! The form was read from the live page on 2026-12-20: one `input[type=file]`,
//! a Draft.js description (`.public-DraftEditor-content`, prefilled with the file
//! name, its length shown as `N/4000`), a "Who can see this post" select
//! (`[role=combobox]` with `[role=option]` Everyone / Friends / Only you), and
//! `button[data-e2e=post_video_button]`. Posting lands on
//! tiktokstudio/content, whose rows link `/@<user>/video/<id>`. The
//! editor and the form keep separate copies of the caption, and the form takes
//! an edit only while the page has focus, which the publisher's minimized
//! window never has (both live posts of 12-20 and 12-21 kept the file name with
//! the caption on screen). So the caption goes in with
//! `execCommand('insertText')` under emulated focus, and the form's own copy
//! is read back before Post.
//!
//! Anything after Post is clicked is `uncertain`, never retried: a second send is
//! a duplicate post. Every publish logs `social_browser_posted` or a failure verdict.

use super::social::{self, SocialCtx};
use super::social_browser::{self as sb, SESSION};
use super::social_publish::{BoxFut, Draft, Failure, Published, Publisher};
use super::AppState;
use axum::http::{HeaderMap, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;

pub struct TikTok;

const UPLOAD: &str = "https://www.tiktok.com/tiktokstudio/upload";
const MAX_CHARS: usize = 4000;
const EDITOR: &str = ".public-DraftEditor-content";
/// The caption TikTok's FORM holds, which is what it posts. The editor on
/// screen is a separate copy: on 2026-12-21 it and its counter showed the
/// caption while the form still held the file name, and the video went out as
/// "tiktok-test". Null when TikTok's page no longer exposes it.
const FORM_CAPTION_JS: &str = "(()=>{const e=document.querySelector('.public-DraftEditor-content');const k=e&&Object.keys(e).find(k=>k.startsWith('__reactFiber'));let f=k?e[k]:null;for(let n=0;f&&n<60;n++,f=f.return){const v=(f.memoizedProps||{}).value;if(v&&v.getCurrentContent)return v.getCurrentContent().getPlainText()}return null})()";
const POST_JS: &str = "(()=>{const b=document.querySelector('button[data-e2e=post_video_button]');return b&&!b.disabled&&b.getAttribute('aria-disabled')!=='true'?b:null})()";

/// One TikTok account amux can post as.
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
        return Err(Failure::refused(StatusCode::BAD_REQUEST, "name the TikTok account: \"mixpeek\" posts as @mixpeek"));
    }
    let key = format!("AMUX_TIKTOK_PROFILE_{}", name.to_ascii_uppercase().replace(['-', '.'], "_"));
    let profile = social::env_val(ctx, &key).map(|p| p.trim().to_string()).filter(|p| !p.is_empty());
    // The username it must be signed in as, when it differs from the account
    // name (an account added in the Social tab with its handle).
    let handle = social::env_val(ctx, &format!("AMUX_TIKTOK_HANDLE_{}", name.to_ascii_uppercase().replace(['-', '.'], "_")))
        .map(|h| h.trim().trim_start_matches('@').to_ascii_lowercase())
        .filter(|h| !h.is_empty());
    match (name.as_str(), profile) {
        (_, Some(profile)) => Ok(Account { account: name.clone(), profile, username: handle.unwrap_or(name) }),
        ("mixpeek", None) => Ok(Account { account: name.clone(), profile: sb::PROFILE.into(), username: name }),
        (_, None) => Err(Failure::refused(
            StatusCode::BAD_REQUEST,
            format!("TikTok account {name:?} has no browser profile: add it in the Social tab with its handle and the profile it is signed in to (or set {key} to that profile's name)"),
        )),
    }
}

/// The "Who can see this post" option for a draft, or None for a draft that is
/// composed and discarded.
fn audience(d: &Draft) -> Result<Option<&'static str>, Failure> {
    match d.privacy.as_deref().map(|p| p.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("public") | Some("everyone") => Ok(Some("Everyone")),
        Some("friends") => Ok(Some("Friends")),
        Some("private") | Some("only_me") | Some("self") => Ok(Some("Only you")),
        Some("draft") => Ok(None),
        Some(other) => Err(Failure::refused(
            StatusCode::BAD_REQUEST,
            format!("TikTok privacy is public, friends, private or draft; {other:?} is not one"),
        )),
    }
}

/// What a caption counts as in TikTok's `N/4000` counter (UTF-16 units, as a
/// browser string length).
fn counted(caption: &str) -> usize {
    caption.encode_utf16().count()
}

fn is_video(path: &str) -> bool {
    let ext = std::path::Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "mp4" | "mov" | "webm" | "m4v")
}

/// The video id in a TikTok video link (`/@user/video/<digits>`).
fn video_id(url: &str) -> Option<String> {
    let id: String = url.split("/video/").nth(1)?.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!id.is_empty()).then_some(id)
}

async fn eval(state: &AppState, js: &str) -> Result<Value, String> {
    sb::eval_in(state, SESSION, js).await
}

async fn until(state: &AppState, js: &str, secs: u64) -> Result<bool, String> {
    sb::until_in(state, SESSION, js, secs).await
}

/// A best-effort click whose failure is logged, never silent: a dialog that
/// was not there is normal, a browser that stopped answering is not.
async fn try_eval(state: &AppState, step: &'static str, js: &str) {
    if let Err(e) = eval(state, js).await {
        tracing::warn!(platform = "tiktok", step, error = %e, verdict = "social_tiktok_step_failed", "a TikTok browser step did not run");
    }
}

/// Leave the upload page without posting: Discard, then the confirmation.
async fn discard(state: &AppState) {
    let click = |label: &'static str, scope: &'static str| {
        format!("(()=>{{const r={scope};const b=r&&[...r.querySelectorAll('button')].find(b=>(b.innerText||'').trim()==={l});if(b){{b.click();return true}}return false}})()", l = json!(label))
    };
    try_eval(state, "discard", &click("Discard", "document")).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    try_eval(state, "discard_confirm", &click("Discard", "[...document.querySelectorAll('[role=dialog]')].pop()")).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
}

/// Whether TikTok's form holds `caption`, ignoring how it breaks lines and
/// spaces. `None` when the page did not say.
fn form_holds(held: &Value, caption: &str) -> Option<bool> {
    let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    held.as_str().map(|h| squash(h) == squash(caption))
}

/// Upload the file and fill the form. Nothing is posted.
async fn compose(state: &AppState, d: &Draft, acct: &Account, want: Option<&str>) -> Result<(), Failure> {
    let drive = |verb: &'static str, body: Value| super::browser::drive(state, SESSION, verb, body);
    super::browser::drive_status(state, SESSION, "start", sb::start_body(&acct.profile, UPLOAD)).await.map_err(sb::start_failure)?;
    drive("navigate", json!({"url": UPLOAD})).await.map_err(Failure::retry)?;
    if !until(state, "!!document.querySelector('input[type=file]')", 30).await.map_err(Failure::retry)? {
        return Err(sb::no_composer("TikTok", &format!("@{}", acct.username), &acct.profile, UPLOAD, &sb::landed(state).await));
    }
    // Who is signed in, before anything is uploaded.
    let who = eval(state, "fetch('/passport/web/account/info/?aid=1988',{credentials:'include'}).then(r=>r.json()).then(j=>((j&&j.data&&j.data.username)||'').toLowerCase()).catch(()=>'')")
        .await
        .map_err(Failure::retry)?;
    let who = who.as_str().unwrap_or("").to_string();
    if who != acct.username {
        return Err(Failure::refused(
            StatusCode::CONFLICT,
            format!("TikTok in the `{}` profile is signed in as {:?}, not @{}; nothing was uploaded", acct.profile, who, acct.username),
        ));
    }
    drive("files", json!({"selector": "input[type=file]", "files": [d.file]})).await.map_err(Failure::retry)?;
    let ready = format!("!!document.querySelector({})&&/\\bUploaded\\b/.test(document.body.innerText)", json!(EDITOR));
    if !until(state, &ready, 600).await.map_err(Failure::retry)? {
        discard(state).await;
        return Err(Failure::retry("TikTok did not finish uploading the video within 10 minutes"));
    }
    // The caption replaces the file name TikTok prefills.
    let set = format!(
        "(()=>{{const e=document.querySelector({});if(!e)return false;e.focus();const s=getSelection();s.removeAllRanges();const r=document.createRange();r.selectNodeContents(e);s.addRange(r);return {}}})()",
        json!(EDITOR),
        if d.caption.is_empty() { "document.execCommand('delete')".to_string() } else { format!("document.execCommand('insertText',false,{})", json!(d.caption)) }
    );
    sb::eval_focused_in(state, SESSION, &set).await.map_err(Failure::retry)?;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let count = eval(state, "(()=>{const m=document.body.innerText.match(/(\\d+)\\/4000/);return m?Number(m[1]):-1})()").await.map_err(Failure::retry)?;
    if count.as_i64() != Some(counted(&d.caption) as i64) {
        discard(state).await;
        tracing::warn!(platform = "tiktok", account = %acct.account, want = counted(&d.caption), got = %count,
            verdict = "social_tiktok_caption_mismatch", "TikTok's description did not take the caption");
        return Err(Failure::retry(format!("TikTok's description holds {count} characters, not the caption's {}; nothing was posted", counted(&d.caption))));
    }
    let held = eval(state, FORM_CAPTION_JS).await.map_err(Failure::retry)?;
    match form_holds(&held, &d.caption) {
        Some(true) => {}
        Some(false) => {
            discard(state).await;
            tracing::warn!(platform = "tiktok", account = %acct.account, form = %held, measured = true, n_considered = 1,
                verdict = "social_tiktok_form_caption_mismatch", "TikTok's form would post a different caption than the one shown");
            return Err(Failure::retry(format!("TikTok's form holds the caption {held}, not the one typed; nothing was posted")));
        }
        None => tracing::warn!(platform = "tiktok", account = %acct.account, measured = false, n_considered = 0,
            why_unmeasured = "TikTok's page no longer exposes its form value", verdict = "social_tiktok_form_caption_unread",
            "only the on-screen counter vouches for this caption"),
    }
    if let Some(label) = want {
        let pick = format!(
            "(async()=>{{const c=[...document.querySelectorAll('[role=combobox]')].find(e=>/^(Everyone|Friends|Only you)$/.test((e.innerText||'').trim()));if(!c)return 'no select';if((c.innerText||'').trim()==={l})return 'ok';c.click();await new Promise(r=>setTimeout(r,600));const o=[...document.querySelectorAll('[role=option]')].find(o=>(o.innerText||'').trim().split('\\n')[0]==={l});if(!o)return 'no option';o.click();await new Promise(r=>setTimeout(r,600));return (c.innerText||'').trim()==={l}?'ok':'not set'}})()",
            l = json!(label)
        );
        let got = eval(state, &pick).await.map_err(Failure::retry)?;
        if got != json!("ok") {
            discard(state).await;
            return Err(Failure::retry(format!("could not set TikTok's \"Who can see this post\" to {label}: {got}; nothing was posted")));
        }
    }
    if !until(state, &format!("!!{POST_JS}"), 30).await.map_err(Failure::retry)? {
        discard(state).await;
        return Err(Failure::retry("TikTok's Post button did not enable; nothing was posted"));
    }
    Ok(())
}

async fn publish(state: &AppState, d: &Draft, acct: &Account) -> Result<Published, Failure> {
    let want = audience(d)?;
    match compose(state, d, acct, want).await {
        Err(f) if sb::hit_signin_wall(&f) && sb::refresh_login(state, SESSION, "TikTok", &acct.profile, UPLOAD).await => compose(state, d, acct, want).await?,
        done => done?,
    }
    let Some(label) = want else {
        discard(state).await;
        tracing::info!(platform = "tiktok", account = %acct.account, chars = d.caption.chars().count(),
            verdict = "social_browser_draft_composed", "TikTok post composed and discarded (privacy draft)");
        return Err(Failure::refused(StatusCode::OK, "uploaded and filled in TikTok Studio, then discarded: privacy was draft, nothing was posted")
            .with(json!({"draft": true, "composed": true})));
    };
    let clicked = eval(state, &format!("(()=>{{const b={POST_JS};if(!b)return false;b.click();return true}})()"))
        .await
        .map_err(|e| Failure::uncertain(format!("clicking Post: {e}")))?;
    if clicked != json!(true) {
        discard(state).await;
        return Err(Failure::retry("TikTok's Post button was not enabled"));
    }
    // A "post now?" confirmation appears while TikTok's checks still run.
    for _ in 0..6 {
        tokio::time::sleep(Duration::from_millis(1000)).await;
        try_eval(state, "post_confirm", "(()=>{const d=[...document.querySelectorAll('[role=dialog]')].pop();const b=d&&[...d.querySelectorAll('button')].find(b=>/^(post now|post)$/i.test((b.innerText||'').trim()));if(b){b.click();return true}return false})()").await;
        if eval(state, "location.pathname.includes('/tiktokstudio/content')").await.ok() == Some(json!(true)) {
            break;
        }
    }
    if !until(state, "location.pathname.includes('/tiktokstudio/content')", 60).await.unwrap_or(false) {
        return Err(Failure::uncertain(format!("clicked Post, but TikTok did not open the post list within 60 s: check @{} before resending", acct.username)));
    }
    // The newest row whose text carries the caption (or the file name TikTok
    // shows for an empty one).
    let file_stem = std::path::Path::new(&d.file).file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
    let head: String = if d.caption.trim().is_empty() { file_stem } else { d.caption.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect() };
    let find = format!(
        "(()=>{{const n=s=>(s||'').replace(/\\s+/g,' ').trim();const h=n({});for(const a of document.querySelectorAll('a[href*=\"/video/\"]')){{let r=a;for(let i=0;i<8&&r&&!n(r.innerText).includes(h);i++)r=r.parentElement;if(r&&n(r.innerText).includes(h))return a.href}}return ''}})()",
        json!(head)
    );
    let mut url = String::new();
    for _ in 0..60 {
        if let Ok(Value::String(h)) = eval(state, &find).await {
            if !h.is_empty() {
                url = h;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }
    let Some(id) = video_id(&url) else {
        return Err(Failure::uncertain(format!("clicked Post, but TikTok's post list showed no row for it within 60 s: check @{} before resending", acct.username)));
    };
    let visibility = match label { "Everyone" => "public", "Friends" => "friends", _ => "private" };
    tracing::info!(platform = "tiktok", account = %acct.account, post_id = %id, visibility, verdict = "social_browser_posted", "TikTok post published through the browser");
    Ok(Published {
        post_id: id,
        url,
        visibility: visibility.into(),
        title: String::new(),
        notes: vec![format!("posted through the amux browser as @{} ({label})", acct.username)],
        extra: json!({"via": "browser", "backend": "browser", "profile": acct.profile, "account": acct.account}),
    })
}

impl Publisher for TikTok {
    fn platform(&self) -> &'static str {
        "tiktok"
    }

    fn check(&self, ctx: &SocialCtx, d: &Draft) -> Result<(), Failure> {
        account_of(ctx, &d.account)?;
        let want = audience(d)?;
        if d.file.trim().is_empty() || !is_video(&d.file) {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, "a TikTok post is one video file (mp4, mov, webm or m4v)"));
        }
        if !d.files.is_empty() {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, "a TikTok post takes one video; files is not supported"));
        }
        if !std::path::Path::new(&d.file).is_file() {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("no such file: {}", d.file)));
        }
        if counted(&d.caption) > MAX_CHARS {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("a TikTok caption is at most {MAX_CHARS} characters")));
        }
        let public_ok = social::env_val(ctx, "AMUX_SOCIAL_PUBLIC").as_deref() == Some("1");
        if matches!(want, Some("Everyone" | "Friends")) && !public_ok {
            return Err(Failure::refused(
                StatusCode::FORBIDDEN,
                "a TikTok post to Everyone or Friends is public: set AMUX_SOCIAL_PUBLIC=1 (the owner's switch), or privacy \"private\" (Only you) or \"draft\"",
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
                tracing::warn!(platform = "tiktok", account = %acct.account, error = %f.error, kind = ?f.kind,
                    verdict = "social_tiktok_failed", "TikTok browser publish did not post");
            }
            sb::release(state).await;
            out
        })
    }

    fn metrics<'a>(&'a self, _ctx: &'a SocialCtx, _state: &'a AppState, _headers: HeaderMap, _post: &'a Value)
        -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async move { Err("TikTok metrics are not built for the browser publisher".to_string()) })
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

    fn draft(account: &str, file: &str, privacy: Option<&str>) -> Draft {
        Draft { platform: "tiktok".into(), account: account.into(), file: file.into(), caption: "hello #mixpeek".into(),
            privacy: privacy.map(String::from), ..Default::default() }
    }

    #[test]
    fn the_account_names_its_profile_and_username() {
        let none = ctx(&[]);
        assert_eq!(account_of(&none, "@Mixpeek").ok().unwrap(),
            Account { account: "mixpeek".into(), profile: "ethan".into(), username: "mixpeek".into() });
        assert!(account_of(&none, "").unwrap_err().error.contains("name the TikTok account"), "no default account");
        assert!(account_of(&none, "amux").unwrap_err().error.contains("AMUX_TIKTOK_PROFILE_AMUX"));
        let set = ctx(&[("AMUX_TIKTOK_PROFILE_AMUX", " amux-tiktok ")]);
        assert_eq!(account_of(&set, "amux").ok().unwrap().profile, "amux-tiktok");
    }

    #[test]
    fn only_you_needs_no_public_switch_and_everyone_does() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("clip.mp4");
        std::fs::write(&f, b"x").unwrap();
        let f = f.to_str().unwrap();
        let shut = ctx(&[]);
        let open = ctx(&[("AMUX_SOCIAL_PUBLIC", "1")]);
        assert!(TikTok.check(&shut, &draft("mixpeek", f, Some("private"))).is_ok(), "Only you is not public");
        assert!(TikTok.check(&shut, &draft("mixpeek", f, Some("draft"))).is_ok());
        assert!(TikTok.check(&shut, &draft("mixpeek", f, None)).unwrap_err().error.contains("AMUX_SOCIAL_PUBLIC"));
        assert!(TikTok.check(&shut, &draft("mixpeek", f, Some("friends"))).is_err(), "Friends is still an audience");
        assert!(TikTok.check(&open, &draft("mixpeek", f, None)).is_ok());
        assert!(TikTok.check(&open, &draft("mixpeek", f, Some("unlisted"))).is_err(), "an unknown privacy is refused");
        assert!(TikTok.check(&open, &draft("mixpeek", "/nope/clip.mp4", None)).unwrap_err().error.contains("no such file"));
        let png = dir.path().join("a.png");
        std::fs::write(&png, b"x").unwrap();
        assert!(TikTok.check(&open, &draft("mixpeek", png.to_str().unwrap(), None)).is_err(), "TikTok takes a video");
        let mut long = draft("mixpeek", f, None);
        long.caption = "x".repeat(MAX_CHARS + 1);
        assert!(TikTok.check(&open, &long).is_err());
    }

    #[test]
    fn audience_maps_privacy_to_tiktoks_options() {
        let d = |p: Option<&str>| Draft { privacy: p.map(String::from), ..Default::default() };
        assert_eq!(audience(&d(None)).ok().unwrap(), Some("Everyone"));
        assert_eq!(audience(&d(Some("public"))).ok().unwrap(), Some("Everyone"));
        assert_eq!(audience(&d(Some("friends"))).ok().unwrap(), Some("Friends"));
        assert_eq!(audience(&d(Some("private"))).ok().unwrap(), Some("Only you"));
        assert_eq!(audience(&d(Some("draft"))).ok().unwrap(), None);
    }

    #[test]
    fn the_counter_counts_like_a_browser_string() {
        assert_eq!(counted("amux test caption #mixpeek "), 27, "the length TikTok showed live on 2026-12-20");
        assert_eq!(counted("🚀"), 2, "an emoji is two UTF-16 units, as in the page's counter");
    }

    /// The live failure of 2026-12-21: the editor showed the caption, the
    /// form still held the file name, and that is what was posted.
    #[test]
    fn a_caption_the_form_never_took_is_not_postable() {
        assert_eq!(form_holds(&json!("tiktok-test"), "amux live test 1221, only me"), Some(false));
        assert_eq!(form_holds(&json!("one\ntwo #mixpeek "), "one\n\ntwo #mixpeek"), Some(true));
        assert_eq!(form_holds(&json!(""), ""), Some(true));
        assert_eq!(form_holds(&Value::Null, "x"), None, "an unread form is not a match");
    }

    #[test]
    fn the_post_id_comes_from_the_video_link() {
        assert_eq!(video_id("https://www.tiktok.com/@mixpeek/video/7721394745427234062").as_deref(), Some("7721394745427234062"));
        assert_eq!(video_id("https://www.tiktok.com/@mixpeek/video/7721394745427234062?lang=en").as_deref(), Some("7721394745427234062"));
        assert_eq!(video_id("https://www.tiktok.com/@mixpeek"), None);
    }

    #[test]
    fn the_publisher_is_registered_and_listed() {
        assert_eq!(super::super::social_publish::publisher("tiktok").map(|p| p.platform()), Some("tiktok"));
        assert!(super::super::social_publish::PUBLISHERS.contains(&"tiktok"));
    }
}
