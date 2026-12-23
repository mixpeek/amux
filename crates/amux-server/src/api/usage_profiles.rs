//! Claude usage per profile: one Settings row for each Claude login in use.
//!
//! A profile is a `CLAUDE_CONFIG_DIR`. A wrapper (`AMUX_CLAUDE_CMD`, the
//! owner's `claude-profile`) runs some repos under a second folder to use a
//! second account: here the Teams login under `~/.claude-team` for
//! `~/Repos/watrfall`, the personal Max login everywhere else. Each folder
//! keeps its own login in its own keychain entry, and Anthropic meters each
//! account separately. `/api/usage` used to probe only the server's own
//! folder, so the Teams quota (17 of 50 live Claude processes on 2026-12-18)
//! never appeared in Settings and the one Claude row could not say which
//! login it measured.
//!
//! Which profiles exist is read, not configured:
//! - every folder a worker's Claude was observed running under
//!   (`cc_config_dir` in its meta, recorded by `claude_config`);
//! - every `~/.claude-*` folder holding a signed-in `.claude.json`;
//! - `AMUX_CLAUDE_CONFIG_DIRS` (`:`-separated) for a folder elsewhere that no
//!   worker has used yet.
//!
//! The owner can rename a profile or hide one (`POST /api/usage/profiles`,
//! kept in the `claude_profiles` pref). Discovery stays automatic: a choice
//! only changes how a found folder is shown, and a hidden folder is not
//! probed at all, so an old copy costs no usage request.
//!
//! A folder with no signed-in account is skipped: there is no quota to show.
//! The server's own folder is the existing `claude` row, which gains a
//! `profile` and worker count once a second profile exists.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::provider::claude::{keychain_service_for, UsageProbe};

/// At most this many extra profiles are probed per refresh, so a home folder
/// full of `.claude-*` copies cannot fan out into a burst of usage requests.
pub(crate) const MAX_PROFILES: usize = 8;

/// One non-default Claude login and its usage probe.
#[derive(Debug, Clone)]
pub(crate) struct ProfileReading {
    pub config_dir: String,
    pub account: Option<String>,
    pub organization: Option<String>,
    /// Running Claude workers on this folder; `None` when tmux did not answer.
    pub workers: Option<usize>,
    pub probe: UsageProbe,
}

/// Every profile the server can see. `default_workers` counts the Claude
/// workers on the server's own folder (the `claude` row).
#[derive(Debug, Clone, Default)]
pub(crate) struct ClaudeProfiles {
    pub default_dir: String,
    pub default_workers: Option<usize>,
    pub others: Vec<ProfileReading>,
    /// Folders found but not probed because of [`MAX_PROFILES`].
    pub truncated: usize,
    /// Signed-in folders the owner hid: found, not probed, listed so they can
    /// be shown again.
    pub hidden: Vec<HiddenProfile>,
}

/// A profile the owner hid from the usage list.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HiddenProfile {
    pub config_dir: String,
    pub account: Option<String>,
}

/// The pref holding the owner's choices, a JSON object keyed by folder.
pub(crate) const PREF_KEY: &str = "claude_profiles";
/// Longest name a profile may be given.
pub(crate) const MAX_NAME_CHARS: usize = 40;

/// How the owner wants one folder shown.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProfileChoice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

impl ProfileChoice {
    pub(crate) fn is_empty(&self) -> bool {
        self.name.is_none() && !self.hidden
    }
}

pub(crate) type ProfileChoices = BTreeMap<String, ProfileChoice>;

/// The folder key a choice is stored under: trimmed, no trailing slash.
pub(crate) fn dir_key(dir: &str) -> String {
    dir.trim().trim_end_matches('/').to_string()
}

/// Read the stored choices. A value that does not parse is reported and
/// treated as no choices, so a bad pref never hides the usage list.
pub(crate) fn parse_choices(raw: Option<&str>) -> ProfileChoices {
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        return ProfileChoices::new();
    };
    match serde_json::from_str::<ProfileChoices>(raw) {
        Ok(c) => c.into_iter().map(|(k, v)| (dir_key(&k), v)).filter(|(k, v)| !k.is_empty() && !v.is_empty()).collect(),
        Err(e) => {
            tracing::warn!(target: "amux::usage_probe", provider = "claude", verdict = "profile_choices_unreadable",
                measured = true, n_considered = 1, error = %e, "the claude_profiles pref is not valid; every profile is shown under its folder name");
            ProfileChoices::new()
        }
    }
}

