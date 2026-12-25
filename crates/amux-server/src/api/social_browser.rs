//! Social publishers that post through the amux browser, for platforms whose
//! posting API is gated (LinkedIn's Community Management approval, X's paid
//! tier). The browser is the saved profile signed in to the account, driven
//! through the same in-process handlers as /api/browser (browser::drive), so
//! scope, ownership and the audit trail apply as they do to a worker.
//!
//! LinkedIn has no private post, so without `AMUX_SOCIAL_PUBLIC=1` a draft is
//! refused when it is queued. `privacy: "draft"` composes the post in the real
//! composer and discards it: the way to check the flow without posting.
//! Anything that goes wrong after Post is clicked is `uncertain`, never
//! retried, because a second send is a duplicate public post.
//!
//! `AMUX_SOCIAL_LINKEDIN_PAGE_<ACCOUNT>=<page id>|<page name>` adds a company
//! page the `ethan` login administers, driven like the amux page.
//!
//! Two built-in accounts. `ethan` posts on the owner's own profile from the feed
//! composer; `amux` posts as the amux company page (id 146906104, which the
//! `ethan` login administers) from the page's admin composer, and the
//! composer's identity is checked to read "amux" before anything is typed.
//! The owner approved the page for automatic posting; his own profile needs his
//! sign-off per post (amux-gtm, 2026-10-30).
//!
//! The composers are found by role and text, never LinkedIn's generated class
//! names: the feed's div[role=textbox].ProseMirror with a "Media" button, the
//! page's Quill editor ("What do you want to talk about?") in the "Create post
//! modal" dialog with an "Add media" button; both post with a "Post" button.
//! Read 2026-10-30 from the live pages.

use super::social::{self, SocialCtx};
use super::social_publish::{BoxFut, Draft, Failure, Published, Publisher};
use super::AppState;
use axum::http::{HeaderMap, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;

pub struct LinkedIn;

/// The saved browser profile signed in to the posting account.
pub(crate) const PROFILE: &str = "ethan";
/// The one browser session every browser publisher drives, apart from every
/// worker's. One per publisher let LinkedIn's session keep the `ethan` profile
/// and refuse X's start with 409 (2026-10-30, the first live X draft).
pub(crate) const SESSION: &str = "social-browser";
/// One browser publish at a time: a queued group posting to LinkedIn and X
/// shares the profile.
pub(crate) static PUBLISHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Close the publisher's browser (or, when it joined one a worker or person
/// already had open, only its own tab) so the profile is free again. Starts
/// join: amux-gtm's own session held the `ethan` profile and the publisher's
/// start was refused 409 (2026-10-30), which at a scheduled time is a post
/// that never goes out.
pub(crate) async fn release(state: &AppState) {
    if let Err(e) = super::browser::drive(state, SESSION, "stop", json!({"session": SESSION})).await {
        tracing::warn!(error = %e, verdict = "social_browser_stop_failed", "the social publisher could not close its browser");
    }
}
/// A browser start the browser REFUSED (a 4xx: the profile is held by another
/// session, or the request was not allowed) is a refusal with that status; only
/// a failure to get an answer is a 502 to retry. Every start error used to be
/// a 502 (AF-1065: POST /api/social/posts answered 502 for a 409 "a browser is
/// already running under session 'social-linkedin'"), which the 5xx detector
/// rightly filed as amux failing.
pub(crate) fn start_failure((status, error): (StatusCode, String)) -> Failure {
    if status.is_client_error() {
        Failure::refused(status, error)
    } else {
        Failure::retry(error)
    }
}

/// The start request every browser publisher sends: HEADED. Headless Chrome
/// names itself in its user agent ("HeadlessChrome/158"), and LinkedIn sends
/// that browser to its sign-in wall with the same cookies a headed one is let
/// in with (2026-12-09: the amux page's posts of 12-03, 12-04 and 12-09 all
/// failed "showed no composer", and a headed start with the same profile
/// landed on the feed). A headed start opens minimized on a desktop and falls
/// back to headless on a host with no display (browser::launch).
pub(crate) fn start_body(profile: &str, url: &str) -> Value {
    json!({"profile": profile, "url": url, "session": SESSION, "join": true, "headless": false})
}

/// Whether `url` is a platform's sign-in page rather than the page asked for:
/// the session was refused, which no retry fixes.
fn signin_wall(url: &str) -> bool {
    let u = url.to_ascii_lowercase();
    ["linkedin.com/authwall", "linkedin.com/login", "linkedin.com/uas/login", "linkedin.com/checkpoint", "x.com/i/flow/login", "x.com/login", "tiktok.com/login", "threads.com/login", "threads.net/login"]
        .iter()
        .any(|w| u.contains(w))
}

/// Whether a sign-in page is worth one more try after copying the login again.
/// Once: a second wall means the owner's own Chrome is signed out too.
fn resync_and_retry(attempt: u32, at: &str) -> bool {
    attempt == 0 && signin_wall(at)
}

/// Copy the owner's Chrome logins into `profile` again. LinkedIn ends a copied
/// login on its own: one synced at 10:33 on 2026-12-22 met the sign-in page at
/// 11:03, and row 72 failed at login for the third time in two days, while the
/// copy runs every six hours. The browser is closed first, because a running
/// one keeps its old cookies. True: something was copied.
async fn resync_login(state: &AppState, platform: &'static str, profile: &str) -> bool {
    release(state).await;
    for _ in 0..20 {
        if crate::integrations::browser::running_snapshot_for(profile).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let reports = crate::runtime_jobs::browser_login_sync::run_pass(Some(profile)).await;
    let copied = reports.iter().filter(|r| r.skipped.is_none()).map(|r| r.copied).sum::<usize>();
    let why = reports.iter().find_map(|r| r.skipped.clone()).unwrap_or_default();
    tracing::warn!(platform, profile, copied, why = %why, measured = true, n_considered = reports.len(),
        verdict = if copied > 0 { "social_browser_login_resynced" } else { "social_browser_login_not_resynced" },
        "the publisher met a sign-in page; the owner's login was copied again for one more try");
    copied > 0
}

/// Where the publisher's page actually is, for an error that has to say.
pub(crate) async fn landed(state: &AppState) -> String {
    eval(state, "location.href").await.ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

/// The refusal for a composer that never appeared, naming where the page went.
/// A sign-in wall is logged as its own verdict so a sweep finds a signed-out
/// publisher before the next scheduled post fails the same way.
pub(crate) fn no_composer(platform: &str, who: &str, profile: &str, asked: &str, at: &str) -> Failure {
    if signin_wall(at) {
        tracing::warn!(platform, profile, landed = %at, verdict = "social_browser_signin_wall",
            "the social publisher's browser was sent to the platform's sign-in page");
        return Failure::refused(
            StatusCode::FAILED_DEPENDENCY,
            format!("{platform} sent the `{profile}` browser to its sign-in page ({at}) instead of {asked}: its session there was refused. Sign in to {platform} in Chrome, then POST /api/browser/sync-logins"),
        )
        .with(json!({"signin_wall": true}));
    }
    Failure::refused(
        StatusCode::FAILED_DEPENDENCY,
        format!("{platform} showed no composer for {who} at {asked} (the page was at {at}): is the `{profile}` browser profile signed in (and an admin of the page)?"),
    )
}

/// Whether `f` is [`no_composer`]'s sign-in wall. Only then can a fresh copy of
/// the login help, and nothing has been typed or uploaded yet.
pub(crate) fn hit_signin_wall(f: &Failure) -> bool {
    f.detail["signin_wall"] == json!(true)
}

/// The tab id in `amux cdp open`'s "Opened new tab: <id>  <url>".
fn opened_tab(out: &str) -> Option<&str> {
    let id = out.split("Opened new tab: ").nth(1)?.split_whitespace().next()?;
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit())).then_some(id)
}

/// Copy the site's login again from the owner's running Chrome into `profile`.
///
/// The periodic login sync reads Chrome's cookie file. On 2026-12-21 TikTok and
/// Threads both refused the login it had copied a minute earlier, while Chrome
/// itself was signed in; opening the site in Chrome and saving that tab's login
/// is what a publisher needs, and at 2am nobody is there to do it by hand.
/// The platform's page opens in a minimized Chrome window and is closed again.
pub(crate) async fn refresh_login(state: &AppState, session: &str, platform: &str, profile: &str, url: &str) -> bool {
    // The import starts the profile's own browser, so ours must be closed.
    if let Err(e) = super::browser::drive(state, session, "stop", json!({"profile": profile})).await {
        tracing::warn!(platform, profile, error = %e, verdict = "social_login_refresh_stop_failed", "the publisher's browser did not close before its login refresh");
    }
    let cli = |args: Vec<String>, secs: u64| async move {
        let run = tokio::process::Command::new(super::boxes::amux_cli())
            .arg("cdp")
            .args(&args)
            .env("AMUX_SESSION", session)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(Duration::from_secs(secs), run).await {
            Err(_) => Err(format!("amux cdp {} did not finish in {secs}s", args[0])),
            Ok(Err(e)) => Err(format!("amux cdp {}: {e}", args[0])),
            Ok(Ok(o)) if !o.status.success() => Err(format!("amux cdp {}: {}", args[0], String::from_utf8_lossy(&o.stderr).trim())),
            Ok(Ok(o)) => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        }
    };
    let saved = async {
        let out = cli(vec!["open".into(), url.into()], 45).await?;
        let tab = opened_tab(&out).ok_or_else(|| "amux cdp open named no tab".to_string())?.to_string();
        // The site renews its login as the page loads.
        tokio::time::sleep(Duration::from_secs(5)).await;
        let saved = cli(vec!["save-profile".into(), tab.clone(), profile.into()], 90).await;
        let closed = cli(vec!["close".into(), tab], 15).await;
        if let Err(e) = closed {
            tracing::warn!(platform, profile, error = %e, verdict = "social_login_refresh_tab_left_open", "the login refresh left its Chrome tab open");
        }
        saved
    }
    .await;
    match saved {
        Ok(_) => {
            tracing::info!(platform, profile, measured = true, n_considered = 1, verdict = "social_login_refreshed",
                "the platform refused the copied login; copied it again from the owner's Chrome");
            true
        }
        Err(e) => {
            tracing::warn!(platform, profile, error = %e, measured = true, n_considered = 1, verdict = "social_login_refresh_failed",
                "the platform refused the copied login and it could not be copied again from the owner's Chrome");
            false
        }
    }
}

/// Opens the personal composer: the feed with its share box active, which
/// LinkedIn redirects to /sharing/compose.
const COMPOSE: &str = "https://www.linkedin.com/feed/?shareActive=true";
/// LinkedIn's limit for a post's text.
const MAX_CHARS: usize = 3000;


fn is_draft(d: &Draft) -> bool {
    d.privacy.as_deref().map(str::trim) == Some("draft")
}

/// Posting as a person is named, never a default: with the public switch on
/// for every platform, a caller asking for "linkedin" could expect a company
/// page and post on the owner's own profile instead.
fn account_ok(account: &str) -> bool {
    target(account).is_some()
}

/// Where one account's composer lives and how to drive it.
struct Target {
    account: &'static str,
    who: &'static str,
    /// The page that holds (or opens) the composer.
    url: &'static str,
    /// JavaScript returning true once the composer can be opened or is open.
    ready_js: &'static str,
    /// JavaScript that opens the composer, or "" when `url` opens it.
    open_js: &'static str,
    editor: &'static str,
    /// JavaScript returning true when the open composer posts as this account.
    identity_js: &'static str,
    media_label: &'static str,
    /// The list the account's new posts appear on, read again after Post when
    /// no "View post" link shows; "" to skip that lookup.
    list_url: &'static str,
}

const PERSONAL: Target = Target {
    account: "ethan",
    // Set per install by personal_target(): the name LinkedIn shows for the owner.
    who: "your own profile",
    // The composer opens by URL. LinkedIn's 2026-12 feed draws "Start a post"
    // as a div whose click() opens nothing, so #8 failed twice on 12-10 with
    // "the LinkedIn composer did not open" while the button was on screen.
    url: COMPOSE,
    ready_js: "!!document.querySelector('div[role=textbox].ProseMirror, div.tiptap.ProseMirror[contenteditable=true]')",
    open_js: "",
    editor: "div[role=textbox].ProseMirror, div.tiptap.ProseMirror[contenteditable=true]",
    // The composer names who it posts as on its first button.
    // Fails closed until AMUX_SOCIAL_LINKEDIN_PERSONAL_NAME names the profile.
    identity_js: "false",
    media_label: "Media",
    // The feed is full of other people's posts: a new one there is not ours.
    list_url: "",
};

const PAGE: Target = Target {
    account: "amux",
    who: "the amux company page",
    url: "https://www.linkedin.com/company/146906104/admin/page-posts/published/?share=true",
    ready_js: "!![...document.querySelectorAll('[role=dialog]')].find(d=>/create post modal/i.test(d.innerText||''))",
    open_js: "",
    // Quill when the composer opens; tiptap after a media step (amux-gtm,
    // 2026-10-30). Inside the create-post dialog only: the page also has a
    // Quill comment box.
    editor: "[role=dialog] div.ql-editor[role=textbox][aria-placeholder^='What do you want'], [role=dialog] div.tiptap.ProseMirror[contenteditable=true]",
    identity_js: "(()=>{const d=[...document.querySelectorAll('[role=dialog]')].find(d=>/create post modal/i.test(d.innerText||''));return !!d&&[...d.querySelectorAll('button')].some(b=>/^\\s*amux\\b/i.test(b.innerText||''))})()",
    media_label: "Add media",
    list_url: "https://www.linkedin.com/company/146906104/admin/page-posts/published/",
};

fn target(account: &str) -> Option<&'static Target> {
    let account = account.trim();
    if account == PERSONAL.account {
        return Some(personal_target());
    }
    [&PAGE].into_iter().find(|t| t.account == account).or_else(|| env_page(account))
}

