//! Background pass that keeps opted-in browser profiles signed in, by
//! mirroring the owner's Chrome (integrations::browser_login_sync).
//!
//! Every AMUX_BROWSER_LOGIN_SYNC_SECS (default 6 h; 0 disables), and on
//! demand via POST /api/browser/sync-logins (one URL: POST /api/browser/sync-site). Log signals:
//! `verdict="browser_login_sync"` per profile (copied, removed, signed_in,
//! not_signed_in, skipped) and `"browser_login_sync_pass"` per pass.

use crate::integrations::browser as chrome;
use crate::integrations::browser_login_sync as sync;

const JOB: &str = super::registry::ids::BROWSER_LOGIN_SYNC;
const TICK_SECS: u64 = 6 * 3600;

pub fn tick_secs() -> u64 {
    std::env::var(super::per_job_disable_var(JOB))
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(TICK_SECS)
}

/// The amux browser session the check pages load in.
const CHECK_SESSION: &str = "login-check";

/// One pass at a time: the job and an on-demand call share the profiles.
static PASS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Load each check page in `profile`'s own browser and judge where it landed.
/// `Err` when the browser could not be used, which proves nothing.
async fn prove(home: &std::path::Path, profile: &str, checks: &[(String, String)]) -> Result<Vec<(String, Option<bool>)>, String> {
    if chrome::running_snapshot_for(profile).is_some() {
        return Err("its browser started meanwhile".into());
    }
    chrome::start(home, profile, "about:blank", CHECK_SESSION, "amux", true).await.map_err(|e| format!("its browser did not start: {e:#}"))?;
    let mut out = Vec::new();
    let client = match chrome::resolve_page(CHECK_SESSION, None).await {
        Ok(p) => chrome::CdpClient::connect(&p.ws_url).await.map_err(|e| format!("{e:#}")),
        Err(_) => Err("no page to load the checks in".into()),
    };
    let failed = match client {
        Ok(mut c) => {
            for (site, url) in checks {
                out.push((site.clone(), check(&mut c, url).await));
            }
            None
        }
        Err(e) => Some(e),
    };
    // A worker that joined meanwhile keeps the browser; the reaper ends it.
    if chrome::joiners_of(profile).is_empty() {
        chrome::stop_profile_as(home, profile, "amux").await;
    }
    failed.map_or(Ok(out), Err)
}

/// One page. An app redirects to its sign-in page from script after it loads,
/// so it is judged once the address has stopped changing.
async fn check(c: &mut chrome::CdpClient, url: &str) -> Option<bool> {
    chrome::navigate_and_settle(c, url).await.ok()?;
    let (mut last, mut same) = (String::new(), 0);
    for _ in 0..12 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let at = c.eval("location.href", 5).await.ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
        same = if at == last { same + 1 } else { 0 };
        last = at;
        if same >= 4 {
            break;
        }
    }
    let password = c.eval("!!document.querySelector('input[type=password]')", 5).await.ok().and_then(|v| v.as_bool()).unwrap_or(false);
    sync::judge(url, &last, password)
}