/// The choices stored on this server.
pub(crate) fn load_choices(conn: &rusqlite::Connection) -> ProfileChoices {
    let raw: Option<String> =
        conn.query_row("SELECT value FROM prefs WHERE key = ?1", [PREF_KEY], |r| r.get(0)).ok();
    parse_choices(raw.as_deref())
}

/// The folders the owner hid, sorted.
pub(crate) fn hidden_dirs(choices: &ProfileChoices) -> Vec<String> {
    choices.iter().filter(|(_, c)| c.hidden).map(|(k, _)| k.clone()).collect()
}

/// A name as typed, made safe to store: trimmed, control characters
/// dropped, at most [`MAX_NAME_CHARS`]. Empty means "use the folder name".
pub(crate) fn clean_name(raw: &str) -> Option<String> {
    let name: String = raw.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(MAX_NAME_CHARS).collect();
    let name = name.trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// The name a folder is shown under: the owner's, else the folder's own.
pub(crate) fn shown_name(dir: &str, choices: &ProfileChoices) -> String {
    choices.get(&dir_key(dir)).and_then(|c| c.name.clone()).unwrap_or_else(|| profile_name(dir))
}

/// Apply the owner's names to every profile row and to the hidden list.
/// Runs on each response, so a rename shows without a new usage probe.
pub(crate) fn apply_choices(body: &mut Value, choices: &ProfileChoices) {
    let rename = |row: &mut Value| {
        let Some(dir) = row.get("config_dir").and_then(Value::as_str).map(str::to_string) else { return };
        let folder = profile_name(&dir);
        let name = shown_name(&dir, choices);
        row["folder_profile"] = json!(folder);
        row["renamed"] = json!(name != folder);
        row["profile"] = json!(name);
        if row.get("label").is_some() {
            row["label"] = json!(format!("Claude · {name}"));
        }
    };
    if let Some(rows) = body.get_mut("providers").and_then(Value::as_array_mut) {
        rows.iter_mut().filter(|r| r.get("profile").is_some()).for_each(rename);
    }
    if let Some(rows) = body.get_mut("claude_profiles_hidden").and_then(Value::as_array_mut) {
        rows.iter_mut().for_each(rename);
    }
}

/// The server's own config folder: `CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub(crate) fn own_dir(home: &Path, env_dir: Option<&str>) -> PathBuf {
    match env_dir.map(str::trim) {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => home.join(".claude"),
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let strip = |p: &Path| PathBuf::from(p.to_string_lossy().trim_end_matches('/'));
    strip(a) == strip(b)
}

/// The account a folder is signed in as, from its `.claude.json`. The
/// default folder (`~/.claude`) keeps that file in `$HOME`, not inside itself.
pub(crate) fn folder_account(home: &Path, dir: &Path) -> (Option<String>, Option<String>) {
    let file = if same_dir(dir, &home.join(".claude")) {
        home.join(".claude.json")
    } else {
        dir.join(".claude.json")
    };
    let account = std::fs::read(&file)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("oauthAccount").cloned());
    let field = |k: &str| {
        account
            .as_ref()
            .and_then(|a| a.get(k))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    (field("emailAddress"), field("organizationName"))
}

/// Count Claude workers by config folder from worker meta. A worker is a
/// Claude worker when its meta carries any `cc_` key (only Claude workers
/// record a conversation or folder). An absent or empty `cc_config_dir` is the
/// server's own folder, keyed `""`. `running`, when given, keeps only those
/// workers: meta outlives a stopped worker (99 records against 33 live Claude
/// processes on the default folder, 2026-12-18).
pub(crate) fn workers_by_dir(
    sessions_dir: &Path,
    home: &Path,
    running: Option<&std::collections::BTreeSet<String>>,
) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(sessions_dir) else {
        return counts;
    };
    let default = home.join(".claude");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(worker) = name.strip_suffix(".meta.json") else {
            continue;
        };
        if running.is_some_and(|r| !r.contains(worker)) {
            continue;
        }
        let Some(meta) = std::fs::read(entry.path())
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        else {
            continue;
        };
        let Some(obj) = meta.as_object() else { continue };
        if !obj.keys().any(|k| k.starts_with("cc_")) {
            continue;
        }
        let dir = obj
            .get(super::claude_config::META_KEY)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let key = if dir.is_empty() || same_dir(Path::new(dir), &default) { "" } else { dir };
        *counts.entry(key.trim_end_matches('/').to_string()).or_insert(0) += 1;
    }
    counts
}