/// The owner's own profile, checked to post as the name LinkedIn shows on the
/// composer: AMUX_SOCIAL_LINKEDIN_PERSONAL_NAME. Unset, the identity check
/// refuses, so nothing is posted on a profile amux could not confirm.
fn personal_target() -> &'static Target {
    static BUILT: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, &'static Target>>> = std::sync::OnceLock::new();
    let name = std::env::var("AMUX_SOCIAL_LINKEDIN_PERSONAL_NAME").unwrap_or_default().trim().to_string();
    let mut built = BUILT.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    built.entry(name.clone()).or_insert_with(|| Box::leak(Box::new(personal_for(&name))))
}

fn personal_for(name: &str) -> Target {
    if name.is_empty() {
        tracing::warn!(platform = "linkedin", verdict = "social_linkedin_personal_name_unset", measured = true, n_considered = 0,
            "AMUX_SOCIAL_LINKEDIN_PERSONAL_NAME is unset: posts to the owner's own profile are refused");
        return Target { who: "your own profile (set AMUX_SOCIAL_LINKEDIN_PERSONAL_NAME to the name LinkedIn shows)", ..PERSONAL };
    }
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
    let name_re: String = name.chars().map(|c| if c.is_alphanumeric() || c == ' ' { c.to_string() } else { format!("\\{c}") }).collect();
    Target {
        who: leak(name.to_string()),
        identity_js: leak(format!(
            "[...document.querySelectorAll('button,[role=button]')].some(b=>/^\\s*{name_re}\\s*$/.test(b.getAttribute('aria-label')||b.innerText||''))"
        )),
        ..PERSONAL
    }
}

/// `AMUX_SOCIAL_LINKEDIN_PAGE_<ACCOUNT>` as (page id, page name): digits, a
/// `|`, then the name the page's composer shows, for example `12345|Acme`.
fn page_spec(raw: &str) -> Option<(String, String)> {
    let (id, name) = raw.trim().split_once('|')?;
    let (id, name) = (id.trim(), name.trim());
    let name_ok = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '.' | '&'));
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) && name_ok).then(|| (id.to_string(), name.to_string()))
}

/// The composer of a company page named in the environment, driven exactly as
/// the amux page is: its admin composer, with the identity checked to read the
/// page's name before anything is typed.
fn page_target(account: &str, id: &str, name: &str) -> Target {
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
    let name_re: String = name.chars().map(|c| if c.is_alphanumeric() { c.to_string() } else { format!("\\{c}") }).collect();
    Target {
        account: leak(account.to_string()),
        who: leak(format!("the {name} company page")),
        url: leak(format!("https://www.linkedin.com/company/{id}/admin/page-posts/published/?share=true")),
        ready_js: PAGE.ready_js,
        open_js: "",
        editor: PAGE.editor,
        identity_js: leak(format!(
            "(()=>{{const d=[...document.querySelectorAll('[role=dialog]')].find(d=>/create post modal/i.test(d.innerText||''));return !!d&&[...d.querySelectorAll('button')].some(b=>/^\\s*{name_re}\\b/i.test(b.innerText||''))}})()"
        )),
        media_label: PAGE.media_label,
        list_url: leak(format!("https://www.linkedin.com/company/{id}/admin/page-posts/published/")),
    }
}