/// Prove the copied logins and undo any that turned out dead.
async fn settle(home: &std::path::Path, spec: &sync::SyncSpec, rep: &mut sync::ProfileSyncReport, before: &std::path::Path, now: i64) {
    let checks: Vec<(String, String)> = spec.checks.iter().filter(|(s, _)| rep.unproven.contains(s)).cloned().collect();
    if checks.is_empty() {
        return;
    }
    match prove(home, &spec.profile, &checks).await {
        Ok(p) => sync::apply_proof(rep, &p),
        Err(why) => {
            tracing::warn!(target: "amux::browser", profile = %spec.profile, why = %why, measured = false, n_considered = checks.len(),
                verdict = "browser_login_unproven", "browser login sync: the copied logins were not checked, so none is reported signed in");
            return;
        }
    }
    if rep.signed_out.is_empty() {
        return;
    }
    let dead = rep.signed_out.clone();
    let back = if chrome::running_snapshot_for(&spec.profile).is_some() {
        Err("its browser is in use".to_string())
    } else {
        sync::give_back(home, &spec.profile, before, &dead, now).map_err(|e| e.to_string())
    };
    match back {
        Ok(b) => {
            let again: Vec<(String, String)> = checks.into_iter().filter(|(s, _)| b.contains(s)).collect();
            rep.kept_previous = b;
            if !again.is_empty() {
                if let Ok(p) = prove(home, &spec.profile, &again).await {
                    sync::apply_proof(rep, &p);
                }
            }
        }
        Err(why) => tracing::warn!(target: "amux::browser", profile = %spec.profile, sites = ?dead, why = %why, measured = true,
            n_considered = dead.len(), verdict = "browser_login_not_given_back",
            "browser login sync: a copied login is dead and the profile's earlier one could not be put back"),
    }
    tracing::warn!(target: "amux::browser", profile = %spec.profile, dead = ?dead, given_back = ?rep.kept_previous, still_signed_out = ?rep.signed_out,
        measured = true, n_considered = spec.checks.len(), verdict = "browser_login_copy_dead",
        "browser login sync: a login copied from the owner's Chrome got a sign-in page");
}

/// One pass over every opted-in profile, or just `only` when given.
pub async fn run_pass(only: Option<&str>) -> Vec<sync::ProfileSyncReport> {
    let _one = PASS.lock().await;
    let home = chrome::amux_home();
    let chrome_dir = chrome::chrome_user_data_dir();
    let reg = chrome::registry_load(&home);
    let now = chrono::Utc::now().timestamp();
    let specs = sync::specs_from_registry(&reg);
    let access = crate::api::browser_scope::AccessIndex::build(&crate::api::session_verbs::home(), None);
    let mut out = Vec::new();
    for spec in specs.iter().filter(|s| only.is_none_or(|o| o == s.profile)) {
        let everyone = access.for_profile(&spec.profile)["all_workers"].as_bool().unwrap_or(true);
        let r = if let Some(why) = sync::held_for_scope(&spec.role, everyone) {
            sync::ProfileSyncReport { profile: spec.profile.clone(), skipped: Some(why), ..Default::default() }
        } else {
            let running = chrome::running_snapshot_for(&spec.profile).is_some();
            match tempfile::tempdir() {
                Ok(before) => {
                    let (h, cd, sp, b) = (home.clone(), chrome_dir.clone(), spec.clone(), before.path().to_path_buf());
                    let mut rep = tokio::task::spawn_blocking(move || sync::sync_profile(&h, &cd, &sp, running, now, &b)).await
                        .unwrap_or_else(|e| sync::ProfileSyncReport { profile: spec.profile.clone(), skipped: Some(format!("the copy failed: {e}")), ..Default::default() });
                    if rep.skipped.is_none() {
                        settle(&home, spec, &mut rep, before.path(), now).await;
                    }
                    rep
                }
                Err(e) => sync::ProfileSyncReport { profile: spec.profile.clone(), skipped: Some(format!("no temp dir: {e}")), ..Default::default() },
            }
        };
        if let Some(why) = &r.skipped {
            tracing::warn!(target: "amux::browser", profile = %r.profile, source = r.source.as_deref().unwrap_or(""),
                why = %why, measured = false, n_considered = spec.sites.len(), verdict = "browser_login_sync",
                "browser login sync skipped a profile");
        } else {
            tracing::info!(target: "amux::browser", profile = %r.profile, source = r.source.as_deref().unwrap_or(""),
                copied = r.copied, removed = r.removed, sessions_persisted = r.sessions_persisted,
                signed_in = ?r.signed_in, signed_out = ?r.signed_out, unproven = r.unproven.len(), not_signed_in = ?r.not_signed_in, measured = true,
                n_considered = spec.sites.len(), verdict = "browser_login_sync",
                "browser profile mirrored from the owner's Chrome");
        }
        out.push(r);
    }
    tracing::info!(target: "amux::browser", profiles = out.len(),
        synced = out.iter().filter(|r| r.skipped.is_none()).count(), measured = true,
        n_considered = specs.len(), verdict = "browser_login_sync_pass", "browser login sync pass finished");
    out
}