/// Every non-default folder with a signed-in account, sorted, without the
/// server's own. Returns the folders to probe, how many were left out by the
/// cap, and the found folders the owner hid (which never count against it).
pub(crate) fn discover(
    home: &Path,
    own: &Path,
    recorded: impl IntoIterator<Item = String>,
    extra: &str,
    hidden: &[String],
) -> (Vec<PathBuf>, usize, Vec<PathBuf>) {
    let mut found: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(home) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(".claude-") && e.path().is_dir() {
                found.push(e.path());
            }
        }
    }
    found.extend(recorded.into_iter().filter(|d| !d.trim().is_empty()).map(PathBuf::from));
    found.extend(extra.split(':').map(str::trim).filter(|d| !d.is_empty()).map(PathBuf::from));
    let default = home.join(".claude");
    let mut dirs: Vec<PathBuf> = found
        .into_iter()
        .map(|p| PathBuf::from(p.to_string_lossy().trim_end_matches('/')))
        // ~/.claude is the unsuffixed keychain entry: it is the server's own
        // row, or (with CLAUDE_CONFIG_DIR set on the server) not this probe's.
        .filter(|p| !same_dir(p, own) && !same_dir(p, &default))
        .filter(|p| p.is_dir() && folder_account(home, p).0.is_some())
        .collect();
    dirs.sort();
    dirs.dedup();
    let (hid, mut dirs): (Vec<PathBuf>, Vec<PathBuf>) =
        dirs.into_iter().partition(|d| hidden.iter().any(|h| same_dir(d, Path::new(h))));
    let truncated = dirs.len().saturating_sub(MAX_PROFILES);
    dirs.truncate(MAX_PROFILES);
    (dirs, truncated, hid)
}

/// A short name for a folder: `~/.claude` is `default`, `~/.claude-team` is
/// `team`, anything else its folder name without a leading dot.
pub(crate) fn profile_name(dir: &str) -> String {
    let base = Path::new(dir.trim_end_matches('/'))
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if base == ".claude" || base.is_empty() {
        return "default".into();
    }
    let name = base.strip_prefix(".claude-").unwrap_or(base.trim_start_matches('.'));
    if name.is_empty() { "default".into() } else { name.to_string() }
}