/// A page from `AMUX_SOCIAL_LINKEDIN_PAGE_<ACCOUNT>`, built once per distinct
/// setting and kept for the life of the process.
fn env_page(account: &str) -> Option<&'static Target> {
    static PAGES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, &'static Target>>> = std::sync::OnceLock::new();
    let slug: String = account.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    if slug.is_empty() {
        return None;
    }
    let raw = std::env::var(format!("AMUX_SOCIAL_LINKEDIN_PAGE_{slug}")).ok()?;
    let Some((id, name)) = page_spec(&raw) else {
        tracing::warn!(platform = "linkedin", account, verdict = "social_linkedin_page_setting_invalid", measured = true, n_considered = 1,
            "AMUX_SOCIAL_LINKEDIN_PAGE_<ACCOUNT> must read <page id>|<page name>; this account has no page");
        return None;
    };
    let mut pages = PAGES.get_or_init(Default::default).lock().ok()?;
    let key = format!("{account}\u{1}{id}\u{1}{name}");
    Some(*pages.entry(key).or_insert_with(|| Box::leak(Box::new(page_target(account, &id, &name)))))
}

/// Whether `account` posts as a company page through the browser.
pub fn is_page(account: &str) -> bool {
    target(account).is_some_and(|t| t.account != PERSONAL.account)
}

/// Run a JavaScript expression in the LinkedIn session's page.
async fn eval(state: &AppState, script: &str) -> Result<Value, String> {
    eval_in(state, SESSION, script).await
}

/// Run a JavaScript expression in `session`'s page and return its value.
pub(crate) async fn eval_in(state: &AppState, session: &str, script: &str) -> Result<Value, String> {
    let v = super::browser::drive(state, session, "eval", json!({"script": script})).await?;
    Ok(v.get("result").cloned().or_else(|| v.pointer("/data/result").cloned()).unwrap_or(Value::Null))
}

/// [`eval_in`] with the page believing its window has focus, for typing into
/// an editor that ignores input in the publisher's minimized window.
pub(crate) async fn eval_focused_in(state: &AppState, session: &str, script: &str) -> Result<Value, String> {
    let v = super::browser::drive(state, session, "eval", json!({"script": script, "focused": true})).await?;
    Ok(v.get("result").cloned().or_else(|| v.pointer("/data/result").cloned()).unwrap_or(Value::Null))
}

/// Poll `script` in the LinkedIn session until it returns true, up to `secs`.
async fn until(state: &AppState, script: &str, secs: u64) -> Result<bool, String> {
    until_in(state, SESSION, script, secs).await
}

