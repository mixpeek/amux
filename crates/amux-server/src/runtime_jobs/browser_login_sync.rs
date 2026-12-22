//! Background pass that keeps opted-in browser profiles signed in, by
//! mirroring the owner's Chrome (integrations::browser_login_sync).
//!
//! Every AMUX_BROWSER_LOGIN_SYNC_SECS (default 6 h; 0 disables), and on
//! demand via POST /api/browser/sync-logins. Log signals:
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

pub fn spawn() -> super::PeriodicTask {
    super::spawn_periodic(JOB, tick_secs().max(60), move || async move {
        if tick_secs() == 0 {
            return;
        }
        run_pass(None).await;
    })
}