/// The production reading: discover, count, and probe each profile.
pub(crate) async fn read_profiles(hidden: Vec<String>) -> ClaudeProfiles {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let env_dir = std::env::var("CLAUDE_CONFIG_DIR").ok();
    let extra = super::settings::effective_env(&crate::config::amux_home(), "AMUX_CLAUDE_CONFIG_DIRS")
        .unwrap_or_default();
    let running = super::session_verbs::running_workers_measured().await;
    let counted = running.is_some();
    let scan_home = home.clone();
    let scan = tokio::task::spawn_blocking(move || {
        let own = own_dir(&scan_home, env_dir.as_deref());
        let sessions = super::session_verbs::sessions_dir();
        // Profiles come from every worker ever recorded; counts from running ones.
        let recorded: Vec<String> =
            workers_by_dir(&sessions, &scan_home, None).into_keys().filter(|k| !k.is_empty()).collect();
        let counts = workers_by_dir(&sessions, &scan_home, running.as_ref());
        let (dirs, truncated, hid) = discover(&scan_home, &own, recorded, &extra, &hidden);
        let accounts: Vec<_> = dirs.iter().map(|d| folder_account(&scan_home, d)).collect();
        let hid: Vec<HiddenProfile> = hid
            .iter()
            .map(|d| HiddenProfile { config_dir: d.to_string_lossy().into_owned(), account: folder_account(&scan_home, d).0 })
            .collect();
        (own, counts, dirs, accounts, truncated, hid)
    })
    .await;
    let Ok((own, counts, dirs, accounts, truncated, hid)) = scan else {
        tracing::warn!(target: "amux::usage_probe", provider = "claude", verdict = "profiles_unmeasured",
            "the Claude profile scan did not finish; only the server's own login is shown");
        return ClaudeProfiles::default();
    };
    if truncated > 0 {
        tracing::warn!(target: "amux::usage_probe", provider = "claude", verdict = "profiles_truncated",
            probed = dirs.len(), skipped = truncated, "more Claude profiles than the per-refresh cap");
    }
    let probes = futures::future::join_all(dirs.iter().map(|d| {
        let dir = d.to_string_lossy().into_owned();
        async move { crate::provider::claude::probe_usage_for_config_dir(&dir).await }
    }))
    .await;
    let others = dirs
        .iter()
        .zip(accounts)
        .zip(probes)
        .map(|((dir, (account, organization)), probe)| {
            let config_dir = dir.to_string_lossy().into_owned();
            ProfileReading {
                workers: counted.then(|| counts.get(&config_dir).copied().unwrap_or(0)),
                config_dir,
                account,
                organization,
                probe,
            }
        })
        .collect::<Vec<_>>();
    tracing::debug!(target: "amux::usage_probe", provider = "claude", verdict = "profiles_read",
        measured = true, n_considered = others.len() + 1, "Claude profiles read");
    ClaudeProfiles {
        default_dir: own.to_string_lossy().into_owned(),
        default_workers: counted.then(|| counts.get("").copied().unwrap_or(0)),
        others,
        truncated,
        hidden: hid,
    }
}

/// The Settings row for one non-default profile, shaped exactly like the
/// `claude` row (same windows, labels and failure causes) plus who it is.
pub(crate) fn shape_row(p: &ProfileReading, shape_probe: impl Fn(UsageProbe) -> Value, shape_claude: impl Fn(&Value) -> Value) -> Value {
    let mut body = shape_probe(p.probe.clone());
    if let Some(a) = &p.account {
        body["account_email"] = json!(a);
    }
    let mut row = shape_claude(&body);
    let name = profile_name(&p.config_dir);
    let suffix = keychain_service_for(&p.config_dir);
    let suffix = suffix.rsplit('-').next().unwrap_or_default();
    row["id"] = json!(format!("claude:{suffix}"));
    row["provider"] = json!("claude");
    row["label"] = json!(format!("Claude · {name}"));
    row["profile"] = json!(name);
    row["config_dir"] = json!(p.config_dir);
    row["organization"] = json!(p.organization);
    row["workers"] = json!(p.workers);
    row
}