pub(crate) async fn until_in(state: &AppState, session: &str, script: &str, secs: u64) -> Result<bool, String> {
    for _ in 0..secs * 2 {
        if eval_in(state, session, script).await? == json!(true) {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(false)
}

/// The Post button of the composer in view: the LAST VISIBLE one, for the same
/// reason as `visible_editor_js`. This took the first match, so after baf01fdb2
/// the caption went into the visible composer and the click went to the hidden,
/// empty copy, which LinkedIn published (amux-gtm, 2026-11-02:
/// urn:li:ugcPost:7523066574971412480). e2e/social-linkedin-post-button.spec.ts
/// runs this string in a browser.
/// Marks the file box to hand the media to and answers how many the page has:
/// `K` tries back, so the newest first. The page can hold an older box that
/// nothing listens to.
const FILE_BOX_JS: &str = "(()=>{const all=[...document.querySelectorAll('input[type=file]')];document.querySelectorAll('[data-amux-file]').forEach(e=>e.removeAttribute('data-amux-file'));if(!all.length)return 0;all[all.length-1-(K%all.length)].setAttribute('data-amux-file','1');return all.length})()";

/// Whether LinkedIn's media editor still asks for a file: its empty screen, with
/// "Select files to begin" over an "Upload from computer" button.
const EDITOR_EMPTY_JS: &str = "(()=>[...document.querySelectorAll('h1,h2,h3,p,span,button,label')].some(e=>/^\\s*(select files to begin|upload from computer)\\s*$/i.test(e.innerText||'')&&e.getClientRects().length&&getComputedStyle(e).visibility!=='hidden'))()";

/// How many times the file is handed over before giving up.
const ATTACH_TRIES: usize = 6;

/// One poll of the wait after a media upload: clicks an enabled, visible Next
/// or Done in LinkedIn's media editor and answers "next"; else answers "post"
/// when the composer's Post is enabled; else "wait".
const MEDIA_STEP_JS: &str = "(()=>{const n=[...document.querySelectorAll('button')].find(b=>/^\\s*(next|done)\\s*$/i.test(b.innerText||'')&&!b.disabled&&b.getClientRects().length&&getComputedStyle(b).visibility!=='hidden');if(n){n.click();return 'next'}const b=[...document.querySelectorAll('button')].filter(b=>/^\\s*post\\s*$/i.test(b.innerText||'')&&b.getClientRects().length&&getComputedStyle(b).visibility!=='hidden').pop();return b&&!b.disabled?'post':'wait'})()";

/// JS for the published post's link: the confirmation's "View post", else the
/// listed post with this caption (`__HEAD__`), else one that was not listed
/// before. Only a real post counts: LinkedIn puts adverts for its own products
/// in a page's post list (`urn:li:inAppPromotedContent:`), and on 2026-12-25 one
/// was taken for queue post 80 while that post was still processing.
const POST_LINK_JS: &str = "(()=>{const real=e=>/^urn:li:(activity|ugcPost|share):/.test(e.getAttribute('data-urn')||'');const to=e=>'https://www.linkedin.com/feed/update/'+e.getAttribute('data-urn')+'/';const a=[...document.querySelectorAll('a[href*=\"/feed/update/urn:li:\"]')].find(a=>/view post/i.test(a.innerText||'')||a.closest('[role=alert],[aria-live]'));if(a)return a.href;const l=[...document.querySelectorAll('[data-urn^=\"urn:li:\"]')].filter(real);const p=l.find(e=>(e.innerText||'').includes(__HEAD__));if(p)return to(p);const seen=window.__amuxSeenUrns;const n=seen&&l.find(e=>!seen.includes(e.getAttribute('data-urn')));return n?to(n):''})()";

const POST_BUTTON_JS: &str = "(()=>{const b=[...document.querySelectorAll('button')].filter(b=>/^\\s*post\\s*$/i.test(b.innerText||'')&&b.getClientRects().length&&getComputedStyle(b).visibility!=='hidden').pop();return b&&!b.disabled?b:null})()";

/// JS for the editor Post submits: the LAST VISIBLE match. The media step
/// leaves an earlier, hidden copy of the composer in the page, and
/// `querySelector` returned that one: the caption was typed into it and read
/// back from it, and the visible composer posted empty (the amux page's video
/// post of 2026-10-31 12:00, urn:li:ugcPost:7522326873993891840).
fn visible_editor_js(editor: &str) -> String {
    format!(
        "[...document.querySelectorAll({})].filter(e=>e.getClientRects().length&&getComputedStyle(e).visibility!=='hidden').pop()",
        json!(editor)
    )
}

/// Whether the visible composer's text box holds the whole caption
/// (whitespace collapsed). Read back after typing and again right before Post.
async fn caption_in_editor(state: &AppState, editor: &str, caption: &str) -> Result<bool, String> {
    // The editor's own model where it has one (Quill keeps it on its
    // container), else what the box shows.
    let js = format!(
        "(()=>{{const n=s=>(s||'').replace(/\\s+/g,' ').trim();const e={};if(!e)return false;const c=e.closest('.ql-container');const q=c&&c.__quill;const t=q&&typeof q.getText==='function'?q.getText():e.innerText;return n(t).includes(n({}))}})()",
        visible_editor_js(editor),
        json!(caption)
    );
    Ok(eval(state, &js).await? == json!(true))
}

/// Seconds between typing the caption and the read-back before Post.
const CAPTION_SETTLE_S: u64 = 3;

/// Close the composer without posting, discarding what was typed.
async fn discard(state: &AppState) {
    let _ = super::browser::drive(state, SESSION, "key", json!({"key": "Escape"})).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let _ = eval(state, "(()=>{const b=[...document.querySelectorAll('button')].find(b=>/^\\s*discard\\s*$/i.test(b.innerText||''));if(b){b.click();return true}return false})()").await;
}

/// Open `t`'s composer with the caption (and file) in it. Nothing is sent.
/// How long to wait for LinkedIn to finish a media upload of `mb` megabytes:
/// 180 s plus 1 s per MB, at most 20 minutes.
fn upload_wait_secs(mb: u64) -> u64 {
    180u64.saturating_add(mb).min(20 * 60)
}

/// A URL's path, without its query or fragment (a login redirect carries
/// session parameters that do not belong in an error).
fn url_path(url: &str) -> &str {
    let u = url.split(['?', '#']).next().unwrap_or("");
    match u.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
        None => u,
    }
}

/// The failure for an upload whose Post button never enabled, naming the page
/// the browser was on. A LinkedIn login or checkpoint page is a sign-out, not
/// a slow upload, and is refused rather than retried.
fn upload_timeout(mb: u64, wait: u64, at: &str, title: &str, editor_open: bool) -> Failure {
    let page = format!("{} \"{}\"", if at.is_empty() { "an unreadable page" } else { url_path(at) }, title.trim());
    if signin_wall(at) {
        tracing::warn!(mb, waited_secs = wait, page = %page, measured = true, n_considered = 1, verdict = "linkedin_upload_signed_out",
            "LinkedIn signed the publisher out during a media upload");
        return Failure::refused(
            StatusCode::FAILED_DEPENDENCY,
            format!("LinkedIn signed the `{PROFILE}` browser out during the media upload: after {wait} s for a {mb} MB file the page was {page}. Sign in to LinkedIn in Chrome, then POST /api/browser/sync-logins"),
        );
    }
    tracing::warn!(mb, waited_secs = wait, page = %page, measured = true, n_considered = 1, verdict = "linkedin_upload_timeout",
        "LinkedIn's Post button never enabled after a media upload");
    let editor = if editor_open {
        "LinkedIn's media editor was still open (an enabled Next or Done was showing)"
    } else {
        "the media editor was closed"
    };
    Failure::retry(format!("the media did not finish uploading to LinkedIn: waited {wait} s for a {mb} MB file; {editor}; the page was {page}"))
}

async fn compose(state: &AppState, t: &Target, d: &Draft) -> Result<(), Failure> {
    let drive = |verb: &'static str, body: Value| super::browser::drive(state, SESSION, verb, body);
    let mut attempt = 0;
    loop {
        super::browser::drive_status(state, SESSION, "start", start_body(PROFILE, t.url))
            .await.map_err(start_failure)?;
        drive("navigate", json!({"url": t.url})).await.map_err(Failure::retry)?;
        if until(state, t.ready_js, 30).await.map_err(Failure::retry)? {
            break;
        }
        let at = landed(state).await;
        // The login of the owner's open Chrome first: on 2026-12-24 LinkedIn took
        // that one and refused every copy made from Chrome's files, which also
        // replaced a working login with an ended one.
        if !(resync_and_retry(attempt, &at)
            && (refresh_login(state, SESSION, "LinkedIn", PROFILE, "https://www.linkedin.com/feed/").await
                || resync_login(state, "linkedin", PROFILE).await))
        {
            return Err(no_composer("LinkedIn", t.who, PROFILE, t.url, &at));
        }
        attempt += 1;
    }
    if !t.open_js.is_empty() {
        eval(state, t.open_js).await.map_err(Failure::retry)?;
    }
    let editor = t.editor;
    if !until(state, &format!("!!document.querySelector({})", json!(editor)), 15).await.map_err(Failure::retry)? {
        return Err(Failure::retry("the LinkedIn composer did not open"));
    }
    // Who the post would go out as, before a single character is typed.
    if eval(state, t.identity_js).await.map_err(Failure::retry)? != json!(true) {
        discard(state).await;
        return Err(Failure::refused(
            StatusCode::CONFLICT,
            format!("the LinkedIn composer is not posting as {}; nothing was typed", t.who),
        ));
    }
    // MEDIA FIRST, THEN THE CAPTION. The media step takes the composer through
    // LinkedIn's media editor and back, and the text typed before it was gone
    // when it returned: the amux page's 12:00 video post on 2026-10-30
    // published with no caption (urn:li:ugcPost:7521964437470167040).
    if !d.file.is_empty() {
        eval(state, &format!("(()=>{{const b=[...document.querySelectorAll('button')].find(b=>b.getAttribute('aria-label')==={});if(b){{b.click();return true}}return false}})()", json!(t.media_label)))
            .await
            .map_err(Failure::retry)?;
        if !until(state, "!!document.querySelector('input[type=file]')", 15).await.map_err(Failure::retry)? {
            discard(state).await;
            return Err(Failure::retry("LinkedIn's media picker did not open"));
        }
        // THE EDITOR HAS TO TAKE THE FILE. On 2026-12-24 it held the file and kept
        // saying "Select files to begin", because the minimized window's page was
        // not drawing (`browser::keep_awake` is the cure). The file is handed over
        // until that screen is gone, so a page that never moves on says so in
        // seconds instead of after a three-minute wait for an upload.
        let (mut boxes, mut took) = (json!(0), false);
        for k in 0..ATTACH_TRIES {
            boxes = eval(state, &FILE_BOX_JS.replace('K', &k.to_string())).await.map_err(Failure::retry)?;
            let r = drive("files", json!({"selector": "[data-amux-file]", "files": [d.file]})).await;
            took = until(state, &format!("!({EDITOR_EMPTY_JS})"), 5).await.map_err(Failure::retry)?;
            tracing::info!(attempt = k + 1, boxes = %boxes, took, attached = %r.as_ref().map(|v| v["attached"].to_string()).unwrap_or_else(|e| e.clone()),
                measured = true, n_considered = 1, verdict = if took { "linkedin_media_taken" } else { "linkedin_media_not_taken" },
                "handed the media to LinkedIn's editor");
            if took {
                break;
            }
        }
        if !took {
            discard(state).await;
            return Err(Failure::retry(format!(
                "LinkedIn's media editor never took the file: handed over {ATTACH_TRIES} times to {boxes} file box(es), and it still asked for one")));
        }
        // A big video takes longer than a flat wait: queue post 230, a 204 MB
        // video, failed three times on 2026-12-21 at 180 s.
        let mb = std::fs::metadata(&d.file).map(|m| m.len().div_ceil(1 << 20)).unwrap_or(0);
        let wait = upload_wait_secs(mb);
        // The media editor ends in Next (image) or Done, and LinkedIn's video
        // editor shows Next only after a while. Three clicks in the first six
        // seconds missed it, and the Post wait ran out with the editor still
        // open (50 MB video, three failures at 16:15 on 2026-12-21). So every
        // poll of the wait advances the editor when it can.
        let started = std::time::Instant::now();
        let (mut clicks, mut editor_open, mut ready) = (0u32, false, false);
        for _ in 0..wait * 2 {
            match eval(state, MEDIA_STEP_JS).await.map_err(Failure::retry)?.as_str() {
                Some("post") => {
                    ready = true;
                    break;
                }
                Some("next") => {
                    clicks += 1;
                    editor_open = true;
                }
                _ => editor_open = false,
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let secs = started.elapsed().as_secs();
        if ready {
            tracing::info!(clicks, secs, mb, measured = true, n_considered = 1, verdict = "linkedin_media_editor_advanced",
                "LinkedIn's media editor reached the composer's Post button");
        } else {
            tracing::warn!(clicks, secs, mb, editor_open, measured = true, n_considered = 1, verdict = "linkedin_media_editor_stuck",
                "LinkedIn's Post button never enabled after a media upload");
            // Read the page before discarding: a sign-out mid-upload (queue
            // post 72, 2026-12-21 15:30, 7 MB) read as a slow upload.
            let at = landed(state).await;
            let title = eval(state, "document.title").await.ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
            discard(state).await;
            return Err(upload_timeout(mb, wait, &at, &title, editor_open));
        }
        if !until(state, &format!("!!document.querySelector({})", json!(editor)), 15).await.map_err(Failure::retry)? {
            discard(state).await;
            return Err(Failure::retry("the LinkedIn composer had no text box after the media step"));
        }
    }
    // Focus the visible editor (see visible_editor_js), not the first match.
    let focused = eval(state, &format!("(()=>{{const e={};if(!e)return false;e.scrollIntoView({{block:'center'}});e.click();e.focus();return document.activeElement===e||e.contains(document.activeElement)}})()", visible_editor_js(editor)))
        .await
        .map_err(Failure::retry)?;
    if focused != json!(true) {
        discard(state).await;
        return Err(Failure::retry("could not focus LinkedIn's visible text box"));
    }
    drive("type", json!({"text": d.caption})).await.map_err(Failure::retry)?;
    // LET THE COMPOSER TAKE THE TEXT IN BEFORE POST. Every video post typed
    // its caption and clicked Post within a second (audit: files, then type
    // 6 s later, then Post), and three of them published with no caption
    // while the box showed it (amux-gtm, 2026-11-03: AMX-D3ACA3,
    // urn:li:ugcPost:7523429064787959808). A composed draft shows the text in
    // the editor's own model a second after typing; the post reads LinkedIn's
    // state, which follows the editor, so it gets time to catch up.
    tokio::time::sleep(Duration::from_secs(CAPTION_SETTLE_S)).await;
    if !caption_in_editor(state, editor, &d.caption).await.map_err(Failure::retry)? {
        discard(state).await;
        return Err(Failure::retry("the caption did not land in the LinkedIn composer"));
    }
    Ok(())
}

impl Publisher for LinkedIn {
    fn platform(&self) -> &'static str {
        "linkedin"
    }

    fn check(&self, ctx: &SocialCtx, d: &Draft) -> Result<(), Failure> {
        if !account_ok(&d.account) {
            return Err(Failure::refused(
                StatusCode::BAD_REQUEST,
                format!(
                    "name the LinkedIn account: \"amux\" posts as the amux company page, \"ethan\" on the owner's own profile (his sign-off per post); {:?} is neither",
                    d.account
                ),
            ));
        }
        let n = d.caption.trim().chars().count();
        if n == 0 {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, "a LinkedIn post needs a caption"));
        }
        if n > MAX_CHARS {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("a LinkedIn post is at most {MAX_CHARS} characters; this one is {n}")));
        }
        if !d.file.is_empty() && !std::path::Path::new(&d.file).is_file() {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("no such file: {}", d.file)));
        }
        let public_ok = social::env_val(ctx, "AMUX_SOCIAL_PUBLIC").as_deref() == Some("1");
        if !public_ok && !is_draft(d) {
            return Err(Failure::refused(
                StatusCode::FORBIDDEN,
                "LinkedIn has no private post: set AMUX_SOCIAL_PUBLIC=1 (the owner's switch), or privacy \"draft\" to compose and discard",
            ));
        }
        Ok(())
    }

    fn publish<'a>(&'a self, ctx: &'a SocialCtx, state: &'a AppState, _headers: HeaderMap, d: &'a Draft)
        -> BoxFut<'a, Result<Published, Failure>> {
        Box::pin(async move {
            self.check(ctx, d)?;
            let _one = PUBLISHING.lock().await;
            let out = linkedin_publish(state, d).await;
            release(state).await;
            out
        })
    }

    fn metrics<'a>(&'a self, _ctx: &'a SocialCtx, state: &'a AppState, _headers: HeaderMap, post: &'a Value)
        -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async move {
            let urn = post["post_id"].as_str().unwrap_or("").to_string();
            let _one = PUBLISHING.lock().await;
            let out = linkedin_metrics(state, &urn).await;
            release(state).await;
            out
        })
    }
}