/// The host of `url`, or None when it is not an http(s) URL.
pub fn host_of(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url.trim()).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.host_str().map(str::to_ascii_lowercase)).flatten()
}

/// Every cookie store that may hold a login for `url`: each Chrome profile
/// and each saved amux profile (AF-1947). Names and counts only.
pub fn locate(url: &str) -> Option<(String, Vec<sync::LoginHolder>)> {
    let host = host_of(url)?;
    let home = chrome::amux_home();
    let chrome_dir = chrome::chrome_user_data_dir();
    let amux: Vec<(String, std::path::PathBuf)> = chrome::list_profiles(&home, false)
        .into_iter()
        .map(|p| {
            let dir = chrome::resolve_profile_dir(&home, &chrome_dir, &p.name).join("Default");
            (p.name, dir)
        })
        .collect();
    let holders = sync::locate_login(&chrome_dir, &amux, &host, chrono::Utc::now().timestamp());
    Some((host, holders))
}

/// What to tell the owner when no Chrome profile holds the login: the exact
/// Chrome profile to sign in to, by the account it is signed in as.
pub fn where_to_sign_in(holders: &[sync::LoginHolder], identity: Option<&str>, host: &str) -> String {
    let checked: Vec<String> = holders
        .iter()
        .filter(|h| h.browser == "chrome")
        .map(|h| format!("{}{}", h.profile, h.account.as_deref().map(|a| format!(" ({a})")).unwrap_or_default()))
        .collect();
    let target = identity
        .and_then(|id| holders.iter().find(|h| h.browser == "chrome" && h.account.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(id))))
        .map(|h| format!("the Chrome profile signed in as {} ({})", h.account.as_deref().unwrap_or(""), h.profile))
        .unwrap_or_else(|| "a Chrome profile on this Mac".into());
    format!(
        "No browser on this Mac holds a login for {host}. Chrome profiles checked: {}. Ask the owner to sign in to {host} in {target}, \
         then run `amux browser sync <url>` again. A sign-in on another device, or in a window of another browser, does not reach amux.",
        if checked.is_empty() { "none readable".into() } else { checked.join(", ") }
    )
}