/// What the server's own `claude` row gains once another profile exists
/// (shown or hidden: a hidden one is still a second login).
pub(crate) fn default_profile(p: &ClaudeProfiles) -> Option<Value> {
    if p.others.is_empty() && p.hidden.is_empty() {
        return None;
    }
    let name = profile_name(&p.default_dir);
    Some(json!({
        "label": format!("Claude · {name}"),
        "profile": name,
        "config_dir": p.default_dir,
        "workers": p.default_workers,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signed_in(dir: &Path, email: &str, org: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": email, "organizationName": org}}).to_string(),
        )
        .unwrap();
    }

    /// Live: this host's real profiles, keychain and worker meta. Prints the
    /// rows (never a credential). `cargo test -- --ignored live_profiles`.
    #[tokio::test]
    #[ignore]
    async fn live_profiles_on_this_host() {
        let running = super::super::session_verbs::running_workers_measured().await;
        println!("running workers: {:?}", running.as_ref().map(|r| r.len()));
        let p = read_profiles(vec![]).await;
        println!("default {} workers={:?}", p.default_dir, p.default_workers);
        for o in &p.others {
            let windows = o.probe.exact_body().and_then(|b| b.get("five_hour")).and_then(|w| w.get("utilization")).cloned();
            println!("profile {} account={:?} org={:?} workers={:?} five_hour_pct={:?} probe_ok={}", o.config_dir, o.account, o.organization, o.workers, windows, o.probe.exact_body().is_some());
        }
        assert!(!p.others.is_empty(), "no second profile found on this host");
    }

    #[test]
    fn profile_names_read_like_the_wrapper_names_them() {
        assert_eq!(profile_name("/Users/x/.claude"), "default");
        assert_eq!(profile_name("/Users/x/.claude-team"), "team");
        assert_eq!(profile_name("/Users/x/.claude-team/"), "team");
        assert_eq!(profile_name("/opt/claude-work"), "claude-work");
        assert_eq!(profile_name("/Users/x/.work"), "work");
    }

    /// The owner's layout: personal in ~/.claude (account file in $HOME),
    /// Teams in ~/.claude-team. A signed-out copy and the server's own folder
    /// are not extra profiles; a recorded folder outside $HOME is.
    #[test]
    fn every_signed_in_folder_but_the_servers_own_is_a_profile() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path();
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(home.join(".claude.json"), json!({"oauthAccount": {"emailAddress": "me@personal"}}).to_string()).unwrap();
        signed_in(&home.join(".claude-team"), "me@team", "Watrfall");
        std::fs::create_dir_all(home.join(".claude-backup")).unwrap(); // no login
        let elsewhere = home.join("work/claude-cfg");
        signed_in(&elsewhere, "me@work", "Work");
        let own = own_dir(home, None);

        let (dirs, truncated, _) = discover(home, &own, [elsewhere.to_string_lossy().into_owned()], "", &[]);
        assert_eq!(dirs, vec![home.join(".claude-team"), elsewhere.clone()]);
        assert_eq!(truncated, 0);
        assert_eq!(folder_account(home, &home.join(".claude")).0.as_deref(), Some("me@personal"));
        assert_eq!(folder_account(home, &home.join(".claude-team")), (Some("me@team".into()), Some("Watrfall".into())));

        // A server that itself runs under the team folder does not list it twice.
        let (dirs, _, _) = discover(home, &own_dir(home, Some(&home.join(".claude-team/").to_string_lossy())), [], "", &[]);
        assert_eq!(dirs, Vec::<PathBuf>::new());

        // The configured list reaches a folder no worker has used yet.
        let (dirs, _, _) = discover(home, &own, [], &format!(" :{}/", elsewhere.display()), &[]);
        assert_eq!(dirs, vec![home.join(".claude-team"), elsewhere]);
    }

    #[test]
    fn profiles_past_the_cap_are_counted_not_probed() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..MAX_PROFILES + 2 {
            signed_in(&t.path().join(format!(".claude-p{i:02}")), "a@b", "o");
        }
        let (dirs, truncated, _) = discover(t.path(), &own_dir(t.path(), None), [], "", &[]);
        assert_eq!((dirs.len(), truncated), (MAX_PROFILES, 2));

        // Hiding two frees their places: hidden folders are not probed and do not count.
        let hide = [t.path().join(".claude-p00/"), t.path().join(".claude-p01")].map(|p| p.to_string_lossy().into_owned());
        let (dirs, truncated, hid) = discover(t.path(), &own_dir(t.path(), None), [], "", &hide);
        assert_eq!((dirs.len(), truncated), (MAX_PROFILES, 0));
        assert_eq!(hid, vec![t.path().join(".claude-p00"), t.path().join(".claude-p01")]);
        assert!(!dirs.contains(&t.path().join(".claude-p00")), "a hidden folder is not probed");
    }

    /// The owner's names and hides, as stored in the pref: a rename changes
    /// the label and keeps the folder name beside it; a bad pref shows all.
    #[test]
    fn owner_choices_rename_rows_and_a_bad_pref_hides_nothing() {
        let choices = parse_choices(Some(r#"{"/h/.claude-team/": {"name": "Watrfall"}, "/h/.claude-old": {"hidden": true}, "/h/.claude-x": {}}"#));
        assert_eq!(choices.len(), 2, "an empty choice is dropped: {choices:?}");
        assert_eq!(hidden_dirs(&choices), vec!["/h/.claude-old".to_string()]);
        assert_eq!(shown_name("/h/.claude-team", &choices), "Watrfall");
        assert_eq!(shown_name("/h/.claude", &choices), "default");

        let mut body = json!({
            "providers": [
                {"id": "claude", "label": "Claude · default", "profile": "default", "config_dir": "/h/.claude"},
                {"id": "claude:abc", "label": "Claude · team", "profile": "team", "config_dir": "/h/.claude-team"},
                {"id": "codex", "label": "Codex"},
            ],
            "claude_profiles_hidden": [{"config_dir": "/h/.claude-old", "profile": "old"}],
        });
        apply_choices(&mut body, &choices);
        let rows = body["providers"].as_array().unwrap();
        assert_eq!((rows[1]["label"].as_str(), rows[1]["folder_profile"].as_str(), rows[1]["renamed"].as_bool()),
            (Some("Claude · Watrfall"), Some("team"), Some(true)));
        assert_eq!((rows[0]["label"].as_str(), rows[0]["renamed"].as_bool()), (Some("Claude · default"), Some(false)));
        assert!(rows[2].get("renamed").is_none(), "other providers are untouched");
        assert_eq!(body["claude_profiles_hidden"][0]["profile"], "old");

        assert!(parse_choices(Some("not json")).is_empty());
        assert!(parse_choices(None).is_empty());
        assert_eq!(clean_name("  Wat\nrfall  ").as_deref(), Some("Watrfall"));
        assert_eq!(clean_name("   "), None);
        assert_eq!(clean_name(&"x".repeat(99)).map(|n| n.chars().count()), Some(MAX_NAME_CHARS));
    }

    #[test]
    fn workers_are_counted_by_the_folder_their_claude_ran_under() {
        let t = tempfile::tempdir().unwrap();
        let home = Path::new("/Users/x");
        let w = |n: &str, v: Value| std::fs::write(t.path().join(format!("{n}.meta.json")), v.to_string()).unwrap();
        w("a", json!({"cc_config_dir": "/Users/x/.claude-team"}));
        w("b", json!({"cc_config_dir": "/Users/x/.claude-team/", "cc_cwd": "/r"}));
        w("c", json!({"cc_conversation_id": "u1"}));            // default, key absent
        w("d", json!({"cc_config_dir": ""}));                    // default, recorded empty
        w("e", json!({"cc_config_dir": "/Users/x/.claude"}));    // default, spelled out
        w("f", json!({"task_summary": "codex worker"}));         // not a Claude worker
        std::fs::write(t.path().join("g.env"), "X=1").unwrap();
        let counts = workers_by_dir(t.path(), home, None);
        assert_eq!(counts.get(""), Some(&3));
        assert_eq!(counts.get("/Users/x/.claude-team"), Some(&2));
        assert_eq!(counts.len(), 2);
        // Only running workers count once tmux has answered.
        let running: std::collections::BTreeSet<String> = ["a", "c", "f"].map(String::from).into();
        let counts = workers_by_dir(t.path(), home, Some(&running));
        assert_eq!(counts.get(""), Some(&1));
        assert_eq!(counts.get("/Users/x/.claude-team"), Some(&1));
    }

    #[test]
    fn a_profile_row_names_its_login_and_keeps_the_claude_shape() {
        let p = ProfileReading {
            config_dir: "/Users/javan/.claude-team".into(),
            account: Some("me@team".into()),
            organization: Some("Watrfall".into()),
            workers: Some(17),
            probe: UsageProbe::NoToken,
        };
        let row = shape_row(&p, |_| json!({"available": false, "cause": "no_token"}), |b| {
            json!({"id": "claude", "label": "Claude", "account": b["account_email"], "cause": b["cause"]})
        });
        assert_eq!(row["id"], "claude:440743c1");
        assert_eq!(row["provider"], "claude");
        assert_eq!(row["label"], "Claude · team");
        assert_eq!(row["account"], "me@team");
        assert_eq!(row["organization"], "Watrfall");
        assert_eq!(row["workers"], 17);
        assert_eq!(row["cause"], "no_token");

        let mut all = ClaudeProfiles { default_dir: "/Users/javan/.claude".into(), default_workers: Some(33), ..Default::default() };
        assert!(default_profile(&all).is_none(), "one profile: the claude row stays as it was");
        all.others.push(p);
        let d = default_profile(&all).unwrap();
        assert_eq!((d["profile"].as_str(), d["workers"].as_u64()), (Some("default"), Some(33)));
    }
}