/// The page's Content engagement table: one row per post, its cells by header.
/// A row names its post by URN only in its Boost link.
const PAGE_ANALYTICS: &str = "https://www.linkedin.com/company/146906104/admin/analytics/updates/";
const PAGE_ANALYTICS_JS: &str = "(()=>{const t=[...document.querySelectorAll('table')].find(t=>/Impressions/.test(t.innerText));if(!t)return null;const h=[...t.querySelectorAll('th')].map(c=>c.innerText.trim());return [...t.querySelectorAll('tbody tr')].map(r=>{const c=[...r.querySelectorAll('td')].map(d=>d.innerText.trim());const a=r.querySelector('a[href*=\"content=\"]');return {urn:a?decodeURIComponent((a.href.match(/content=([^&]+)/)||[])[1]||''):'',cells:Object.fromEntries(h.map((n,i)=>[n,c[i]]))}})})()";

async fn linkedin_metrics(state: &AppState, urn: &str) -> Result<Value, String> {
    super::browser::drive_status(state, SESSION, "start", start_body(PROFILE, PAGE_ANALYTICS))
        .await.map_err(|(_, e)| e)?;
    super::browser::drive(state, SESSION, "navigate", json!({"url": PAGE_ANALYTICS})).await?;
    if !until(state, "[...document.querySelectorAll('table')].some(t=>/Impressions/.test(t.innerText))", 30).await? {
        return Err("LinkedIn's page analytics table did not load".to_string());
    }
    page_metrics(&eval(state, PAGE_ANALYTICS_JS).await?, urn)
}

/// One post's numbers from the table. LinkedIn prints "-" until it has them,
/// and a row with none is not a measured zero: it stays unmeasured and retries.
fn page_metrics(rows: &Value, urn: &str) -> Result<Value, String> {
    let row = rows.as_array().and_then(|r| r.iter().find(|x| x["urn"] == urn))
        .ok_or_else(|| format!("{urn} is not in the amux page's analytics table (a personal post, or older than its 14 days)"))?;
    let n = |k: &str| row["cells"][k].as_str().and_then(|v| v.replace(',', "").parse::<i64>().ok());
    let (impressions, views, clicks, reactions, comments, shares) =
        (n("Impressions"), n("Views"), n("Clicks"), n("Reactions"), n("Comments"), n("Reposts"));
    if impressions.is_none() && views.is_none() && reactions.is_none() {
        return Err("LinkedIn shows no numbers for this post yet".to_string());
    }
    let engagement = [reactions, comments, shares].iter().flatten().sum::<i64>();
    Ok(json!({"impressions": impressions, "views": views, "clicks": clicks, "likes": reactions,
        "reactions": reactions, "comments": comments, "shares": shares, "engagement": engagement,
        "sources": {"page_analytics": {"measured": true}}}))
}