/// Copy one URL's login from the owner's Chrome into amux profile `profile`,
/// then load the URL there and judge the page (AF-1947). The owner naming the
/// site ("I signed in to X") is what lets an unlisted site be copied; the copy
/// is scoped to the cookies a browser sends to that host, logged with who
/// asked and why, and undone when the page still asks for a sign-in.
pub async fn sync_url(profile: &str, url: &str, from: Option<&str>, worker: &str, reason: &str) -> serde_json::Value {
    use serde_json::json;
    let Some((host, holders)) = locate(url) else {
        return json!({"ok": false, "verdict": "bad_url", "error": "url must be an http(s) URL"});
    };
    let site = crate::integrations::browser_logins::site_of(&host).unwrap_or_default();
    if sync::is_session_bound(&site) {
        return json!({"ok": false, "verdict": "session_bound", "host": host,
            "error": format!("{site} sessions are bound to the browser that holds them; copying signs the owner out everywhere")});
    }
    let _one = PASS.lock().await;
    let home = chrome::amux_home();
    let chrome_dir = chrome::chrome_user_data_dir();
    let reg = chrome::registry_load(&home);
    let entry = reg.get(profile).cloned().unwrap_or_default();
    let identity = entry["sync"]["chrome_identity"].as_str().or(entry["identity"].as_str()).map(str::to_string);
    let role = entry["role"].as_str().unwrap_or("");
    let access = crate::api::browser_scope::AccessIndex::build(&crate::api::session_verbs::home(), Some(worker).filter(|w| !w.is_empty()));
    let acc = access.for_profile(profile);
    if acc["allowed_for_you"] == json!(false) {
        return json!({"ok": false, "verdict": "profile_not_allowed", "profile": profile, "error": format!("{worker} may not use amux profile {profile}")});
    }
    if let Some(why) = sync::held_for_scope(role, acc["all_workers"].as_bool().unwrap_or(true)) {
        return json!({"ok": false, "verdict": "held_for_scope", "profile": profile, "error": why});
    }
    let source = match from.filter(|f| !f.trim().is_empty()) {
        Some(f) if holders.iter().any(|h| h.browser == "chrome" && h.profile == f) => Ok(f.to_string()),
        Some(f) => Err(format!("no Chrome profile named {f}")),
        None => sync::choose_source(&holders, identity.as_deref()),
    };
    let source = match source {
        Ok(s) => s,
        Err(why) => {
            let advice = where_to_sign_in(&holders, identity.as_deref(), &host);
            tracing::warn!(target: "amux::browser", profile, host = %host, worker, reason, why = %why, measured = true,
                n_considered = holders.len(), verdict = "browser_login_sync_url_no_source",
                "browser sync: no Chrome profile holds a login for this URL");
            return json!({"ok": false, "verdict": if why == "no_login_in_chrome" { "no_login_in_chrome" } else { "source_ambiguous" },
                "host": host, "profile": profile, "error": why, "advice": advice, "checked": holders});
        }
    };
    if chrome::running_snapshot_for(profile).is_some() {
        return json!({"ok": false, "verdict": "profile_running", "host": host, "profile": profile, "source": source,
            "error": format!("amux profile {profile}'s browser is running, so its cookie DB is live; retry when it stops (`amux browser status` names who holds it)")});
    }
    let dir = chrome::resolve_profile_dir(&home, &chrome_dir, profile).join("Default");
    let target = sync::cookie_db(&dir).unwrap_or_else(|| dir.join("Cookies"));
    let before = match tempfile::tempdir() {
        Ok(t) => t,
        Err(e) => return json!({"ok": false, "verdict": "io", "error": e.to_string()}),
    };
    let now = chrono::Utc::now().timestamp();
    let (cd, src, tg, h, b) = (chrome_dir.clone(), source.clone(), target.clone(), host.clone(), before.path().to_path_buf());
    let copy = tokio::task::spawn_blocking(move || sync::sync_host(&cd, &src, &tg, &h, now, &b)).await.unwrap_or_else(|e| Err(e.to_string()));
    let (copied, removed, persisted) = match copy {
        Ok(c) => c,
        Err(e) => return json!({"ok": false, "verdict": "copy_failed", "host": host, "source": source, "error": e}),
    };
    let proof = prove(&home, profile, &[(host.clone(), url.to_string())]).await;
    let signed_in: Option<bool> = match &proof {
        Ok(p) => p.first().and_then(|(_, v)| *v),
        Err(_) => None,
    };
    let mut given_back = false;
    if signed_in == Some(false) && chrome::running_snapshot_for(profile).is_none() {
        given_back = sync::give_back_host(before.path(), &target, &host, now).is_ok();
    }
    tracing::info!(target: "amux::browser", profile, host = %host, source = %source, worker, reason, copied, removed, persisted,
        signed_in = ?signed_in, given_back, proof_error = proof.as_ref().err().map(String::as_str).unwrap_or(""), measured = true,
        n_considered = holders.len(), verdict = "browser_login_sync_url",
        "browser sync: one URL's login copied from the owner's Chrome");
    json!({
        "ok": signed_in == Some(true),
        "verdict": match signed_in { Some(true) => "signed_in", Some(false) => "signed_out", None => "unproven" },
        "host": host, "profile": profile, "source": source,
        "source_account": holders.iter().find(|h| h.browser == "chrome" && h.profile == source).and_then(|h| h.account.clone()),
        "copied": copied, "removed": removed, "sessions_persisted": persisted,
        "signed_in": signed_in, "given_back": given_back,
        "proof_error": proof.err(),
        "next": format!("amux browser route start '{{\"profile\":\"{profile}\",\"url\":\"{url}\"}}'"),
    })
}