async fn linkedin_publish(state: &AppState, d: &Draft) -> Result<Published, Failure> {
        {
            let t = target(&d.account).expect("checked");
            super::social_publish::mark_unsent(state, true).await?;
            compose(state, t, d).await?;
            // The last read before anything is sent: the post goes out only
            // with the caption in the box (amux-gtm, 2026-10-30).
            if !caption_in_editor(state, t.editor, &d.caption).await.map_err(Failure::retry)? {
                discard(state).await;
                tracing::warn!(platform = "linkedin", account = t.account, verdict = "social_browser_caption_missing",
                    "the caption was not in LinkedIn's composer right before Post; discarded, nothing posted");
                return Err(Failure::retry("the caption was not in LinkedIn's composer right before Post; nothing was posted"));
            }
            if is_draft(d) {
                discard(state).await;
                tracing::info!(platform = "linkedin", account = t.account, chars = d.caption.chars().count(), file = !d.file.is_empty(),
                    verdict = "social_browser_draft_composed", "LinkedIn post composed and discarded (privacy draft)");
                return Err(Failure::refused(StatusCode::OK, "composed in LinkedIn's composer and discarded: privacy was draft, nothing was posted")
                    .with(json!({"draft": true, "composed": true})));
            }
            // From here the platform may receive it: every failure is uncertain.
            // What the page already lists, so a post with no caption can still
            // be found: it is the one that was not there before the click.
            if let Err(e) = eval(state, "(()=>{window.__amuxSeenUrns=[...document.querySelectorAll('[data-urn^=\"urn:li:\"]')].map(e=>e.getAttribute('data-urn'));return true})()").await {
                tracing::warn!(platform = "linkedin", account = t.account, error = %e, verdict = "social_browser_post_list_unread", measured = false,
                    "could not note the page's posts before Post; a post without its caption cannot be found by being new");
            }
            if let Err(f) = super::social_publish::mark_unsent(state, false).await {
                discard(state).await;
                return Err(f);
            }
            let clicked = eval(state, &format!("(()=>{{const b={POST_BUTTON_JS};if(!b)return false;b.click();return true}})()"))
                .await
                .map_err(|e| Failure::uncertain(format!("clicking Post: {e}")))?;
            if clicked != json!(true) {
                discard(state).await;
                return Err(Failure::retry("LinkedIn's Post button was not enabled"));
            }
            // The confirmation's "View post" link, or (a page lands on its post
            // list) the newest post carrying this caption.
            let head: String = d.caption.trim().chars().take(40).collect();
            let link_js = POST_LINK_JS.replace("__HEAD__", &json!(head).to_string());
            let mut url = String::new();
            for _ in 0..60 {
                if let Ok(Value::String(h)) = eval(state, &link_js).await {
                    if !h.is_empty() {
                        url = h;
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            // A video post shows no "View post" link and does not reach the
            // open list while it processes (amux-gtm, 2026-11-03: no link, and
            // the post was on the list later). Reload the list and take the
            // post with this caption, or the one that was not there before.
            if url.is_empty() && !t.list_url.is_empty() {
                let seen = match eval(state, "JSON.stringify(window.__amuxSeenUrns||null)").await {
                    Ok(Value::String(s)) => s,
                    _ => "null".to_string(),
                };
                // The reload clears the page's note of what was there before Post: put it back.
                let listed = format!("(()=>{{window.__amuxSeenUrns={seen};return document.querySelectorAll('[data-urn^=\"urn:li:\"]').length>0}})()");
                for _ in 0..8 {
                    if let Err(e) = super::browser::drive(state, SESSION, "navigate", json!({"url": t.list_url})).await {
                        tracing::warn!(platform = "linkedin", account = t.account, error = %e, verdict = "social_browser_list_reload_failed",
                            "could not reload the post list while looking for the post");
                        continue;
                    }
                    if !until(state, &listed, 15).await.unwrap_or(false) {
                        continue;
                    }
                    if let Ok(Value::String(h)) = eval(state, &link_js).await {
                        if !h.is_empty() {
                            tracing::info!(platform = "linkedin", account = t.account, verdict = "social_browser_post_found_on_list", measured = true, n_considered = 1,
                                "no View post link after Post; found the post on the account's post list");
                            url = h;
                            break;
                        }
                    }
                }
            }
            let Some(urn) = url.split("/feed/update/").nth(1).map(|s| s.trim_end_matches('/').split('?').next().unwrap_or("").to_string()).filter(|s| s.starts_with("urn:li:")) else {
                tracing::warn!(platform = "linkedin", account = t.account, verdict = "social_browser_no_post_link", measured = true, n_considered = 1,
                    "clicked Post and found no View post link and no new post on the page");
                return Err(Failure::uncertain("clicked Post, but LinkedIn showed no \"View post\" link and the post list showed no new post within about 2 minutes: check the page's posts before resending")
                    .with(json!({"verdict": "social_browser_no_post_link"})));
            };
            // READ THE PUBLISHED POST BACK (amux-gtm, 2026-10-31): the composer
            // read-back passed while the post went out with no caption. Open
            // the post and look for the caption's start; a post without it is
            // reported, with its link, so it is edited rather than resent.
            let _ = super::browser::drive(state, SESSION, "navigate", json!({"url": url})).await;
            let shown_js = format!(
                "(()=>{{const n=s=>(s||'').replace(/\\s+/g,' ').trim().toLowerCase();return n(document.body.innerText).includes(n({}))}})()",
                json!(head)
            );
            if !until(state, &shown_js, 20).await.unwrap_or(false) {
                tracing::warn!(platform = "linkedin", account = t.account, post_id = %urn, verdict = "social_browser_posted_without_caption",
                    "LinkedIn published the post, but its page does not show the caption");
                return Err(Failure::uncertain(format!(
                    "posted, but the published post does not show the caption: add it with Edit post at {url}; do not resend"
                ))
                .with(json!({"post_id": urn, "url": url, "caption_on_post": false, "verdict": "social_browser_posted_without_caption"})));
            }
            tracing::info!(platform = "linkedin", account = t.account, post_id = %urn, verdict = "social_browser_posted", "LinkedIn post published through the browser");
            Ok(Published {
                post_id: urn,
                url,
                visibility: "public".into(),
                title: String::new(),
                notes: vec![format!("posted through the amux browser as {}", t.who)],
                extra: json!({"via": "browser", "profile": PROFILE, "account": t.account}),
            })
        }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_linkedin_upload_wait_grows_with_the_file() {
        assert_eq!(upload_wait_secs(0), 180);
        assert_eq!(upload_wait_secs(204), 384, "queue post 230's 204 MB video");
        assert_eq!(upload_wait_secs(1020), 1200);
        assert_eq!(upload_wait_secs(5000), 1200, "capped at 20 minutes");
    }

    #[test]
    fn a_sign_out_during_an_upload_reads_as_a_sign_out() {
        use super::super::social_publish::FailKind;
        // Queue post 72: 7 MB, and the profile had been signed out.
        let f = upload_timeout(7, 187, "https://www.linkedin.com/checkpoint/lg/login-submit?session_redirect=abc", "LinkedIn Login, Sign in | LinkedIn", false);
        assert!(matches!(f.kind, FailKind::Refused), "{}", f.error);
        for part in ["signed the `ethan` browser out", "187 s for a 7 MB file", "/checkpoint/lg/login-submit \"LinkedIn Login, Sign in | LinkedIn\"", "sync-logins"] {
            assert!(f.error.contains(part), "{part}: {}", f.error);
        }
        assert!(!f.error.contains("session_redirect"), "no query string: {}", f.error);
        assert!(!f.error.contains("did not finish uploading"), "{}", f.error);
        // Still in the composer: a slow upload, retried.
        let f = upload_timeout(204, 384, "https://www.linkedin.com/company/146906104/admin/page-posts/published/?share=true", "(3) amux: Page posts | LinkedIn", false);
        assert!(matches!(f.kind, FailKind::Retry), "{}", f.error);
        assert_eq!(f.error, "the media did not finish uploading to LinkedIn: waited 384 s for a 204 MB file; the media editor was closed; the page was /company/146906104/admin/page-posts/published/ \"(3) amux: Page posts | LinkedIn\"");
        assert!(upload_timeout(1, 181, "", "", false).error.contains("an unreadable page"));
        // The 16:15 failures: the editor's Next was showing when it gave up.
        let f = upload_timeout(50, 230, "https://www.linkedin.com/company/146906104/admin/page-posts/published/", "amux | LinkedIn", true);
        assert!(f.error.contains("media editor was still open"), "{}", f.error);
    }

    use super::*;

    #[test]
    fn only_a_signin_wall_asks_for_a_fresh_login() {
        let wall = no_composer("TikTok", "@mixpeek", "ethan", "https://www.tiktok.com/tiktokstudio/upload", "https://www.tiktok.com/login?redirect_url=x");
        assert!(hit_signin_wall(&wall));
        let other = no_composer("TikTok", "@mixpeek", "ethan", "https://www.tiktok.com/tiktokstudio/upload", "https://www.tiktok.com/tiktokstudio/upload");
        assert!(!hit_signin_wall(&other), "a page with no composer is not a refused login");
        assert!(!hit_signin_wall(&Failure::uncertain("clicked Post")), "never retried after Post");
        assert_eq!(opened_tab("Opened new tab: 3B73E3B4  https://www.tiktok.com/  (loaded in 9 ms)\n"), Some("3B73E3B4"));
        assert_eq!(opened_tab("no Chrome"), None);
    }

    #[test]
    fn every_publisher_start_asks_for_a_headed_browser() {
        // LinkedIn walls HeadlessChrome; a start that drops this is the 12-09 outage again.
        for (profile, url) in [(PROFILE, PAGE.url), (PROFILE, PERSONAL.url), (PROFILE, PAGE_ANALYTICS), ("ethan", X_COMPOSE)] {
            let b = start_body(profile, url);
            assert_eq!(b["headless"], json!(false), "{url}");
            assert_eq!((b["session"].as_str(), b["join"].as_bool(), b["url"].as_str()), (Some(SESSION), Some(true), Some(url)));
        }
    }

    /// 12-10: clicking the feed's "Start a post" div opened nothing, twice.
    /// The personal composer opens by URL, with nothing to click.
    #[test]
    fn the_personal_composer_opens_by_url() {
        assert_eq!((PERSONAL.url, PERSONAL.open_js), (COMPOSE, ""));
        assert!(PERSONAL.ready_js.contains("ProseMirror"), "ready means the editor is there");
        assert!(personal_for("Alex Owner").identity_js.contains("Alex Owner"), "the composer is checked to post as the owner");
        assert_eq!(personal_for("").identity_js, "false", "no name set: nothing posts on an unconfirmed profile");
    }

    #[test]
    fn a_sign_in_page_gets_one_fresh_login_and_a_slow_page_none() {
        let wall = "https://www.linkedin.com/uas/login?session_redirect=x";
        assert!(resync_and_retry(0, wall));
        assert!(!resync_and_retry(1, wall), "a second wall is the owner's own sign-out: say so");
        assert!(!resync_and_retry(0, "https://www.linkedin.com/company/1/admin/page-posts/published/"), "a slow page is not a sign-out");
        assert!(!resync_and_retry(0, ""));
    }

    #[test]
    fn a_sign_in_wall_is_named_and_a_slow_page_is_not() {
        let wall = "https://www.linkedin.com/authwall?trk=bf&sessionRedirect=https%3A%2F%2Fwww.linkedin.com%2Fcompany%2F146906104";
        for u in [wall, "https://www.linkedin.com/login/?session_redirect=x", "https://www.linkedin.com/uas/login?x", "https://x.com/i/flow/login"] {
            assert!(signin_wall(u), "{u}");
        }
        for u in [PAGE.url, COMPOSE, "https://www.linkedin.com/sharing/compose", X_COMPOSE, "https://www.linkedin.com/company/146906104/admin/page-posts/published/", ""] {
            assert!(!signin_wall(u), "{u}");
        }
        let f = no_composer("LinkedIn", PAGE.who, PROFILE, PAGE.url, wall);
        let text = format!("{f:?}");
        assert!(text.contains("sign-in page") && text.contains("authwall") && text.contains("sync-logins"), "{text}");
        let f = no_composer("LinkedIn", PAGE.who, PROFILE, PAGE.url, PAGE.url);
        assert!(format!("{f:?}").contains("is the `ethan` browser profile signed in"));
    }

    #[test]
    fn page_analytics_read_a_post_and_never_turn_a_dash_into_zero() {
        let rows = json!([
            {"urn": "urn:li:ugcPost:1", "cells": {"Impressions": "1,204", "Views": "96", "Clicks": "7", "Reactions": "12", "Comments": "3", "Reposts": "1"}},
            {"urn": "urn:li:ugcPost:2", "cells": {"Impressions": "-", "Views": "-", "Reactions": "-"}},
        ]);
        let m = page_metrics(&rows, "urn:li:ugcPost:1").unwrap();
        assert_eq!((m["impressions"].as_i64(), m["views"].as_i64(), m["shares"].as_i64(), m["engagement"].as_i64()),
            (Some(1204), Some(96), Some(1), Some(16)));
        assert!(page_metrics(&rows, "urn:li:ugcPost:2").unwrap_err().contains("no numbers"));
        assert!(page_metrics(&rows, "urn:li:ugcPost:3").unwrap_err().contains("not in"));
    }

    /// AF-1065: a refused browser start passes on its own status; only a
    /// failure without an answer is a 502 to retry.
    #[test]
    fn a_refused_browser_start_is_a_refusal_not_a_bad_gateway() {
        use super::super::social_publish::FailKind;
        let held = start_failure((StatusCode::CONFLICT, "browser start: HTTP 409 Conflict: a browser is already running".into()));
        assert_eq!(held.status, StatusCode::CONFLICT);
        assert!(matches!(held.kind, FailKind::Refused));
        let down = start_failure((StatusCode::BAD_GATEWAY, "browser start: no answer".into()));
        assert_eq!(down.status, StatusCode::BAD_GATEWAY);
        assert!(matches!(down.kind, FailKind::Retry));
        let broke = start_failure((StatusCode::INTERNAL_SERVER_ERROR, "browser start: HTTP 500".into()));
        assert!(matches!(broke.kind, FailKind::Retry), "a server error stays retryable");
    }

    fn ctx(pairs: &'static [(&'static str, &'static str)]) -> SocialCtx {
        SocialCtx {
            env: std::sync::Arc::new(move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())),
            oauth_home: None,
            ..SocialCtx::live()
        }
    }

    fn draft(caption: &str, privacy: Option<&str>) -> Draft {
        Draft { platform: "linkedin".into(), account: "ethan".into(), caption: caption.into(), privacy: privacy.map(String::from), ..Default::default() }
    }

    #[test]
    fn checks_need_no_browser_and_the_public_switch_is_the_owners() {
        let shut = ctx(&[]);
        let open = ctx(&[("AMUX_SOCIAL_PUBLIC", "1")]);
        let p = LinkedIn;
        assert!(p.check(&open, &draft("hello from amux", None)).is_ok());
        let e = p.check(&shut, &draft("hello from amux", None)).unwrap_err();
        assert!(e.error.contains("AMUX_SOCIAL_PUBLIC"), "{}", e.error);
        assert!(p.check(&shut, &draft("hello from amux", Some("draft"))).is_ok(), "a draft composes without the switch");
        assert!(p.check(&open, &draft("   ", None)).is_err(), "an empty caption");
        assert!(p.check(&open, &draft(&"x".repeat(MAX_CHARS + 1), None)).is_err(), "over LinkedIn's limit");
        let mut d = draft("hi", None);
        d.account = "amux".into();
        assert!(p.check(&open, &d).is_ok(), "the amux company page posts");
        assert_eq!(target("amux").map(|t| t.url), Some(PAGE.url));
        assert_eq!(page_spec("88001262|Mixpeek"), Some(("88001262".into(), "Mixpeek".into())));
        for bad in ["88001262", "abc|Mixpeek", "1|", "1|a')+alert(1)//"] {
            assert_eq!(page_spec(bad), None, "{bad}");
        }
        let t = page_target("mixpeek", "88001262", "Mixpeek");
        assert_eq!(t.url, "https://www.linkedin.com/company/88001262/admin/page-posts/published/?share=true");
        assert!(t.identity_js.contains("/^\\s*Mixpeek\\b/i"), "the composer is checked to post as the page: {}", t.identity_js);
        assert_eq!(t.who, "the Mixpeek company page");
        d.account = "company:amux".into();
        assert!(p.check(&open, &d).unwrap_err().error.contains("is neither"));
        d.account = String::new();
        assert!(p.check(&open, &d).unwrap_err().error.contains("name the LinkedIn account"), "posting as a person is never the default");
        let mut d = draft("hi", None);
        d.file = "/nonexistent/clip.mp4".into();
        assert!(p.check(&open, &d).unwrap_err().error.contains("no such file"));
    }
}

// ── X ──────────────────────────────────────────────────────────────────────

/// X (Twitter) through a signed-in browser profile, one per account:
/// - "ethan": the `ethan` profile, signed in as @ethansteininger, the owner's own
///   account (amux-gtm, 2026-10-30);
/// - "amux": the company account, in its own profile (`AMUX_X_AMUX_PROFILE`,
///   default `amux-x`) as the handle `AMUX_X_AMUX_HANDLE` names (owner,
///   2026-11-30: "post on twitter amux twitter"). X keeps one signed-in
///   account per browser, so it cannot share `ethan`.
///
/// Every post checks the signed-in handle before typing, and a worker's post
/// waits for the owner (social_publish.rs needs_owner). The composer is
/// x.com/compose/post, found by data-testid (tweetTextarea_0, fileInput,
/// tweetButton) and read 2026-10-30 from the live page, nothing typed.
/// API v2 posting needs a paid tier, which is the owner's decision.
pub struct X;

/// One X account amux can post as: the browser profile it is signed in to,
/// and the handle that profile must show before anything is typed.
struct XAccount {
    account: &'static str,
    profile: String,
    handle: String,
}

fn x_account(ctx: &SocialCtx, account: &str) -> Result<XAccount, Failure> {
    match account.trim() {
        "ethan" => Ok(XAccount { account: "ethan", profile: PROFILE.into(), handle: "ethansteininger".into() }),
        "amux" => {
            let handle = social::env_val(ctx, "AMUX_X_AMUX_HANDLE")
                .map(|h| h.trim().trim_start_matches('@').to_lowercase())
                .filter(|h| !h.is_empty())
                .ok_or_else(|| Failure::refused(
                    StatusCode::FAILED_DEPENDENCY,
                    "the amux X account is not set up: sign it in to the `amux-x` browser profile and set AMUX_X_AMUX_HANDLE to its handle",
                ))?;
            let profile = social::env_val(ctx, "AMUX_X_AMUX_PROFILE")
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| "amux-x".into());
            Ok(XAccount { account: "amux", profile, handle })
        }
        other => Err(Failure::refused(
            StatusCode::BAD_REQUEST,
            format!("name the X account: \"ethan\" posts as @ethansteininger, \"amux\" as the company account; {other:?} is not one"),
        )),
    }
}
const X_COMPOSE: &str = "https://x.com/compose/post";
const X_EDITOR: &str = "[role=dialog] [data-testid=tweetTextarea_0]";
const X_POST_JS: &str = "(()=>{const b=document.querySelector('[role=dialog] [data-testid=tweetButton]');return b&&!b.disabled&&b.getAttribute('aria-disabled')!=='true'?b:null})()";

async fn x_discard(state: &AppState) {
    let _ = eval_in(state, SESSION, "(()=>{const b=document.querySelector('[data-testid=app-bar-close]');if(b)b.click();return !!b})()").await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    let _ = eval_in(state, SESSION, "(()=>{const b=[...document.querySelectorAll('[role=button],button')].find(b=>/^\\s*discard\\s*$/i.test(b.innerText||''));if(b){b.click();return true}return false})()").await;
}

async fn x_compose(state: &AppState, d: &Draft, acct: &XAccount) -> Result<(), Failure> {
    let drive = |verb: &'static str, body: Value| super::browser::drive(state, SESSION, verb, body);
    let (profile, handle) = (acct.profile.as_str(), acct.handle.as_str());
    super::browser::drive_status(state, SESSION, "start", start_body(profile, X_COMPOSE))
        .await.map_err(start_failure)?;
    drive("navigate", json!({"url": X_COMPOSE})).await.map_err(Failure::retry)?;
    if !until_in(state, SESSION, &format!("!!document.querySelector({})", json!(X_EDITOR)), 30).await.map_err(Failure::retry)? {
        return Err(no_composer("X", &format!("@{handle}"), profile, X_COMPOSE, &landed(state).await));
    }
    let who = format!("(document.querySelector('a[data-testid=AppTabBar_Profile_Link]')?.getAttribute('href')||'').toLowerCase()==='/{handle}'");
    if eval_in(state, SESSION, &who).await.map_err(Failure::retry)? != json!(true) {
        x_discard(state).await;
        return Err(Failure::refused(StatusCode::CONFLICT, format!("X in the `{profile}` profile is not signed in as @{handle}; nothing was typed")));
    }
    drive("click", json!({"selector": X_EDITOR})).await.map_err(Failure::retry)?;
    drive("type", json!({"text": d.caption})).await.map_err(Failure::retry)?;
    let head: String = d.caption.trim().chars().take(40).collect();
    if eval_in(state, SESSION, &format!("(document.querySelector({})?.innerText||'').includes({})", json!(X_EDITOR), json!(head)))
        .await
        .map_err(Failure::retry)?
        != json!(true)
    {
        x_discard(state).await;
        return Err(Failure::retry("the caption did not land in X's composer"));
    }
    if !d.file.is_empty() {
        drive("files", json!({"selector": "[role=dialog] input[data-testid=fileInput]", "files": [d.file]})).await.map_err(Failure::retry)?;
        // Post is enabled again once the upload finishes.
        if !until_in(state, SESSION, &format!("!!{X_POST_JS}"), 180).await.map_err(Failure::retry)? {
            x_discard(state).await;
            return Err(Failure::retry("the media did not finish uploading to X"));
        }
    }
    Ok(())
}

impl Publisher for X {
    fn platform(&self) -> &'static str {
        "x"
    }

    fn check(&self, ctx: &SocialCtx, d: &Draft) -> Result<(), Failure> {
        x_account(ctx, &d.account)?;
        let n = d.caption.trim().chars().count();
        if n == 0 {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, "an X post needs a caption"));
        }
        if let Some(why) = social::x_too_long(ctx, &d.account, n) {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, why));
        }
        if !d.file.is_empty() && !std::path::Path::new(&d.file).is_file() {
            return Err(Failure::refused(StatusCode::BAD_REQUEST, format!("no such file: {}", d.file)));
        }
        let public_ok = social::env_val(ctx, "AMUX_SOCIAL_PUBLIC").as_deref() == Some("1");
        if !public_ok && !is_draft(d) {
            return Err(Failure::refused(
                StatusCode::FORBIDDEN,
                "an X post is public: set AMUX_SOCIAL_PUBLIC=1 (the owner's switch), or privacy \"draft\" to compose and discard",
            ));
        }
        Ok(())
    }

    fn publish<'a>(&'a self, ctx: &'a SocialCtx, state: &'a AppState, _headers: HeaderMap, d: &'a Draft)
        -> BoxFut<'a, Result<Published, Failure>> {
        Box::pin(async move {
            self.check(ctx, d)?;
            let _one = PUBLISHING.lock().await;
            let acct = x_account(ctx, &d.account)?;
            let out = x_publish(state, d, &acct).await;
            release(state).await;
            out
        })
    }

    fn metrics<'a>(&'a self, _ctx: &'a SocialCtx, _state: &'a AppState, _headers: HeaderMap, _post: &'a Value)
        -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async move { Err("X metrics are not built for the browser publisher".to_string()) })
    }
}

async fn x_publish(state: &AppState, d: &Draft, acct: &XAccount) -> Result<Published, Failure> {
        {
            let (profile, handle) = (acct.profile.as_str(), acct.handle.as_str());
            x_compose(state, d, acct).await?;
            if is_draft(d) {
                x_discard(state).await;
                tracing::info!(platform = "x", account = acct.account, chars = d.caption.chars().count(), file = !d.file.is_empty(),
                    verdict = "social_browser_draft_composed", "X post composed and discarded (privacy draft)");
                return Err(Failure::refused(StatusCode::OK, "composed in X's composer and discarded: privacy was draft, nothing was posted")
                    .with(json!({"draft": true, "composed": true})));
            }
            let clicked = eval_in(state, SESSION, &format!("(()=>{{const b={X_POST_JS};if(!b)return false;b.click();return true}})()"))
                .await
                .map_err(|e| Failure::uncertain(format!("clicking Post: {e}")))?;
            if clicked != json!(true) {
                x_discard(state).await;
                return Err(Failure::retry("X's Post button was not enabled"));
            }
            // The "Your post was sent" toast links to the post.
            let link_js = format!("(()=>{{const a=[...document.querySelectorAll('[data-testid=toast] a[href*=\"/status/\"]')].find(a=>a.getAttribute('href').toLowerCase().startsWith('/{handle}/status/'));return a?a.href:''}})()");
            let mut url = String::new();
            for _ in 0..60 {
                if let Ok(Value::String(h)) = eval_in(state, SESSION, &link_js).await {
                    if !h.is_empty() {
                        url = h;
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let Some(id) = url.split("/status/").nth(1).map(|s| s.split(['/', '?']).next().unwrap_or("").to_string()).filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())) else {
                return Err(Failure::uncertain(format!("clicked Post, but X showed no link to the post within 30 s: check @{handle} before resending")));
            };
            tracing::info!(platform = "x", account = acct.account, post_id = %id, verdict = "social_browser_posted", "X post published through the browser");
            Ok(Published {
                post_id: id,
                url,
                visibility: "public".into(),
                title: String::new(),
                notes: vec![format!("posted through the amux browser as @{handle}")],
                extra: json!({"via": "browser", "profile": profile, "account": acct.account}),
            })
        }
}

#[cfg(test)]
mod x_tests {
    use super::*;

    fn ctx(pairs: &'static [(&'static str, &'static str)]) -> SocialCtx {
        SocialCtx {
            env: std::sync::Arc::new(move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())),
            oauth_home: None,
            ..SocialCtx::live()
        }
    }

    fn draft(account: &str, caption: &str, privacy: Option<&str>) -> Draft {
        Draft { platform: "x".into(), account: account.into(), caption: caption.into(), privacy: privacy.map(String::from), ..Default::default() }
    }

    #[test]
    fn x_names_its_account_and_the_public_switch_is_the_owners() {
        let shut = ctx(&[]);
        let open = ctx(&[("AMUX_SOCIAL_PUBLIC", "1")]);
        assert!(X.check(&open, &draft("ethan", "hello", None)).is_ok());
        assert!(X.check(&open, &draft("", "hello", None)).unwrap_err().error.contains("name the X account"), "posting as a person is never the default");
        assert!(X.check(&open, &draft("amux", "hello", None)).is_err(), "the amux account needs its handle set");
        let amux = ctx(&[("AMUX_SOCIAL_PUBLIC", "1"), ("AMUX_X_AMUX_HANDLE", "@AmuxHQ")]);
        assert!(X.check(&amux, &draft("amux", "hello", None)).is_ok(), "with a handle, amux posts");
        let a = x_account(&amux, "amux").ok().unwrap();
        assert_eq!((a.profile.as_str(), a.handle.as_str()), ("amux-x", "amuxhq"), "default profile; handle without @, lowercased");
        assert!(X.check(&amux, &draft("someone", "hello", None)).is_err(), "an unknown account is refused");
        assert!(X.check(&shut, &draft("ethan", "hello", None)).unwrap_err().error.contains("AMUX_SOCIAL_PUBLIC"));
        assert!(X.check(&shut, &draft("ethan", "hello", Some("draft"))).is_ok());
        assert!(X.check(&open, &draft("ethan", &"x".repeat(social::X_MAX_CHARS + 1), None)).is_err());
    }

    /// Owner, 2026-12-14: a Premium account posts long. Only the accounts named
    /// in AMUX_SOCIAL_X_LONG_ACCOUNTS get 25,000; everyone else keeps 280, and
    /// the refusal names the switch.
    #[test]
    fn a_premium_account_named_by_the_owner_posts_long() {
        let long = "x".repeat(1221);
        let plain = ctx(&[("AMUX_SOCIAL_PUBLIC", "1")]);
        let why = X.check(&plain, &draft("ethan", &long, None)).unwrap_err().error;
        assert!(why.contains("AMUX_SOCIAL_X_LONG_ACCOUNTS"), "{why}");
        let premium = ctx(&[("AMUX_SOCIAL_PUBLIC", "1"), ("AMUX_SOCIAL_X_LONG_ACCOUNTS", " Ethan , other")]);
        assert!(X.check(&premium, &draft("ethan", &long, None)).is_ok(), "a listed account takes a long post");
        assert!(X.check(&premium, &draft("ethan", &"x".repeat(social::X_PREMIUM_MAX_CHARS + 1), None)).is_err());
        let amux = ctx(&[("AMUX_SOCIAL_PUBLIC", "1"), ("AMUX_X_AMUX_HANDLE", "@AmuxHQ"), ("AMUX_SOCIAL_X_LONG_ACCOUNTS", "ethan")]);
        assert!(X.check(&amux, &draft("amux", &long, None)).is_err(), "an account not on the list keeps 280");
    }
}