/// Recent live checks, so `amux browser for` in a loop does not relaunch the
/// profile's browser every call: (profile, host) -> (when, signed_in).
type LiveChecks = std::collections::HashMap<(String, String), (i64, Option<bool>)>;
static LIVE: std::sync::LazyLock<std::sync::Mutex<LiveChecks>> =
    std::sync::LazyLock::new(Default::default);
const LIVE_TTL_S: i64 = 600;

/// Load `url` in amux profile `profile` and judge the page: is the profile's
/// session for that site live? (AF-1947: `amux browser for app.slack.com`
/// named profile `ethan` from a Slack cookie while the profile landed on the
/// workspace sign-in page.) A running profile is not checked, since its
/// browser belongs to the workers using it.
pub async fn check_live(profile: &str, url: &str) -> serde_json::Value {
    use serde_json::json;
    let Some(host) = host_of(url) else {
        return json!({"verdict": "bad_url", "error": "url must be an http(s) URL"});
    };
    let site = crate::integrations::browser_logins::site_of(&host).unwrap_or_else(|| host.clone());
    let now = chrono::Utc::now().timestamp();
    let key = (profile.to_string(), host.clone());
    let cached = LIVE.lock().ok().and_then(|m| m.get(&key).copied()).filter(|(at, _)| now - at < LIVE_TTL_S);
    let (signed_in, checked_at, why) = if let Some((at, v)) = cached {
        (v, at, "cached".to_string())
    } else if chrome::running_snapshot_for(profile).is_some() {
        (None, now, "its browser is running; the page was not loaded in it".to_string())
    } else {
        let _one = PASS.lock().await;
        match prove(&chrome::amux_home(), profile, &[(site.clone(), url.to_string())]).await {
            Ok(p) => {
                let v = p.first().and_then(|(_, v)| *v);
                if let Ok(mut m) = LIVE.lock() {
                    m.insert(key, (now, v));
                }
                (v, now, "loaded".to_string())
            }
            Err(e) => (None, now, e),
        }
    };
    let advice = (signed_in == Some(false)).then(|| {
        let reg = chrome::registry_load(&chrome::amux_home());
        let identity = reg.get(profile).and_then(|e| e["sync"]["chrome_identity"].as_str().or(e["identity"].as_str())).map(str::to_string);
        let place = identity.map(|i| format!("the owner's Chrome profile signed in as {i}")).unwrap_or_else(|| "the owner's Chrome".into());
        format!("signed out of {site} in profile {profile}; sign in at {url} in {place}, then: amux browser sync {url} --reason \"<the owner's message>\"")
    });
    tracing::info!(target: "amux::browser", profile, host = %host, signed_in = ?signed_in, why = %why, measured = signed_in.is_some(),
        n_considered = 1, verdict = "browser_login_live_check", "browser: a profile's session for a site was checked by loading the page");
    json!({"profile": profile, "host": host, "site": site, "signed_in": signed_in, "measured": signed_in.is_some(),
        "checked_at": checked_at, "why": why, "advice": advice,
        "verdict": match signed_in { Some(true) => "signed_in", Some(false) => "signed_out", None => "unchecked" }})
}

pub fn spawn() -> super::PeriodicTask {
    super::spawn_periodic(JOB, tick_secs().max(60), move || async move {
        if tick_secs() == 0 {
            return;
        }
        run_pass(None).await;
    })
}
