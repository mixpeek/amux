//! Native Chrome profile management + launch (RR-0092; plan lesson L7).
//!
//! Profile locations are the PYTHON server's, not a new scheme — L7's whole
//! lesson is that create-path and use-path must be the same bytes, and the
//! existing logged-in profiles live where `_bu_profile_dir` in amux-server.py
//! resolves them (NOT under `~/.amux/browser-profiles/`, which nothing ever
//! used — verified by grep before writing this):
//! - `default` (or empty)  -> `<amux_home>/playwright-auth/profile`
//! - named, legacy         -> `<amux_home>/playwright-auth/profiles/<name>`
//!   when that directory exists (the 35+ real logged-in profiles are here)
//! - named, otherwise      -> imported on first use from
//!   `<chrome-user-data-dir>/<name>` into the amux-owned location above
//!
//! NEW profiles are created under `playwright-auth/profiles/<name>` — the
//! amux-owned location — because this launcher passes `--user-data-dir`
//! straight at the profile dir. (Python's create targets the shared Chrome
//! dir for browser-use interop; the native launcher IS the consumer here, so
//! amux-owned is the location whose create-path == use-path.) Existing
//! Chrome-dir profiles are never launched in place. Chrome locks its ENTIRE
//! user-data-dir even when a different `--profile-directory` is selected, so
//! doing that made automation require quitting every ordinary Chrome window.
//! First use now takes an atomic, cache-free snapshot into an isolated amux
//! user-data-dir and launches the snapshot. The user's browser can stay open,
//! and its profile is never driven or mutated by amux.
//!
//! Lock-file hygiene: Chrome drops `SingletonLock`/`SingletonCookie`/
//! `SingletonSocket` on a clean exit and leaves them when killed; a stale set
//! blocks the next launch (AMUX-2070). We clean them on demand and at startup
//! reconcile — but ONLY inside amux-owned dirs (`playwright-auth/...`). The
//! real Chrome user-data-dir is the human's live browser; deleting its locks
//! while it runs would corrupt their session, so it is never touched.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

/// Chrome removes these on clean exit; their presence after exit means the
/// profile was never flushed (Python `_CHROME_SINGLETONS`).
pub const CHROME_SINGLETONS: [&str; 3] = ["SingletonLock", "SingletonCookie", "SingletonSocket"];

pub use crate::config::amux_home;

/// The user's real Chrome user-data-dir (Python `_chrome_user_data_dir`).
pub fn chrome_user_data_dir() -> PathBuf {
    // Allows an owner-selected Chrome installation/profile root and isolated
    // acceptance fixtures without borrowing the human browser's directories.
    if let Some(root) = std::env::var_os("AMUX_BROWSER_CHROME_USER_DATA_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(root);
    }
    let home = std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/"));
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Google/Chrome")
    } else if cfg!(windows) {
        std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or(home)
            .join("Google/Chrome/User Data")
    } else {
        home.join(".config/google-chrome")
    }
}

/// Chrome user profiles from `Local State` → `profile.info_cache`.
/// Returns directory names ("Default", "Profile 11", …) sorted.
pub fn list_chrome_profiles() -> Vec<String> {
    let local_state = chrome_user_data_dir().join("Local State");
    let data = match std::fs::read_to_string(&local_state) {
        Ok(s) => s,
        Err(_) => return vec![],
    };
    let parsed: serde_json::Value = match serde_json::from_str(&data) {
        Ok(v) => v,
        Err(_) => return vec![],
    };
    let Some(cache) = parsed
        .get("profile")
        .and_then(|p| p.get("info_cache"))
        .and_then(|c| c.as_object())
    else {
        return vec![];
    };
    let mut names: Vec<String> = cache.keys().cloned().collect();
    names.sort();
    names
}

/// Python `_bu_profile_dir`: where a profile name lives on disk. Pure in its
/// inputs so tests can drive it hermetically.
pub fn resolve_profile_dir(home: &Path, chrome_dir: &Path, name: &str) -> PathBuf {
    let n = name.trim();
    if n.is_empty() || n == "default" {
        return home.join("playwright-auth").join("profile");
    }
    let legacy = home.join("playwright-auth").join("profiles").join(n);
    if legacy.is_dir() {
        return legacy;
    }
    chrome_dir.join(n)
}

/// How to hand a resolved profile dir to Chrome (Python
/// `_bu_profile_launch_target`): a dir nested in the Chrome user-data-dir is
/// a `--profile-directory`, an amux-owned dir IS the `--user-data-dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchTarget {
    pub user_data_dir: PathBuf,
    pub profile_directory: Option<String>,
}

pub fn launch_target(home: &Path, chrome_dir: &Path, name: &str) -> LaunchTarget {
    let d = resolve_profile_dir(home, chrome_dir, name);
    if d.parent() == Some(chrome_dir) {
        LaunchTarget {
            user_data_dir: chrome_dir.to_path_buf(),
            profile_directory: d.file_name().map(|s| s.to_string_lossy().into_owned()),
        }
    } else {
        LaunchTarget {
            user_data_dir: d,
            profile_directory: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedChromeProfile {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub files: u64,
    pub bytes: u64,
}

/// Turn an io error from the Chrome-profile import into something a person can
/// act on (AF-502).
///
/// Every failure in this path used to surface as a bare `std::io::Error`: no
/// paths, no statement of what was being attempted, no remedy. Measured in a
/// live onboarding session (2026-09-04) — a user clicked "auto profile / import
/// on first use", got a one-line error, and neither they NOR the person walking
/// them through it could read it. The session's own words were "Error Chrome
/// for Vanos rename" and then "What just happened?"
///
/// The errno is the discriminator and it is the part nobody looks up.
/// PermissionDenied here is almost always macOS TCC rather than file modes:
/// Chrome's user-data-dir lives under ~/Library/Application Support, which is
/// protected, so the server needs Full Disk Access to read it. That is a
/// two-click fix and it is invisible from the error alone.
///
/// Pure so the wording is testable without a filesystem.
pub fn import_failure_message(
    step: &str,
    from: &Path,
    to: &Path,
    kind: std::io::ErrorKind,
    raw: &str,
) -> String {
    let cause = match kind {
        std::io::ErrorKind::PermissionDenied => {
            "macOS is almost certainly refusing the read rather than the file modes being \
             wrong: Chrome's profile lives under ~/Library/Application Support, which is \
             TCC-protected. Give the amux server Full Disk Access — System Settings > \
             Privacy & Security > Full Disk Access — then retry. Nothing needs to be \
             deleted or recreated."
        }
        std::io::ErrorKind::NotFound => {
            "the source profile is not where Chrome usually keeps it. Check the profile \
             name against the directories in your Chrome user-data-dir; a display name in \
             Chrome's profile menu is NOT the directory name (`Profile 3`, `Default`)."
        }
        std::io::ErrorKind::AlreadyExists => {
            "something already occupies the destination. amux treats a complete \
             destination as a concurrent importer winning the race, so reaching here means \
             the destination exists but is not a usable directory. Move it aside and retry."
        }
        std::io::ErrorKind::StorageFull => {
            "the disk is full. A profile import copies the whole profile, which is \
             routinely hundreds of megabytes."
        }
        _ if raw.contains("Cross-device") || raw.contains("os error 18") => {
            "the staging directory and the destination are on different filesystems, so \
             the atomic rename cannot work. This happens when ~/.amux is a symlink onto \
             another volume."
        }
        _ => {
            "no known-cause mapping for this errno — the raw error is the whole of what \
             amux knows, and that is worth reporting."
        }
    };
    format!(
        "Chrome profile import failed during {step}.\n  from: {}\n  to:   {}\n  error: {raw}\n\n\
         Most likely: {cause}",
        from.display(),
        to.display()
    )
}

/// Import a human Chrome profile into an isolated amux user-data-dir.
///
/// Chrome's profile lock belongs to the whole user-data-dir, not the selected
/// profile directory. Launching `--user-data-dir=<the human Chrome dir>` thus
/// delegates to an already-running Chrome and exits before CDP binds. More
/// importantly, deleting that lock to force the launch would risk the user's
/// browser data. A point-in-time copy is the safe boundary: workers get the
/// login state they selected while ordinary Chrome remains independent.
///
/// The copy is assembled under a unique sibling and renamed into place, so a
/// crash never exposes a half-profile as runnable. Volatile caches and lock
/// files are omitted; Chrome recreates them. Symlinks are skipped so a profile
/// cannot make the importer escape either tree.
pub fn import_chrome_profile(
    home: &Path,
    chrome_dir: &Path,
    name: &str,
) -> anyhow::Result<Option<ImportedChromeProfile>> {
    let name = name.trim();
    if name.is_empty() || name == "default" {
        return Ok(None);
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ' '))
    {
        anyhow::bail!("Chrome profile name must be [A-Za-z0-9._-]+");
    }
    let destination = home.join("playwright-auth").join("profiles").join(name);
    if destination.is_dir() {
        return Ok(None);
    }
    let source = chrome_dir.join(name);
    if !source.is_dir() {
        return Err(anyhow::Error::new(ProfileMissing {
            profile: name.to_string(),
            source,
        }));
    }

    let parent = destination
        .parent()
        .ok_or_else(|| anyhow::anyhow!("browser profile destination has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp = parent.join(format!(".import-{name}-{}-{stamp}", std::process::id()));
    let copied = (|| -> anyhow::Result<(u64, u64)> {
        std::fs::create_dir(&temp)?;
        let profile_root = temp.join("Default");
        let mut stats = (0u64, 0u64);
        copy_profile_tree(&source, &profile_root, &mut stats)?;
        copy_import_local_state(chrome_dir, name, &temp)?;
        Ok(stats)
    })();
    let (files, bytes) = match copied {
        Ok(v) => v,
        Err(e) => {
            // AF-502: the COPY is where a fresh Mac actually fails, and it
            // failed with a bare io error. Chrome's user-data-dir is under
            // ~/Library/Application Support, which is TCC-protected, so reading
            // it without Full Disk Access is a PermissionDenied that says
            // nothing about permissions in the sense a person can act on.
            let io_kind = e.downcast_ref::<std::io::Error>().map(std::io::Error::kind);
            let raw = format!("{e:#}");
            let _ = std::fs::remove_dir_all(&temp);
            tracing::warn!(
                profile = %name, step = "copy", kind = ?io_kind, error = %raw,
                source = %source.display(), temp = %temp.display(),
                "browser: Chrome profile import failed (AF-502)"
            );
            let Some(kind) = io_kind else {
                // Not an io error at all (a bad Local State JSON, say). Keep it
                // as it is rather than dressing it in a filesystem explanation
                // that would send the reader at the wrong thing.
                return Err(e.context(format!(
                    "Chrome profile import failed while copying {} into place",
                    source.display()
                )));
            };
            return Err(anyhow::anyhow!(import_failure_message(
                "the copy of the source profile",
                &source,
                &temp,
                kind,
                &raw
            )));
        }
    };
    match std::fs::rename(&temp, &destination) {
        Ok(()) => {}
        // A concurrent importer won the race. Its atomic destination is valid;
        // discard our complete duplicate and let this start use the winner.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && destination.is_dir() => {
            let _ = std::fs::remove_dir_all(&temp);
            return Ok(None);
        }
        Err(e) => {
            let kind = e.kind();
            let raw = e.to_string();
            let _ = std::fs::remove_dir_all(&temp);
            tracing::warn!(
                profile = %name, step = "rename", kind = ?kind, error = %raw,
                temp = %temp.display(), destination = %destination.display(),
                "browser: Chrome profile import failed (AF-502)"
            );
            return Err(anyhow::anyhow!(import_failure_message(
                "the final rename into place",
                &temp,
                &destination,
                kind,
                &raw
            )));
        }
    }
    // This is selected login state, not disposable scratch. Registering it
    // exempts the isolated copy from the profile TTL reaper. A failed registry
    // write rolls back only the destination we just created; the human source
    // remains untouched throughout.
    if let Err(e) = registry_register(home, name, "", "") {
        let _ = std::fs::remove_dir_all(&destination);
        return Err(e.context("register imported Chrome profile"));
    }
    Ok(Some(ImportedChromeProfile {
        source,
        destination,
        files,
        bytes,
    }))
}

fn copy_profile_tree(src: &Path, dst: &Path, stats: &mut (u64, u64)) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = match entry {
            Ok(v) => v,
            // A live Chrome can rotate a transient entry between read_dir and
            // inspection. A vanished cache is not an import failure.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let name = entry.file_name();
        let label = name.to_string_lossy();
        if import_entry_is_volatile(&label) {
            continue;
        }
        let ty = match entry.file_type() {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let to = dst.join(&name);
        if ty.is_symlink() {
            continue;
        }
        if ty.is_dir() {
            copy_profile_tree(&entry.path(), &to, stats)?;
        } else if ty.is_file() {
            match std::fs::copy(entry.path(), &to) {
                Ok(n) => {
                    stats.0 += 1;
                    stats.1 += n;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

fn import_entry_is_volatile(name: &str) -> bool {
    name == "LOCK"
        || name.starts_with("Singleton")
        || matches!(
            name,
            "Cache"
                | "Code Cache"
                | "GPUCache"
                | "DawnCache"
                | "GrShaderCache"
                | "GraphiteDawnCache"
                | "ShaderCache"
                | "Crashpad"
        )
}

fn copy_import_local_state(chrome_dir: &Path, source_name: &str, dst: &Path) -> anyhow::Result<()> {
    let path = chrome_dir.join("Local State");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    let mut value: serde_json::Value = serde_json::from_str(&raw)?;
    if let Some(profile) = value
        .get_mut("profile")
        .and_then(serde_json::Value::as_object_mut)
    {
        let source_info = profile
            .get("info_cache")
            .and_then(serde_json::Value::as_object)
            .and_then(|m| m.get(source_name))
            .cloned()
            .unwrap_or_else(|| json!({ "name": source_name }));
        profile.insert("last_used".into(), json!("Default"));
        profile.insert("last_active_profiles".into(), json!(["Default"]));
        profile.insert("info_cache".into(), json!({ "Default": source_info }));
    }
    std::fs::write(dst.join("Local State"), serde_json::to_vec(&value)?)?;
    Ok(())
}

/// Is this dir one amux owns outright (safe to create, clean locks in,
/// delete)? Anything else — notably the real Chrome user-data-dir — is the
/// human's and is never mutated beyond what Chrome itself does.
pub fn is_amux_owned(home: &Path, dir: &Path) -> bool {
    dir.starts_with(home.join("playwright-auth"))
}

// ---- inventory ------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct BrowserProfile {
    pub name: String,
    pub path: String,
    /// Unix seconds from the profile dir's mtime — Chrome touches the dir on
    /// use, so this is "when was this profile last opened", cheaply.
    pub last_used: Option<i64>,
    /// Only when the caller asked (`?sizes=1`): walking a 565MB profile took
    /// 2.9s in the Python listing and starved the picker, so sizes stay
    /// opt-in here too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_mb: Option<f64>,
    /// Registry metadata (`playwright-auth/profiles.json`, shared with the
    /// Python server): which domains this profile is signed into.
    pub domains: Vec<String>,
    pub label: String,
    /// Registry `role`: primary | personal | restricted | customer | test |
    /// deprecated, or "" (see integrations::browser_logins).
    pub role: String,
    /// Registry `identity`: who this profile signs in as (an email or a name).
    pub identity: String,
    pub registered: bool,
    /// Does the directory this name resolves to actually EXIST?
    ///
    /// `registered` and `on_disk` are independent and the interesting case is
    /// registered-and-absent: the registry keeps the profile's `domains`, so a
    /// picker shows a profile claiming to be signed into us.posthog.com with
    /// nothing behind it. Starting it creates an empty dir and the lane acts
    /// LOGGED OUT while every field in the listing says otherwise.
    ///
    /// `last_used` is already None in that case, but None also means "made and
    /// never opened", so it cannot carry this. Measured 2026-09-23: 11 registry
    /// entries, 2 of them (`ethan-posthog`, `lob`) with no directory, and
    /// nothing anywhere said so (AMUX-5020).
    pub on_disk: bool,
    /// Who the registry says owns this profile (`owner`, else `created_by`,
    /// else `saved_by`), or None when nobody recorded one (AMUX-5307).
    pub owner: Option<String>,
}

fn dir_mtime_unix(p: &Path) -> Option<i64> {
    let modified = std::fs::metadata(p).ok()?.modified().ok()?;
    Some(
        modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    )
}

/// Recursive on-disk size without a walkdir dep (profiles are a few hundred
/// files; the Python listing does the same walk).
pub fn dir_size_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total += meta.len();
            }
        }
    }
    total
}

/// Registry metadata (Python `_bu_registry_load`): name -> {domains, label}.
pub fn registry_load(home: &Path) -> serde_json::Map<String, serde_json::Value> {
    let path = home.join("playwright-auth").join("profiles.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Inventory of amux-owned profiles: a directory that exists IS a profile
/// (the Python listing's hard-won rule — the registry adds metadata, it is
/// not the source of truth for existence).
pub fn list_profiles(home: &Path, with_sizes: bool) -> Vec<BrowserProfile> {
    let registry = registry_load(home);
    let mut names: std::collections::BTreeSet<String> = registry.keys().cloned().collect();
    let profiles_dir = home.join("playwright-auth").join("profiles");
    if let Ok(entries) = std::fs::read_dir(&profiles_dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_dir() && !name.starts_with('.') {
                names.insert(name);
            }
        }
    }
    if home.join("playwright-auth").join("profile").is_dir() {
        names.insert("default".into());
    }

    let chrome_dir = chrome_user_data_dir();
    names
        .into_iter()
        .map(|name| {
            let dir = resolve_profile_dir(home, &chrome_dir, &name);
            let meta = registry.get(&name).and_then(|v| v.as_object());
            BrowserProfile {
                path: dir.display().to_string(),
                last_used: dir_mtime_unix(&dir),
                // 3-decimal precision: a 2KB profile must not round to 0.0
                // (a nonzero directory reading as empty is a lie; display
                // rounding is the UI's call).
                size_mb: with_sizes.then(|| {
                    (dir_size_bytes(&dir) as f64 / (1024.0 * 1024.0) * 1000.0).round() / 1000.0
                }),
                domains: meta
                    .and_then(|m| m.get("domains"))
                    .and_then(|d| d.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
                label: meta
                    .and_then(|m| m.get("label"))
                    .and_then(|l| l.as_str())
                    .unwrap_or("")
                    .to_string(),
                role: meta
                    .and_then(|m| m.get("role"))
                    .and_then(|l| l.as_str())
                    .unwrap_or("")
                    .to_string(),
                identity: meta
                    .and_then(|m| m.get("identity"))
                    .and_then(|l| l.as_str())
                    .unwrap_or("")
                    .to_string(),
                registered: meta.is_some(),
                on_disk: dir.is_dir(),
                owner: meta.and_then(|m| {
                    ["owner", "created_by", "saved_by"].iter().find_map(|k| {
                        m.get(*k)
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .map(str::to_string)
                    })
                }),
                name,
            }
        })
        .collect::<Vec<_>>()
        .into_iter()
        .inspect(|p| {
            // Two-fix rule: the next one of these announces itself in a sweep
            // rather than waiting for somebody to notice a logged-out lane.
            if p.registered && !p.on_disk {
                tracing::warn!(
                    profile = %p.name,
                    path = %p.path,
                    domains = p.domains.len(),
                    measured = true,
                    verdict = "browser_registered_profile_missing",
                    "browser: a REGISTERED profile has no directory — starting it \
                     creates an empty one and the lane acts logged out"
                );
            }
        })
        .collect()
}

// ---- lock files -----------------------------------------------------------

/// Which Singleton* entries are present. `symlink_metadata` (lstat), not
/// `exists()`: the entries are symlinks pointing at `<host>-<pid>`, and
/// `exists()` follows the link — a live lock with an unresolvable target
/// would read as absent exactly when the check matters (Python
/// `_chrome_locks_present` carries the same comment).
pub fn locks_present(dir: &Path) -> Vec<String> {
    CHROME_SINGLETONS
        .iter()
        .filter(|n| dir.join(n).symlink_metadata().is_ok())
        .map(|n| n.to_string())
        .collect()
}

/// Remove Singleton* entries from ONE dir. Callers are responsible for only
/// pointing this at amux-owned dirs whose Chrome is known dead.
pub fn clean_locks(dir: &Path) -> Vec<String> {
    let mut removed = Vec::new();
    for n in CHROME_SINGLETONS {
        let p = dir.join(n);
        if p.symlink_metadata().is_ok() && std::fs::remove_file(&p).is_ok() {
            removed.push(n.to_string());
        }
    }
    removed
}

/// PID Chrome records in the `SingletonLock` symlink (`<host>-<pid>`).
///
/// Chrome places the lock at the USER-DATA-DIR level, not inside the selected
/// `--profile-directory`. That distinction matters for profiles from the
/// human's normal Chrome: launching `Profile 7` while `Default` is open still
/// delegates the URL to the already-running Chrome process. Parsing from the
/// right keeps hostnames containing dashes valid.
fn singleton_lock_owner_pid(dir: &Path) -> Option<u32> {
    let target = std::fs::read_link(dir.join("SingletonLock")).ok()?;
    let target = target.to_string_lossy();
    let (_, pid) = target.rsplit_once('-')?;
    let pid = pid.parse::<u32>().ok()?;
    (pid != 0).then_some(pid)
}

/// A live Chrome outside amux already owns this human user-data-dir.
///
/// Never infer this from lock PRESENCE alone: Chrome can leave stale locks
/// after a crash. The PID recorded in `SingletonLock` must still be alive, and
/// it must not be one of amux's registered browsers (a same-profile restart is
/// allowed to reach the normal stop-and-replace path below).
fn unmanaged_live_lock_owner(home: &Path, dir: &Path) -> Option<u32> {
    if is_amux_owned(home, dir) {
        return None;
    }
    let pid = singleton_lock_owner_pid(dir)?;
    if !pid_alive(pid) {
        return None;
    }
    let managed = RUNNING
        .lock()
        .expect("browser registry poisoned")
        .values()
        .any(|r| r.pid == pid);
    (!managed).then_some(pid)
}

/// Startup reconcile: at boot no amux-launched Chrome exists, so any lock in
/// an amux-owned profile dir is stale by definition and blocks the next
/// launch. Returns (dir, removed-locks) pairs so the caller can log WHAT was
/// cleaned, not just that cleaning happened (ethos rule 4).
pub fn reconcile_locks_at_startup(home: &Path) -> Vec<(PathBuf, Vec<String>)> {
    let mut dirs = vec![home.join("playwright-auth").join("profile")];
    if let Ok(entries) = std::fs::read_dir(home.join("playwright-auth").join("profiles")) {
        for e in entries.flatten() {
            if e.path().is_dir() {
                dirs.push(e.path());
            }
        }
    }
    let mut cleaned = Vec::new();
    for dir in dirs {
        debug_assert!(is_amux_owned(home, &dir));
        let removed = clean_locks(&dir);
        if !removed.is_empty() {
            cleaned.push((dir, removed));
        }
    }
    cleaned
}

// ---- Chrome launch + CDP over HTTP ----------------------------------------

/// The one browser this server has running (the dashboard's start/stop model
/// is a single session). Starting while one runs stops the old one first.
pub struct RunningBrowser {
    pub profile: String,
    pub user_data_dir: PathBuf,
    pub cdp_port: u16,
    pub started_at: i64,
    /// Unix timestamp of the last navigate/screenshot/action verb. Stamped by
    /// `touch_verb` on every driver call so the reaper can detect stale browsers
    /// that have pages open but nobody driving them (2026-08-30).
    pub last_verb_at: i64,
    /// Always known. `child` is None for a browser ADOPTED after a server
    /// restart — we did not spawn it, so we have no handle, but we can still
    /// speak CDP to it and still kill it by pid.
    pub pid: u32,
    /// The session that started this browser (AMUX-3063). "" for a browser
    /// adopted from a pre-fix running-file. The one browser is a machine
    /// singleton, so an anonymous `start` STOMPS whoever staged it — measured
    /// 2026-08-20 09:24:57: an unattributed default-profile start killed
    /// amux-gtm's staged NetSuite login mid-handoff. The API layer refuses a
    /// cross-session start without an explicit takeover flag using this field.
    pub started_by: String,
    /// How it was launched; None for an adopted one, which nobody here launched.
    pub headless: Option<bool>,
    child: Option<tokio::process::Child>,
}

impl RunningBrowser {
    /// Has its Chrome exited? Our own child stays a process until it is waited
    /// for, so [`pid_alive`] says yes after it is gone, and every stop waited
    /// out its whole 8 s limit (measured 2026-12-25: 8.2 and 8.4 s).
    fn exited(&mut self) -> bool {
        match self.child.as_mut().map(|c| c.try_wait()) {
            Some(Ok(status)) => status.is_some(),
            Some(Err(_)) | None => !pid_alive(self.pid),
        }
    }
}

/// The one running browser's ownership snapshot: (profile, started_by,
/// started_at, pid, cdp_port). What the start handler's takeover guard reads.
///
/// `cdp_port` joined the tuple for AMUX-3610. The takeover refusal has to be
/// able to say "0 tabs open for 18.5 hours", and it cannot ask without the port.
/// A caller told only "someone else holds this" must choose between blocking
/// forever and destroying possibly-live state, which is a shared single-instance
/// resource whose only escape hatch is destructive.
/// One profile's browser, if it is running.
pub fn running_snapshot_for(profile: &str) -> Option<(String, String, i64, u32, u16)> {
    RUNNING
        .lock()
        .expect("browser registry poisoned")
        .get(profile)
        .map(|r| {
            (
                r.profile.clone(),
                r.started_by.clone(),
                r.started_at,
                r.pid,
                r.cdp_port,
            )
        })
}

/// Every running browser, newest first. The status verb renders all of them;
/// nothing may assume a single one (AMUX-3828).
/// Tuple: (profile, started_by, started_at, pid, cdp_port, last_verb_at)
pub fn running_all() -> Vec<(String, String, i64, u32, u16, i64)> {
    let mut v: Vec<_> = RUNNING
        .lock()
        .expect("browser registry poisoned")
        .values()
        .map(|r| {
            (
                r.profile.clone(),
                r.started_by.clone(),
                r.started_at,
                r.pid,
                r.cdp_port,
                r.last_verb_at,
            )
        })
        .collect();
    v.sort_by_key(|r| std::cmp::Reverse(r.2));
    v
}

/// The clock `last_verb_at` is stamped with. Shared so a reader computing an age
/// against it cannot use a different `now` (AMUX-4685: /keepalive reports the
/// seconds remaining before the activity arm fires, which is only meaningful
/// against the same clock the stamp used).
pub fn now_secs_i64() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Stamp the current time as the last verb on a profile. Called by every
/// driver verb (navigate, screenshot, action, state) so the reaper can tell
/// "browser with open page but nobody driving it" from "browser in active use".
pub fn touch_verb(profile: &str) {
    let now = now_secs_i64();
    if let Ok(mut g) = RUNNING.lock() {
        if let Some(b) = g.get_mut(profile) {
            b.last_verb_at = now;
        }
    }
}

/// Like `touch_verb` but looks up the browser by `started_by` == session.
/// Mirrors the `port_for_session` fallback: if no owner matches but exactly
/// one browser is running, that browser gets the stamp (it is the one being
/// driven). Called from API verb handlers where we have the session name.
pub fn touch_verb_for_session(session: &str) {
    let now = now_secs_i64();
    if let Ok(mut g) = RUNNING.lock() {
        // Prefer the browser owned by this session.
        if !session.is_empty() {
            if let Some(b) = g.values_mut().find(|b| b.started_by == session) {
                b.last_verb_at = now;
                return;
            }
            // Then the browser this session JOINED. A joiner drives a tab in a
            // browser another session started, so `started_by` never matches it,
            // and with more than one browser running the fallback below does not
            // fire either: the shared browser read as idle while a joiner drove it
            // and the activity reaper released it mid-task (NetSuite session,
            // 2026-10-26, "since_verb_s=327" while the joiner was fetching CSVs).
            if let Some(profile) = joined_profile(session) {
                if let Some(b) = g.values_mut().find(|b| b.profile == profile) {
                    b.last_verb_at = now;
                    return;
                }
            }
        }
        // Single-browser fallback: mirrors port_for_session.
        if g.len() == 1 {
            if let Some(b) = g.values_mut().next() {
                b.last_verb_at = now;
            }
        }
    }
}

/// Why the last browser is gone (AMUX-3414: a silent Chrome exit left NOTHING
/// on record — no API call in the window, no exit reason anywhere, and two
/// sessions spent a morning on hypotheses the log could have settled).
/// `reason` is "stopped" (an explicit /stop, with `by` naming the actor) or
/// "exited" (Chrome went away on its own; code/signal when we spawned it and
/// could reap, null for an adopted browser we could only poll). In-memory
/// only: a server restart clears it, which GET /status says out loud.
pub static LAST_EXIT: LazyLock<Mutex<Option<serde_json::Value>>> =
    LazyLock::new(|| Mutex::new(None));

/// Watch the registered browser and RECORD its death instead of letting the
/// registry silently disagree with the process table. One global loop, spawned
/// lazily by start()/adopt: every 5s, a spawned child gets try_wait() (real
/// exit code/signal), an adopted one gets a kill -0 liveness poll. On death:
/// WARN with everything known, set LAST_EXIT, clear the registry and the
/// persisted running-file so no verb adopts a corpse.
fn spawn_exit_monitor() {
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            // (profile, pid, started_by, exit code, signal)
            type DeadBrowser = (String, u32, String, Option<i32>, Option<i32>);
            let dead: Option<DeadBrowser> = {
                let mut g = RUNNING.lock().expect("browser registry poisoned");
                // FIRST dead browser this tick, if any. One per tick is fine at
                // a 5s cadence and keeps the borrow simple; the next tick takes
                // the next corpse (AMUX-3828).
                let mut dead_key: Option<String> = None;
                for (k, rb) in g.iter_mut() {
                    if rb
                        .child
                        .as_mut()
                        .is_some_and(|c| matches!(c.try_wait(), Ok(Some(_))))
                    {
                        dead_key = Some(k.clone());
                        break;
                    }
                }
                match dead_key.and_then(|k| g.get_mut(&k)) {
                    None => None,
                    Some(rb) => match rb.child.as_mut() {
                        Some(child) => match child.try_wait() {
                            Ok(Some(status)) => {
                                #[cfg(unix)]
                                let signal = std::os::unix::process::ExitStatusExt::signal(&status);
                                #[cfg(not(unix))]
                                let signal = None;
                                Some((
                                    rb.profile.clone(),
                                    rb.pid,
                                    rb.started_by.clone(),
                                    status.code(),
                                    signal,
                                ))
                            }
                            _ => None,
                        },
                        None => None, // adopted: polled below without the lock held
                    },
                }
            };
            // Adopted browser (no child handle): poll liveness outside the lock.
            let adopted_dead = if dead.is_none() {
                // The first ADOPTED browser (no child handle) whose pid is
                // gone. Checked one per tick like the spawned case above; with
                // several browsers the next tick takes the next (AMUX-3828).
                let snap = running_all().into_iter().find(|(p, _, _, _, _, _)| {
                    RUNNING
                        .lock()
                        .expect("browser registry poisoned")
                        .get(p)
                        .is_some_and(|r| r.child.is_none())
                });
                match snap {
                    Some((profile, owner, _, pid, _, _)) => {
                        let alive = pid_alive(pid);
                        // Only report dead if the registry STILL names this pid
                        // (a stop/start between poll and here changes the pid).
                        // Still the SAME pid under THIS profile (a stop/start
                        // between poll and here changes it).
                        if !alive
                            && running_snapshot_for(&profile).map(|(_, _, _, p, _)| p) == Some(pid)
                        {
                            Some((profile, pid, owner, None, None))
                        } else {
                            None
                        }
                    }
                    None => None,
                }
            } else {
                None
            };
            if let Some((profile, pid, owner, code, signal)) = dead.or(adopted_dead) {
                tracing::warn!(
                    profile, pid, started_by = %owner, code, signal,
                    "browser: Chrome EXITED outside any /stop — recording last_exit and clearing \
                     the registry (AMUX-3414: a silent exit used to leave nothing on record)"
                );
                *LAST_EXIT.lock().expect("last-exit poisoned") = Some(serde_json::json!({
                    "ts": chrono::Utc::now().timestamp(),
                    "reason": "exited",
                    "profile": profile,
                    "pid": pid,
                    "started_by": owner,
                    "code": code,
                    "signal": signal,
                }));
                RUNNING
                    .lock()
                    .expect("browser registry poisoned")
                    .remove(&profile);
                clear_running_for(&amux_home(), &profile);
            }
        }
    });
}

/// Test seam: registry seeding for the takeover-guard tests, which must
/// exercise the refusal WITHOUT launching a Chrome. `child` stays None.
#[cfg(test)]
pub fn test_seed_running(profile: &str, started_by: &str, pid: u32) {
    test_seed_running_port(profile, started_by, pid, 1)
}

/// Seed with an explicit CDP port. Two seeded browsers must be able to DIFFER
/// in port, or a test asserting that two workers get different browsers passes
/// vacuously against a registry that hands both the same one (AMUX-3828).
#[cfg(test)]
pub fn test_seed_running_port(profile: &str, started_by: &str, pid: u32, port: u16) {
    RUNNING.lock().expect("browser registry poisoned").insert(
        profile.to_string(),
        RunningBrowser {
            profile: profile.into(),
            user_data_dir: PathBuf::new(),
            cdp_port: port,
            started_at: 0,
            last_verb_at: 0,
            pid,
            started_by: started_by.into(),
            headless: None,
            child: None,
        },
    );
}
#[cfg(test)]
pub fn test_clear_running() {
    RUNNING.lock().expect("browser registry poisoned").clear();
}

/// Where the handle survives a restart (AC-325).
///
/// The registry was in-process ONLY, so every server rebuild turned a live
/// browser into "no amux-launched browser is running" while Chrome kept
/// running — orphaned and unreachable at the same time. On a shared checkout
/// where peers' compile loops restart this server constantly, that killed every
/// browser sequence longer than a few seconds, which is every UI verification
/// (start -> auth -> switch org -> navigate -> click -> read). Two sessions
/// spent two days concluding the rig was flaky; it was being killed on a
/// schedule set by other lanes.
///
/// This is AC-296 in rust: python's driver registry had the same in-memory
/// assumption and was fixed by persisting the marker.
fn running_state_path(home: &Path) -> PathBuf {
    home.join("browser-running.json")
}

fn last_exit_path(home: &Path) -> PathBuf {
    home.join("browser-last-exit.json")
}

/// Record why the browser is gone, in memory AND on disk (AF-378).
///
/// `LAST_EXIT` alone is in-memory, and its own note says a server restart clears
/// it. That is a worse limitation than it reads, because of WHICH restart clears
/// it. The commonest death is "killed alongside a server restart", and the adopt
/// path below records that correctly in the NEW process, so the record does
/// survive the restart that caused the death. What kills it is the NEXT restart,
/// unrelated and usually minutes later: this box rebuilds and swaps the server on
/// every commit, so the explanation evaporates long before anyone asks.
///
/// Reported by tailspin 2026-08-31: two browsers on two ports, each dying
/// within minutes, and all they saw was ConnectionRefusedError on the CDP socket
/// mid-suite. `status()` would have explained it; a process watching a socket does
/// not call `status()`, and by the time it did the record was gone.
///
/// Best-effort on purpose. A failure to WRITE the explanation must never fail the
/// path that is already handling a death.
pub(crate) fn record_last_exit(home: &Path, v: serde_json::Value) {
    *LAST_EXIT.lock().expect("last-exit poisoned") = Some(v.clone());
    let _ = std::fs::write(last_exit_path(home), v.to_string());
}

/// The persisted record, for when this process has none of its own.
///
/// Tagged `from_disk` so a reader can tell a record THIS server observed from one
/// it inherited. Without that the two read identically, which is the distinction
/// the in-memory note was careful about in the first place.
pub(crate) fn persisted_last_exit(home: &Path) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(last_exit_path(home)).ok()?;
    let mut v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if let Some(o) = v.as_object_mut() {
        o.insert("from_disk".into(), serde_json::json!(true));
    }
    Some(v)
}

/// Does an already-recorded exit explain the death of `pid`? Same pid and
/// recorded within the last day. A pid is reused eventually, and a day-old
/// record about a recycled pid must not mask a real unobserved death.
pub(crate) fn last_exit_explains(prev: &serde_json::Value, pid: u32, now: i64) -> bool {
    prev["pid"].as_u64() == Some(pid as u64)
        && now.saturating_sub(prev["ts"].as_i64().unwrap_or(0)) < 86_400
}

/// The running-file, as a MAP keyed by profile (AMUX-3828).
///
/// One file holding every browser, rather than one file per profile: profile
/// names are user input and would have to be sanitised into filenames, and a
/// traversal bug in a path built from a profile name is a worse failure than
/// anything this file is protecting. Rewritten atomically under a dedicated
/// file-update lock, independently of the live registry lock, so concurrent
/// starts, exits and startup guards cannot interleave a read-modify-write.
///
/// READS TOLERATE THE LEGACY SHAPE. Before this change the file was a single
/// bare object; a server that upgrades mid-flight must still adopt the browser
/// it left behind rather than orphaning a live Chrome nobody can stop.
fn read_running_file(home: &Path) -> std::collections::HashMap<String, serde_json::Value> {
    let Ok(raw) = std::fs::read_to_string(running_state_path(home)) else {
        return Default::default();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Default::default();
    };
    // Legacy: a bare record with a `pid` at the top level.
    if v.get("pid").is_some() {
        let profile = v
            .get("profile")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("default")
            .to_string();
        return std::collections::HashMap::from([(profile, v)]);
    }
    v.as_object()
        .map(|o| o.iter().map(|(k, x)| (k.clone(), x.clone())).collect())
        .unwrap_or_default()
}

static RUNNING_FILE_UPDATES: Mutex<()> = Mutex::new(());

fn write_running_file(home: &Path, map: &std::collections::HashMap<String, serde_json::Value>) {
    let obj: serde_json::Map<String, serde_json::Value> =
        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let path = running_state_path(home);
    let temp = home.join(format!("browser-running-{}.tmp", ulid::Ulid::new()));
    if let Err(error) = std::fs::write(&temp, serde_json::Value::Object(obj).to_string())
        .and_then(|_| std::fs::rename(&temp, &path))
    {
        let _ = std::fs::remove_file(&temp);
        tracing::warn!(%error, measured=true, n_considered=1,
            verdict="browser_running_state_write_failed",
            "browser restart records could not be atomically published");
    }
}

/// How long a just-spawned Chrome is protected from reconciliation (AMUX-4961).
///
/// The CDP wait is 30s, so the grace must cover it with margin. After it
/// expires an unfinished record IS reclaimable, which is what keeps a crashed
/// launch from protecting a dead pid forever.
pub(crate) const STARTUP_GRACE_S: i64 = 45;

/// The grace must OUTLAST the CDP wait it exists for, or it protects nothing at
/// the moment that matters. Checked at compile time rather than by a test: the
/// relationship between two constants cannot be observed at runtime, and a
/// `#[test]` asserting it is the "check that cannot fail" shape — clippy says so
/// directly with `assertions_on_constants`. Shortening the grace below the CDP
/// deadline now fails the BUILD.
const _: () = assert!(
    STARTUP_GRACE_S > 30,
    "the CDP wait is 30s; the grace must outlast it"
);

/// Is this persisted record a browser still inside its startup window?
///
/// A MISSING `cdp_ready` MEANS READY, deliberately: records written before this
/// field existed must keep their old meaning, or an upgrade would grant every
/// stale record a 45s reprieve exactly once.
pub(crate) fn record_is_starting(record: &serde_json::Value, now: i64, grace_s: i64) -> bool {
    !record["cdp_ready"].as_bool().unwrap_or(true)
        && now.saturating_sub(record["started_at"].as_i64().unwrap_or(0)) < grace_s
}

// A flat record writer: every argument is one column of the persisted row, so
// grouping them into a struct would only move the same list one line up.
#[allow(clippy::too_many_arguments)]
fn persist_running(
    home: &Path,
    profile: &str,
    dir: &Path,
    port: u16,
    pid: u32,
    started: i64,
    started_by: &str,
    cdp_ready: bool,
) {
    let _guard = RUNNING_FILE_UPDATES.lock().expect("browser running-file lock poisoned");
    let mut map = read_running_file(home);
    map.insert(
        profile.to_string(),
        serde_json::json!({
            "profile": profile,
            "user_data_dir": dir.to_string_lossy(),
            "cdp_port": port,
            "pid": pid,
            "started_at": started,
            "started_by": started_by,
            // AMUX-4961: a launching Chrome is neither absent nor dead.
            "cdp_ready": cdp_ready,
        }),
    );
    write_running_file(home, &map);
}

/// On a Linux host run by systemd, Chrome starts in its OWN scope unit, so
/// nothing done to the server's unit reaches it. A process group (below) is
/// not enough there: systemd stops a unit by its cgroup, and an amux.service
/// installed before KillMode=process (INIT-1, 2026-08-31) SIGKILLs everything
/// in it on every restart. That is the "found dead on adopt" a NetSuite worker
/// hit twice on 2026-10-26, losing its login each time. `systemd-run --scope`
/// execs Chrome in place, so the pid recorded is still Chrome's. Probed once;
/// `AMUX_BROWSER_SYSTEMD_SCOPE=0` turns it off. Off a systemd host: None.
async fn chrome_systemd_scope() -> Option<&'static [&'static str]> {
    static SCOPE: tokio::sync::OnceCell<Option<&'static [&'static str]>> = tokio::sync::OnceCell::const_new();
    *SCOPE
        .get_or_init(|| async {
            if !cfg!(target_os = "linux") || !Path::new("/run/systemd/system").exists() {
                return None;
            }
            if std::env::var("AMUX_BROWSER_SYSTEMD_SCOPE").is_ok_and(|v| v == "0") {
                tracing::info!(verdict = "browser_scope_off", reason = "AMUX_BROWSER_SYSTEMD_SCOPE=0", "browser: Chrome starts in the server's own cgroup");
                return None;
            }
            // SAFETY: getuid has no preconditions and cannot fail.
            let root = unsafe { libc::getuid() } == 0;
            let prefix: &'static [&'static str] = if root {
                &["systemd-run", "--scope", "--quiet", "--collect"]
            } else {
                &["systemd-run", "--user", "--scope", "--quiet", "--collect"]
            };
            let probe = tokio::process::Command::new(prefix[0])
                .args(&prefix[1..])
                .arg("true")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .output();
            match tokio::time::timeout(Duration::from_secs(5), probe).await {
                Ok(Ok(out)) if out.status.success() => {
                    tracing::info!(verdict = "browser_scope_on", user = !root, "browser: Chrome starts in its own systemd scope, so a server restart cannot take it down");
                    Some(prefix)
                }
                other => {
                    let why = match other {
                        Ok(Ok(out)) => String::from_utf8_lossy(&out.stderr).trim().chars().take(200).collect::<String>(),
                        Ok(Err(e)) => e.to_string(),
                        Err(_) => "timed out after 5s".to_string(),
                    };
                    tracing::warn!(verdict = "browser_scope_unavailable", why = %why, user = !root,
                        "browser: systemd-run --scope did not work, so Chrome starts in the server's cgroup and a restart of an amux unit without KillMode=process kills it");
                    None
                }
            }
        })
        .await
}

/// Drop ONE profile's record. The others must survive — clearing the whole file
/// on a single browser's death is how the remaining ones become unadoptable
/// orphans after a restart.
fn clear_running_for(home: &Path, profile: &str) {
    let _guard = RUNNING_FILE_UPDATES.lock().expect("browser running-file lock poisoned");
    let mut map = read_running_file(home);
    map.remove(profile);
    if map.is_empty() {
        let _ = std::fs::remove_file(running_state_path(home));
    } else {
        write_running_file(home, &map);
    }
}

/// Re-adopt a browser this server did not spawn, if one is still there.
///
/// Verified against the LIVE process before adopting: the pid must exist AND
/// its CDP port must answer. A stale file must never resurrect a dead browser —
/// that would replace an honest "not running" with a confident wrong handle,
/// which is worse than the bug being fixed.
pub async fn adopt_if_orphaned(home: &Path) -> bool {
    // EVERY persisted record, not the first (AMUX-3828). With N browsers a
    // restart leaves N orphans, and adopting only one leaves the rest live but
    // unmanaged — running Chromes nobody can stop, holding profiles nobody can
    // reuse. Each is judged on its own liveness.
    let mut adopted_any = false;
    for (prof_key, v) in read_running_file(home) {
        if RUNNING
            .lock()
            .expect("browser registry poisoned")
            .contains_key(&prof_key)
        {
            continue;
        }
        if adopt_one(home, &v).await {
            adopted_any = true;
        }
    }
    adopted_any
}

/// Adopt ONE persisted record if its browser is genuinely alive.
async fn adopt_one(home: &Path, v: &serde_json::Value) -> bool {
    let port = v
        .get("cdp_port")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as u16;
    let raw_pid = v
        .get("pid")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let pid = persisted_process_id(v);
    let Some(pid) = pid else {
        if raw_pid != 0 {
            tracing::warn!(
                raw_pid,
                verdict = "invalid_process_id_refused",
                "browser: refused an unsafe process id from the persisted running-file; \
                 it cannot be adopted or signalled"
            );
        }
        return false;
    };
    if port == 0 {
        return false;
    }
    // Does CDP still answer? That is the only proof that matters — a live pid
    // whose Chrome has wedged is not an adoptable browser.
    if cdp_list(port).await.is_err() {
        // RECORD THE CORPSE, do not just sweep it (AMUX-3414). The exit
        // monitor dies WITH the server, so a Chrome killed during a server
        // restart — the builder adopts a new binary several times an hour on
        // this machine, and the deaths correlate — leaves no in-process
        // record. The restarted server finding a running-file whose browser
        // is dead IS the observation; clearing it silently was why two lanes
        // spent a morning on hypotheses for a death nothing logged.
        let started_by = v
            .get("started_by")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let profile = v
            .get("profile")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("default");
        tracing::warn!(
            pid,
            port,
            profile,
            started_by,
            "browser: running-file names a browser that is GONE (CDP dead) — it died while \
             no server was watching, most likely killed alongside a server restart; \
             recording last_exit and clearing the file"
        );
        // A reaper or /stop that killed THIS pid already wrote why. Overwriting
        // it with "died while the server was down" turned a known activity
        // reap into a false server-restart story, and two lanes chased the
        // wrong cause (2026-10-26). Keep the specific record; log that we did.
        if let Some(prev) = persisted_last_exit(home) {
            if last_exit_explains(&prev, pid, chrono::Utc::now().timestamp()) {
                tracing::info!(
                    pid, port, profile, started_by,
                    prev_reason = prev["reason"].as_str().unwrap_or(""),
                    verdict = "adopt_kept_recorded_exit_reason",
                    "browser: running-file names a dead browser whose exit was already recorded; \
                     keeping that reason instead of guessing a server restart"
                );
                clear_running_for(home, profile);
                return false;
            }
        }
        record_last_exit(
            home,
            serde_json::json!({
                "ts": chrono::Utc::now().timestamp(),
                "reason": "found dead on adopt (died while the server was down or restarting)",
                "profile": profile,
                "pid": pid,
                "started_by": started_by,
                "code": serde_json::Value::Null,
                "signal": serde_json::Value::Null,
            }),
        );
        clear_running_for(home, profile);
        return false;
    }
    let profile = v
        .get("profile")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("default")
        .to_string();
    let dir = v
        .get("user_data_dir")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_default();
    let started = v
        .get("started_at")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let started_by = v
        .get("started_by")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    RUNNING.lock().expect("browser registry poisoned").insert(
        profile.clone(),
        RunningBrowser {
            profile,
            user_data_dir: dir,
            cdp_port: port,
            started_at: started,
            // The ACTIVITY clock starts at adoption. It used to be `started`, so
            // a browser launched two hours before a deploy read as idle for two
            // hours the moment the new server adopted it, and the activity
            // reaper released it on its next tick unless a keepalive happened
            // to land first: tailspin-parity's browser was reaped three
            // times on 2026-10-16 ("since_verb_s=7215" six minutes after a
            // deploy) while its drivers sent /keepalive every 60s. The previous
            // process's last verb is unknown, and an unknown is not idleness,
            // so the adopted browser gets one full window.
            last_verb_at: now_secs_i64(),
            pid,
            started_by,
            headless: None,
            child: None,
        },
    );
    tracing::info!(
        pid,
        port,
        started_at = started,
        verdict = "browser_adopted_activity_clock_reset",
        "browser: adopted an orphan left by a previous server process; its activity \
         window starts now, since the previous process's last verb is unknown"
    );
    spawn_exit_monitor();
    true
}

/// Every LIVE Chrome holding this exact `--user-data-dir`, from the OS.
///
/// `browser-running.json` records ONE pid, so every reconcile built on it can
/// clear at most one orphan — and since AMUX-3184 detached Chrome into its own
/// process group (so it survives the builder's re-exec, which is the whole
/// point), each start/restart cycle can strand another. They accumulate
/// silently, and Chrome's user-data-dir is single-instance: the second and
/// later ones show the user "Something went wrong when opening your profile.
/// Some features may be unavailable."
///
/// Measured 2026-08-24 from the owner's report: FIVE live Chromes on
/// `playwright-auth/profile`, ports 58242, 63713, 53913, 53402 and 60005, plus
/// a sixth on `profiles/netsuite`. The state file named one of them.
///
/// So ask the OS, which knows all of them, instead of a handle we remembered.
/// Scoped hard: an EXACT match on the flag value, and only inside amux-owned
/// dirs — the user's own Chrome must never be a candidate.
fn live_chromes_on_dir(home: &Path, target_dir: &Path) -> Vec<u32> {
    if !is_amux_owned(home, target_dir) {
        return Vec::new();
    }
    let flag = format!("--user-data-dir={}", target_dir.display());
    let out = match std::process::Command::new("ps")
        .args(["-ax", "-o", "pid=,command="])
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!(
                ?e,
                "browser: could not list processes to find profile co-tenants"
            );
            return Vec::new();
        }
    };
    pids_on_dir(&String::from_utf8_lossy(&out.stdout), &flag)
}

/// The directory browser routing launches its CDP fallback Chromes under
/// (`scripts/browser-route-driver.mjs`, one subdir per selected profile).
pub fn route_chrome_root(home: &Path) -> PathBuf {
    home.join("browser-routing").join("chrome")
}

/// SIGTERM every live Chrome on one browser-routing CDP dir. Returns how many
/// were signalled.
///
/// The routing driver spawns these detached and unref'd, so the native
/// registry never knows they exist and no reaper arm ever saw them. On macOS
/// that is worse than a leak: the headless process still checks in with
/// LaunchServices as `com.google.Chrome`, so while the human's own Chrome is
/// closed every link clicked in any app opens in it. Measured 2026-10-13: one
/// left idle for 9 hours took the owner's link clicks into a blank window.
///
/// Scoped like `live_chromes_on_dir`: only a dir under the routing root,
/// matched by the exact flag, so the user's own Chrome is never a candidate.
/// TERM, not KILL, so the copied profile flushes its cookies.
pub async fn stop_route_chrome(home: &Path, dir: &Path) -> usize {
    if !dir.starts_with(route_chrome_root(home)) {
        return 0;
    }
    let flag = format!("--user-data-dir={}", dir.display());
    let Ok(out) = std::process::Command::new("ps")
        .args(["-ax", "-o", "pid=,command="])
        .output()
    else {
        return 0;
    };
    let pids = pids_on_dir(&String::from_utf8_lossy(&out.stdout), &flag);
    for pid in &pids {
        let _ = run_kill(*pid, "-TERM", "browser route chrome reap").await;
    }
    pids.len()
}

/// Pure half of [`live_chromes_on_dir`], so the matching rule is testable
/// without a live `ps` and without live Chromes to kill.
fn pids_on_dir(ps_output: &str, flag: &str) -> Vec<u32> {
    ps_output
        .lines()
        // EXACT ARG MATCH, NOT `contains`. `playwright-auth/profile` is a
        // PREFIX of `playwright-auth/profiles/netsuite`, so a substring test on
        // the flag makes the DEFAULT profile match every named one — measured
        // before shipping, on the live machine: `contains` found 9 processes on
        // the default dir INCLUDING the `netsuite` browser holding a staged
        // login, while the exact rule finds 7 and leaves netsuite alone. A
        // launch on `default` would have killed every other profile's browser,
        // which is a far worse bug than the one being fixed.
        //
        // Tokenising on whitespace is safe HERE and only here: the
        // `is_amux_owned` gate in the caller means the dir is under `~/.amux`,
        // which has no spaces. The user's own Chrome dirs do ("Application
        // Support") and are excluded by that same gate.
        .filter(|l| l.split_whitespace().any(|tok| tok == flag))
        // Helper processes carry `--type=renderer` and friends and die with
        // their parent; killing them individually is noise at best.
        .filter(|l| !l.split_whitespace().any(|t| t.starts_with("--type=")))
        .filter_map(|l| l.split_whitespace().next()?.parse::<u32>().ok())
        .collect()
}

/// Before launching, make sure no Chrome from a PRIOR server process still holds
/// `target_dir`. The in-memory RUNNING registry does not survive the builder's
/// re-exec, so a live orphan is invisible to `start()`, and a second Chrome on
/// the same `--user-data-dir` delegates to that orphan and exits 0 before binding
/// any debug port ("Chrome exited 0 before CDP came up", AMUX-3207). Three cases,
/// all closed here so the launch never delegates:
///   - orphan with LIVE CDP: adopt it into RUNNING, so start()'s replace-check
///     stops it by pid (the reported incident: pid 54237, CDP 53470, still alive).
///   - orphan whose CDP has WEDGED: adopt cannot speak to it and clears the file,
///     but the process still owns the dir. Kill it by the pid the running-file
///     recorded, or the next launch delegates to a zombie forever.
///   - CO-TENANTS THE STATE FILE NEVER NAMED (AMUX-3674): the file records one
///     pid, and detached Chrome survives a re-exec, so earlier launches strand
///     browsers nothing remembers. [`live_chromes_on_dir`] asks the OS instead.
async fn reconcile_orphan_before_launch(home: &Path, target_dir: &Path) {
    // Snapshot the persisted pid/dir BEFORE adopt, which clears the file on dead CDP.
    let persisted = std::fs::read_to_string(running_state_path(home))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    // Live-CDP orphan: adopt so start()'s replace path stops it.
    if adopt_if_orphaned(home).await {
        return;
    }
    // Dead-CDP orphan still holding the dir: kill by pid so the launch does not
    // delegate to it. Only when the recorded dir matches what we are about to
    // launch on, so we never kill a browser on an unrelated profile.
    if let Some(v) = persisted {
        let pid = persisted_process_id(&v).unwrap_or(0);
        let dir = v
            .get("user_data_dir")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if pid != 0 && Path::new(dir) == target_dir {
            // A CONCURRENT LAUNCH IS NOT A DEAD ORPHAN (AMUX-4961).
            //
            // Registering the pid before the CDP wait (so the stray branch
            // below sees it as a tenant) moves it into THIS branch's sights
            // instead: a launching Chrome has a persisted pid and no CDP yet,
            // which is exactly what this arm reaps. Closing one branch and
            // opening the other is not a fix, so the record carries whether it
            // has reached CDP, and a starting one is left alone until its
            // grace expires.
            let starting = record_is_starting(&v, crate::config::now_f64() as i64, STARTUP_GRACE_S);
            if starting {
                tracing::debug!(
                    pid,
                    dir,
                    verdict = "startup_grace_respected",
                    "browser: a launch on this profile is still waiting for CDP; not reaping it"
                );
            }
            let alive = !starting && pid_alive(pid);
            if alive {
                tracing::warn!(
                    pid, dir,
                    "browser: killing an orphan Chrome that held the profile but whose CDP was \
                     unreachable — a launch on this dir would delegate to it and exit 0 (AMUX-3207)"
                );
                let _ = run_kill(pid, "-KILL", "orphan reconciliation").await;
                clear_running_for(home, v.get("profile").and_then(Value::as_str).unwrap_or("default"));
            }
        }
    }

    // THE ONES THE STATE FILE NEVER KNEW ABOUT (AMUX-3674).
    //
    // Everything above reconciles the ONE pid we persisted. Detached Chrome
    // survives a server re-exec, so earlier launches strand co-tenants the file
    // no longer names, and a launch onto a dir another Chrome already holds
    // gets Chrome's profile-lock modal instead of a working browser.
    //
    // Runs LAST and unconditionally, including after `adopt_if_orphaned`
    // returned early — the adopted one is a legitimate tenant and is excluded
    // by pid, but its co-tenants are not.
    // EVERY registered pid is a legitimate tenant, not just one (AMUX-3828).
    // With N browsers, filtering on a single pid would have this loop kill its
    // own siblings — the exact "two Chromes on one dir" harm it exists to stop,
    // caused by the fix for it.
    let mut adopted: std::collections::HashSet<u32> = running_all()
        .into_iter()
        .map(|(_, _, _, pid, _, _)| pid)
        .collect();
    // A LAUNCH IN FLIGHT IS A LEGITIMATE TENANT TOO (AMUX-4961).
    //
    // `running_all()` reads the IN-MEMORY registry, and a start does not join
    // it until CDP has answered — the insert sits beside the final persist at
    // the end of `start`. So for the whole 30s CDP wait a just-spawned Chrome
    // is live on the dir and absent from this set, which is exactly the stray
    // predicate below. Without this line the sweep reaps the very browser
    // another start is still waiting on, and the caller reads "exited signal: 9
    // (SIGKILL) before CDP came up" — indistinguishable from the host-level
    // kill AMUX-4939 turned out to be.
    //
    // The persisted file is the cross-invocation channel here; the in-memory
    // registry cannot be, because the record has to be visible to a DIFFERENT
    // call to `start` before this one finishes.
    {
        let now = crate::config::now_f64() as i64;
        for record in read_running_file(home).values() {
            if record_is_starting(record, now, STARTUP_GRACE_S) {
                if let Some(pid) = persisted_process_id(record) {
                    adopted.insert(pid);
                }
            }
        }
    }
    let strays: Vec<u32> = live_chromes_on_dir(home, target_dir)
        .into_iter()
        .filter(|p| !adopted.contains(p))
        .collect();
    for pid in &strays {
        tracing::warn!(
            pid, dir = %target_dir.display(),
            "browser: killing a stray Chrome co-tenant on this profile — two Chromes on one \
             user-data-dir is what shows the user 'Something went wrong when opening your \
             profile' (AMUX-3674)"
        );
        let _ = run_kill(*pid, "-KILL", "stray browser reconciliation").await;
    }
    if !strays.is_empty() {
        // Counted, not just logged: a silent cleanup cannot tell anyone the
        // leak is still happening, and the leak is the actual defect. This is
        // the number to watch — it should trend to zero once nothing strands.
        tracing::warn!(
            count = strays.len(), dir = %target_dir.display(),
            "browser: profile had {} stray co-tenant(s) before launch — each one was a \
             corrupted-profile modal waiting to happen",
            strays.len()
        );
    }
}

/// EVERY RUNNING BROWSER, KEYED BY PROFILE (AMUX-3828; the owner: "multiple
/// browsers shouldnt be an issue").
///
/// One slot per PROFILE, not per machine and not per session, because the
/// invariant this registry exists to protect is a filesystem one: two Chrome
/// processes on one `user_data_dir` corrupt it. Profiles are separate
/// directories under `playwright-auth/profiles/`, so N browsers on N profiles
/// is safe by construction — and keying by SESSION would have permitted the one
/// arrangement that is not.
///
/// The map is the guard: an occupied key IS the refusal, so the safety property
/// cannot drift from the data structure the way a separate check would.
pub static RUNNING: LazyLock<Mutex<std::collections::HashMap<String, RunningBrowser>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Serialises every TEST that reads or writes `RUNNING` (AMUX-4718).
///
/// `RUNNING`'s own `Mutex` makes each access atomic and does nothing for the
/// property tests need, which is that the map does not change BETWEEN a test's
/// seed and its assertion. Four tests across three modules call
/// `test_clear_running`, cargo runs them on parallel threads in one binary, and
/// a `clear()` landing inside another test's window empties the registry under
/// it.
///
/// Measured 2026-09-16 before this lock existed: `cargo test -p amux-server
/// --lib browser` failed 4 runs of 4, with 1, 3, 3 and 2 failures, always from
/// the same three names. Each of those passes 6 of 6 alone. The FULL suite
/// failed 1 run in 5, which is why this went unfixed: the instrument most
/// people run is the weak one, and a green there means very little.
///
/// READERS TAKE IT TOO, and that is the half a writer-only lock would miss.
/// `driver_verbs_answer_natively_never_proxy` seeds nothing and asserts a 409
/// for "no browser running"; a peer's seed turns that into a 200. It was one of
/// the three.
///
/// `tokio::sync::Mutex`, not `std`: the guard is held across `.await` in every
/// one of these tests, which is a clippy deny and a real hazard on a
/// multi-threaded runtime.
#[cfg(test)]
pub static TEST_REGISTRY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Locate a Chrome/Chromium binary. None is an honest answer the API
/// surfaces as 501 — not a fallback to some other browser.
pub fn chrome_binary() -> Option<PathBuf> {
    let fixed = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ];
    for c in fixed {
        let p = PathBuf::from(c);
        if p.is_file() {
            return Some(p);
        }
    }
    let names = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
    ];
    let path = std::env::var("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        for n in names {
            let p = dir.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn ephemeral_port() -> anyhow::Result<u16> {
    // Bind :0, read the port, release. A race with another process is
    // possible but Chrome fails loudly if it loses, and CDP wait catches it.
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

/// base64(sha256(DER SubjectPublicKeyInfo)) of amux's own TLS cert — the exact
/// form Chrome's `--ignore-certificate-errors-spki-list` expects.
///
/// Read from `~/.amux/tls/cert.pem` at LAUNCH time rather than baked in as a
/// constant: tls.rs regenerates that material when it expires or is deleted, and
/// a hardcoded pin would then silently stop matching — the browser would go back
/// to failing on amux's own URL with nothing pointing at why. Deriving it from
/// the same file the server presents means the pin cannot drift from the cert.
///
/// Returns None if the cert is unreadable or malformed, in which case the flag is
/// simply not passed: no pin is strictly worse for reaching amux, but inventing
/// or guessing a pin would be worse still, and a blanket cert bypass is never the
/// fallback (see the call site's note about the auth profile).
fn amux_cert_spki_b64(home: &Path) -> Option<String> {
    use base64::Engine as _;
    use sha2::Digest as _;
    // Derived from the KEY via rcgen — which already generated this material in
    // tls.rs and hands back the DER SubjectPublicKeyInfo directly. That avoids
    // both a new x509 dependency and hand-slicing ASN.1 out of the certificate,
    // which is the step this kind of helper usually gets subtly wrong.
    let key_pem = std::fs::read_to_string(home.join("tls").join("key.pem")).ok()?;
    let key_pair = rcgen::KeyPair::from_pem(&key_pem).ok()?;
    let digest = sha2::Sha256::digest(key_pair.public_key_der());
    Some(base64::engine::general_purpose::STANDARD.encode(digest))
}

#[derive(Debug, Clone, Serialize)]
pub struct StartedBrowser {
    pub profile: String,
    /// Present only on the first start of a profile selected from ordinary
    /// Chrome. The browser runs from `user_data_dir`, never from this source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_imported_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_imported_files: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_imported_bytes: Option<u64>,
    pub pid: Option<u32>,
    pub cdp_port: u16,
    pub cdp_http: String,
    pub user_data_dir: String,
    pub started_at: i64,
    /// The URL of the page tab this launch actually produced.
    ///
    /// `start()` took a `url` and returned NOTHING about where the browser
    /// ended up, so `/api/browser/start`'s response had no url of any kind.
    /// The dashboard read it as `d.data && d.data.url`, which is undefined for
    /// this endpoint, fell back to the url it had ASKED for, and printed
    /// "Navigated" unconditionally. So the one word the user gets meant both
    /// "you are on the page you typed" and "Chrome started and went somewhere
    /// else entirely" — reported 2026-08-25 as "it says navigated but i dont
    /// see anything", with google.com requested and a session-restored
    /// app.hubspot.com/login on screen.
    ///
    /// HONEST ABOUT ITS OWN LIMITS: this is read immediately after launch, so a
    /// slow page can still be `about:blank` here and a redirect may not have
    /// resolved. It is evidence of WHERE THE TAB WENT, not a load-complete
    /// signal — the caller must not treat a mismatch as failure, only as a fact
    /// worth showing. `None` when CDP listed no page tab at all.
    pub launch_url: Option<String>,
    /// Whether the requested page finished loading before start returned.
    /// `None` when no page was requested. False comes with `note`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_ready: Option<bool>,
    /// The browser was already open, and this start went to the page in it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A start for a browser this session already runs goes to the page in it. It
/// used to close that Chrome and launch another, which cost 28 s on a busy Mac
/// (2026-12-25). None when there is nothing to reuse or it does not answer, and
/// the caller launches a new one as before.
pub async fn reuse(profile: &str, url: &str, session: &str, headless: bool) -> Option<StartedBrowser> {
    if url.is_empty() {
        return None;
    }
    let (pid, port, dir, started_at) = whole(&RUNNING).get(profile).filter(|r| r.headless == Some(headless))
        .map(|r| (r.pid, r.cdp_port, r.user_data_dir.display().to_string(), r.started_at))?;
    let went = async {
        let page = resolve_page(session, None).await.map_err(|e| match e {
            DriverError::NotRunning => anyhow::anyhow!("not running"),
            DriverError::Cdp(e) => e,
        })?;
        // A session with two browsers may be on the other one.
        anyhow::ensure!(page.cdp_port == port, "the session is on another browser");
        let mut c = CdpClient::connect(&page.ws_url).await?;
        // A stuck page is found here, not after the navigation's own limit.
        c.eval("1", 3).await?;
        navigate_and_settle(&mut c, url).await
    };
    let v = match went.await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(session, profile, error = %e, measured = true, n_considered = 1, verdict = "browser_start_not_reused",
                "[browser] the open browser could not go to the page, so it is replaced");
            return None;
        }
    };
    tracing::info!(session, profile, measured = true, n_considered = 1, verdict = "browser_start_reused",
        "[browser] a start went to the page in the browser that was already open");
    touch_verb_for_session(session);
    let ready = v["ready_state"] == "complete";
    let note = if v["nav_failed"] == true { Some("the page did not load; the browser is open") }
        else if !ready { Some("the page is still loading; wait for something on it before you act") } else { None };
    Some(StartedBrowser {
        profile: profile.to_string(),
        profile_imported_from: None,
        profile_imported_files: None,
        profile_imported_bytes: None,
        pid: Some(pid),
        cdp_port: port,
        cdp_http: format!("http://127.0.0.1:{port}"),
        user_data_dir: dir,
        started_at,
        launch_url: v["url"].as_str().map(str::to_string),
        page_ready: Some(ready),
        reused: true,
        note: note.map(str::to_string),
    })
}

/// The tail of Chrome's launch stderr, formatted for an error message, or "" if
/// the file is missing or empty. Turns "CDP never answered" from an opaque
/// timeout into an actionable reason (a bad flag, a locked profile, no display).
fn chrome_stderr_tail(path: &Path) -> String {
    let Ok(s) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let s = s.trim();
    if s.is_empty() {
        return String::new();
    }
    let n = s.chars().count();
    let tail: String = s.chars().skip(n.saturating_sub(600)).collect();
    format!(" (chrome stderr: {tail})")
}

/// What one CDP readiness poll actually got (AMUX-3689).
///
/// Pure and separate from the wait loop so the distinction it exists to draw can
/// be tested without spawning a Chrome. The distinction: **Chrome answering with
/// a status we reject is not Chrome being silent**, and the loop reported both
/// as "never answered within 30s" while the stderr quoted in the same message
/// said `DevTools listening on ws://127.0.0.1:<the very port>`. An investigator
/// reading "never answered" goes looking at Chrome's startup; an investigator
/// reading "HTTP 403" goes looking at what amux asked for.
fn describe_cdp_probe(outcome: &Result<reqwest::Response, reqwest::Error>, http: &str) -> String {
    match outcome {
        Ok(r) => format!("HTTP {} from {http}/json/version", r.status()),
        Err(e) if e.is_connect() => "connection refused (nothing listening)".into(),
        Err(e) if e.is_timeout() => "no response within the 1s poll timeout".into(),
        Err(e) => format!("{e}"),
    }
}

/// Keep a FAILED launch's stderr where the retry cannot destroy it (AMUX-3689).
///
/// `start()` opens the stderr path with `File::create`, which truncates. So the
/// diagnostic for a failure is deleted by the next attempt on the same profile,
/// and a caller that fails always retries. `primer` hit the CDP timeout six
/// times on 2026-08-24 and only the last one's file survived, leaving the 600
/// char tail already pasted into the error as the entire record of the incident.
/// That is the artifact you need MOST of when a failure repeats, destroyed by
/// the fact that it repeated.
///
/// Copies rather than renames, because Chrome is still running and still holds
/// the descriptor. Best-effort throughout: a browser launch must not fail
/// because a diagnostic copy failed, so every error here returns "" and the
/// caller's message is merely shorter.
fn preserve_failed_stderr(path: &Path) -> String {
    let Some(dir) = path.parent() else {
        return String::new();
    };
    // A WALL CLOCK IS NOT A UNIQUENESS SOURCE, and this function learned it
    // twice from its own test. Draft one stamped SECONDS: two retries inside one
    // second minted the same name, the copy overwrote the previous failure, and
    // the function silently did the exact thing it exists to prevent (the exit-0
    // delegation path fails in 1.5 to 3s, so that is routine). Draft two moved to
    // MILLISECONDS and the same assertion failed again, because two calls in a
    // unit test land in one millisecond just as happily.
    //
    // Any finer clock is the same bet at a smaller scale. So the stamp is for
    // humans and for sorting, and the SEQUENCE is what guarantees uniqueness:
    // probe until the name is free. Zero-padded so lexicographic order still
    // matches chronological order within a millisecond, which the prune below
    // relies on.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let base = format!("amux-chrome-launch.failed-{stamp}");
    let mut kept = dir.join(format!("{base}-000.stderr"));
    let mut seq = 0u32;
    // Bounded: 1000 failures inside one millisecond is not a state worth looping
    // for, and overwriting the last name beats spinning in a launch path.
    while kept.exists() && seq < 999 {
        seq += 1;
        kept = dir.join(format!("{base}-{seq:03}.stderr"));
    }
    if std::fs::copy(path, &kept).is_err() {
        return String::new();
    }
    // Bounded, or a profile that fails all day fills the disk with its own
    // evidence. Newest 5 by name, which sorts by the millisecond stamp above.
    if let Ok(rd) = std::fs::read_dir(dir) {
        let mut old: Vec<_> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("amux-chrome-launch.failed-"))
            })
            .collect();
        old.sort();
        while old.len() > 5 {
            let _ = std::fs::remove_file(old.remove(0));
        }
    }
    format!(" Full stderr kept at {}.", kept.display())
}

/// Chrome's `kBadFlags` (chrome/browser/ui/startup/bad_flags_prompt.cc) that
/// this launcher could ever pass. Any of them puts the yellow "You are using an
/// unsupported command-line flag ... Stability and security will suffer."
/// infobar across the top of every window UNLESS the launch also declares
/// itself a test harness — see `chrome_launch_args`. Kept as data so the test
/// pinning that invariant cannot drift from the flags actually passed.
#[cfg(test)]
const CHROME_BAD_FLAGS: [&str; 2] = [
    "--ignore-certificate-errors",
    "--ignore-certificate-errors-spki-list",
];

/// Cookie rows each profile held when its browser launched, and whether that
/// launch was headless, by user-data-dir (#568). Compared on stop.
static COOKIES_AT_LAUNCH: LazyLock<Mutex<std::collections::HashMap<PathBuf, (i64, bool)>>> =
    LazyLock::new(Default::default);

/// Cookie rows in a profile's jar, read from a copy so a live jar is never
/// opened in place. `Some(0)` for a profile never opened; `None` unreadable.
fn cookie_rows(dir: &Path) -> Option<i64> {
    let db = dir.join("Default").join("Cookies");
    if !db.is_file() {
        return Some(0);
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("amux-cookie-count-{}-{nanos}.sqlite", std::process::id()));
    std::fs::copy(&db, &tmp).ok()?;
    let n = rusqlite::Connection::open(&tmp)
        .and_then(|c| c.query_row("SELECT COUNT(*) FROM cookies", [], |r| r.get::<_, i64>(0)))
        .ok();
    let _ = std::fs::remove_file(&tmp);
    n
}

fn note_cookies_at_launch(dir: &Path, headless: bool) {
    if let Some(n) = cookie_rows(dir) {
        COOKIES_AT_LAUNCH.lock().unwrap_or_else(|p| p.into_inner()).insert(dir.to_path_buf(), (n, headless));
    }
}

/// On stop: how many cookie rows the profile lost across this launch, logged
/// as `browser_profile_cookies_fell` when it lost any. A headless start of a
/// Chrome-synced profile on macOS deleted every copied login this way and
/// nothing said so (#568). `None` when there is no launch count to compare.
pub(crate) fn cookies_lost_since_launch(profile: &str, dir: &Path) -> Option<i64> {
    let (before, headless) = COOKIES_AT_LAUNCH.lock().unwrap_or_else(|p| p.into_inner()).remove(dir)?;
    let after = cookie_rows(dir)?;
    let lost = before - after;
    if lost > 0 {
        tracing::warn!(profile, before, after, lost, headless, measured = true, n_considered = before,
            verdict = "browser_profile_cookies_fell",
            "browser stop: the profile holds fewer cookies than when it launched; a login may be gone");
    }
    Some(lost)
}

/// Every flag Chrome is launched with, in order, as ONE list. Pure in its
/// inputs so the invariants between flags can be tested without spawning a
/// Chrome (`launch_args_tests`); `start()` feeds it straight to the Command.
fn chrome_launch_args(
    port: u16,
    target: &LaunchTarget,
    headless: bool,
    spki: Option<&str>,
    url: &str,
) -> Vec<String> {
    let mut args = vec![
        format!("--remote-debugging-port={port}"),
        format!("--user-data-dir={}", target.user_data_dir.display()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        // --test-type: the SPKI pin below is on Chrome's kBadFlags list, so every
        // launch opened with the "unsupported command-line flag" infobar across
        // the window (The owner's screenshot, 2026-08-24, MR-38). Chrome skips ALL of
        // its startup infobars for a launch that declares itself a test harness:
        // chrome/browser/ui/startup/infobar_utils.cc returns before
        // ShowBadFlagsPrompt when `kTestType || IsAutomationEnabled()`.
        // --test-type is the right one of the two: --enable-automation also
        // skips the bad-flags bar but adds its own "Chrome is being controlled by
        // automated test software" bar, and this is a browser a human logs into.
        // ChromeDriver passes `--test-type=webdriver` on every session for the
        // same reason. It changes nothing about what the pin permits — the pin
        // is still the only certificate exemption. Passed unconditionally rather
        // than only alongside the pin, so a future bad flag added here inherits
        // the suppression instead of re-introducing the banner.
        "--test-type".to_string(),
    ];
    // AMUX-3508: same profile dirs, no window — the logins made headfully in
    // the amux Browser UI ride along, which is the whole point of profiles
    // being durable. `new` headless shares the profile format with headful
    // Chrome (the old --headless did not persist everything).
    if headless {
        args.push("--headless=new".to_string());
    }
    // amux serves its own dashboard over a SELF-SIGNED cert, so without this the
    // one site this browser most needs to reach — amux itself — lands on
    // chrome-error://chromewebdata/ and every subsequent verb runs against the
    // error page. Dogfooding: the browser primitive could not browse the product
    // that ships it.
    //
    // Deliberately SPKI-PINNED to amux's own key rather than the blanket
    // --ignore-certificate-errors. This profile (~/.amux/playwright-auth/profile)
    // holds real logged-in sessions for third-party sites; globally disabling
    // certificate validation there would expose those cookies to any MITM on the
    // network. The pin excuses exactly one public key and leaves validation fully
    // intact for everything else — including, importantly, still rejecting a
    // DIFFERENT bad cert on localhost.
    if let Some(spki) = spki {
        args.push(format!("--ignore-certificate-errors-spki-list={spki}"));
    }
    if let Some(pd) = &target.profile_directory {
        args.push(format!("--profile-directory={pd}"));
    }
    if !url.trim().is_empty() {
        args.push(url.trim().to_string());
    }
    args
}

/// Launch Chrome on a profile. Cleans stale locks first (amux-owned dirs
/// only — see module docs), waits for the CDP HTTP endpoint to answer so a
/// returned port is a WORKING port, and records the child for stop().
/// `session` is the lane this launch belongs to. It exists because of AC-336:
/// the tab Chrome opens for `url` must be CLAIMED by the caller, or the next
/// lane to run a driver verb adopts it as an unowned page.
/// Clears a `starting` record unless the launch completes (AMUX-4961).
///
/// A GUARD RATHER THAN A CLEAR AT EACH EXIT. Registering the pid before the CDP
/// wait deliberately overrides the old ordering, whose comment explained why it
/// was late: "written AFTER the handle is live so a file never claims a browser
/// that failed to start." That property is worth keeping, and `start` has three
/// error exits between spawn and the final persist — a fourth added later would
/// not know to clear. Drop does not forget.
// A failed or cancelled launch must release the exact child it spawned. The
// published child deliberately survives registry drops for server re-adoption.
struct PendingChrome(Option<tokio::process::Child>);
impl PendingChrome {
    fn publish(mut self) -> tokio::process::Child {
        self.0.take().expect("pending Chrome child")
    }
}
impl std::ops::Deref for PendingChrome {
    type Target = tokio::process::Child;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("pending Chrome child")
    }
}
impl std::ops::DerefMut for PendingChrome {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("pending Chrome child")
    }
}
impl Drop for PendingChrome {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let pid = child.id();
            let outcome = child.start_kill();
            tracing::warn!(?pid, measured=true, n_considered=1, error=?outcome.err(),
                verdict="browser_unpublished_launch_released",
                "failed or cancelled startup released its own Chrome child");
        }
    }
}

struct StartingRecord<'a> {
    home: &'a Path,
    profile: &'a str,
    armed: bool,
}

impl StartingRecord<'_> {
    /// The launch reached CDP; the final persist owns the record now.
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for StartingRecord<'_> {
    fn drop(&mut self) {
        if self.armed {
            clear_running_for(self.home, self.profile);
        }
    }
}

/// Why a HEADED Chrome cannot open on this host, or `None` when it can.
///
/// A Linux server reached over the network (a dedicated customer host, a
/// cloud VM) usually has no X or Wayland display. A headed launch there dies
/// in ~250ms with "Missing X server or $DISPLAY", so `profile/create`, whose
/// whole purpose is a human signing in, failed outright on the first such
/// host it met (contoso.amux.io, 2026-10-06). macOS and Windows always have a
/// window server for a logged-in user, so only Linux is checked.
pub fn headed_unavailable_reason() -> Option<&'static str> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let set = |k: &str| std::env::var(k).is_ok_and(|v| !v.trim().is_empty());
    if set("DISPLAY") || set("WAYLAND_DISPLAY") {
        None
    } else {
        Some("no X/Wayland display on this host (DISPLAY and WAYLAND_DISPLAY are unset)")
    }
}

/// A headless Chrome on macOS cannot read logins copied from the owner's Chrome
/// and deletes them on load, so a profile holding them never starts headless,
/// whoever asks. The API refused it, but the login check starts here: on
/// 2026-12-24 it dropped 598 and then 620 of `ethan`'s cookies while checking
/// whether they worked.
fn keep_synced_logins(home: &Path, profile: &str, headless: bool) -> anyhow::Result<bool> {
    use crate::api::browser::{keychain_launch, KeychainLaunch};
    let synced = crate::integrations::browser_login_sync::synced_from_chrome(&registry_load(home), profile);
    let how = keychain_launch(headless, synced, cfg!(target_os = "macos"), start_minimized_by_default(), headed_unavailable_reason().is_some());
    if how != KeychainLaunch::AsAsked {
        tracing::info!(profile, measured = true, n_considered = 1, verdict = "browser_synced_profile_not_headless", how = ?how,
            "a headless start would delete this profile's copied logins");
    }
    match how {
        KeychainLaunch::AsAsked => Ok(headless),
        KeychainLaunch::HeadedMinimized => Ok(false),
        KeychainLaunch::Refuse => anyhow::bail!(
            "'{profile}' holds logins copied from the owner's Chrome; a headless Chrome on this host deletes them, and minimized starts are off"),
    }
}

pub async fn start(
    home: &Path,
    profile: &str,
    url: &str,
    session: &str,
    started_by: &str,
    headless: bool,
) -> anyhow::Result<StartedBrowser> {
    // A headed request on a display-less host launches headless instead of
    // failing: the profile dir and cookie jar are identical either way (new
    // headless shares the format, see launch_args), and a human signs in
    // through the dashboard Browser tab's live view, which renders a headless
    // page. Callers that promise a window read headed_unavailable_reason()
    // and say so in their response; this WARN is the log signal.
    let headless = match (headless, headed_unavailable_reason()) {
        (false, Some(why)) => {
            tracing::warn!(
                verdict = "headed_browser_no_display",
                profile,
                session,
                why,
                "headed browser requested on a display-less host; launching headless (sign in via the dashboard Browser live view)"
            );
            true
        }
        _ => headless,
    };
    let headless = keep_synced_logins(home, profile, headless)?;
    // A Chrome from a PREVIOUS server process may still hold this profile. The
    // RUNNING registry is in-memory and does not survive the builder's constant
    // re-exec, so start() used to be blind to that orphan: it checked only
    // RUNNING, found nothing, and launched a SECOND Chrome on the same
    // --user-data-dir. Chrome delegates to the instance already holding the
    // profile and exits 0, so the new debug port never binds ("Chrome exited 0
    // before CDP came up", AMUX-3207). The driver-verb path already reconciles
    // via adopt_if_orphaned (connect_session); start() did not. Reconcile here,
    // before the replace-check, so the orphan is STOPPED rather than delegated to.
    let chrome_dir = chrome_user_data_dir();
    let unresolved = launch_target(home, &chrome_dir, profile);
    let imported = if is_amux_owned(home, &unresolved.user_data_dir) {
        None
    } else {
        // Never launch automation against the human browser's user-data-dir.
        // Besides risking profile corruption, Chrome delegates the launch to
        // the already-running app and exits before CDP exists. Copying can be
        // substantial, so keep it off the async runtime's worker threads.
        let import_home = home.to_path_buf();
        let import_chrome = chrome_dir.clone();
        let import_name = profile.to_string();
        let result = tokio::task::spawn_blocking(move || {
            import_chrome_profile(&import_home, &import_chrome, &import_name)
        })
        .await
        .map_err(|e| anyhow::anyhow!("Chrome profile import task failed: {e}"))??;
        if let Some(i) = &result {
            tracing::info!(
                profile,
                source = %i.source.display(),
                destination = %i.destination.display(),
                files = i.files,
                bytes = i.bytes,
                "browser: imported a human Chrome profile into an isolated amux profile"
            );
        }
        result
    };
    let target = launch_target(home, &chrome_dir, profile);
    if !is_amux_owned(home, &target.user_data_dir) {
        anyhow::bail!(
            "refusing to launch automation against the human Chrome user-data-dir {}; the \
             isolated profile import did not produce a runnable destination",
            target.user_data_dir.display()
        );
    }
    reconcile_orphan_before_launch(home, &target.user_data_dir).await;

    // A profile inside the HUMAN'S Chrome directory shares one SingletonLock
    // across every profile in that Chrome process. If the human Chrome is
    // running, spawning another `Google Chrome` does not fail harmlessly: it
    // hands the URL to the existing, non-debuggable process and exits 0. A
    // retry loop therefore opens one real tab per retry (MO-3146: tailspin
    // opened dozens before the user noticed).
    //
    // Fail BEFORE spawn. We neither stop the human's process nor remove its
    // lock; both would mutate state amux does not own. The typed 409 tells an
    // agent not to retry and gives both honest exits: fully quit Chrome once,
    // or drive the live browser through /chrome-cdp after enabling remote
    // debugging. The WARN is deliberately stable and carries a verdict so a
    // log sweep sees prevented incidents rather than only the user's tab bar.
    if let Some(owner_pid) = unmanaged_live_lock_owner(home, &target.user_data_dir) {
        tracing::warn!(
            profile,
            owner_pid,
            dir = %target.user_data_dir.display(),
            verdict = "prevented_before_spawn",
            retryable = false,
            "browser: prevented launch into a live human Chrome — retrying would open another tab (MO-3146)"
        );
        return Err(anyhow::Error::new(ExternalProfileInUse {
            profile: profile.to_string(),
            user_data_dir: target.user_data_dir,
            owner_pid,
        }));
    }

    let binary = chrome_binary().ok_or_else(|| {
        anyhow::anyhow!("no Chrome/Chromium binary found (looked in /Applications and PATH)")
    })?;

    // ONE BROWSER PER PROFILE, and only this profile (AMUX-3828). This used to
    // stop whatever was running, which is what made the browser a machine
    // singleton. The invariant was never "one Chrome" — it is "one Chrome per
    // user_data_dir", because that is what corrupts. A browser on a DIFFERENT
    // profile is a legitimate neighbour and is left alone.
    if RUNNING
        .lock()
        .expect("browser registry poisoned")
        .contains_key(profile)
    {
        // NAME THE DISPLACER AND SAY IT WAS A DISPLACEMENT (AF-378 follow-up).
        // `started_by` is the resolved attribution of whoever asked for THIS
        // start; it was already in hand here and was being dropped, so every
        // browser replaced by a peer's start recorded `by: null`. The reason is
        // "displaced by a new start" rather than "stopped" because nobody asked
        // to stop it: naming the starter as the stopper would be a wrong
        // attribution, which is the failure this record exists to prevent.
        let _ = stop_profile_as_reason(home, profile, started_by, "displaced by a new start").await;
    }

    if is_amux_owned(home, &target.user_data_dir) {
        std::fs::create_dir_all(&target.user_data_dir)?;
        // The child registry is empty (stopped above), so any lock here is a
        // leftover from a dead Chrome and would block this launch.
        let removed = clean_locks(&target.user_data_dir);
        if !removed.is_empty() {
            tracing::info!(dir = %target.user_data_dir.display(), ?removed, "cleaned stale Chrome locks before launch");
        }
    }

    let port = ephemeral_port()?;
    // Chrome on Linux reads its certificate store from ~/.local/share/pki/nssdb
    // and logs an error on every launch when the folder is missing (NetSuite
    // worker, 2026-10-26: harmless, but it reads as a failure in the log the
    // worker is debugging from). An empty folder is what Chrome expects.
    if cfg!(target_os = "linux") {
        if let Some(h) = std::env::var_os("HOME") {
            let _ = std::fs::create_dir_all(PathBuf::from(h).join(".local/share/pki/nssdb"));
        }
    }
    let scope = chrome_systemd_scope().await;
    let mut cmd = match scope {
        Some(prefix) => {
            let mut c = tokio::process::Command::new(prefix[0]);
            c.args(&prefix[1..]).arg(&binary);
            c
        }
        None => tokio::process::Command::new(&binary),
    };
    // OWN PROCESS GROUP (AMUX-3414 root cause). Chrome inherited this server's
    // group, and the builder's self-adoption relaunch (`launchctl kickstart -k`)
    // kills the whole group — so every build adoption, several per hour on this
    // machine, silently killed the running browser. That contradicted AC-325's
    // entire adopt design, which assumes the browser SURVIVES a server restart;
    // it never did, and the deaths recorded no reason (three staged-login kills
    // in one morning were root-caused by starting a browser, committing, and
    // watching the adoption take it down). Detached, the group kill misses
    // Chrome and the next server process adopts it, as designed.
    #[cfg(unix)]
    cmd.process_group(0);
    let spki = amux_cert_spki_b64(home);
    note_cookies_at_launch(&target.user_data_dir, headless);
    cmd.args(chrome_launch_args(
        port,
        &target,
        headless,
        spki.as_deref(),
        url,
    ));
    // Capture Chrome's stderr so a launch failure is DIAGNOSABLE. It used to go
    // to /dev/null, so "CDP never answered" could not distinguish a crash (a bad
    // flag, a locked profile, no display) from a slow start — the exact failure
    // this wait exists to report. A file is non-blocking; its tail is read back
    // into the error below.
    let stderr_path = target.user_data_dir.join("amux-chrome-launch.stderr");
    cmd.stdout(std::process::Stdio::null());
    match std::fs::File::create(&stderr_path) {
        Ok(f) => {
            cmd.stderr(std::process::Stdio::from(f));
        }
        Err(_) => {
            cmd.stderr(std::process::Stdio::null());
        }
    }
    let mut child = PendingChrome(Some(cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("spawn {}: {e}", binary.display()))?));
    let pid = child.id();

    // REGISTER BEFORE THE CDP WAIT (AMUX-4961). Until this, a Chrome was live
    // on the profile dir and absent from the running-file for up to 30s, which
    // is precisely the stray predicate a CONCURRENT start reconciles against —
    // it would SIGKILL this one and the caller would see "exited signal: 9
    // (SIGKILL) before CDP came up", indistinguishable from the host-level kill
    // that AMUX-4939 turned out to be.
    //
    // `cdp_ready: false` is what keeps this from simply moving the kill into
    // the dead-CDP-orphan branch, which reaps a persisted pid whose CDP does
    // not answer — which a launching Chrome's, by definition, does not yet.
    let starting_guard = pid.map(|p| {
        persist_running(
            home,
            profile,
            &target.user_data_dir,
            port,
            p,
            chrono::Utc::now().timestamp(),
            started_by,
            false,
        );
        StartingRecord {
            home,
            profile,
            armed: true,
        }
    });

    // A port Chrome never bound is not a started browser; wait for CDP HTTP.
    // Two failure modes, told apart because they need opposite responses:
    //  - Chrome EXITED before CDP came up (crash): report the exit status and
    //    the stderr tail IMMEDIATELY — waiting the full window for a dead
    //    process is pointless and the exit reason is what the caller needs.
    //  - Chrome is ALIVE but slow: a real logged-in profile on a busy machine
    //    (a 50-lane fleet) routinely takes longer than the old 12s to open the
    //    debugging port, so give a live Chrome up to 30s before giving up.
    let http = format!("http://127.0.0.1:{port}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    // ONE CLIENT, not one per poll. This loop runs ~120 times in a 30s wait and
    // built a fresh `reqwest::Client` on every pass, each of which allocates a
    // connection pool, a TLS config, and on macOS reads the system proxy
    // settings through SystemConfiguration. Nothing here needs a new client.
    let probe = reqwest::Client::new();
    // WHAT THE LAST POLL ACTUALLY GOT (AMUX-3689). The loop discarded every
    // outcome, so connection-refused, a timeout, a 403 and a 500 all produced
    // the identical "CDP never answered within 30s".
    //
    // That is not merely vague, it can be FALSE, and the specimen proves it: on
    // 2026-08-24 `primer` hit this six times, and the stderr embedded in the very
    // same message reads `DevTools listening on ws://127.0.0.1:60005/...` for the
    // port the message says never answered. CDP came up ~3s in and amux polled
    // it for another 27s. "Never answered" and "answered with a status I did not
    // accept" send an investigator to opposite places, and this could not say
    // which had happened.
    let mut attempts: u32 = 0;
    // Deliberately uninitialised: every path that READS it assigns it first, in
    // the same iteration. A placeholder here would be a value that can never be
    // observed, i.e. a state the message could claim and never mean.
    let mut last_probe: String;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            // A CLEAN exit (status 0) before CDP is the delegation signature: the
            // new Chrome handed its URL to an instance already holding this
            // profile and quit. reconcile_orphan_before_launch should now prevent
            // it, so reaching here means an orphan slipped past reconciliation
            // (e.g. an untracked Chrome outside the running-file). Name the cause
            // and WARN so a log sweep catches the class, not just this instance.
            let delegated = is_delegation_exit(&status);
            let hint = if delegated {
                " — exit 0 is the delegation signature: another Chrome already holds this \
                 --user-data-dir. amux reconciles known orphans before launch (AMUX-3207); an \
                 untracked Chrome on this profile can still cause it. Try again, or GET \
                 /api/browser/status and stop it first."
            } else {
                ""
            };
            let tail = chrome_stderr_tail(&stderr_path);
            if delegated {
                tracing::warn!(
                    ?pid, port, dir = %target.user_data_dir.display(),
                    "browser: launch delegated to an existing Chrome and exited 0 before CDP bound (AMUX-3207)"
                );
            } else {
                // A CRASH BEFORE CDP REACHED THE CALLER AS A 502 AND LOGGED
                // NOTHING (AMUX-4939). Both neighbours WARN — the delegation
                // arm above, and the CDP-timeout arm below which says so in as
                // many words ("WARN so a log sweep sees the CLASS") — and this
                // arm, the one that fires when Chrome dies outright, was the
                // silent one. Measured 2026-09-22: two launches were SIGKILLed
                // 7s apart, each caller got a 502, and this module logged not
                // one line all day. The card exists only because the autofix
                // 5xx path reads the request log; no log sweep could have
                // found it.
                //
                // `signal` is the field to group on, because it splits two
                // causes needing opposite responses. A SIGNAL is someone else
                // killing Chrome: the 2026-09-22 specimen was macOS amfid
                // failing code-signature validation at exec ~370ms in, hours
                // after a Chrome self-update, which is nothing amux can fix. A
                // NON-ZERO EXIT is Chrome itself refusing what we asked for.
                // `stderr_empty` separates them further — a Chrome that never
                // wrote a byte never reached its own startup, which points
                // outside Chrome.
                let signal = std::os::unix::process::ExitStatusExt::signal(&status);
                tracing::warn!(
                    ?pid, port, dir = %target.user_data_dir.display(),
                    ?signal, code = ?status.code(), stderr_empty = tail.is_empty(),
                    verdict = classify_launch_death(&status),
                    "browser: Chrome died before CDP bound — launch failed (AMUX-4939)"
                );
            }
            let msg = format!(
                "Chrome (pid {pid:?}) exited {status} before CDP on port {port} came up{}{hint}",
                tail
            );
            // Same string either way; only the TYPE differs, and only when the
            // caller can act (AF-381).
            if delegated {
                return Err(anyhow::Error::new(ProfileDelegated(msg)));
            }
            anyhow::bail!(msg);
        }
        attempts += 1;
        let outcome = probe
            .get(format!("{http}/json/version"))
            .timeout(std::time::Duration::from_secs(1))
            .send()
            .await;
        match outcome {
            Ok(r) if r.status().is_success() => break,
            other => {
                last_probe = describe_cdp_probe(&other, &http);
                if std::time::Instant::now() > deadline {
                    // WARN so a log sweep sees the CLASS, not just this instance
                    // (/api/logs/analyze groups the 502 but cannot read a
                    // free-text error body for the discriminator).
                    tracing::warn!(
                        ?pid, port, attempts, last_probe = %last_probe,
                        stderr = %stderr_path.display(),
                        "browser: CDP wait timed out (AMUX-3689)"
                    );
                    let kept = preserve_failed_stderr(&stderr_path);
                    anyhow::bail!(
                        "Chrome (pid {pid:?}) is running but CDP on port {port} did not become \
                         usable within 30s. Last of {attempts} polls: {last_probe}.{}{}",
                        kept,
                        chrome_stderr_tail(&stderr_path)
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
    }

    // Imported cookies.json must reach Chrome BEFORE the first authenticated
    // navigation. Consume once; subsequent logouts must not resurrect old tokens.
    if target.user_data_dir.join("cookies.json").is_file() {
        match apply_imported_cookies(&target.user_data_dir, port).await {
            Ok(count) => tracing::info!(profile, count, verdict="browser_import_applied", "imported cookies applied and read back from Chrome"),
            Err(e) => {
                tracing::warn!(profile, error=%e, verdict="browser_import_failed", "imported cookies could not be installed");
                let _ = child.kill().await;
                return Err(e);
            }
        }
        // The initial tab may have loaded before cookies were installed.
        if !url.is_empty() {
            if let Some(ws) = cdp_list(port).await?.as_array().and_then(|a|a.iter().find(|t|t["type"]=="page")).and_then(|t|t["webSocketDebuggerUrl"].as_str()) {
                let mut c=CdpClient::connect(ws).await?;
                navigate_and_settle(&mut c,url).await?;
            }
        }
    }

    // AC-336: CLAIM THE TAB WE JUST OPENED, FOR THE LANE THAT ASKED FOR IT.
    //
    // `resolve_page` treats a page tab as available unless it appears in
    // NATIVE_TARGETS — i.e. unless some lane has already DRIVEN it through this
    // API. The tab Chrome opens for this `url` has never been driven, so it was
    // indistinguishable from an unowned tab, and the next lane to call a driver
    // verb with no binding of its own adopted it. That is precisely the hijack
    // `resolve_page`'s own comment promises not to do ("open a fresh one rather
    // than hijacking a peer's tab"), reached through the one tab kind that was
    // never registered.
    //
    // How it presented: I called /start with url=cloud.amux.io/sign-in, then
    // /action, and eval ran against localhost:4177/solutions/creative-dna — a
    // PEER lane's dev server, opened by their own /start. Every response said
    // ok:true, because from the driver's side adopting an unowned tab is the
    // documented behaviour. I typed a god-mode credential into it.
    //
    // A freshly launched Chrome has exactly one page tab, so taking the first
    // one is right regardless of what `url` redirected to — which is why this
    // matches on tab TYPE and not on the URL string.
    // The CDP call happens BEFORE the lock is taken: NATIVE_TARGETS is a
    // std::sync::Mutex, and holding one across an await deadlocks the runtime.
    // The same listing already resolves the page tab; its URL was being thrown
    // away, which is why the response could not say where the browser landed.
    // WAIT FOR THE PAGE THE CALLER ASKED FOR. Chrome gets `url` on its command
    // line and CDP answers before the launch tab has committed it, so a start
    // used to return with the tab still on about:blank and the lane's first
    // `state` read a blank page (2026-10-17 replay: linkedin.com started and
    // observed about:blank in the same second). Bounded: a slow site returns
    // with what it has, and says so.
    let wants_page = !url.is_empty() && url != "about:blank";
    let settle = if wants_page { Some(settle_launch_tab(port, session, url).await) } else { None };
    let launch_page = cdp_list(port).await.ok().and_then(|tabs| {
        tabs.as_array()
            .and_then(|ts| {
                ts.iter()
                    .find(|t| t.get("type").and_then(Value::as_str) == Some("page"))
            })
            .map(|t| {
                (
                    t.get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    t.get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                )
            })
    });
    let launch_url = launch_page
        .as_ref()
        .map(|(_, u)| u.clone())
        .filter(|u| !u.is_empty());
    let launch_tab = launch_page
        .as_ref()
        .map(|(id, _)| id.clone())
        .filter(|id| !id.is_empty());
    {
        // THIS LANE'S BINDING ONLY. This cleared every lane's, from when one
        // browser served the machine, so a peer's start took a worker off the
        // sign-in window it was on. A dead id is harmless: Chrome never gives
        // one out twice, so it matches no live tab.
        let mut map = whole(&NATIVE_TARGETS);
        map.remove(session);
        if let Some(id) = &launch_tab {
            map.insert(session.to_string(), id.clone());
        }
    }
    match &launch_tab {
        Some(id) => {
            tracing::info!(session, target = %id, "claimed the launch tab for the starting lane (AC-336)")
        }
        // Not fatal: the lane simply has no binding yet and resolve_page will
        // open it a fresh tab. Logged because a silent miss here is what the
        // whole card is about.
        None => tracing::warn!(
            session,
            port,
            "launch tab not claimed — CDP listed no page tab"
        ),
    }

    // MINIMISE BY DEFAULT (AMUX-4357), against this browser's own port so no
    // other profile is touched. FIRE AND FORGET: the window already appeared on
    // spawn, so blocking the start return on it buys nothing and only adds
    // latency (which raced a unit test's exit-monitor into reaping a seeded
    // browser). The spawned task logs its own outcome for the sweep.
    if !headless && start_minimized_by_default() {
        let mport = port;
        tokio::spawn(async move {
            if minimize_launched(mport).await {
                tracing::info!(port = mport, "browser: window minimised after start (AMUX-4357; AMUX_BROWSER_START_MINIMIZED=0 keeps it on screen)");
            }
        });
    }
    let started_at = chrono::Utc::now().timestamp();
    let info = StartedBrowser {
        profile: profile.to_string(),
        profile_imported_from: imported.as_ref().map(|i| i.source.display().to_string()),
        profile_imported_files: imported.as_ref().map(|i| i.files),
        profile_imported_bytes: imported.as_ref().map(|i| i.bytes),
        pid,
        cdp_port: port,
        cdp_http: http,
        user_data_dir: target.user_data_dir.display().to_string(),
        started_at,
        launch_url,
        page_ready: settle.as_ref().map(|s| s.settled),
        reused: false,
        note: settle.as_ref().and_then(unsettled_start_note),
    };
    // `child.id()` is None only once the child has been reaped; a browser we
    // just spawned always has one. Refusing here beats persisting pid 0, which
    // `kill` would interpret as the whole process group.
    let pid_num = pid.ok_or_else(|| anyhow::anyhow!("chrome spawned without a pid"))?;
    let udd_for_state = target.user_data_dir.clone();
    RUNNING.lock().expect("browser registry poisoned").insert(
        profile.to_string(),
        RunningBrowser {
            profile: profile.to_string(),
            user_data_dir: target.user_data_dir,
            cdp_port: port,
            started_at,
            last_verb_at: started_at,
            pid: pid_num,
            // Ownership is the EXPLICIT attribution, never the tab-binding
            // default ("amux") — an anonymous start records "" so the guard can
            // refuse the next anonymous caller instead of treating them as the
            // same session (amux-cloud's validation catch on AMUX-3063).
            started_by: started_by.to_string(),
            headless: Some(headless),
            child: Some(child.publish()),
        },
    );
    // Survive a server restart (AC-325). Written AFTER the handle is live so a
    // file never claims a browser that failed to start.
    persist_running(
        home,
        profile,
        &udd_for_state,
        port,
        pid_num,
        started_at,
        started_by,
        true,
    );
    // CDP answered, so the record is no longer provisional and the guard must
    // not clear it on the way out.
    if let Some(guard) = starting_guard {
        guard.disarm();
    }
    spawn_exit_monitor();
    Ok(info)
}

#[derive(Debug, Clone, Serialize)]
pub struct StopReport {
    pub stopped: bool,
    pub profile: Option<String>,
    /// True when Chrome exited and dropped its own Singleton locks — the
    /// signal that Cookies/Local Storage were flushed (AMUX-2070).
    pub clean_exit: Option<bool>,
    pub locks_cleaned: Vec<String>,
}

/// Stop the tracked Chrome. SIGTERM first — TERM is the signal Chrome
/// flushes Cookies/Local Storage on; SIGKILL is precisely what loses them
/// (Python `_chrome_terminate_automation`'s lesson) — escalating to SIGKILL
/// only if it ignores TERM for 8s.
pub async fn stop(home: &Path) -> StopReport {
    stop_as(home, "").await
}

/// Stop ONE profile's browser, leaving every other running (AMUX-3828).
pub async fn stop_profile(home: &Path, profile: &str) -> StopReport {
    stop_profile_as(home, profile, "").await
}

/// Stop, recording WHO in last_exit (AMUX-3063: an unattributed stop is half
/// of how a staged login died anonymously; the request log had the row but
/// nothing browser-side named the actor or the owner it took the browser from).
pub async fn stop_as(home: &Path, stopped_by: &str) -> StopReport {
    // No profile named: stop the OLDEST, which is the closest honest reading of
    // a bare `stop` now that there can be several (AMUX-3828). The API layer
    // always names one; this arm exists for internal callers and tests.
    let oldest = {
        let g = RUNNING.lock().expect("browser registry poisoned");
        g.values()
            .min_by_key(|r| r.started_at)
            .map(|r| r.profile.clone())
    };
    let Some(profile) = oldest else {
        return StopReport {
            stopped: false,
            profile: None,
            clean_exit: None,
            locks_cleaned: vec![],
        };
    };
    stop_profile_as(home, &profile, stopped_by).await
}

/// [`stop_as`] for one named profile.
/// The `last_exit` record, as a pure value so it can be asserted on.
///
/// Extracted because the behaviour worth pinning lives in two fields and the
/// function that writes them early-returns when nothing is running, so there is
/// no seam to test through. `by` is NULL rather than "" on purpose: an empty
/// string and an unnamed actor read identically to a consumer, and telling them
/// apart is the whole point of the record (AMUX-3063).
fn exit_record(
    reason: &str,
    stopped_by: &str,
    profile: &str,
    pid: u32,
    started_by: &str,
    ts: i64,
) -> serde_json::Value {
    serde_json::json!({
        "ts": ts,
        "reason": reason,
        "by": if stopped_by.is_empty() { serde_json::Value::Null } else { serde_json::json!(stopped_by) },
        "profile": profile,
        "pid": pid,
        "started_by": started_by,
    })
}

pub async fn stop_profile_as(home: &Path, profile: &str, stopped_by: &str) -> StopReport {
    stop_profile_as_reason(home, profile, stopped_by, "stopped").await
}

/// Stop, naming BOTH the actor and WHY (AF-378 follow-up).
///
/// `stop_profile_as` hardcoded `reason: "stopped"`, which is right for a `/stop`
/// and wrong for the internal stop inside `start()`: there nobody asked for a
/// stop, a peer asked for a START and the running browser was displaced to make
/// room. Recording that as "stopped by <the new starter>" would name them as the
/// stopper, which is a subtly wrong attribution of exactly the kind this record
/// exists to prevent.
///
/// Found by reading a VALUE rather than a field's presence. amux-homepage
/// verified AF-378 by checking `last_exit` was populated, and the value they
/// pasted back was `{by: None, reason: stopped, started_by: mixpeek-cicd}` — the
/// record survived, and the one field the card is about was null. The path that
/// produced it was `start()` calling the actor-less `stop_profile`, while the
/// actor sat in its own `started_by` parameter the whole time.
pub async fn stop_profile_as_reason(
    home: &Path,
    profile: &str,
    stopped_by: &str,
    reason: &str,
) -> StopReport {
    let running = RUNNING
        .lock()
        .expect("browser registry poisoned")
        .remove(profile);
    let Some(mut running) = running else {
        return StopReport {
            stopped: false,
            profile: None,
            clean_exit: None,
            locks_cleaned: vec![],
        };
    };
    *LAST_EXIT.lock().expect("last-exit poisoned") = Some(exit_record(
        reason,
        stopped_by,
        &running.profile,
        running.pid,
        &running.started_by,
        chrono::Utc::now().timestamp(),
    ));

    // Validate before crossing the signed OS pid boundary. procps `kill` on
    // Linux accepts u32::MAX and turns it into the process-group sentinel -1;
    // a test fixture using that supposedly-impossible pid terminated the CI
    // runner and every sibling process (ATE-44). A Chrome child can never be
    // pid 0/1, so refusing those reserved values is also the safe direction.
    let signalable = checked_process_id(running.pid).is_some();
    // std/tokio only offer SIGKILL; /bin/kill sends the TERM Chrome needs to
    // flush Cookies and Local Storage. `run_kill` validates before spawning.
    // Browser.close runs Chrome's normal shutdown path, which commits cookies
    // installed through CDP. TERM alone can exit before that store is flushed.
    // The login a site keeps in session cookies goes to disk first, so the
    // next start of this profile is still signed in (keep_session_cookies).
    match keep_session_cookies(running.cdp_port).await {
        Ok(n) if n > 0 => tracing::info!(profile = %running.profile, kept = n, verdict = "browser_session_cookies_kept",
            measured = true, n_considered = n, "browser stop: session cookies kept so the login survives (values not logged)"),
        Ok(_) => {}
        Err(e) => tracing::warn!(profile = %running.profile, error = %e, verdict = "browser_session_cookies_not_kept",
            measured = false, n_considered = 0, "browser stop: could not keep session cookies; a session login may be lost"),
    }
    if let Ok(tabs)=cdp_list(running.cdp_port).await {
        if let Some(ws)=tabs.as_array().and_then(|a|a.iter().find(|t|t["type"]=="page")).and_then(|t|t["webSocketDebuggerUrl"].as_str()) {
            if let Ok(mut c)=CdpClient::connect(ws).await {
                let _=c.call("Browser.close",serde_json::json!({}),Duration::from_secs(3)).await;
            }
        }
    }
    let close_deadline=std::time::Instant::now()+Duration::from_secs(8);
    while !running.exited()&&std::time::Instant::now()<close_deadline {tokio::time::sleep(Duration::from_millis(50)).await;}
    if !running.exited(){let _ = run_kill(running.pid, "-TERM", "browser stop").await;}
    match running.child.as_mut() {
        Some(ch) => {
            let graceful = tokio::time::timeout(std::time::Duration::from_secs(8), ch.wait()).await;
            if graceful.is_err() {
                let _ = ch.kill().await; // last resort; may lose storage flush
                let _ = ch.wait().await;
            }
        }
        None => {
            // ADOPTED: not our child, so we cannot wait() on it. Poll for exit
            // by pid instead, keeping the same 8s TERM budget before SIGKILL —
            // the flush window is the point, not the handle.
            if signalable {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
                while std::time::Instant::now() < deadline {
                    if !pid_alive(running.pid) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                let _ = run_kill(running.pid, "-KILL", "adopted browser stop").await;
            }
        }
    }
    clear_running_for(home, &running.profile);
    tracing::info!(profile=%running.profile, measured=true, n_considered=1,
        remaining_profiles=read_running_file(home).len(),
        verdict="browser_profile_restart_record_retired",
        "retired only the stopped profile's restart record");

    let clean_exit = locks_present(&running.user_data_dir).is_empty();
    cookies_lost_since_launch(&running.profile, &running.user_data_dir);
    let locks_cleaned = if !clean_exit && is_amux_owned(home, &running.user_data_dir) {
        // The child is reaped; remaining locks are stale by definition.
        clean_locks(&running.user_data_dir)
    } else {
        vec![]
    };
    StopReport {
        stopped: true,
        profile: Some(running.profile),
        clean_exit: Some(clean_exit),
        locks_cleaned,
    }
}

/// A running profile's SESSION cookies, made persistent for
/// `browser_login_sync::SESSION_TTL_DAYS` (2026-10-26, a NetSuite worker:
/// "browser profiles drop login sessions when the browser stops, so every
/// closure means a full NetSuite login again"). Chrome writes only persistent
/// cookies to disk, so a login a site keeps in a session cookie was lost on
/// every stop, reap or restart: measured on Chrome 151, a session cookie never
/// survived a relaunch, after Browser.close, SIGTERM or SIGKILL alike. Made
/// persistent, it survived Browser.close and (once Chrome's ~30s cookie flush
/// ran) SIGKILL. Same bounded policy as imported and synced logins; the site
/// can still end the session on its side.
///
/// Pure over the Storage.getCookies rows, so it is tested without a browser.
pub(crate) fn session_cookies_to_keep(rows: &[Value], now: i64) -> Vec<Value> {
    let until = now + crate::integrations::browser_login_sync::SESSION_TTL_DAYS * 86_400;
    rows.iter()
        .filter(|c| c.get("session").and_then(Value::as_bool).unwrap_or(false))
        .map(|c| {
            let mut c = c.clone();
            c["expires"] = serde_json::json!(until);
            c["session"] = serde_json::json!(false);
            c
        })
        .collect()
}

/// Apply [`session_cookies_to_keep`] to the browser on `port`. Called by the
/// reaper on every tick for each running profile, and by a stop before
/// Browser.close. Counts only; values are never logged.
pub async fn keep_session_cookies(port: u16) -> anyhow::Result<usize> {
    let tabs = cdp_list(port).await?;
    let Some(ws) = tabs
        .as_array()
        .and_then(|a| a.iter().find(|t| t["type"] == "page"))
        .and_then(|t| t["webSocketDebuggerUrl"].as_str())
    else {
        return Ok(0);
    };
    let mut c = CdpClient::connect(ws).await?;
    let seen = c.call("Storage.getCookies", serde_json::json!({}), Duration::from_secs(10)).await?;
    let rows = seen["cookies"].as_array().cloned().unwrap_or_default();
    let keep = session_cookies_to_keep(&rows, chrono::Utc::now().timestamp());
    if keep.is_empty() {
        return Ok(0);
    }
    let params = crate::integrations::computer::cookie_params(&keep);
    c.call("Storage.setCookies", serde_json::json!({ "cookies": params }), Duration::from_secs(10)).await?;
    Ok(keep.len())
}

/// What a browser's pages are doing, read from Chrome itself, for the reaper.
///
/// The activity clock only moved on amux's own verbs, so a worker driving
/// Chrome over CDP directly, or keeping it alive by polling `route state`,
/// read as idle and lost its browser mid-report (NetSuite, 2026-10-26). Three
/// things Chrome does report are evidence someone is using it:
/// `fingerprint` (each page's id, URL and title: a change since the last look
/// is work), `attached` (pages a debugger client is attached to, which is a
/// driver connected right now; `/json/list` cannot show this, Target.getTargets
/// can), and `loading` (pages whose document has not finished loading, which
/// must never be closed under someone).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageActivity {
    pub pages: usize,
    pub attached: usize,
    pub loading: usize,
    pub fingerprint: String,
}

pub async fn page_activity(port: u16) -> anyhow::Result<PageActivity> {
    let version = cdp_json(
        reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/json/version"))
            .timeout(Duration::from_secs(3))
            .send()
            .await?,
        &format!("CDP /json/version on port {port}"),
    )
    .await?;
    let ws = version["webSocketDebuggerUrl"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("CDP /json/version on port {port} named no browser socket"))?;
    let mut browser = CdpClient::connect(ws).await?;
    let targets = browser.call("Target.getTargets", serde_json::json!({}), Duration::from_secs(5)).await?;
    let mut out = PageActivity::default();
    let mut keys = vec![];
    for t in targets["targetInfos"].as_array().into_iter().flatten() {
        if t["type"] != "page" {
            continue;
        }
        out.pages += 1;
        if t["attached"].as_bool() == Some(true) {
            out.attached += 1;
        }
        keys.push(format!(
            "{}|{}|{}",
            t["targetId"].as_str().unwrap_or(""),
            t["url"].as_str().unwrap_or(""),
            t["title"].as_str().unwrap_or("")
        ));
    }
    keys.sort();
    out.fingerprint = keys.join("\n");
    drop(browser);
    // Load state needs the page itself; only real pages, and only a few.
    let listed = cdp_list(port).await?;
    for t in listed.as_array().into_iter().flatten().filter(|t| t["type"] == "page").take(8) {
        let Some(ws) = t["webSocketDebuggerUrl"].as_str() else { continue };
        let Ok(mut c) = CdpClient::connect(ws).await else { continue };
        let state = c
            .call(
                "Runtime.evaluate",
                serde_json::json!({ "expression": "document.readyState", "returnByValue": true }),
                Duration::from_secs(3),
            )
            .await;
        if let Ok(v) = state {
            if v["result"]["value"].as_str().is_some_and(|s| s != "complete") {
                out.loading += 1;
            }
        }
    }
    Ok(out)
}

/// CDP over plain HTTP: the tab list. (Command traffic — screenshot, eval,
/// input — is the WebSocket client below, [`CdpClient`].)
/// Apply a pending import once and verify each cookie's value in the running
/// browser. Verification never logs values. The retained receipt has counts only.
async fn apply_imported_cookies(dir: &Path, port: u16) -> anyhow::Result<usize> {
    let file=dir.join("cookies.json");
    let mut cookies:Vec<Value>=serde_json::from_slice(&std::fs::read(&file)?)?;
    // Retain imported session cookies across normal Chrome shutdown, using the
    // same bounded policy as login sync; the site can still revoke the session.
    for cookie in &mut cookies {
        if cookie.get("expires").and_then(Value::as_f64).is_none_or(|e|e<=0.0) {
            cookie["expires"]=serde_json::json!(chrono::Utc::now().timestamp()+crate::integrations::browser_login_sync::SESSION_TTL_DAYS*86400);
            cookie["session"]=serde_json::json!(false);
        }
    }
    let tabs=cdp_list(port).await?;
    let ws=tabs.as_array().and_then(|a|a.iter().find(|t|t["type"]=="page")).and_then(|t|t["webSocketDebuggerUrl"].as_str()).ok_or_else(||anyhow::anyhow!("no tab available to install imported cookies"))?;
    let mut c=CdpClient::connect(ws).await?;
    let cookies=crate::integrations::computer::cookie_params(&cookies);
    c.call("Storage.setCookies",serde_json::json!({"cookies":cookies}),Duration::from_secs(20)).await?;
    let seen=c.call("Storage.getCookies",serde_json::json!({}),Duration::from_secs(20)).await?;
    let rows=seen["cookies"].as_array().ok_or_else(||anyhow::anyhow!("cookie readback missing"))?;
    let now=chrono::Utc::now().timestamp() as f64;
    for expected in &cookies {
        if expected["expires"].as_f64().is_some_and(|e|e>0.0&&e<=now) {continue;}
        anyhow::ensure!(rows.iter().any(|r|r["name"]==expected["name"]&&r["domain"]==expected["domain"]&&r["path"]==expected["path"]&&r["value"]==expected["value"]),"imported cookie readback mismatch (values withheld)");
    }
    let count=cookies.len();
    std::fs::write(dir.join("import-receipt.json"),serde_json::to_vec(&serde_json::json!({"applied":true,"cookies":count,"verified_at":chrono::Utc::now().timestamp()}))?)?;
    std::fs::remove_file(file)?;
    // state.json is a second plaintext copy of the same imported secrets.
    let _=std::fs::remove_file(dir.join("state.json"));
    Ok(count)
}

pub async fn cdp_list(port: u16) -> anyhow::Result<serde_json::Value> {
    let r = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .timeout(std::time::Duration::from_secs(3))
        .send()
        .await?;
    cdp_json(r, &format!("CDP /json/list on port {port}")).await
}

/// WHAT A CDP HTTP HELPER ACTUALLY GOT, WHEN IT WAS NOT JSON (AMUX-4932).
///
/// `.json()` on a response nobody status-checked reports serde's "error
/// decoding response body: expected value at line 1 column 1" and nothing
/// else — naming neither the endpoint, nor the HTTP status, nor what the body
/// held. One specimen reached a caller as a bare 502 after 12.1s on 2026-09-21
/// and carried nothing to investigate: an empty body and a 403 produce the
/// identical sentence, and they send an investigator to opposite places.
///
/// This is the lesson AMUX-3689 already taught the readiness probe a few
/// hundred lines up ("connection-refused, a timeout, a 403 and a 500 all
/// produced the identical 'CDP never answered within 30s'"). These two helpers
/// never got it.
async fn cdp_json(resp: reqwest::Response, what: &str) -> anyhow::Result<serde_json::Value> {
    let status = resp.status().as_u16();
    // `text()` first, unconditionally: the body is the evidence, and consuming
    // it as JSON destroys it exactly when it was not JSON.
    let body = resp.text().await.unwrap_or_default();
    decode_cdp_json(status, &body, what)
}

/// Pure half of [`cdp_json`], extracted for the reason `describe_cdp_probe` and
/// `is_delegation_exit` are: pinning what the message says must not require a
/// live Chrome serving a malformed body on cue.
pub fn decode_cdp_json(status: u16, body: &str, what: &str) -> anyhow::Result<serde_json::Value> {
    serde_json::from_str(body).map_err(|e| {
        // EMPTY AND NON-EMPTY ARE DIFFERENT FAULTS. An empty body is Chrome
        // closing the connection without answering; a non-empty one that fails
        // to parse is Chrome answering something else (an HTML error page, a
        // proxy interception). Quoting the head tells them apart at a glance,
        // and `<empty>` is a statement rather than a blank nobody can read.
        let head: String = body.chars().take(200).collect();
        let shown = if head.trim().is_empty() {
            "<empty>".to_string()
        } else {
            head
        };
        anyhow::anyhow!("{what} answered HTTP {status} with a body that is not JSON ({e}): {shown}")
    })
}

/// CDP over plain HTTP: open a new tab. Chrome 111+ requires PUT on
/// /json/new; older builds only accept GET — try PUT, fall back.
pub async fn cdp_new_tab(port: u16, url: &str) -> anyhow::Result<serde_json::Value> {
    let client = reqwest::Client::new();
    let endpoint = format!(
        "http://127.0.0.1:{port}/json/new?{}",
        serde_urlencoded_url(url)
    );
    let put = client
        .put(&endpoint)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await;
    // WHY THE FALLBACK RAN, KEPT (AMUX-5039). The `_` arm used to discard the
    // PUT's outcome, so when GET then failed, GET's error was the only one that
    // survived. Chrome's is `405 ... Using unsafe HTTP verb GET to invoke
    // /json/new. This action supports only PUT verb`, which reads as "amux uses
    // GET, switch to PUT" while this function has led with PUT since Chrome
    // 111. Measured 2026-09-23: three 502s on GET /api/browser/screenshot whose
    // body said exactly that, sending the reader to implement a fix already
    // three lines above the one they were reading.
    let put_failure = match &put {
        Ok(r) if r.status().is_success() => None,
        Ok(r) => Some(format!("PUT answered HTTP {}", r.status())),
        Err(e) => Some(format!("PUT failed: {e}")),
    };
    // AND THE FALLBACK ONLY RUNS FOR THE REASON IT EXISTS. It is here for
    // pre-111 Chrome, which accepts GET and refuses PUT. On anything newer GET
    // can NEVER succeed, so falling back on a TIMEOUT buys nothing and costs
    // the diagnosis: measured 2026-09-23, this endpoint's worst request took
    // 27.5s against a 5s PUT timeout, so a slow browser blew the PUT, GET was
    // refused instantly at the HTTP layer, and a timeout arrived wearing a verb
    // error. Reproduced against Chrome/153.0.8010.54: PUT 200, GET 405.
    //
    // 405/501 is Chrome SAYING it does not support the verb, which is the only
    // signal that the other verb might work. A connect error or a timeout says
    // nothing about verbs and is surfaced as itself.
    let put_refused_the_verb = matches!(
        &put,
        Ok(r) if matches!(
            r.status(),
            reqwest::StatusCode::METHOD_NOT_ALLOWED | reqwest::StatusCode::NOT_IMPLEMENTED
        )
    );
    let resp = match put {
        Ok(r) if r.status().is_success() => r,
        other => {
            if !put_refused_the_verb {
                // Report the PUT, not a GET that was never going to work.
                return match other {
                    Ok(r) => cdp_json(r, &format!("CDP /json/new on port {port} (PUT)")).await,
                    Err(e) => Err(anyhow::anyhow!(
                        "CDP /json/new on port {port}: PUT failed and amux did not fall back \
                         to GET, because Chrome did not refuse the VERB (a 405/501) — it \
                         failed to answer at all, and GET cannot fix that: {e}"
                    )),
                };
            }
            client
                .get(&endpoint)
                .timeout(std::time::Duration::from_secs(5))
                .send()
                .await?
        }
    };
    // The PUT's failure leads, because it is the one that explains why a
    // verb Chrome rejects was tried at all.
    let what = match &put_failure {
        Some(why) => format!("CDP /json/new on port {port} ({why}, so amux fell back to GET)"),
        None => format!("CDP /json/new on port {port}"),
    };
    cdp_json(resp, &what).await
}

/// Minimal query-encoding for the one place we build a query string by hand
/// (reqwest's `query()` would double-encode an already-composed URL value).
fn serde_urlencoded_url(url: &str) -> String {
    let mut out = String::from("url=");
    for b in url.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---- CDP WebSocket client (AMUX-2598 cutover) -----------------------------
//
// The driver verbs (/navigate /screenshot /state /action /inspect /search)
// used to proxy to the Python server's browser engine; they now speak the
// DevTools protocol directly to the Chrome THIS process launched via
// [`start`]: JSON-RPC over the page target's local ws:// endpoint. One
// connection per API call — the protocol is stateless at our grain — and the
// only cross-call state lives either in this process (the session→tab map)
// or in the PAGE itself as an injected shim (console/network capture,
// element index list), exactly like the Python implementation
// (`_BROWSER_CAPTURE_JS` / `window.__amux`), so a dropped connection loses
// nothing a re-run cannot rebuild.

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};

/// A WebSocket connection to one CDP target.
pub struct CdpClient {
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    next_id: u64,
    /// Iframe sessions attached so far, (sessionId, url). Chrome reports a
    /// frame's attachedToTarget once, on the first Target.setAutoAttach, so a
    /// second attach_frames on the same connection saw nothing and amux
    /// order's submit step found no payment frame after the fill (AF-1617).
    frames: Vec<(String, String)>,
    /// The URL this client connected to, so a caller can open a fresh
    /// connection to the same page (`reopen`).
    ws_url: String,
}

/// Fold this attach's events into the frames already attached on the
/// connection and return all of them: new iframes are added, detached ones
/// dropped, so a later caller sees every live frame (AF-1617).
fn merge_attached_frames(known: &mut Vec<(String, String)>, events: &[Value]) -> Vec<(String, String)> {
    for e in events {
        match e["method"].as_str() {
            Some("Target.attachedToTarget")
                if e.pointer("/params/targetInfo/type").and_then(Value::as_str) == Some("iframe") =>
            {
                if let Some(sid) = e.pointer("/params/sessionId").and_then(Value::as_str) {
                    let url = e.pointer("/params/targetInfo/url").and_then(Value::as_str).unwrap_or("").to_string();
                    known.retain(|(k, _)| k != sid);
                    known.push((sid.to_string(), url));
                }
            }
            Some("Target.detachedFromTarget") => {
                if let Some(sid) = e.pointer("/params/sessionId").and_then(Value::as_str) {
                    known.retain(|(k, _)| k != sid);
                }
            }
            _ => {}
        }
    }
    known.clone()
}

#[cfg(test)]
mod cookies_across_launch_tests {
    use super::*;

    /// #568: a launch that leaves the profile with fewer cookies than it
    /// started with is counted on stop; one that keeps them reports 0.
    #[test]
    fn a_stop_counts_the_cookies_a_launch_lost() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("p568");
        std::fs::create_dir_all(profile.join("Default")).unwrap();
        let conn = rusqlite::Connection::open(profile.join("Default").join("Cookies")).unwrap();
        conn.execute_batch("CREATE TABLE cookies (host_key TEXT, name TEXT);").unwrap();
        for i in 0..5 {
            conn.execute("INSERT INTO cookies VALUES ('.example.com', ?1)", [format!("c{i}")]).unwrap();
        }
        note_cookies_at_launch(&profile, true);
        conn.execute("DELETE FROM cookies WHERE name IN ('c0','c1','c2')", []).unwrap();
        assert_eq!(cookies_lost_since_launch("p568", &profile), Some(3));
        assert_eq!(cookies_lost_since_launch("p568", &profile), None, "one comparison per launch");
        note_cookies_at_launch(&profile, false);
        assert_eq!(cookies_lost_since_launch("p568", &profile), Some(0));
    }
}

#[cfg(test)]
mod attached_frames_tests {
    use super::*;

    /// AF-1617: the second attach on one connection gets no attachedToTarget
    /// for frames attached by the first, and must still return them.
    #[test]
    fn a_second_attach_still_returns_the_frames_the_first_attached() {
        let mut known = Vec::new();
        let first = vec![
            json!({"method": "Target.attachedToTarget", "params": {"sessionId": "S1",
                "targetInfo": {"type": "iframe", "url": "https://js.stripe.com/v3/elements-inner"}}}),
            json!({"method": "Target.attachedToTarget", "params": {"sessionId": "P1",
                "targetInfo": {"type": "page", "url": "https://x"}}}),
        ];
        assert_eq!(merge_attached_frames(&mut known, &first).len(), 1);
        let again = merge_attached_frames(&mut known, &[]);
        assert_eq!(again, vec![("S1".to_string(), "https://js.stripe.com/v3/elements-inner".to_string())]);
        let gone = vec![json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "S1"}})];
        assert!(merge_attached_frames(&mut known, &gone).is_empty(), "a detached frame is dropped");
    }
}

/// What to do with a CDP frame that will not parse (AMUX-4824).
#[derive(Debug, PartialEq, Eq)]
enum FrameVerdict {
    /// The frame carries OUR id, so the response we are waiting for is the
    /// damaged one. Fail now rather than waiting out the deadline.
    Ours,
    /// Another command's response, or an event, or unattributable. Not this
    /// call's problem; keep reading until the deadline.
    Skip,
}

impl CdpClient {
    /// HARD INVARIANT (owner directive, AMUX-2598): browser automation
    /// executes on the SERVER machine, never in a dashboard-viewing client's
    /// browser. This client therefore connects exclusively to LOOPBACK CDP
    /// endpoints — the Chrome this process spawned advertises exactly those —
    /// and refuses anything else, so no code path can quietly grow a remote
    /// browser dependency.
    /// A new connection to the same page. Its first Target.setAutoAttach
    /// reports every iframe as it is NOW, including one the page rebuilt after
    /// this client attached (Stripe re-mounts its card frame when the billing
    /// country is set; amux order's submit then saw no Subscribe, AF-1617).
    pub async fn reopen(&self) -> anyhow::Result<Self> {
        Self::connect(&self.ws_url).await
    }

    pub async fn connect(ws_url: &str) -> anyhow::Result<Self> {
        let host_ok = ws_url
            .strip_prefix("ws://")
            .and_then(|rest| rest.split('/').next())
            .map(|hp| {
                let host = hp.rsplit_once(':').map(|(h, _)| h).unwrap_or(hp);
                matches!(host, "127.0.0.1" | "localhost" | "[::1]")
            })
            .unwrap_or(false);
        if !host_ok {
            anyhow::bail!(
                "refusing non-loopback CDP endpoint {ws_url}: browser automation runs only \
                 against the server-machine Chrome this process launched"
            );
        }
        let (ws, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| anyhow::anyhow!("CDP websocket connect {ws_url}: {e}"))?;
        Ok(Self { ws, next_id: 0, frames: Vec::new(), ws_url: ws_url.to_string() })
    }

    /// Recover a CDP frame's `id` from text that does NOT parse as JSON (AMUX-4824).
    ///
    /// A truncated frame still carries its head, and CDP puts `"id":<n>` in the
    /// object's first field, so the id survives exactly the damage that makes the
    /// frame unparseable. That is the whole point: it answers "was this mine?" when
    /// the parser cannot.
    ///
    /// DELIBERATELY NOT A JSON PARSER. It scans for the first `"id":` and reads the
    /// digits after it. An EVENT has no `id` at all (it has `method`), so `None`
    /// means "not a response", which is already a reason to skip. A wrong answer
    /// here is bounded: attributing a frame to us that is not ours fails one call
    /// that would otherwise time out; failing to attribute ours turns a fast error
    /// into a deadline. Neither invents a result.
    fn cdp_frame_id_hint(text: &str) -> Option<u64> {
        // Only look at the head. A frame whose `id` is megabytes in is not a CDP
        // response, and scanning the whole of a large malformed payload for every
        // skipped frame is work with no answer at the end of it.
        let head = &text[..text.len().min(512)];
        let at = head.find("\"id\":")? + 5;
        let rest = head[at..].trim_start();
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    }

    /// The shipped decision, as a function so a test can drive it (AMUX-4824).
    ///
    /// Inline, this was a `match` arm inside the socket loop, and nothing but a
    /// live CDP connection could reach it. That is the same shape that let a
    /// deadline test pass against a rebuilt expression earlier today: a decision
    /// only exercised through machinery nobody can stand up in a test is a decision
    /// no mutation can reach.
    fn unparseable_frame_verdict(hint: Option<u64>, waiting_for: u64) -> FrameVerdict {
        match hint {
            Some(found) if found == waiting_for => FrameVerdict::Ours,
            // `None` is an EVENT (no id at all) or a frame damaged past
            // attribution. Both are skipped: claiming them would fail a call over
            // a message it never asked for, which is the defect this fixes.
            _ => FrameVerdict::Skip,
        }
    }

    /// One CDP command. Chrome interleaves EVENT messages on the same
    /// socket; anything without our id is skipped, and the deadline caps the
    /// whole exchange so a wedged page degrades to an error, not a hung
    /// handler. A CDP-level error surfaces with its message — never as an
    /// empty success.
    pub async fn call(
        &mut self,
        method: &str,
        params: Value,
        timeout: std::time::Duration,
    ) -> anyhow::Result<Value> {
        self.call_in(None, method, params, timeout, None).await
    }

    /// `call`, optionally inside a child session (a cross-origin iframe this
    /// socket attached to, see `attach_frames`), and optionally keeping the
    /// EVENTS that arrive while waiting instead of dropping them.
    pub async fn call_in(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: Value,
        timeout: std::time::Duration,
        mut events: Option<&mut Vec<Value>>,
    ) -> anyhow::Result<Value> {
        // A pop-up stops the page: nothing sent now would be answered.
        if let Some(dialog) = super::browser_keeper::dialog(&self.ws_url) {
            return Err(anyhow::Error::new(super::browser_keeper::DialogOpen { dialog, during: false }));
        }
        let ws_url = self.ws_url.clone();
        self.next_id += 1;
        let id = self.next_id;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(sid) = session {
            msg["sessionId"] = json!(sid);
        }
        let payload = msg.to_string();
        let fut = async {
            use tokio_tungstenite::tungstenite::Message;
            self.ws.send(Message::Text(payload)).await?;
            let mut skipped_unparseable = 0u32;
            loop {
                let Some(frame) = self.ws.next().await else {
                    anyhow::bail!(
                        "CDP websocket closed during {method} ({skipped_unparseable} unparseable \
                         frame(s) skipped)"
                    );
                };
                match frame? {
                    Message::Text(t) => {
                        // AN UNPARSEABLE FRAME IS ONLY FATAL IF IT IS OURS
                        // (AMUX-4824). Chrome interleaves EVENTS on this
                        // socket, and this used to parse every text frame
                        // before looking at the id, so a malformed event
                        // killed an unrelated command. The comment four lines
                        // below already says an id mismatch is "not ours, keep
                        // reading"; a frame that will not parse never reached
                        // that check.
                        //
                        // Observed: GET /api/browser/state answered 502 four
                        // times in 16s with "unexpected end of hex escape at
                        // line 1 column 2917" — serde's message for input that
                        // ENDS inside a \uXXXX, i.e. a truncated frame (a lone
                        // surrogate reports differently). Nothing distinguished
                        // "Chrome truncated OUR result" from "Chrome truncated
                        // some event we did not ask for".
                        let v: Value = match serde_json::from_str(&t) {
                            Ok(v) => v,
                            Err(e) => {
                                // Recover the id WITHOUT a full parse, so a
                                // malformed frame can still be attributed.
                                match Self::unparseable_frame_verdict(
                                    Self::cdp_frame_id_hint(&t),
                                    id,
                                ) {
                                    FrameVerdict::Ours => {
                                        return Err(anyhow::anyhow!(
                                            "CDP sent non-JSON during {method}: {e}                                              (frame {} bytes, id {id} matched ours)",
                                            t.len()
                                        ));
                                    }
                                    FrameVerdict::Skip => {
                                        // Not ours, or unattributable. Skipping
                                        // is what an id mismatch already does.
                                        // The deadline still bounds the loop, so
                                        // a truly lost response degrades to a
                                        // timeout rather than hanging.
                                        let hint = Self::cdp_frame_id_hint(&t);
                                        skipped_unparseable += 1;
                                        tracing::warn!(
                                            target: "amux::browser",
                                            verdict = "cdp_frame_unparseable",
                                            %method, error = %e, bytes = t.len(),
                                            id_hint = ?hint, waiting_for = id,
                                            measured = true, n_considered = 1,
                                            "skipped a CDP frame that is not valid JSON and is not                                              the response this call is waiting for"
                                        );
                                        continue;
                                    }
                                }
                            }
                        };
                        if v.get("id").and_then(Value::as_u64) == Some(id) {
                            if let Some(err) = v.get("error") {
                                anyhow::bail!(
                                    "CDP {method}: {}",
                                    err.get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("error")
                                );
                            }
                            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                        }
                        // No id match: a protocol event — not ours, keep reading.
                        if let Some(ev) = events.as_deref_mut() {
                            if v.get("method").is_some() {
                                ev.push(v);
                            }
                        }
                    }
                    Message::Close(_) => anyhow::bail!(
                        "CDP websocket closed during {method} ({skipped_unparseable} unparseable \
                         frame(s) skipped)"
                    ),
                    _ => {} // Ping/Pong/Binary: tungstenite answers pings itself.
                }
            }
        };
        // One opening while this waits ends the wait: the answer never comes.
        // The answer is looked at first, so a call that did finish says so.
        let fut = async {
            tokio::select! {
                biased;
                r = fut => r,
                dialog = super::browser_keeper::opened(&ws_url) =>
                    Err(anyhow::Error::new(super::browser_keeper::DialogOpen { dialog, during: true })),
            }
        };
        match tokio::time::timeout(timeout, fut).await {
            Ok(r) => r,
            // TYPED, not just a message (AMUX-3672). The API boundary maps a
            // timeout to 504 and a protocol error to 502, and it must decide
            // that from a TYPE rather than by matching this string — the wording
            // here would then be load-bearing for a status code, which is the
            // fragile coupling ethos rule 7 keeps producing.
            Err(_) => Err(anyhow::Error::new(CdpTimeout {
                method: method.to_string(),
                secs: timeout.as_secs(),
            })),
        }
    }

    /// Attach to the page's cross-origin iframes. Chrome runs each in its own
    /// process, so `Runtime.evaluate` on the page never reaches into one (a
    /// Stripe or Braintree card field). `Target.setAutoAttach` with `flatten`
    /// announces each existing one as `Target.attachedToTarget` on THIS socket;
    /// commands then go to it with its `sessionId` (`call_in`, `eval_in`).
    /// Returns (sessionId, url) per iframe. `settle` is how long to keep
    /// collecting announcements after Chrome acknowledges.
    pub async fn attach_frames(
        &mut self,
        settle: std::time::Duration,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let mut events = Vec::new();
        self.call_in(
            None,
            "Target.setAutoAttach",
            json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }),
            std::time::Duration::from_secs(10),
            Some(&mut events),
        )
        .await?;
        let deadline = tokio::time::Instant::now() + settle;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            use tokio_tungstenite::tungstenite::Message;
            match tokio::time::timeout(left, self.ws.next()).await {
                Ok(Some(Ok(Message::Text(t)))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&t) {
                        if v.get("method").is_some() {
                            events.push(v);
                        }
                    }
                }
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(e))) => return Err(e.into()),
                Ok(None) => anyhow::bail!("CDP websocket closed while attaching frames"),
                Err(_) => break,
            }
        }
        Ok(merge_attached_frames(&mut self.frames, &events))
    }

    /// Runtime.evaluate with by-value results. A page exception is an ERROR
    /// carrying the page's own description, never a silent null — an eval
    /// that cannot fail reads as "the page had no answer" (ethos rule 7).
    pub async fn eval(&mut self, expr: &str, timeout_s: u64) -> anyhow::Result<Value> {
        self.eval_session(None, expr, timeout_s, false).await
    }

    /// `eval` for a script that clicks. Chrome blocks a window opened by a
    /// script no person set off, so a "Sign in with…" button clicked by its
    /// selector did nothing and still answered ok (measured 2026-12-25).
    async fn eval_click(&mut self, expr: &str, timeout_s: u64) -> anyhow::Result<Value> {
        self.eval_session(None, expr, timeout_s, true).await
    }

    /// `eval` inside an attached iframe (`attach_frames`).
    pub async fn eval_in(&mut self, session: &str, expr: &str, timeout_s: u64) -> anyhow::Result<Value> {
        self.eval_session(Some(session), expr, timeout_s, false).await
    }

    async fn eval_session(&mut self, session: Option<&str>, expr: &str, timeout_s: u64, user_gesture: bool) -> anyhow::Result<Value> {
        let r = self
            .call_in(
                session,
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true, "awaitPromise": true, "userGesture": user_gesture }),
                std::time::Duration::from_secs(timeout_s),
                None,
            )
            .await?;
        if let Some(ex) = r.get("exceptionDetails") {
            let desc = ex
                .pointer("/exception/description")
                .and_then(Value::as_str)
                .or_else(|| ex.get("text").and_then(Value::as_str))
                .unwrap_or("page threw");
            // Carried as a TYPE (AMUX-98), same technique as CdpTimeout right
            // below: a caller-supplied selector that is not valid CSS (e.g.
            // Playwright-style `text=...` syntax reaching a native
            // `document.querySelector`) throws HERE, inside the page — the
            // caller's mistake, not amux's. Every OTHER caller of `eval()`
            // (click_selector, the "wait" selector probe, ...) used to
            // propagate this as a bare anyhow error indistinguishable from a
            // real transport failure, so the API boundary answered 502 for a
            // malformed selector — "amux is broken" for what was actually a
            // well-formed refusal. Message text is UNCHANGED ("eval: {desc}"),
            // only the type changed, so this is not a wire-format break.
            return Err(anyhow::Error::new(PageException(desc.to_string())));
        }
        Ok(r.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }
}

// ---- driver session → tab resolution --------------------------------------

/// Which CDP page tab each amux browser-session name operates on, inside the
/// one Chrome this server launched. AC-293's resolution order (explicit →
/// X-Amux-Session → "amux") happens in the API layer; this map is keyed by
/// the RESOLVED name. Two sessions never silently share a tab: an unbound
/// session binds only to a tab no OTHER session claims (the AC-293 incident
/// was two lanes driving one browser and diagnosing each other's pages).
pub static NATIVE_TARGETS: LazyLock<Mutex<std::collections::HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Why a driver verb cannot run. `NotRunning` is the caller's fixable state
/// (the API answers 409 + a pointer at /start); `Cdp` is the browser
/// misbehaving (502).
#[derive(Debug)]
pub enum DriverError {
    NotRunning,
    Cdp(anyhow::Error),
}

/// A CDP call that never answered (AMUX-3672).
///
/// Carried as a TYPE so the API boundary can answer 504 Gateway Timeout instead
/// of 502 Bad Gateway. Both used to be `Cdp`, so both became 502 — and
/// `/api/logs/analyze` groups by (status, method, target), which folded "the
/// browser is WEDGED" and "the browser REJECTED our call" into one group. Two
/// different faults, one row, and only the error body told them apart.
///
/// That is what made the 2026-08-24 15:57 report need its card body to diagnose:
/// `Emulation.setDeviceMetricsOverride timed out after 10s` was a symptom of
/// five Chromes contending one profile (AMUX-3674), and nothing in the log
/// grouping could have said "this one is a hang".
#[derive(Debug)]
pub struct CdpTimeout {
    pub method: String,
    pub secs: u64,
}

impl std::fmt::Display for CdpTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Unchanged wording: it is what the existing card bodies and the
        // AMUX-3207 notes quote, and a status code no longer depends on it.
        write!(f, "CDP {} timed out after {}s", self.method, self.secs)
    }
}

impl std::error::Error for CdpTimeout {}

/// A page-side exception from `Runtime.evaluate` (AMUX-98) — the SCRIPT
/// threw, most commonly because a caller-supplied selector interpolated
/// into a `document.querySelector(...)` call is not valid CSS (e.g. a
/// Playwright-style `text=...` selector, which native `querySelector` does
/// not understand and rejects with a `SyntaxError`). This is the caller's
/// mistake, same class as the NOELEMENT/NOTVISIBLE/STALE sentinels
/// `click_outcome` already maps to 400 — it just arrives as an exception
/// instead of a benign string return, because the malformed selector fails
/// before the click JS's own logic ever runs.
///
/// Carried as a TYPE, same technique as [`CdpTimeout`] right above (and for
/// the identical reason, AMUX-3672): the API boundary decides the status
/// code from the error's TYPE, never by matching its message text, so a
/// future rewording can't silently flip a 400 into a 502.
#[derive(Debug)]
pub struct PageException(pub String);

impl std::fmt::Display for PageException {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Unchanged wording ("eval: {desc}") from the old bail!() this
        // replaced — callers and tests that match on the message see no
        // difference; only the type is now inspectable.
        write!(f, "eval: {}", self.0)
    }
}

impl std::error::Error for PageException {}

/// The launch was DELEGATED, not broken: a Chrome already holding this
/// `--user-data-dir` accepted the URL and the new process exited 0 before CDP
/// bound. The caller can resolve it (stop the holder, or just retry), which is
/// the same class `DriverError::NotRunning` already answers 409 for.
///
/// TYPED FOR THE SAME REASON `PageException` IS (AF-381). `api/browser.rs`'s
/// `start` maps every `Err` to 502, so this arrived as "the upstream is broken,
/// your request was fine" while its own hint told the caller to go and fix it —
/// and a client that retries on 5xx retries a conflict that will not clear
/// itself. `cdp_status`'s rule applies verbatim: decide on the TYPE, never by
/// matching the message, or the status breaks the first time someone rephrases
/// the hint.
///
/// Display reproduces the `bail!()` string it replaces EXACTLY, so nothing that
/// quotes the message sees a difference; only the type is now inspectable.
#[derive(Debug)]
pub struct ProfileDelegated(pub String);

impl std::fmt::Display for ProfileDelegated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ProfileDelegated {}

/// A live, non-amux Chrome owns the user-data-dir needed for this profile.
///
/// Typed so the API can return a structured, non-retryable 409 without
/// message matching. Unlike [`ProfileDelegated`], this is detected BEFORE a
/// Chrome process is spawned, so `spawned:false` is a fact the caller can use.
#[derive(Debug)]
pub struct ExternalProfileInUse {
    pub profile: String,
    pub user_data_dir: PathBuf,
    pub owner_pid: u32,
}

impl std::fmt::Display for ExternalProfileInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Chrome profile {:?} uses the human Chrome data directory {}, which is already \
             locked by live process {}. amux did not launch Chrome: Chrome would hand the URL \
             to that existing window, and every retry would open another tab. Do not retry \
             while this 409 persists. Fully quit Chrome (all windows) and retry once, or \
             enable remote debugging at chrome://inspect/#remote-debugging and use \
             /chrome-cdp to drive the live browser.",
            self.profile,
            self.user_data_dir.display(),
            self.owner_pid
        )
    }
}

impl std::error::Error for ExternalProfileInUse {}

/// The request named a Chrome profile that has no directory to import.
///
/// AMUX-4638: this left `start` as a 502, so a caller's typo reached every 5xx
/// sweep as an upstream fault and was filed three times (AMUX-4431, AMUX-4509,
/// AMUX-4638). Typed so the API answers 404 on the TYPE, the rule
/// [`ProfileDelegated`] follows. Display reproduces the `bail!()` string it
/// replaces exactly, so anything quoting the message sees no difference.
#[derive(Debug)]
pub struct ProfileMissing {
    pub profile: String,
    pub source: PathBuf,
}

impl std::fmt::Display for ProfileMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Chrome profile {:?} does not exist at {}; create an amux profile with POST \
             /api/browser/profile/create instead",
            self.profile,
            self.source.display()
        )
    }
}

impl std::error::Error for ProfileMissing {}

/// Is a Chrome that exited BEFORE CDP bound the delegation signature?
///
/// Exit 0 means it handed its URL to an instance already holding the profile
/// and quit cleanly; any other code means the launch genuinely failed. One line,
/// extracted only so it can be PINNED: mutating the construction site to never
/// build `ProfileDelegated` survived the whole suite, because the classifier had
/// a test and the decision feeding it did not (AF-381, and the same seam class
/// as AF-438). The launch loop needs a real Chrome to exercise; this does not.
pub fn is_delegation_exit(status: &std::process::ExitStatus) -> bool {
    status.success()
}

/// Which KIND of death a Chrome that never reached CDP suffered (AMUX-4939).
///
/// Extracted for the same reason `describe_cdp_probe` and `is_delegation_exit`
/// are: the distinction is the one an investigator acts on, and pinning it must
/// not require spawning a Chrome that dies on cue.
///
/// The split is between causes that need OPPOSITE responses. `killed_by_signal`
/// is somebody else killing Chrome, so the thing to go read is the host: the
/// 2026-09-22 specimen was macOS `amfid` failing code-signature validation at
/// exec ~370ms in, hours after a Chrome self-update, and no amux change would
/// have prevented it. `exited_nonzero` is Chrome itself refusing what amux
/// asked for, which IS amux's to fix. Grouping both under one "launch failed"
/// counter sends every reader to the wrong half of that.
///
/// Exit 0 never reaches here: `is_delegation_exit` consumes it upstream, so
/// `exited_nonzero` is accurate at the only call site.
pub fn classify_launch_death(status: &std::process::ExitStatus) -> &'static str {
    if std::os::unix::process::ExitStatusExt::signal(status).is_some() {
        "killed_by_signal"
    } else {
        "exited_nonzero"
    }
}

impl From<anyhow::Error> for DriverError {
    fn from(e: anyhow::Error) -> Self {
        DriverError::Cdp(e)
    }
}

/// The resolved page a driver verb runs against.
pub struct DriverPage {
    pub cdp_port: u16,
    pub target_id: String,
    pub ws_url: String,
    pub url: String,
    pub title: String,
}

/// Resolve the page for a session: its bound tab if still alive, else the
/// first live page tab no other session claims (bound as a side effect),
/// else a fresh tab on `create_url` (default about:blank). The port comes
/// from [`RUNNING`] only — verbs NEVER attach to a browser this process did
/// not launch (a human's Chrome is not ours to drive).
pub async fn resolve_page(
    session: &str,
    create_url: Option<&str>,
) -> Result<DriverPage, DriverError> {
    resolve_page_avoiding(session, create_url, None).await
}

/// How many times a bound target was abandoned because its socket would not
/// open (AMUX-3708). Read by `GET /api/browser/status`.
pub static STALE_BINDING_RECOVERIES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The registry row for a CDP port: (profile, started_by, pid).
///
/// READS THE STRUCT BY FIELD NAME, deliberately, rather than going through
/// `running_all()`. That helper returns a positional tuple which peers widen as
/// the reaper grows — it gained a sixth element on 2026-08-30, mid-edit, and
/// every destructuring call site broke at once for a field none of them wanted.
/// Naming the three fields this path actually needs makes the next widening a
/// non-event here.
fn registry_row_for_port(port: u16) -> Option<(String, String, u32)> {
    RUNNING
        .lock()
        .expect("browser registry poisoned")
        .values()
        .find(|r| r.cdp_port == port)
        .map(|r| (r.profile.clone(), r.started_by.clone(), r.pid))
}

/// How many times a verb found the registry naming a browser whose PROCESS is
/// gone (AMUX-3886). Read by `GET /api/browser/status`.
/// How many times a verb found a browser ALIVE but wedged (its CDP port stopped
/// answering) and stopped it so the next verb has a clean state (AMUX-5021).
///
/// Deliberately NOT folded into `DEAD_BROWSER_RECOVERIES`: that one counts
/// browsers whose PROCESS was gone, and a wedged browser's process is running.
/// AMUX-3886 exists to tell those two apart, so one counter for both would
/// undo it exactly where a reader looks to check.
pub static WEDGED_BROWSER_RECOVERIES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub static DEAD_BROWSER_RECOVERIES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Is `pid` a currently-live process? `kill(pid, 0)` sends no signal but
/// performs the existence+permission check — Ok/EPERM means alive, ESRCH means
/// gone.
fn checked_process_id(pid: u32) -> Option<i32> {
    let pid = i32::try_from(pid).ok()?;
    (pid > 1).then_some(pid)
}

fn persisted_process_id(v: &serde_json::Value) -> Option<u32> {
    let raw = v.get("pid")?.as_u64()?;
    let pid = u32::try_from(raw).ok()?;
    checked_process_id(pid)?;
    Some(pid)
}

/// Construct arguments that can signal one process, never a POSIX process-group
/// sentinel. `None` means the caller MUST return before spawning `/bin/kill`.
///
/// The WARN is the two-fix signal for the CI-killing ATE-44 failure: the next
/// malformed persisted pid or unsafe test sentinel is visible in the normal
/// server log instead of being parsed by an external utility and broadcast.
fn checked_kill_args(
    pid: u32,
    signal: &'static str,
    operation: &'static str,
) -> Option<[String; 2]> {
    let Some(pid) = checked_process_id(pid) else {
        tracing::warn!(
            pid,
            signal,
            operation,
            verdict = "invalid_process_id_refused",
            "browser: refused to signal an unsafe process id; no OS signal was sent"
        );
        return None;
    };
    Some([signal.to_string(), pid.to_string()])
}

#[cfg(test)]
tokio::task_local! {
    static TEST_KILL_COMMANDS: std::cell::RefCell<Vec<[String; 2]>>;
}

/// The only external-signal launch point. Invalid PIDs return before both the
/// test observer and `Command::new`, so the reaper regression can prove that
/// its unsigned sentinel never invoked kill at all.
async fn run_kill(
    pid: u32,
    signal: &'static str,
    operation: &'static str,
) -> Option<std::io::Result<std::process::ExitStatus>> {
    let args = checked_kill_args(pid, signal, operation)?;
    #[cfg(test)]
    let _ = TEST_KILL_COMMANDS.try_with(|commands| commands.borrow_mut().push(args.clone()));
    Some(
        tokio::process::Command::new("kill")
            .args(args)
            .status()
            .await,
    )
}

#[cfg(test)]
pub async fn test_with_kill_capture<F>(future: F) -> F::Output
where
    F: std::future::Future,
{
    TEST_KILL_COMMANDS
        .scope(std::cell::RefCell::new(Vec::new()), future)
        .await
}

#[cfg(test)]
pub fn test_kill_commands() -> Vec<[String; 2]> {
    TEST_KILL_COMMANDS
        .try_with(|commands| commands.borrow().clone())
        .unwrap_or_default()
}

#[cfg(test)]
pub async fn test_normal_pid_reaches_kill(pid: u32) -> bool {
    matches!(run_kill(pid, "-0", "normal pid control").await, Some(Ok(status)) if status.success())
}

fn pid_alive(pid: u32) -> bool {
    let Some(pid) = checked_process_id(pid) else {
        tracing::warn!(
            pid,
            signal = 0,
            operation = "browser liveness probe",
            verdict = "invalid_process_id_refused",
            "browser: refused to probe an unsafe process id; no OS signal was sent"
        );
        return false;
    };
    // Signal 0 performs the existence+permission check without affecting the
    // target. EPERM still proves the process exists.
    // SAFETY: `checked_process_id` admits only a positive non-special signed
    // pid, never 0 or -1, so this cannot target a process group.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// What a `/json/list` failure on a registered port MEANS. Pure on purpose.
///
/// PURE FOR THE SAME REASON AS `choose_target`. The effectful version has to
/// clear the registry, rewrite the running-file under `~/.amux` and record a
/// corpse; a test that drove it would reach the REAL `~/.amux` and could clear
/// a live lane's browser (AF-111 is exactly this hazard). Splitting the
/// decision out is what makes the check runnable in CI at all, rather than an
/// `#[ignore]`d live test that never fails because it never executes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CdpListVerdict {
    /// The registry no longer names this port — a stop raced us. Nothing to
    /// clear, no pid to judge; report the CDP fault with its cause.
    Unregistered,
    /// The process is ALIVE and its CDP port did not answer: wedged or
    /// refusing, not gone. A real 502, and the pid is what makes it diagnosable.
    Wedged { pid: u32, profile: String },
    /// The process is GONE while the registry still named it. The caller's
    /// fixable state, not amux failing.
    Gone {
        pid: u32,
        profile: String,
        started_by: String,
    },
}

/// The rule, separated from its side effects. `entry` is the registry row for
/// the port (profile, started_by, pid), `alive` its `kill -0` result.
pub(crate) fn classify_cdp_list_failure(
    entry: Option<(String, String, u32)>,
    alive: bool,
) -> CdpListVerdict {
    match entry {
        None => CdpListVerdict::Unregistered,
        Some((profile, _, pid)) if alive => CdpListVerdict::Wedged { pid, profile },
        Some((profile, started_by, pid)) => CdpListVerdict::Gone {
            pid,
            profile,
            started_by,
        },
    }
}

/// `/json/list` failed on a port the registry says is ours. SAY WHICH FAULT
/// THIS IS before handing it back.
///
/// AMUX-3886. Two 502s from `general-canvas-apps` on 2026-08-29 carried
/// `error sending request for url (http://127.0.0.1:49731/json/list)` and
/// nothing else, and the server log had NO line for either — the whole
/// `cdp_list` failure path was silent. Three different faults reach this point
/// and the old code could not tell them apart, because the one string it
/// produced is identical for a refused connect, a DNS failure and a timeout.
///
/// A GONE process must not wear a 5xx: that is the caller's fixable state
/// (start a browser), which is the card's own instruction — "if this is really
/// a refusal, the fix is the STATUS CODE, not the caller". The corpse is
/// recorded exactly as `adopt_one` records it, and the registry cleared, so the
/// next verb says `NotRunning` instead of retrying a dead port.
///
/// The exit monitor polls every 5s and would eventually notice a dead pid; this
/// runs on the REQUEST, so the caller that hits the gap gets the answer rather
/// than a 502 that reads as a mystery.
async fn cdp_list_failure(session: &str, port: u16, e: anyhow::Error) -> DriverError {
    let entry = registry_row_for_port(port);
    let alive = entry.as_ref().is_some_and(|(_, _, pid)| pid_alive(*pid));
    match classify_cdp_list_failure(entry, alive) {
        CdpListVerdict::Unregistered => {
            tracing::warn!(
                session, port, cause = %format!("{e:#}"),
                "browser: /json/list failed on a port no longer in the registry (AMUX-3886)"
            );
            DriverError::Cdp(e)
        }
        CdpListVerdict::Wedged { pid, profile } => {
            // RECOVER IT INSTEAD OF INSTRUCTING A HUMAN TO (AMUX-5021).
            //
            // AMUX-3886 got the DIAGNOSIS right and stopped one step short of
            // the fix. The `Gone` arm below already self-heals: it records the
            // corpse, clears the registry and answers with the fixable state.
            // This arm returned a 502 whose body told the operator to run the
            // two verbs amux itself owns — "POST /api/browser/stop then
            // /api/browser/start to replace it".
            //
            // CLAUDE.md's standing harness rule is explicit about that shape:
            // "if normal project or worker progress needs a manual override,
            // restart, retry ... treat that need as an Amux defect. Implement
            // bounded, logged discovery and recovery."
            //
            // Measured: 3 of 872 requests to /api/browser/screenshot (0.34%),
            // all inside one 90-second window on 2026-09-23. The first waited
            // 27,491 ms before giving up; the next two failed in 18 ms and
            // 62 ms. So the caller already tolerates a long wait here, and
            // `stop_profile_as_reason` is bounded: SIGTERM, then SIGKILL after
            // an 8s budget.
            //
            // SIGTERM FIRST MATTERS and is why this reuses the stop path rather
            // than killing directly — TERM is the signal Chrome flushes
            // Cookies and Local Storage on, so a logged-in profile survives the
            // recovery. SIGKILL is precisely what loses them.
            //
            // It does NOT restart. The `Gone` arm does not either, and starting
            // a browser has side effects (a profile lock, a window) that belong
            // to whoever asked for one. The caller gets `NotRunning`, which is
            // the same fixable state a dead browser produces, and `start` is
            // theirs to call.
            tracing::warn!(
                session, port, pid, profile, cause = %format!("{e:#}"),
                verdict = "browser_wedged_recovered",
                "browser: Chrome is ALIVE but its CDP port did not answer — wedged or refusing, \
                 not gone. Stopping it so the next verb has a clean state instead of returning \
                 a 502 that asks a human to do it (AMUX-5021, was AMUX-3886)"
            );
            let report = stop_profile_as_reason(
                &amux_home(),
                &profile,
                "amux:wedged-cdp-recovery",
                "CDP port stopped answering /json/list while the process was alive",
            )
            .await;
            tracing::info!(
                session, port, pid, profile,
                stopped = report.stopped,
                verdict = "browser_wedged_recovered",
                measured = true,
                "browser: wedged Chrome stopped; the caller gets NotRunning and may start a \
                 replacement"
            );
            NATIVE_TARGETS
                .lock()
                .expect("native targets poisoned")
                .remove(session);
            // A SEPARATE COUNTER, because reusing the existing one would make it
            // lie. `DEAD_BROWSER_RECOVERIES` is documented as "how many times a
            // verb found the registry naming a browser whose PROCESS is gone".
            // A wedged browser's process is emphatically NOT gone — that is the
            // whole distinction AMUX-3886 drew, and folding the two together
            // would erase it in the one place someone reads to check.
            WEDGED_BROWSER_RECOVERIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            DriverError::NotRunning
        }
        CdpListVerdict::Gone {
            pid,
            profile,
            started_by,
        } => {
            tracing::warn!(
                session, port, pid, profile, started_by = %started_by, cause = %format!("{e:#}"),
                "browser: the registry named a browser whose PROCESS IS GONE — recording \
                 last_exit, clearing the registry, and answering the caller with the fixable \
                 state instead of a 502 (AMUX-3886)"
            );
            *LAST_EXIT.lock().expect("last-exit poisoned") = Some(serde_json::json!({
                "ts": chrono::Utc::now().timestamp(),
                "reason": "found dead on a verb (the registry still named it; CDP and the pid are both gone)",
                "profile": profile,
                "pid": pid,
                "started_by": started_by,
                "code": serde_json::Value::Null,
                "signal": serde_json::Value::Null,
            }));
            RUNNING
                .lock()
                .expect("browser registry poisoned")
                .remove(&profile);
            NATIVE_TARGETS
                .lock()
                .expect("native targets poisoned")
                .remove(session);
            clear_running_for(&amux_home(), &profile);
            DEAD_BROWSER_RECOVERIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            DriverError::NotRunning
        }
    }
}

#[cfg(test)]
mod cdp_list_failure_tests {
    use super::*;

    /// AMUX-5021. A WEDGED browser must be RECOVERED, not reported with
    /// instructions for a human.
    ///
    /// `Gone` already self-heals — records the corpse, clears the registry,
    /// answers `NotRunning`. `Wedged` returned a 502 whose body said "POST
    /// /api/browser/stop then /api/browser/start to replace it", two verbs
    /// amux owns. CLAUDE.md's standing harness rule calls that an amux defect.
    ///
    /// A SOURCE GUARD, and the reason is worth stating rather than hiding.
    /// Driving this end to end needs a registry entry whose pid is ALIVE, and
    /// the recovery then kills it — so the test would have to spawn a real
    /// child. That part is fine. What is not: `cdp_list_failure` calls
    /// `amux_home()` directly, `amux_home` reads process env, and this
    /// codebase's own config.rs warns that an env-mutating test races every
    /// other test that reads a home. So the recovery would run against the
    /// LIVE `~/.amux` and rewrite `browser-running.json` from a unit test.
    /// The wiring is what regresses here; the decision it depends on
    /// (`classify_cdp_list_failure`) is pure and tested separately.
    #[test]
    fn a_wedged_browser_is_recovered_rather_than_handed_back_as_a_502() {
        let src = include_str!("browser.rs");
        let at = src
            .find("CdpListVerdict::Wedged { pid, profile } =>")
            .expect("the Wedged arm is gone; this guard has lost its subject");
        let end = src[at..]
            .find("CdpListVerdict::Gone {")
            .map(|i| at + i)
            .expect("the Gone arm follows Wedged; the match shape changed");
        let arm = &src[at..end];

        assert!(
            arm.contains("stop_profile_as_reason("),
            "the Wedged arm no longer stops the wedged browser, so the caller is \
             back to being told to do it by hand:\n{arm}"
        );
        assert!(
            arm.contains("DriverError::NotRunning"),
            "the Wedged arm must answer with the FIXABLE state, the way Gone does, \
             rather than a 5xx:\n{arm}"
        );
        // NEGATIVES SEARCH THE CODE, NOT THE COMMENTS.
        //
        // A negative assertion over `include_str!` finds the arm's own prose.
        // Building the needle with `format!` was my first fix and it is not
        // enough: the phrase this arm must no longer EMIT is quoted in the
        // comment explaining why it no longer emits it, so the literal is in
        // the file whatever the test does. Stripping `//` lines fixes the class
        // rather than the instance, and every negative below is over `code`.
        //
        // Fifth self-matching check in one session. The tell was never care; it
        // was the result disagreeing with what I expected to have exercised.
        let code: String = arm
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !code.contains("libc::kill("),
            "the Wedged arm kills directly; going through the stop path is what \
             gives Chrome a TERM to flush cookies on:\n{code}"
        );
        assert!(
            !code.contains("POST /api/browser/stop then"),
            "the Wedged arm still tells the operator to run the verbs amux just \
             ran:\n{code}"
        );
        // The positives must hold over the CODE too, or stripping comments could
        // hide a regression where the call survives only in prose.
        assert!(code.contains("stop_profile_as_reason("), "{code}");
        assert!(code.contains("DriverError::NotRunning"), "{code}");
    }

    /// THE DEFECT AMUX-3886 IS ABOUT, pinned against a real socket.
    ///
    /// `to_string()` on the error `cdp_list` returns prints the outermost frame
    /// only. That frame names the URL and NOTHING about the fault, so a refused
    /// connect, a DNS failure and a timeout all render as the same bytes — which
    /// is why two 502s on 2026-08-29 were undiagnosable four hours later.
    ///
    /// Asserts BOTH directions on purpose. Without the negative arm this test
    /// would still pass if `{:#}` silently started behaving like `{}`, and the
    /// whole fix would be gone with the check still green.
    #[tokio::test]
    async fn cdp_list_error_keeps_its_cause_only_in_the_alternate_form() {
        // Bind then drop, so the port is certainly closed and the connect is
        // REFUSED rather than timing out (the 2026-08-29 samples answered in
        // ~1ms, which is a refusal, not the 3s timeout).
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().expect("addr").port();
        drop(l);

        let e = cdp_list(port).await.expect_err("a closed port must fail");
        let plain = e.to_string();
        let with_cause = format!("{e:#}");

        assert!(
            !plain.to_lowercase().contains("refused"),
            "the CONTROL has stopped holding: `to_string()` now carries the cause, so this test \
             no longer proves anything. Got: {plain}"
        );
        assert!(
            with_cause.to_lowercase().contains("refused"),
            "the alternate form must carry the cause that separates a refusal from a timeout. \
             Got: {with_cause}"
        );
        assert!(
            with_cause.len() > plain.len(),
            "cause chain must ADD to the message: plain={plain:?} alt={with_cause:?}"
        );
    }

    /// A GONE process is the caller's fixable state, not amux failing.
    #[test]
    fn a_gone_process_is_not_running_and_a_live_one_is_wedged() {
        let entry = || Some(("default".to_string(), "some-lane".to_string(), 4242u32));

        assert_eq!(
            classify_cdp_list_failure(entry(), false),
            CdpListVerdict::Gone {
                pid: 4242,
                profile: "default".into(),
                started_by: "some-lane".into()
            },
            "pid gone => the registry is stale; the caller can fix it by starting a browser"
        );
        // CONTROL: same registry row, live pid. A change that answered `Gone`
        // for everything would pass the assertion above and clear a HEALTHY
        // browser out from under its owner.
        assert_eq!(
            classify_cdp_list_failure(entry(), true),
            CdpListVerdict::Wedged {
                pid: 4242,
                profile: "default".into()
            },
            "a live pid must never be swept as a corpse"
        );
        // A stop that raced us leaves no row to judge.
        assert_eq!(
            classify_cdp_list_failure(None, false),
            CdpListVerdict::Unregistered
        );
        assert_eq!(
            classify_cdp_list_failure(None, true),
            CdpListVerdict::Unregistered
        );
    }

    /// `pid_alive` must actually discriminate, or the classifier above is fed a
    /// constant and every arm of it is decoration.
    #[test]
    fn pid_alive_separates_this_process_from_a_reaped_one() {
        assert!(
            pid_alive(std::process::id()),
            "this very process must read as alive"
        );
        // A child we spawn and reap: its pid is genuinely gone, and unlike a
        // made-up number it cannot accidentally belong to something else.
        let mut c = std::process::Command::new("true").spawn().expect("spawn");
        let pid = c.id();
        c.wait().expect("wait");
        assert!(
            !pid_alive(pid),
            "a reaped child (pid {pid}) must read as gone"
        );
    }

    /// The exact Linux runner-kill boundary from ATE-44. procps accepted
    /// 4294967295 and passed it to the signed pid API as -1, which means every
    /// signalable process except the caller. Keep both group sentinels out while
    /// proving an ordinary positive process id still passes.
    #[test]
    fn process_id_validation_rejects_group_sentinels_and_unsigned_wrap() {
        for invalid in [0, 1, (i32::MAX as u32) + 1, u32::MAX] {
            assert_eq!(
                checked_process_id(invalid),
                None,
                "accepted invalid pid {invalid}"
            );
            assert_eq!(
                checked_kill_args(invalid, "-TERM", "test"),
                None,
                "pid {invalid} reached /bin/kill argument construction"
            );
        }
        assert_eq!(
            checked_process_id(2),
            Some(2),
            "ordinary positive pid must remain valid"
        );
        assert_eq!(
            checked_kill_args(42, "-TERM", "test"),
            Some(["-TERM".to_string(), "42".to_string()]),
            "a normal pid must still reach the one-process signal path"
        );
        assert_eq!(
            checked_process_id(i32::MAX as u32),
            Some(i32::MAX),
            "the top of the signed pid range is still one process, not a group"
        );
    }

    #[test]
    fn persisted_state_cannot_create_a_running_browser_with_an_unsafe_pid() {
        for invalid in [
            serde_json::json!({"pid": 0}),
            serde_json::json!({"pid": 1}),
            serde_json::json!({"pid": (i32::MAX as u64) + 1}),
            serde_json::json!({"pid": u32::MAX}),
            serde_json::json!({"pid": u64::MAX}),
            serde_json::json!({"pid": "42"}),
        ] {
            assert_eq!(persisted_process_id(&invalid), None, "accepted {invalid}");
        }
        assert_eq!(
            persisted_process_id(&serde_json::json!({"pid": 42})),
            Some(42)
        );
    }
}

/// These maps are whole after every line that touches them, so a panic
/// elsewhere while one was held is no reason to lose the browser too.
fn whole<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The tab `session` is on, if it has one.
pub fn bound_tab(session: &str) -> Option<String> {
    joined_tab(session).or_else(|| whole(&NATIVE_TARGETS).get(session).cloned())
}

/// The pages open in the browser on this port.
pub async fn page_tabs(port: u16) -> anyhow::Result<Vec<Value>> {
    let v = cdp_list(port).await?;
    Ok(v.as_array().into_iter().flatten().filter(|t| t["type"] == "page").cloned().collect())
}

/// Put `session` on this tab of its browser.
pub fn bind_tab(session: &str, target_id: &str) {
    if let Some(j) = whole(&JOINED).get_mut(session) {
        j.tab = target_id.to_string();
    }
    whole(&NATIVE_TARGETS).insert(session.to_string(), target_id.to_string());
}

/// `resolve_page`, but refusing to hand back `avoid`.
///
/// AMUX-3708. The bound-tab branch below already falls through when the tab is
/// GONE from `/json/list`, which covers a closed or crashed tab. It does not
/// cover the state this card is about: a tab Chrome still LISTS whose renderer
/// is wedged, so the target resolves fine and the WebSocket connect is reset
/// without a closing handshake. Two 502s 40s apart on 2026-08-25 were exactly
/// that pair — `Page.captureScreenshot timed out after 30s` at 11:12:41 leaving
/// the tab wedged, then `Connection reset without closing handshake` in 24ms at
/// 11:13:21 when the next request resolved to the same still-listed target.
/// Recovery arrived at 11:13:25 only because Chrome had by then removed the
/// target, so the existing fall-through could finally see it. Every request in
/// that window 502s, and nothing shortens it.
///
/// `avoid` closes the window: the caller that just failed to open a socket
/// knows which target is bad, which is knowledge `/json/list` does not have.
/// The binding is dropped too, or the next call would resolve straight back to
/// it.
pub async fn resolve_page_avoiding(
    session: &str,
    create_url: Option<&str>,
    avoid: Option<&str>,
) -> Result<DriverPage, DriverError> {
    let Some(port) = port_for_session(session) else {
        return Err(DriverError::NotRunning);
    };
    let tabs_v = match cdp_list(port).await {
        Ok(v) => v,
        Err(e) => return Err(cdp_list_failure(session, port, e).await),
    };
    let empty = vec![];
    let tabs = tabs_v.as_array().unwrap_or(&empty);
    let page_of = |t: &Value| -> Option<DriverPage> {
        Some(DriverPage {
            cdp_port: port,
            target_id: t.get("id")?.as_str()?.to_string(),
            ws_url: t.get("webSocketDebuggerUrl")?.as_str()?.to_string(),
            url: t
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            title: t
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
    };
    let tab_id = |t: &Value| t.get("id").and_then(Value::as_str).map(str::to_string);

    // ON A WINDOW ITS PAGE OPENED (browser_windows). It keeps it, blank or not,
    // and when the window closes, as a sign-in's does, it is back on the page
    // that opened it. Before the joiner's rule, which would open a new tab.
    if let Some(on) = bound_tab(session).filter(|t| super::browser_windows::opened_by_a_page(t) && avoid != Some(t.as_str())) {
        let open: std::collections::HashSet<String> = tabs.iter().filter_map(tab_id).collect();
        let to = if open.contains(&on) { Some(on.clone()) } else { super::browser_windows::with(|w| w.back_from(&on, &open)) };
        if let Some(p) = to.and_then(|id| tabs.iter().find(|t| tab_id(t).as_deref() == Some(id.as_str())).and_then(page_of)) {
            if p.target_id != on {
                tracing::info!(session, from = %on, to = %p.target_id, measured = true, n_considered = 1,
                    verdict = "browser_window_closed_back", "the window this session was on closed; it is back on the page that opened it");
            }
            bind_tab(session, &p.target_id);
            return Ok(p);
        }
    }

    // A JOINER DRIVES ONLY ITS OWN TAB. Every other tab in the browser belongs
    // to the owner whether or not the owner has bound it, so the rebind rules
    // below (prefer a real page, take an unclaimed one) must never run for a
    // joiner. If its tab is gone or unreachable it gets a fresh one.
    if let Some(own) = joined_tab(session) {
        let alive = tabs
            .iter()
            .find(|t| tab_id(t).as_deref() == Some(own.as_str()))
            .and_then(page_of)
            .filter(|_| avoid != Some(own.as_str()));
        let p = match alive {
            Some(p) => p,
            None => {
                let t = cdp_new_tab(port, create_url.unwrap_or("about:blank")).await.map_err(DriverError::Cdp)?;
                let p = page_of(&t).ok_or_else(|| DriverError::Cdp(anyhow::anyhow!("CDP /json/new returned no webSocketDebuggerUrl: {t}")))?;
                if let Some(j) = JOINED.lock().expect("joined registry poisoned").get_mut(session) {
                    j.tab = p.target_id.clone();
                }
                tracing::warn!(session, old_tab = %own, new_tab = %p.target_id, measured = true, n_considered = 1,
                    verdict = "browser_join_tab_replaced", "a joined session's own tab was gone or unreachable; opened a new one rather than using the owner's");
                p
            }
        };
        NATIVE_TARGETS.lock().expect("native targets poisoned").insert(session.to_string(), p.target_id.clone());
        return Ok(p);
    }

    let (bound, claimed_by_others): (Option<String>, std::collections::HashSet<String>) = {
        let map = NATIVE_TARGETS.lock().expect("native targets poisoned");
        (
            map.get(session).cloned(),
            map.iter()
                .filter(|(k, _)| k.as_str() != session)
                .map(|(_, v)| v.clone())
                .collect(),
        )
    };
    // A window a peer's page opened is the peer's.
    let claimed_by_others = super::browser_windows::with(|w| w.with_theirs(&claimed_by_others));
    let (choice, binding_was_stale) =
        choose_target(tabs, bound.as_deref(), &claimed_by_others, avoid);
    if binding_was_stale {
        // The caller just failed to open a socket on this exact target, so the
        // binding is stale however healthy `/json/list` still claims it is. Drop
        // it here rather than at the call site: leaving it would make the very
        // next request resolve straight back to the tab we are abandoning.
        NATIVE_TARGETS
            .lock()
            .expect("native targets poisoned")
            .remove(session);
        STALE_BINDING_RECOVERIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!(
            "[browser] session {session:?} unbound from wedged target {}: Chrome still lists it \
             but its CDP socket would not open (AMUX-3708); rebinding",
            bound.as_deref().unwrap_or("?")
        );
    }
    match choice {
        TargetChoice::KeepBound(tid) | TargetChoice::Rebind(tid) => {
            if let Some(p) = tabs
                .iter()
                .find(|t| tab_id(t).as_deref() == Some(tid.as_str()))
                .and_then(page_of)
            {
                NATIVE_TARGETS
                    .lock()
                    .expect("native targets poisoned")
                    .insert(session.to_string(), p.target_id.clone());
                return Ok(p);
            }
            // Listed but missing a webSocketDebuggerUrl: fall through and open one.
        }
        TargetChoice::NewTab => {}
    }
    // Every page tab is claimed by another session (or none exist): open a
    // fresh one rather than hijacking a peer's tab.
    let t = cdp_new_tab(port, create_url.unwrap_or("about:blank"))
        .await
        .map_err(DriverError::Cdp)?;
    let p = page_of(&t).ok_or_else(|| {
        DriverError::Cdp(anyhow::anyhow!(
            "CDP /json/new returned no webSocketDebuggerUrl: {t}"
        ))
    })?;
    NATIVE_TARGETS
        .lock()
        .expect("native targets poisoned")
        .insert(session.to_string(), p.target_id.clone());
    Ok(p)
}

/// What `resolve_page_avoiding` should do, given only what Chrome listed and
/// what this process has bound.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TargetChoice {
    /// Reuse the session's existing binding.
    KeepBound(String),
    /// Bind the session to this listed tab.
    Rebind(String),
    /// Nothing usable is listed; open a fresh tab.
    NewTab,
}

/// The target-selection rule, separated from its side effects.
///
/// PURE ON PURPOSE (AMUX-3708). Every existing test of this area launches a
/// real Chrome and is `#[ignore]`d, so it never runs in CI — a live-only test
/// for this fix would be a check that cannot fail because it never executes,
/// which is the exact shape ethos rule 7 is about. Extracting the decision is
/// what makes the fix testable at all; unbinding, counting and opening tabs
/// stay in the caller.
///
/// Returns the choice and whether the session's binding was found STALE, i.e.
/// it names the target the caller has just proven unreachable.
pub(crate) fn choose_target(
    tabs: &[Value],
    bound: Option<&str>,
    claimed_by_others: &std::collections::HashSet<String>,
    avoid: Option<&str>,
) -> (TargetChoice, bool) {
    let id_of = |t: &Value| t.get("id").and_then(Value::as_str).map(str::to_string);
    let listed = |tid: &str| {
        tabs.iter()
            .any(|t| id_of(t).as_deref() == Some(tid) && t.get("webSocketDebuggerUrl").is_some())
    };
    let stale = bound.is_some() && bound == avoid;
    let blank_url = |u: &str| u.is_empty() || u == "about:blank" || u.starts_with("chrome://");
    let is_blank_tab = |tid: &str| {
        tabs.iter().any(|t| {
            id_of(t).as_deref() == Some(tid)
                && blank_url(t.get("url").and_then(Value::as_str).unwrap_or(""))
        })
    };
    let real_page_available = tabs.iter().any(|t| {
        t.get("type").and_then(Value::as_str) == Some("page")
            && t.get("webSocketDebuggerUrl").is_some()
            && !blank_url(t.get("url").and_then(Value::as_str).unwrap_or(""))
            && id_of(t).is_some_and(|id| !claimed_by_others.contains(&id))
            && (avoid.is_none() || id_of(t).as_deref() != avoid)
    });
    if let Some(tid) = bound {
        // A bound tab that is GONE from /json/list was already handled before
        // this card: it falls through and rebinds. The case this adds is a tab
        // still LISTED whose socket will not open, which /json/list reports
        // identically to a healthy one — only the failing caller knows.
        //
        // A BLANK BINDING DOES NOT SURVIVE A REAL PAGE (AMUX-3834, second pass).
        // The first fix taught the REBIND to prefer a real page, which stops the
        // drift happening — and does nothing for a session ALREADY stuck on a
        // blank tab, because a blank tab is listed and this arm kept it forever.
        // tailspin was right to walk back the fix: their binding was already
        // stuck, so preventing future drift could not help them, and I confirmed
        // it here — screenshot and eval BOTH returned about:blank on this
        // machine, agreeing with each other and both wrong.
        //
        // So: keep a blank binding only while there is nothing better. That
        // makes a stuck session self-heal on its next verb rather than needing a
        // navigate to break it out.
        if !stale && listed(tid) && !(is_blank_tab(tid) && real_page_available) {
            return (TargetChoice::KeepBound(tid.to_string()), false);
        }
    }
    // PREFER A REAL PAGE OVER A BLANK ONE (AMUX-3834, tailspin).
    //
    // This used to take the FIRST listed page, and `/json/list` order is
    // Chrome's, not ours. So when a bound tab died while a fresh `about:blank`
    // was open — a new-tab page, a popup, an opener Chrome spawned — the rebind
    // took the blank one, and because a blank tab IS listed the `KeepBound` arm
    // above then held the session there permanently. Screenshot and eval both
    // read that binding and both showed a blank page; only `navigate` escaped,
    // because it passes a URL and re-targets. That asymmetry is what made this
    // look like "screenshot resolves differently from action" when in fact every
    // verb shared one drifted binding.
    //
    // The cost of the old behaviour was not a blank screenshot. It was a
    // screenshot that LOOKS like evidence: tailspin cross-checked with eval
    // and caught it, and someone who did not would have concluded their UI
    // change did not render.
    //
    // A PREFERENCE, NOT A FILTER. If the only tab is blank, bind to it — the
    // alternative is opening tabs forever when blank is genuinely all there is.
    let is_blank = |t: &Value| {
        let u = t.get("url").and_then(Value::as_str).unwrap_or("");
        u.is_empty() || u == "about:blank" || u.starts_with("chrome://")
    };
    let usable = |t: &&Value| {
        t.get("type").and_then(Value::as_str) == Some("page")
            && id_of(t).is_some_and(|id| !claimed_by_others.contains(&id))
            // Never rebind to the target the caller just told us is
            // unreachable. Dropping the binding makes it "unclaimed", so
            // without this the rebind picks straight back up the tab we are
            // abandoning.
            && (avoid.is_none() || id_of(t).as_deref() != avoid)
            && t.get("webSocketDebuggerUrl").is_some()
    };
    let pick = tabs
        .iter()
        .find(|t| usable(t) && !is_blank(t))
        .or_else(|| tabs.iter().find(usable))
        .and_then(id_of);
    match pick {
        Some(tid) => (TargetChoice::Rebind(tid), stale),
        None => (TargetChoice::NewTab, stale),
    }
}

/// The browser `session` started MOST RECENTLY, for rule 1 below.
///
/// A lane can start more than one browser (a Console profile, then a NetSuite
/// profile). This used to take the FIRST match in HashMap order, which is
/// arbitrary: on 2026-10-06 a lane started `netsuite` and its very next
/// `eval` ran on the still-open `claude` profile's Console page. The lane's
/// latest `start` is the browser it means. Ties on the second-resolution
/// `started_at` break on pid. Ambiguity is logged so a sweep sees lanes
/// holding several browsers.
fn latest_started_by<'a>(
    g: &'a std::collections::HashMap<String, RunningBrowser>,
    session: &str,
) -> Option<&'a RunningBrowser> {
    if session.is_empty() {
        return None;
    }
    let mine: Vec<&RunningBrowser> = g.values().filter(|r| r.started_by == session).collect();
    if mine.len() > 1 {
        tracing::warn!(
            verdict = "session_owns_multiple_browsers",
            session,
            n = mine.len(),
            profiles = ?mine.iter().map(|r| r.profile.as_str()).collect::<Vec<_>>(),
            "a session started several browsers; driving the most recently started one"
        );
    }
    mine.into_iter().max_by_key(|r| (r.started_at, r.pid))
}

// ---- joining a running browser ---------------------------------------------
//
// One Chrome runs per profile. A second session wanting the same profile used
// to be refused with a 409, and the shared browser route then dropped to its
// CDP rung: a headless COPY of the human's Chrome profile, made once and never
// refreshed, so its sign-ins went stale (measured 2026-10-17: all 13 CDP
// routes in two days followed exactly that refusal). Joining gives the second
// session its own NEW tab in the running browser, which already holds the
// profile's live sign-ins. It never adopts the owner's tabs, never displaces
// the owner, and its stop closes only its own tab.

/// A session's join of a browser another session started.
#[derive(Clone, Debug)]
pub struct Join {
    pub profile: String,
    /// The tab this session opened. It is the ONLY tab a joiner drives and the
    /// only one its stop closes. The general resolver rebinds a blank binding
    /// to any unclaimed real page, and in a shared browser that is the
    /// owner's tab: measured 2026-10-17, a joined session navigated and then
    /// closed a tab it never opened while its own stayed on about:blank.
    pub tab: String,
    /// The pid of the browser joined. A join belongs to THAT browser: after it
    /// stops (or dies) a later start of the same profile is someone else's
    /// browser, and the stale join used to route the joiner into it and open a
    /// tab there (2026-11-06). 0 in old test fixtures matches any pid.
    pub pid: u32,
}

/// session -> its join.
pub static JOINED: LazyLock<Mutex<std::collections::HashMap<String, Join>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

fn joined_port(g: &std::collections::HashMap<String, RunningBrowser>, session: &str) -> Option<(u16, String)> {
    let (profile, pid) = JOINED.lock().expect("joined registry poisoned").get(session).map(|j| (j.profile.clone(), j.pid))?;
    let r = g.values().find(|r| r.profile == profile)?;
    if pid != 0 && r.pid != pid {
        JOINED.lock().expect("joined registry poisoned").remove(session);
        tracing::warn!(session, profile = %profile, joined_pid = pid, running_pid = r.pid, measured = true, n_considered = 1,
            verdict = "browser_join_stale_dropped", "the browser this session joined stopped; a later start of the profile is not its join");
        return None;
    }
    Some((r.cdp_port, r.profile.clone()))
}


/// Open a fresh tab for `session` in the browser already running `profile`
/// and bind the session to it. Errors when that profile is not running.
pub async fn join_running(session: &str, profile: &str, url: &str) -> Result<DriverPage, DriverError> {
    if session.trim().is_empty() {
        return Err(DriverError::Cdp(anyhow::anyhow!("joining a running browser needs an explicit session")));
    }
    let found = {
        let g = RUNNING.lock().expect("browser registry poisoned");
        g.values().find(|r| r.profile == profile).map(|r| (r.cdp_port, r.pid))
    };
    let Some((port, browser_pid)) = found else { return Err(DriverError::NotRunning) };
    let t = cdp_new_tab(port, if url.is_empty() { "about:blank" } else { url })
        .await
        .map_err(DriverError::Cdp)?;
    let target_id = t.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let ws_url = t.get("webSocketDebuggerUrl").and_then(Value::as_str).unwrap_or_default().to_string();
    if target_id.is_empty() || ws_url.is_empty() {
        return Err(DriverError::Cdp(anyhow::anyhow!("CDP /json/new returned no target: {t}")));
    }
    JOINED.lock().expect("joined registry poisoned")
        .insert(session.to_string(), Join { profile: profile.to_string(), tab: target_id.clone(), pid: browser_pid });
    // Joining IS a verb. Without this stamp a browser adopted long ago and joined
    // a moment ago still carried its old activity clock (2026-10-26: reaped 90s
    // after a join).
    touch_verb(profile);
    NATIVE_TARGETS.lock().expect("native targets poisoned").insert(session.to_string(), target_id.clone());
    tracing::info!(session, profile, cdp_port = port, target = %target_id, measured = true, n_considered = 1,
        verdict = "browser_joined", "a session joined the browser already running its profile, in its own tab");
    Ok(DriverPage { cdp_port: port, target_id, ws_url, url: url.to_string(), title: String::new() })
}

/// Every session currently joined to `profile`'s browser, sorted. The reaper
/// tells these as well as the owner when it releases the browser: a joiner is
/// driving a tab in it and is the session most likely to be mid-task.
pub fn joiners_of(profile: &str) -> Vec<String> {
    let mut v: Vec<String> = JOINED
        .lock()
        .expect("joined registry poisoned")
        .iter()
        .filter(|(_, j)| j.profile == profile)
        .map(|(s, _)| s.clone())
        .collect();
    v.sort();
    v
}

/// The profile `session` joined, if it is a joiner rather than an owner.
pub fn joined_profile(session: &str) -> Option<String> {
    JOINED.lock().expect("joined registry poisoned").get(session).map(|j| j.profile.clone())
}

/// The tab `session` opened by joining, if it is a joiner.
pub fn joined_tab(session: &str) -> Option<String> {
    JOINED.lock().expect("joined registry poisoned").get(session).map(|j| j.tab.clone())
}

/// Release a joined session: close ONLY its own tab and forget the join. The
/// browser and its owner's tabs keep running. Returns (profile, closed tab).
pub async fn leave_joined(session: &str) -> Option<(String, Option<String>)> {
    let Join { profile, tab, .. } = JOINED.lock().expect("joined registry poisoned").remove(session)?;
    NATIVE_TARGETS.lock().expect("native targets poisoned").remove(session);
    let target = Some(tab);
    let port = {
        let g = RUNNING.lock().expect("browser registry poisoned");
        g.values().find(|r| r.profile == profile).map(|r| r.cdp_port)
    };
    if let (Some(port), Some(t)) = (port, target.as_deref()) {
        // Its own tab, and the windows its pages opened.
        for id in super::browser_windows::with(|w| w.family(t)) {
            let closed = reqwest::Client::new()
                .put(format!("http://127.0.0.1:{port}/json/close/{id}"))
                .timeout(std::time::Duration::from_secs(5))
                .send()
                .await;
            if let Err(e) = closed {
                tracing::warn!(session, tab = %id, error = %e, measured = true, n_considered = 1, verdict = "browser_join_tab_not_closed",
                    "[browser] a tab of a session that left could not be closed");
            }
        }
    }
    tracing::info!(session, profile = %profile, target = target.as_deref().unwrap_or(""), measured = true, n_considered = 1,
        verdict = "browser_join_released", "a joined session closed its own tab; the shared browser keeps running");
    Some((profile, target))
}

/// WHICH BROWSER A SESSION MEANS (AMUX-3828).
///
/// 1. The one it STARTED. That is what a lane means by "my browser", and it is
///    what makes two workers on two profiles independent without either naming
///    a profile on every verb.
/// 2. Otherwise the one it JOINED: a browser another session started on the
///    profile it asked for, where it owns a tab of its own.
/// 3. Otherwise, if exactly one is running, that one — an unambiguous situation
///    should not require a parameter.
/// 4. Otherwise None. With several browsers and no claim on any of them, a
///    guess would drive somebody else's page; the caller must name a profile.
///
/// The owner's requirement is BOTH shapes: workers on DIFFERENT browsers are served
/// by (1), and workers SHARING one are served by (2) — the second worker did
/// not start it, exactly one is up, so it drives the same browser rather than
/// being refused.
pub fn port_for_session(session: &str) -> Option<u16> {
    let g = RUNNING.lock().expect("browser registry poisoned");
    if let Some(r) = latest_started_by(&g, session) {
        return Some(r.cdp_port);
    }
    if let Some((port, _)) = joined_port(&g, session) {
        return Some(port);
    }
    if g.len() == 1 {
        return g.values().next().map(|r| r.cdp_port);
    }
    None
}

/// The browser `session` started or joined, and nothing else: no fallback to
/// the only running browser. A card fill drives this (AF-1831): on 12-12 a
/// session with no browser of its own reached another session's live Stripe
/// checkout through that fallback, five seconds after that session's submit.
pub fn owned_port_for_session(session: &str) -> Option<u16> {
    let g = RUNNING.lock().expect("browser registry poisoned");
    latest_started_by(&g, session).map(|r| r.cdp_port).or_else(|| joined_port(&g, session).map(|(p, _)| p))
}

/// The PROFILE of the browser `port_for_session` would pick, by the same two
/// rules, so the profile-scope check (AMUX-5307) judges exactly the browser a
/// driver verb is about to drive.
pub fn profile_for_session(session: &str) -> Option<String> {
    let g = RUNNING.lock().expect("browser registry poisoned");
    if let Some(r) = latest_started_by(&g, session) {
        return Some(r.profile.clone());
    }
    if let Some((_, profile)) = joined_port(&g, session) {
        return Some(profile);
    }
    if g.len() == 1 {
        return g.values().next().map(|r| r.profile.clone());
    }
    None
}

/// Every running browser's CDP port.
pub fn all_ports() -> Vec<u16> {
    RUNNING
        .lock()
        .expect("browser registry poisoned")
        .values()
        .map(|r| r.cdp_port)
        .collect()
}

#[cfg(test)]
mod multi_browser_tests {
    use super::*;

    /// OWNER'S ACCEPTANCE CRITERION, 2026-08-28 12:50: "make sure multiple
    /// workers can use same and different browsers in amux that should be a
    /// test verified criteria."
    ///
    /// BOTH shapes, because they are different mechanisms:
    ///   DIFFERENT browsers — two profiles coexist in the registry, and each
    ///     worker's verbs resolve to its OWN browser. This is what the
    ///     single-slot registry made impossible.
    ///   SAME browser — a second worker that started nothing still resolves to
    ///     the running one, so two workers share it rather than one being
    ///     refused. That is the case the takeover refusal used to eat.
    ///
    /// Uses the registry seam rather than launching Chrome: the property under
    /// test is the SELECTION rule, and a test that needed two real Chromes
    /// would not run in CI.
    /// ONE TEST, NOT TWO, DELIBERATELY. `RUNNING` is process-global, so two
    /// #[test] fns exercising it run concurrently under the default harness and
    /// clobber each other's seeds — which is exactly how the first draft of
    /// this failed: "two profiles must coexist" saw three, and "a profile is a
    /// slot" saw a neighbour's entry. Serial by construction beats a flake.
    ///
    /// THAT REASONING WAS RIGHT AND ITS REMEDY WAS LOCAL (AMUX-4718). Merging
    /// two tests stops THESE two racing and does nothing about the three in
    /// `api::browser::tests` and one in `runtime_jobs::browser_reaper` that
    /// share the same global. Those failed 4 runs of 4 under `--lib browser`.
    /// The lock is the general form of what this comment already knew.
    ///
    /// `blocking_lock` because this is a plain `#[test]` with no runtime, where
    /// it is the correct call. Inside an async test it would panic, which is
    /// why the others `.await` it.
    /// A lane that started TWO browsers means the one it started last
    /// (2026-10-06: `start netsuite` then `eval` ran on the older `claude`
    /// profile's Console page). Pid is set against the expected answer so a
    /// pid-only tie-break cannot pass, and both insertion orders are tried
    /// so HashMap order cannot pass it either.
    /// AF-1831: a card fill must never reach a browser it did not start or
    /// join. The general lookup's single-browser fallback hands a session with
    /// none the only running one; the owned lookup does not.
    #[test]
    fn the_owned_lookup_never_falls_back_to_another_sessions_browser() {
        let _reg = TEST_REGISTRY.blocking_lock();
        test_clear_running();
        test_seed_running_port("default", "funnel", 77, 9201);
        assert_eq!(port_for_session("videos"), Some(9201), "the general lookup still shares the only browser");
        assert_eq!(owned_port_for_session("videos"), None, "an order run must not use the funnel's browser");
        assert_eq!(owned_port_for_session("funnel"), Some(9201));
        assert_eq!(owned_port_for_session(""), None);
        test_clear_running();
    }

    #[test]
    fn a_lane_with_two_browsers_drives_the_one_it_started_last() {
        let _reg = TEST_REGISTRY.blocking_lock();
        for order in [["claude", "netsuite"], ["netsuite", "claude"]] {
            test_clear_running();
            for p in order {
                let (pid, port) = if p == "claude" { (900, 9101) } else { (10, 9102) };
                test_seed_running_port(p, "lane", pid, port);
            }
            {
                let mut g = RUNNING.lock().expect("browser registry poisoned");
                g.get_mut("claude").unwrap().started_at = 100;
                g.get_mut("netsuite").unwrap().started_at = 200;
            }
            assert_eq!(port_for_session("lane"), Some(9102), "order {order:?}");
            assert_eq!(profile_for_session("lane").as_deref(), Some("netsuite"), "order {order:?}");
        }
        test_clear_running();
    }

    /// A joined session's verbs keep the SHARED browser alive. With two
    /// browsers running, neither the owner match nor the single-browser
    /// fallback reached a joiner, so the browser it was driving read as idle
    /// and the activity reaper released it (2026-10-26).
    #[test]
    fn a_joiner_stamps_activity_on_the_browser_it_joined() {
        let _reg = TEST_REGISTRY.blocking_lock();
        test_clear_running();
        test_seed_running_port("shared", "owner-lane", 501, 9201);
        test_seed_running_port("other", "someone-else", 502, 9202);
        JOINED.lock().unwrap().insert("joiner-lane".into(), Join { profile: "shared".into(), tab: "T1".into(), pid: 0 });
        assert_eq!(joiners_of("shared"), vec!["joiner-lane".to_string()]);
        assert!(joiners_of("other").is_empty(), "joiners are per profile");
        touch_verb_for_session("joiner-lane");
        let stamp = |p: &str| running_all().into_iter().find(|r| r.0 == p).map(|r| r.5).unwrap();
        assert!(stamp("shared") > 0, "the joined browser must carry the joiner's verb");
        assert_eq!(stamp("other"), 0, "an unrelated browser must not be stamped");
        JOINED.lock().unwrap().remove("joiner-lane");
        test_clear_running();
    }

    /// A join belongs to the browser it joined. After that browser stops and
    /// the profile starts again as someone else's browser, the stale join used
    /// to route the joiner into the new one (2026-11-06).
    #[test]
    fn a_join_does_not_follow_its_profile_into_a_new_browser() {
        let _reg = TEST_REGISTRY.blocking_lock();
        test_clear_running();
        test_seed_running_port("shared-j", "owner-lane", 601, 9301);
        JOINED.lock().unwrap().insert("joiner-j".into(), Join { profile: "shared-j".into(), tab: "T1".into(), pid: 601 });
        let port = |s: &str| joined_port(&RUNNING.lock().unwrap(), s);
        assert_eq!(port("joiner-j"), Some((9301, "shared-j".to_string())), "the joined browser routes");
        test_seed_running_port("shared-j", "next-owner", 777, 9302);
        assert_eq!(port("joiner-j"), None, "a new browser of the profile is not the join");
        assert!(joined_profile("joiner-j").is_none(), "the stale join is dropped");
        test_clear_running();
    }

    /// The adopt path keeps a recent exit record for the SAME pid instead of
    /// overwriting it with "died while the server was down", and still
    /// records an unexplained death (other pid, or a stale record).
    #[test]
    fn adopt_keeps_a_recorded_exit_reason_for_the_same_pid() {
        let now = 1_800_000_000;
        let prev = serde_json::json!({"ts": now - 30, "pid": 4242, "reason": "stopped", "by": "activity-reaper"});
        assert!(last_exit_explains(&prev, 4242, now));
        assert!(!last_exit_explains(&prev, 4243, now), "another pid's record explains nothing");
        let stale = serde_json::json!({"ts": now - 90_000, "pid": 4242, "reason": "stopped"});
        assert!(!last_exit_explains(&stale, 4242, now), "a day-old record may be a recycled pid");
    }

    /// A start whose page never loaded says so to the caller, not only to the log.
    #[test]
    fn an_unsettled_start_carries_a_note() {
        let blank = LaunchSettle { landed: "about:blank".into(), ready_state: String::new(), settled: false, waited_ms: 10_021 };
        let note = unsettled_start_note(&blank).expect("an unsettled start must carry a note");
        assert!(note.contains("about:blank") && note.contains("10021ms") && note.contains("run state again"), "{note}");
        let done = LaunchSettle { landed: "https://x.test/".into(), ready_state: "complete".into(), settled: true, waited_ms: 300 };
        assert_eq!(unsettled_start_note(&done), None);
    }

    #[test]
    fn multiple_workers_can_use_same_and_different_browsers() {
        let _reg = TEST_REGISTRY.blocking_lock();
        test_clear_running();
        test_seed_running_port("alpha", "worker-a", 111, 9001);
        test_seed_running_port("beta", "worker-b", 222, 9002);

        // DIFFERENT BROWSERS: both coexist, and each worker gets its OWN.
        assert_eq!(running_all().len(), 2, "two profiles must coexist");
        let a = port_for_session("worker-a").expect("worker-a has a browser");
        let b = port_for_session("worker-b").expect("worker-b has a browser");
        assert_ne!(a, b, "two workers on two profiles must not share a port");
        assert_eq!(
            running_snapshot_for("alpha").map(|x| x.1),
            Some("worker-a".into())
        );
        assert_eq!(
            running_snapshot_for("beta").map(|x| x.1),
            Some("worker-b".into())
        );

        // A third worker owning nothing, with TWO running: ambiguous, so it
        // must name a profile rather than be pointed at someone else's page.
        assert_eq!(
            port_for_session("worker-c"),
            None,
            "ambiguous must not guess"
        );

        // SAME BROWSER: with exactly one running, a worker that started nothing
        // still resolves to it — sharing, not refusal.
        test_clear_running();
        test_seed_running_port("shared", "worker-a", 111, 9003);
        let owner = port_for_session("worker-a").expect("the owner resolves");
        let guest = port_for_session("worker-b").expect("a guest resolves to the same one");
        assert_eq!(
            owner, guest,
            "two workers must be able to drive ONE browser"
        );

        // THE INVARIANT THE PROFILE KEY EXISTS FOR: never two entries for one
        // profile, because two Chromes on one user_data_dir corrupt it.
        test_clear_running();
        test_seed_running_port("same", "worker-a", 111, 9004);
        test_seed_running_port("same", "worker-b", 222, 9005);
        assert_eq!(running_all().len(), 1, "a profile is a slot, not a list");
        assert_eq!(
            running_snapshot_for("same").map(|x| x.3),
            Some(222),
            "last write replaces"
        );

        // CONTROL: with nothing running nobody resolves — the rule must not
        // manufacture a browser, or "not running" becomes an invalid port.
        test_clear_running();
        assert_eq!(port_for_session("worker-a"), None);
        assert!(running_all().is_empty());
    }
}

/// Session bindings for GET /api/browser/sessions: (name, target, alive?).
pub async fn session_bindings() -> Vec<(String, String, bool)> {
    // UNION ACROSS EVERY BROWSER (AMUX-3828). A binding is live if its target
    // exists in ANY running browser; scoping to one would report a worker's
    // perfectly good tab as dead because a different worker's browser was
    // consulted.
    let mut live: std::collections::HashSet<String> = Default::default();
    for p in all_ports() {
        if let Ok(v) = cdp_list(p).await {
            if let Some(a) = v.as_array() {
                live.extend(
                    a.iter()
                        .filter_map(|t| t.get("id").and_then(Value::as_str).map(str::to_string)),
                );
            }
        }
    }
    let map = NATIVE_TARGETS
        .lock()
        .expect("native targets poisoned")
        .clone();
    let mut out: Vec<(String, String, bool)> = map
        .into_iter()
        .map(|(name, tid)| (name, tid.clone(), live.contains(&tid)))
        .collect();
    out.sort();
    out
}

/// One open page and the session it belongs to: a tab in the dashboard's Browser tab.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct OpenPage {
    pub session: String,
    pub profile: String,
    pub title: String,
    pub url: String,
}

/// Name every session's page from what Chrome lists. `browsers` is
/// (profile, started_by, its `/json/list`). A browser whose starter has driven
/// nothing yet still gets a row, so a page that is open is never missing.
fn name_pages(
    browsers: &[(String, String, serde_json::Value)],
    bound: &std::collections::HashMap<String, String>,
) -> Vec<OpenPage> {
    let text = |t: &Value, k: &str| t.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let mut out: Vec<OpenPage> = Vec::new();
    for (profile, _, list) in browsers {
        for t in list.as_array().into_iter().flatten() {
            let id = text(t, "id");
            for (session, _) in bound.iter().filter(|(_, tid)| **tid == id) {
                out.push(OpenPage { session: session.clone(), profile: profile.clone(), title: text(t, "title"), url: text(t, "url") });
            }
        }
    }
    for (profile, by, _) in browsers {
        if !by.is_empty() && !out.iter().any(|o| &o.session == by) {
            out.push(OpenPage { session: by.clone(), profile: profile.clone(), title: String::new(), url: String::new() });
        }
    }
    out.sort_by(|a, b| a.session.cmp(&b.session));
    out.dedup_by(|a, b| a.session == b.session);
    out
}

/// Every open page, by session.
pub async fn open_pages() -> Vec<OpenPage> {
    let running: Vec<(String, String, u16)> = RUNNING
        .lock()
        .expect("browser registry poisoned")
        .values()
        .map(|r| (r.profile.clone(), r.started_by.clone(), r.cdp_port))
        .collect();
    let lists = futures::future::join_all(running.iter().map(|r| cdp_list(r.2))).await;
    let browsers: Vec<_> = running.into_iter().zip(lists)
        .map(|((profile, by, _), l)| (profile, by, l.unwrap_or(Value::Null))).collect();
    let bound = NATIVE_TARGETS.lock().expect("native targets poisoned").clone();
    name_pages(&browsers, &bound)
}

#[cfg(test)]
mod open_page_tests {
    use super::*;

    #[test]
    fn a_step_ends_when_the_page_has_reacted_and_gone_quiet() {
        let pre = json!({"url": "u", "title": "t", "gen": "g", "mc": 1});
        let post = |mc: i64, ready: &str| json!({"url": "u", "title": "t", "gen": "g", "mc": mc, "ready": ready});
        assert!(came_to_rest(&pre, &post(4, "complete"), EFFECT_QUIET_MS));
        assert!(!came_to_rest(&pre, &post(4, "complete"), EFFECT_QUIET_MS - 1), "still changing");
        assert!(!came_to_rest(&pre, &post(4, "loading"), 500), "still loading");
        assert!(!came_to_rest(&pre, &post(1, "complete"), 500), "nothing yet: it waits out the budget");
    }

    #[test]
    fn every_open_page_is_named_once_by_its_session() {
        let list = json!([
            {"id": "T1", "type": "page", "title": "Orders", "url": "https://shop.test/orders"},
            {"id": "T2", "type": "page", "title": "Docs", "url": "https://docs.test/"},
            {"id": "T9", "type": "page", "title": "nobody's", "url": "about:blank"},
        ]);
        let browsers = vec![("work".to_string(), "seller".to_string(), list), ("home".into(), "idle".into(), Value::Null)];
        let bound = [("seller", "T1"), ("owner-tab-2", "T2"), ("gone", "T7")].iter()
            .map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let got = name_pages(&browsers, &bound);
        assert_eq!(got.iter().map(|o| (o.session.as_str(), o.profile.as_str(), o.title.as_str())).collect::<Vec<_>>(),
            [("idle", "home", ""), ("owner-tab-2", "work", "Docs"), ("seller", "work", "Orders")]);
    }
}

// ---- observation caps (Python `_obs_cap`, D4: policy lives in env) --------

pub fn obs_eval_cap() -> usize {
    std::env::var("AMUX_OBS_EVAL_CAP")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8000)
}

pub fn obs_state_cap() -> usize {
    std::env::var("AMUX_OBS_STATE_CAP")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24000)
}

/// Python `_obs_cap`: truncate AND say so — silent truncation reads as the
/// page ending there. Char-boundary safe (a byte slice through a multibyte
/// char panics where Python's slice would not).
pub fn obs_cap(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let cut: String = text.chars().take(limit).collect();
    format!(
        "{cut}\n…[truncated at {limit} chars — page stays live; re-query narrower or reopen via the url pointer]"
    )
}

/// AMUX-3062: how much a cap will cut, for a STRUCTURED envelope signal. Returns
/// `Some(full_char_len)` when `text` exceeds `limit`, `None` when it fits. The
/// same predicate `obs_cap` truncates on (`chars > limit`), factored out so a
/// caller can set `truncated: true` + the original length on the response.
/// `obs_cap` appends a human notice INTO the string; that is easy to miss when
/// the envelope still reads `{ok:true}`, which is exactly how a truncated eval
/// read as success (a 10589-char page returned 23 of 34 records and would have
/// passed review). This is the half a run or reviewer checks programmatically.
pub fn obs_truncation(text: &str, limit: usize) -> Option<usize> {
    let full = text.chars().count();
    (full > limit).then_some(full)
}

// ---- driver JS blobs (ported from amux-server.py) -------------------------

/// Python `_BROWSER_CAPTURE_JS` verbatim: idempotent page-side capture shim
/// mirroring console.*, fetch, XHR and window errors into ring buffers on
/// `window.__amux`. Injected after every native /navigate and on first
/// /inspect, so capture state survives our stateless per-call connections.
pub const CAPTURE_JS: &str = r#"
(function(){
  if (window.__amux && window.__amux.__installed) return 'already';
  var CAP = 500;
  var S = window.__amux = window.__amux || {};
  S.console = S.console || []; S.net = S.net || []; S.errors = S.errors || [];
  S.__installed = true;
  var now = function(){ return Date.now(); };
  function push(a, x){ a.push(x); if (a.length > CAP) a.shift(); }
  function fmt(a){
    try {
      if (a instanceof Error) return a.stack || (a.name + ': ' + a.message);
      if (typeof a === 'object' && a !== null) { try { return JSON.stringify(a); } catch(e){ return String(a); } }
      return String(a);
    } catch(e){ return '[unserializable]'; }
  }
  ['log','info','warn','error','debug'].forEach(function(level){
    var orig = console[level]; if (!orig) return;
    console[level] = function(){
      try { push(S.console, { level: level, text: [].map.call(arguments, fmt).join(' '), ts: now() }); } catch(e){}
      return orig.apply(console, arguments);
    };
  });
  window.addEventListener('error', function(e){
    push(S.errors, { text: (e.message || 'error') + (e.filename ? (' @ ' + e.filename + ':' + e.lineno + ':' + e.colno) : ''),
                     stack: (e.error && e.error.stack) || '', ts: now() });
  });
  window.addEventListener('unhandledrejection', function(e){
    var r = e.reason; push(S.errors, { text: 'unhandledrejection: ' + ((r && r.message) || fmt(r)), stack: (r && r.stack) || '', ts: now() });
  });
  if (window.fetch) {
    var of = window.fetch;
    window.fetch = function(input, init){
      var url = (typeof input === 'string') ? input : (input && input.url) || '';
      var method = (init && init.method) || (input && input.method) || 'GET';
      var t0 = now();
      return of.apply(this, arguments).then(function(res){
        push(S.net, { type:'fetch', method:method, url:url, status:res.status, ok:res.ok, ms: now()-t0, ts: t0 }); return res;
      }, function(err){
        push(S.net, { type:'fetch', method:method, url:url, status:0, ok:false, error:String(err), ms: now()-t0, ts: t0 }); throw err;
      });
    };
  }
  var OX = window.XMLHttpRequest;
  if (OX) {
    var NX = function(){
      var xhr = new OX();
      var rec = { type:'xhr', method:'GET', url:'', status:0, ok:false, ms:0, ts: now() };
      var open = xhr.open;
      xhr.open = function(m, u){ rec.method = m; rec.url = u; return open.apply(xhr, arguments); };
      var send = xhr.send;
      xhr.send = function(){ var t0 = now();
        xhr.addEventListener('loadend', function(){ rec.status = xhr.status; rec.ok = (xhr.status >= 200 && xhr.status < 400); rec.ms = now()-t0; push(S.net, rec); });
        return send.apply(xhr, arguments); };
      return xhr;
    };
    NX.prototype = OX.prototype; window.XMLHttpRequest = NX;
  }
  return 'installed';
})()
"#;

/// Python `_BROWSER_INSPECT_JS` verbatim (placeholders `__LIMIT__` /
/// `__CLEAR__` substituted by [`inspect_js`]): read the capture buffers plus
/// the Resource Timing back-fill, which lists requests that fired before the
/// shim was installed.
const INSPECT_JS: &str = r#"
(function(){
  var S = window.__amux || {};
  var L = __LIMIT__;
  function tail(a){ a = a || []; return a.slice(Math.max(0, a.length - L)); }
  var res = [];
  try {
    res = performance.getEntriesByType('resource').slice(-L).map(function(e){
      return { url:e.name, type:e.initiatorType, ms:Math.round(e.duration), size:e.transferSize||0, start:Math.round(e.startTime) };
    });
  } catch(e){}
  var out = { url: location.href, title: document.title, installed: !!S.__installed,
    console: tail(S.console), network: tail(S.net), errors: tail(S.errors), resources: res,
    counts: { console:(S.console||[]).length, network:(S.net||[]).length, errors:(S.errors||[]).length, resources:res.length } };
  if (__CLEAR__) { if (S.console) S.console.length = 0; if (S.net) S.net.length = 0; if (S.errors) S.errors.length = 0; }
  return out;
})()
"#;

pub fn inspect_js(limit: usize, clear: bool) -> String {
    INSPECT_JS
        .replace("__LIMIT__", &limit.to_string())
        .replace("__CLEAR__", if clear { "true" } else { "false" })
}

/// Whether a field holds a secret, as page script: `amuxSecret(e)`. Every read
/// of a field's value goes through it. `state` used to put the value of an
/// unlabelled password field in its `label`, and one-time codes and API keys in
/// `label` and `value` (2026-12-23), so any worker looking at a sign-in page
/// had them in its transcript. A field that was ever seen as a password stays
/// one after a "show password" toggle. The names match the watcher's
/// (api/browser_watch.rs), except that a zip or promo code is no secret.
pub(crate) const SECRET_FIELD_JS: &str = r#"function amuxSecret(e) {
    try {
      if (!e || !('value' in e) || /^(button|submit|reset|image|checkbox|radio|range|color)$/.test(e.type || '')) return false;
      if (e.type === 'password') e.__amuxWasSecret = true;
      if (e.__amuxWasSecret === true) return true;
      var l = (e.labels && e.labels[0] && e.labels[0].innerText) || '';
      var n = [e.name, e.id, e.autocomplete, e.placeholder, e.getAttribute('aria-label'), e.getAttribute('title'), l].join(' ')
        .replace(/(zip|postal|post|promo|coupon|discount|country|area|region|dial|currency|language|source)[ _-]?code/gi, ' ');
      if (/pass(?!eng|port|age|ion|ive)|pwd|secret|token|otp|one.?time|(^|[^a-z])(code|pin|mfa|2fa|totp)([^a-z]|$)|api.?key|access.?key|private.?key|credential|verif|cvc|cvv|card.?num|cc-?(num|csc|exp)|ssn|security.?code/i.test(n)) return true;
      var v = String(e.value || '').trim();
      return (/^[A-Za-z0-9_\-.~+\/=%]{20,}$/.test(v) && /[0-9]/.test(v) && /[A-Za-z]/.test(v))
        || (/^[0-9][0-9 -]{11,22}$/.test(v) && v.replace(/\D/g, '').length >= 12);
    } catch (_) { return true; }
  }"#;

/// Structured perception (the Python state surface's `elements`/`viewport`):
/// enumerate visible interactive elements, keep the live element list on
/// `window.__amux_els` so click-by-index addresses EXACTLY what /state
/// showed, and return `{url,title,viewport,text,elements}`. `__TEXT_CAP__`
/// slices one past the cap so [`obs_cap`] can append its truncation notice
/// only when text was actually cut.
const STATE_JS: &str = r#"
(function(){
  var SEL = 'a[href], button, input, select, textarea, summary, [role="button"], [role="link"], [role="tab"], [role="menuitem"], [role="checkbox"], [role="radio"], [role="switch"], [role="option"], [role="combobox"], [role="textbox"], [onclick], [contenteditable="true"]';
  // DOCUMENT GENERATION + OBSERVATION ID (grounded act). `gen` is minted once
  // per document, so a navigation or reload gives a new one; the counter moves
  // on every observation. /action with an `observation_id` refuses when either
  // moved, so an index can never silently point at a different element after
  // the page rerendered or navigated.
  var gen = window.__amux_gen || (window.__amux_gen = Math.random().toString(36).slice(2, 10));
  window.__amux_obs_n = (window.__amux_obs_n || 0) + 1;
  var obs = gen + '.' + window.__amux_obs_n;
  window.__amux_obs = obs;
  var seen = [], meta = [], framesUnreachable = 0, shadowRoots = 0, frameCount = 0;
  // Same-origin iframes and OPEN shadow roots are walked; a cross-origin frame
  // cannot be read from page script and is COUNTED, never silently skipped.
  function walk(root, frame, depth) {
    var win = (root.ownerDocument || root).defaultView || window;
    root.querySelectorAll(SEL).forEach(function(e){
      var r = e.getBoundingClientRect();
      if (!r.width && !r.height) return;
      var st = win.getComputedStyle(e);
      if (st.visibility === 'hidden' || st.display === 'none') return;
      seen.push(e); meta.push(frame);
    });
    if (depth > 6) return;
    root.querySelectorAll('*').forEach(function(h){
      if (h.shadowRoot) { shadowRoots++; walk(h.shadowRoot, frame, depth + 1); }
    });
    root.querySelectorAll('iframe, frame').forEach(function(f, i){
      frameCount++;
      var d = null;
      try { d = f.contentDocument; } catch (_) {}
      if (!d || !d.documentElement) { framesUnreachable++; return; }
      walk(d, frame.concat([f.getAttribute('name') || f.id || ('frame' + i)]), depth + 1);
    });
  }
  walk(document, [], 0);
  window.__amux_els = seen;
  window.__amux_meta = meta;
  function frameOffset(e) {
    var x = 0, y = 0, w = (e.ownerDocument && e.ownerDocument.defaultView) || window;
    while (w && w !== window && w.frameElement) {
      var fr = w.frameElement.getBoundingClientRect();
      x += fr.left + w.frameElement.clientLeft; y += fr.top + w.frameElement.clientTop;
      w = w.parent;
    }
    return [x, y];
  }
  function roleOf(e) {
    var r = e.getAttribute('role');
    if (r) return r;
    var t = (e.tagName || '').toLowerCase(), ty = (e.getAttribute('type') || '').toLowerCase();
    if (t === 'a') return 'link';
    if (t === 'button' || t === 'summary') return 'button';
    if (t === 'select') return 'combobox';
    if (t === 'textarea') return 'textbox';
    if (t === 'input') {
      if (ty === 'checkbox' || ty === 'radio') return ty;
      if (ty === 'submit' || ty === 'button' || ty === 'reset' || ty === 'image') return 'button';
      if (ty === 'search') return 'searchbox';
      if (ty === 'range') return 'slider';
      return 'textbox';
    }
    if (e.isContentEditable) return 'textbox';
    return 'generic';
  }
  __SECRET_FN__
  // A field's own text, or nothing when it is a secret.
  function openValue(e) { return typeof e.value === 'string' && !amuxSecret(e) ? e.value : ''; }
  function nameOf(e) {
    var n = e.getAttribute('aria-label');
    if (!n && e.getAttribute('aria-labelledby')) {
      n = e.getAttribute('aria-labelledby').split(/\s+/).map(function(id){
        var l = (e.ownerDocument || document).getElementById(id); return l ? l.innerText : '';
      }).join(' ');
    }
    if (!n && e.labels && e.labels.length) n = e.labels[0].innerText;
    n = n || e.getAttribute('alt') || e.innerText || e.getAttribute('title')
        || openValue(e) || e.placeholder || e.getAttribute('name') || e.id || '';
    return String(n).replace(/\s+/g, ' ').trim().slice(0, 80);
  }
  var vw = window.innerWidth, vh = window.innerHeight;
  var els = seen.slice(0, __EL_LIMIT__).map(function(e, i){
    var label = e.getAttribute('aria-label') || e.innerText || openValue(e) || e.placeholder || e.name || e.id || '';
    label = String(label).replace(/\s+/g, ' ').trim().slice(0, 80);
    var r = e.getBoundingClientRect(), o = frameOffset(e);
    var x = Math.round(r.left + o[0]), y = Math.round(r.top + o[1]);
    var out = { index: i, ref: 'e' + i, tag: (e.tagName || '').toLowerCase(), label: label,
                role: roleOf(e), name: nameOf(e),
                rect: [x, y, Math.round(r.width), Math.round(r.height)],
                in_viewport: x + r.width > 0 && y + r.height > 0 && x < vw && y < vh };
    if (meta[i].length) out.frame = meta[i].join(' > ');
    if (e.disabled || e.getAttribute('aria-disabled') === 'true') out.disabled = true;
    if (e.type === 'checkbox' || e.type === 'radio') out.checked = !!e.checked;
    else if (e.getAttribute('aria-checked')) out.checked = e.getAttribute('aria-checked') === 'true';
    if (e.getAttribute('aria-expanded')) out.expanded = e.getAttribute('aria-expanded') === 'true';
    if ((out.role === 'textbox' || out.role === 'searchbox' || out.role === 'combobox') && typeof e.value === 'string') {
      // A secret says that it is filled, and never with what.
      if (amuxSecret(e)) { out.value_hidden = true; out.filled = e.value.length > 0; }
      else out.value = e.value.slice(0, 80);
    }
    return out;
  });
  return { url: location.href, title: document.title,
           observation_id: obs,
           document: { gen: gen, frames: frameCount, frames_unreachable: framesUnreachable, shadow_roots: shadowRoots },
           viewport: { w: vw, h: vh },
           text: ((document.body && document.body.innerText) || '').slice(0, __TEXT_CAP__),
           elements: els,
           // NO SILENT CAPS (AMUX-3721). `seen` holds every visible match and is
           // what click-by-index addresses; `els` is only what we render. When
           // those differ the caller MUST be told, because the failure is
           // invisible otherwise: you get a full-looking list, the element you
           // want is not in it, and the only available conclusion is "it is not
           // on the page" — which is wrong, and which is exactly what happened.
           elements_total: seen.length,
           elements_shown: els.length,
           elements_truncated: seen.length > els.length,
           elements_note: seen.length > els.length
             ? ('showing ' + els.length + ' of ' + seen.length + ' visible elements. '
                + 'The rest ARE addressable: click-by-index resolves against the full list, '
                + 'so indices ' + els.length + '..' + (seen.length - 1) + ' work even though '
                + 'they are not listed here. To find one, eval over window.__amux_els, or '
                + 'click by CSS selector instead of index.')
             : null,
           frames_note: framesUnreachable
             ? (framesUnreachable + ' cross-origin frame(s) could not be read from page script; '
                + 'their elements are NOT in this list. Use a screenshot and click by x,y for those.')
             : null };
})()
"#;

/// Elements shown per state call — matches Python `_bu_parse_elements`'s cap.
pub const STATE_EL_LIMIT: usize = 120;

pub fn state_js() -> String {
    STATE_JS
        .replace("__SECRET_FN__", SECRET_FIELD_JS)
        .replace("__EL_LIMIT__", &STATE_EL_LIMIT.to_string())
        .replace("__TEXT_CAP__", &(obs_state_cap() + 1).to_string())
}

/// The JS expression that resolves a caller's selector to one element (or null).
///
/// CSS goes to `document.querySelector`. Playwright-style `text=Label` (also
/// `text="Label"`) is what agents reach for first, and native `querySelector`
/// throws on it: 42 failed actions in 7 days were exactly that. It resolves to
/// the SMALLEST visible element whose normalized text equals the label
/// (case-insensitive), falling back to the smallest one that contains it, so
/// `text=Scheduler` hits the button, not the page body around it.
pub(crate) fn query_js(selector: &str) -> String {
    let t = selector.trim();
    if let Some(rest) = t.strip_prefix("text=") {
        let label = rest.trim().trim_matches(|c| c == '"' || c == '\'');
        return format!(
            "(function(){{var want={want}.replace(/\\s+/g,' ').trim().toLowerCase();\
             var all=document.querySelectorAll('body *'),eq=null,has=null;\
             for(var i=0;i<all.length;i++){{var e=all[i];\
             if(!e.getClientRects().length)continue;\
             var s=(e.innerText||e.textContent||'').replace(/\\s+/g,' ').trim().toLowerCase();\
             if(!s)continue;\
             if(s===want){{if(!eq||eq.contains(e))eq=e;}}\
             else if(s.indexOf(want)>=0){{if(!has||has.contains(e))has=e;}}}}\
             return eq||has;}})()",
            want = json!(label)
        );
    }
    format!("document.querySelector({})", json!(t))
}

/// Moves focus to `e` as pressing the mouse on it does: to it, or to its nearest
/// focusable ancestor. `element.click()` moves none, so a worker that clicked a
/// field and then typed lost the text while both steps said ok (measured in
/// Chrome 2026-12-24: activeElement stayed the body).
const FOCUS_AS_A_PRESS_JS: &str = "(function(){var r=e.getRootNode(),f=e;\
     if(r.activeElement&&e.contains(r.activeElement))return;\
     for(;f&&f!==e.ownerDocument.body;f=f.parentElement){\
     if(f.focus){f.focus({preventScroll:true});if(r.activeElement===f)return;}}})();";

/// Python `_bu_click_selector`'s resolve-then-click, plus the focus a press moves:
/// distinguishes no-match from hidden from clicked, because a click that
/// silently hits nothing is indistinguishable from one that worked.
fn selector_click_js(selector: &str) -> String {
    format!(
        "(function(){{var e=({sel});\
         if(!e)return 'NOMATCH';\
         e.scrollIntoView({{block:'center'}});\
         var r=e.getBoundingClientRect();\
         if(r.width===0&&r.height===0)return 'NOTVISIBLE';\
         {FOCUS_AS_A_PRESS_JS}\
         e.click();\
         return 'OK|'+(e.tagName||'')+'|'+((e.textContent||'').trim().slice(0,60));}})()",
        sel = query_js(selector)
    )
}

/// Click element N of the `window.__amux_els` list /state built — same
/// discrimination ladder as the selector click, plus STALE (the list
/// outlived a navigation) and NOELEMENT (index out of range / no list yet).
fn index_click_js(index: usize) -> String {
    format!(
        "(function(){{var els=window.__amux_els||[];var e=els[{index}];\
         if(!e)return 'NOELEMENT';\
         if(!e.isConnected)return 'STALE';\
         e.scrollIntoView({{block:'center'}});\
         var r=e.getBoundingClientRect();\
         if(!r.width&&!r.height)return 'NOTVISIBLE';\
         {FOCUS_AS_A_PRESS_JS}\
         e.click();\
         {SECRET_FIELD_JS}\
         return 'OK|'+(e.tagName||'')+'|'+((e.textContent||(amuxSecret(e)?'':e.value)||'').trim().slice(0,60));}})()"
    )
}

// ---- driver verb mechanics -------------------------------------------------

/// Coordinate click: move → press → release, like a pointer would.
pub async fn click_xy(c: &mut CdpClient, x: f64, y: f64) -> anyhow::Result<()> {
    let t = std::time::Duration::from_secs(10);
    c.call(
        "Input.dispatchMouseEvent",
        json!({ "type": "mouseMoved", "x": x, "y": y, "button": "none" }),
        t,
    )
    .await?;
    for ev in ["mousePressed", "mouseReleased"] {
        c.call(
            "Input.dispatchMouseEvent",
            json!({ "type": ev, "x": x, "y": y, "button": "left", "clickCount": 1 }),
            t,
        )
        .await?;
    }
    Ok(())
}

/// Interpret the OK|tag|text / NOMATCH / NOTVISIBLE / STALE / NOELEMENT
/// protocol the click JS speaks. `Ok(json)` may still carry an `error` key —
/// the API layer maps that to a 400, matching Python's selector-click.
pub fn click_outcome(raw: &Value, what: &str, hint: &str) -> Value {
    let out = raw.as_str().unwrap_or("");
    if out == "NOMATCH" || out == "NOELEMENT" {
        return json!({ "error": format!("no element matches {what}"), "hint": hint });
    }
    if out == "NOTVISIBLE" {
        return json!({ "error": format!("element for {what} has zero size (hidden or not laid out)") });
    }
    if out == "STALE" {
        return json!({ "error": format!("element list is stale for {what} — the page navigated; re-fetch GET /api/browser/state") });
    }
    if let Some(rest) = out.strip_prefix("OK|") {
        let mut parts = rest.splitn(2, '|');
        let tag = parts.next().unwrap_or("");
        let txt = parts.next().unwrap_or("");
        return json!({ "ok": true, "clicked": { "tag": tag, "text": txt } });
    }
    json!({ "error": "click produced no result — the page may have navigated mid-click", "raw": raw })
}

/// Click by CSS selector (Python `_bu_click_selector`).
/// Attach local files to an `<input type=file>` (TSPIN-2343).
///
/// # Why this is not an `eval`
///
/// Every other verb in this module drives the page with `Runtime.evaluate`.
/// This one cannot: `input.files` is not assignable from page script, and that
/// is the browser's file-upload security model rather than a gap to route
/// around. `DOM.setFileInputFiles` is the seam the debugger protocol reserves
/// for a driver, and it is what Playwright's `page.setInputFiles` is built on.
///
/// # The element is checked BEFORE the protocol call
///
/// `DOM.setFileInputFiles` against a non-file element fails with a protocol
/// error that names neither the selector nor what was wrong with it, and
/// against a MISSING path it reports SUCCESS — the page then holds an input
/// whose file has no bytes, which reads as a broken upload rather than a bad
/// request. The caller's paths are validated by the handler; the element is
/// validated here, in one round trip, so both failures name themselves.
///
/// Returns `{"error": ...}` for a caller mistake (no such element, wrong
/// element type) and `Err` only for a transport fault, matching
/// [`click_selector`]'s split.
pub async fn set_input_files(
    c: &mut CdpClient,
    selector: &str,
    files: &[String],
) -> anyhow::Result<Value> {
    let ten = std::time::Duration::from_secs(10);
    // One probe, returning a verdict rather than a bare boolean, so a wrong
    // element type can say WHAT it found instead of "not found".
    let probe = format!(
        "(()=>{{const el=({sel});if(!el)return 'NOELEMENT';\
         if(el.tagName!=='INPUT'||(el.type||'').toLowerCase()!=='file')\
         return 'NOTFILE:'+el.tagName+'/'+(el.type||'');\
         return el.multiple?'OK:multiple':'OK:single';}})()",
        sel = query_js(selector)
    );
    let verdict = c.eval(&probe, 20).await?;
    let verdict = verdict.as_str().unwrap_or("");
    if verdict == "NOELEMENT" {
        return Ok(json!({
            "error": format!("no element matches {selector:?}"),
            "fix": "check the selector against GET /api/browser/state",
        }));
    }
    if let Some(found) = verdict.strip_prefix("NOTFILE:") {
        return Ok(json!({
            "error": format!(
                "{selector:?} matched a <{found}>, which is not an <input type=file>"
            ),
            "fix": "point the selector at the file input itself — a label or a styled \
                    wrapper is a common miss, and the real input is often visually hidden",
        }));
    }
    // MULTIPLE FILES NEED `multiple`. Chrome silently keeps only the first
    // otherwise, so the test would attach one file and report N.
    if files.len() > 1 && verdict == "OK:single" {
        return Ok(json!({
            "error": format!(
                "{} files given but {selector:?} is a single-file input (no `multiple` \
                 attribute) — Chrome would keep only the first and report success",
                files.len()
            ),
            "fix": "send one file, or point at an input that has `multiple`",
        }));
    }
    // Now the objectId, which is what setFileInputFiles needs and what an eval
    // result cannot give us.
    let resolved = c
        .call(
            "Runtime.evaluate",
            json!({
                "expression": query_js(selector),
                "returnByValue": false,
            }),
            ten,
        )
        .await?;
    let Some(object_id) = resolved
        .get("result")
        .and_then(|r| r.get("objectId"))
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        // The probe just saw the element, so losing it here is a page that
        // navigated or re-rendered underneath us, not a caller mistake.
        return Ok(json!({
            "error": format!("{selector:?} resolved to no remote object — the page changed between the probe and the attach"),
            "fix": "retry; if it repeats, the element is being re-rendered and needs a `wait` first",
        }));
    };
    // DOM domain must be enabled before setFileInputFiles; idempotent.
    let _ = c.call("DOM.enable", json!({}), ten).await;
    c.call(
        "DOM.setFileInputFiles",
        json!({ "files": files, "objectId": object_id }),
        ten,
    )
    .await?;
    // READ THE INPUT BACK. setFileInputFiles returns an empty result and
    // reports success for a path the browser could not use, so the only honest
    // confirmation is what the page now holds — and that is also what the
    // upload under test will read.
    let attached = c
        .eval(
            &format!(
                "(()=>{{const el=({sel});\
                 return el&&el.files?Array.from(el.files).map(f=>f.name+':'+f.size):[];}})()",
                sel = query_js(selector)
            ),
            20,
        )
        .await?;
    Ok(json!({
        "ok": true,
        "selector": selector,
        "requested": files,
        // name:size per file, straight off the input. A zero size is the shape
        // a missing or unreadable path leaves behind.
        "attached": attached,
    }))
}

pub async fn click_selector(c: &mut CdpClient, selector: &str) -> anyhow::Result<Value> {
    let raw = c.eval_click(&selector_click_js(selector), 20).await?;
    let mut v = click_outcome(
        &raw,
        &format!("selector {selector:?}"),
        "check the selector against GET /api/browser/state",
    );
    if let Some(o) = v.as_object_mut() {
        o.insert("selector".into(), json!(selector));
    }
    Ok(v)
}

/// Click by /state element index. NOELEMENT (no list yet — e.g. the caller
/// never fetched /state on this connection's page) re-enumerates once and
/// retries, so index clicks work on the list /state WOULD show.
pub async fn click_index(c: &mut CdpClient, index: usize) -> anyhow::Result<Value> {
    let mut raw = c.eval_click(&index_click_js(index), 20).await?;
    if raw.as_str() == Some("NOELEMENT") {
        let _ = c.eval(&state_js(), 20).await?;
        raw = c.eval_click(&index_click_js(index), 20).await?;
    }
    let mut v = click_outcome(
        &raw,
        &format!("element index {index}"),
        "indexes come from GET /api/browser/state — re-fetch it",
    );
    if let Some(o) = v.as_object_mut() {
        o.insert("index".into(), json!(index));
    }
    Ok(v)
}

// ---- grounded act: observe -> act -> verify ------------------------------
//
// The old click path answered "OK" when `element.click()` RAN, which says
// nothing about whether the page did anything, and it addressed elements by
// an index that could point somewhere else after a rerender. A review of the
// browser surface (2026-09-26) named both as the main gap for agents: the
// model sees one thing and must act through another addressing scheme, and a
// fired click reads the same as a working one.
//
// So a grounded click (a) resolves a `ref` from /state and refuses it when the
// document or the observation it came from has moved on, (b) waits for the
// element to stop moving, checks it is enabled and that nothing covers its
// centre, (c) sends a REAL pointer click at that point, and (d) reports what
// happened afterwards (`observed_effect`) separately from the dispatch, with an
// optional caller-stated postcondition (`expect`).

/// `e12` -> 12. The ref is the /state list position, spelled so it cannot be
/// mistaken for a count.
pub fn parse_ref(r: &str) -> Option<usize> {
    r.trim().strip_prefix('e').and_then(|n| n.parse().ok())
}

/// Keys `expect` understands. Anything else is a 400 naming these, so a typo
/// cannot read as a met expectation.
pub const EXPECT_KEYS: &[&str] = &[
    "url_contains", "url_changed", "text", "text_gone", "selector", "value", "timeout_ms",
];

pub fn validate_expect(expect: &Value) -> Result<(), String> {
    let Some(o) = expect.as_object() else {
        return Err("expect must be an object".into());
    };
    if o.is_empty() {
        return Err(format!("expect is empty; give at least one of {}", EXPECT_KEYS[..6].join(", ")));
    }
    for k in o.keys() {
        if !EXPECT_KEYS.contains(&k.as_str()) {
            return Err(format!("unknown expect key {k:?} (supported: {})", EXPECT_KEYS.join(", ")));
        }
    }
    Ok(())
}

/// `amuxPoint(e)`: where a pointer lands on `e`, in its own frame's viewport.
/// The middle of its box, unless something else is there: a link wrapped onto a
/// second line has a box around both lines, and its middle can be the button
/// before it (2026-12-25, a click on a link pressed Alert). Then the middle of
/// each piece is tried. `by` names what covers it when no piece can be hit.
pub(crate) const HIT_POINT_JS: &str = r#"function amuxPoint(e) {
  var doc = e.ownerDocument || document, root = e.getRootNode ? e.getRootNode() : doc;
  if (!root.elementFromPoint) root = doc;
  function inside(h) { while (h) { if (h === e) return true; h = h.parentNode || h.host || null; } return false; }
  function mine(h) { return inside(h) || Array.prototype.some.call(e.labels || [], function(l){ return l.contains(h); }); }
  var first = null, boxes = [e.getBoundingClientRect()].concat(Array.prototype.slice.call(e.getClientRects()));
  for (var i = 0; i < boxes.length; i++) {
    var b = boxes[i]; if (!b.width && !b.height) continue;
    var p = {x: b.left + b.width / 2, y: b.top + b.height / 2, by: null}, hit = root.elementFromPoint(p.x, p.y);
    if (mine(hit)) return p;
    if (!first && !hit) { p.by = 'the edge of the window (it is off screen)'; first = p; }
    if (!first) {
      var cls = (typeof hit.className === 'string' && hit.className.trim()) ? '.' + hit.className.trim().split(/\s+/).slice(0, 2).join('.') : '';
      p.by = (hit.tagName || '').toLowerCase() + (hit.id ? '#' + hit.id : '') + cls
        + ' "' + String(hit.innerText || '').replace(/\s+/g, ' ').trim().slice(0, 40) + '"';
      first = p;
    }
  }
  return first;
}"#;

/// The point a selector click presses: `{code, x, y, obscured_by}`, in the same
/// words as [`ground_js`] so [`ground_refusal`] answers for both.
pub(crate) fn selector_point_js(selector: &str) -> String {
    format!(
        "(()=>{{{HIT_POINT_JS}\nconst e={sel};if(!e)return {{code:'NOELEMENT'}};\
         e.scrollIntoView({{block:'center',inline:'center',behavior:'instant'}});const p=amuxPoint(e);\
         if(!p)return {{code:'NOTVISIBLE'}};return {{code:'OK',x:p.x,y:p.y,obscured_by:p.by}};}})()",
        sel = query_js(selector)
    )
}

/// The refusal for a click whose point something else covers.
pub(crate) fn obscured_refusal(what: &str, by: &str) -> Value {
    json!({
        "error": format!("{what} is covered at its centre by {by}"),
        "code": "obscured", "obscured_by": by,
        "hint": "close the overlay or dialog first, or pass force:true to click the point anyway"
    })
}

/// Resolve element `index` for a pointer click. Returns a JSON object whose
/// `code` is OK, STALE_DOCUMENT, STALE_OBSERVATION, NOELEMENT, STALE,
/// DISABLED or NOTVISIBLE. On OK it carries top-level viewport coordinates
/// (frame offsets applied) and `obscured_by` when another element covers the
/// centre.
pub fn ground_js(index: usize, observation_id: Option<&str>) -> String {
    let want = observation_id.map(|o| json!(o)).unwrap_or(Value::Null);
    format!(
        r#"(async function(){{
  var want = {want}, gen = window.__amux_gen || '', cur = window.__amux_obs || '';
  if (want) {{
    if (String(want).split('.')[0] !== gen) return {{code:'STALE_DOCUMENT', current: cur}};
    if (want !== cur) return {{code:'STALE_OBSERVATION', current: cur}};
  }}
  var e = (window.__amux_els || [])[{index}];
  if (!e) return {{code:'NOELEMENT'}};
  if (!e.isConnected) return {{code:'STALE'}};
  if (e.disabled || e.getAttribute('aria-disabled') === 'true') return {{code:'DISABLED'}};
  try {{ e.scrollIntoView({{block:'center', inline:'center'}}); }} catch (_) {{}}
  var last = '', stable = 0, t0 = Date.now(), r;
  while (Date.now() - t0 < 1500) {{
    await new Promise(function(res){{ requestAnimationFrame(function(){{ res(); }}); setTimeout(res, 50); }});
    r = e.getBoundingClientRect();
    var k = [r.left, r.top, r.width, r.height].map(Math.round).join(',');
    if (k === last) {{ if (++stable >= 2) break; }} else {{ stable = 0; last = k; }}
  }}
  r = e.getBoundingClientRect();
  if (!r.width && !r.height) return {{code:'NOTVISIBLE'}};
  {HIT_POINT_JS}
  var doc = e.ownerDocument || document, p = amuxPoint(e), cx = p.x, cy = p.y, obscured = p.by;
  {SECRET_FIELD_JS}
  var x = 0, y = 0, w = doc.defaultView || window;
  while (w && w !== window && w.frameElement) {{
    var fr = w.frameElement.getBoundingClientRect();
    x += fr.left + w.frameElement.clientLeft; y += fr.top + w.frameElement.clientTop; w = w.parent;
  }}
  return {{code:'OK', x: cx + x, y: cy + y, tag: (e.tagName || '').toLowerCase(),
          name: String(e.getAttribute('aria-label') || e.innerText || (amuxSecret(e) ? '' : e.value) || '').replace(/\s+/g, ' ').trim().slice(0, 60),
          obscured_by: obscured, stable: stable >= 2}};
}})()"#
    )
}

/// Map a non-OK grounding code to (http status, body). STALE_* is a 409 the
/// caller fixes by observing again; the rest are 400s about the element.
pub fn ground_refusal(g: &Value, what: &str) -> Option<(u16, Value)> {
    let code = g.get("code").and_then(Value::as_str).unwrap_or("");
    let again = "call GET /api/browser/state again and act on its observation_id and refs";
    Some(match code {
        "OK" => return None,
        "STALE_DOCUMENT" => (409, json!({"error": format!("{what} came from a document that is gone (the page navigated or reloaded)"), "code": "stale_document", "current_observation_id": g.get("current"), "hint": again})),
        "STALE_OBSERVATION" => (409, json!({"error": format!("{what} came from an older observation; the element list was rebuilt since, so its refs may point elsewhere"), "code": "stale_observation", "current_observation_id": g.get("current"), "hint": again})),
        "NOELEMENT" => (400, json!({"error": format!("no element matches {what}"), "code": "no_element", "hint": again})),
        "STALE" => (409, json!({"error": format!("{what} is no longer in the page (it was removed or rerendered)"), "code": "stale_element", "hint": again})),
        "DISABLED" => (409, json!({"error": format!("{what} is disabled"), "code": "disabled"})),
        "NOTVISIBLE" => (400, json!({"error": format!("{what} has zero size (hidden or not laid out)"), "code": "not_visible"})),
        _ => (502, json!({"error": format!("grounding {what} produced no result; the page may have navigated mid-call"), "raw": g})),
    })
}

/// Snapshot taken just before a dispatch. Installs a mutation counter once
/// per document so "did anything change" is a number, not a guess.
pub const EFFECT_PRE_JS: &str = r#"(function(){
  if (!window.__amux_gen) window.__amux_gen = Math.random().toString(36).slice(2, 10);
  if (window.__amux_mc == null) window.__amux_mc = 0;
  // One observer per root, counting into the top window. A document-level
  // observer does not see inside shadow roots or iframes, so a click whose
  // effect lands there would read as "nothing happened" without these.
  function attach(root, depth) {
    if (!root.__amux_mo) {
      try {
        root.__amux_mo = new MutationObserver(function(l){ window.__amux_mc += l.length; });
        root.__amux_mo.observe(root, {subtree: true, childList: true, attributes: true, characterData: true});
      } catch (_) {}
    }
    if (depth > 6) return;
    root.querySelectorAll('*').forEach(function(h){ if (h.shadowRoot) attach(h.shadowRoot, depth + 1); });
    root.querySelectorAll('iframe, frame').forEach(function(f){
      var d = null; try { d = f.contentDocument; } catch (_) {}
      if (d && d.documentElement) attach(d, depth + 1);
    });
  }
  attach(document, 0);
  return {url: location.href, title: document.title, gen: window.__amux_gen, mc: window.__amux_mc};
})()"#;

fn effect_post_js(expect: &Value, index: Option<usize>) -> String {
    let idx = index.map(|i| i.to_string()).unwrap_or_else(|| "null".into());
    format!(
        r#"(function(){{
  var E = {e}, I = {idx}, body = (document.body && document.body.innerText) || '';
  var res = {{url: location.href, title: document.title, gen: window.__amux_gen || '', mc: window.__amux_mc || 0, ready: document.readyState}};
  if (E.text != null) res.text = body.indexOf(String(E.text)) >= 0;
  if (E.text_gone != null) res.text_gone = body.indexOf(String(E.text_gone)) < 0;
  if (E.selector != null) {{
    var q = null; try {{ q = document.querySelector(String(E.selector)); }} catch (_) {{}}
    var b = q && q.getBoundingClientRect(); res.selector = !!(b && (b.width || b.height));
  }}
  if (E.value != null && I !== null) {{ var t = (window.__amux_els || [])[I]; res.value = t && 'value' in t ? String(t.value) : null; }}
  return res;
}})()"#,
        e = expect
    )
}

/// Which stated conditions hold in `post`, given `pre`. `timeout_ms` is not a
/// condition.
pub fn expect_results(expect: &Value, pre: &Value, post: &Value) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    let Some(o) = expect.as_object() else { return out };
    let url = post.get("url").and_then(Value::as_str).unwrap_or("");
    for (k, v) in o {
        let met = match k.as_str() {
            "url_contains" => v.as_str().is_some_and(|n| url.contains(n)),
            "url_changed" => (url != pre.get("url").and_then(Value::as_str).unwrap_or("")) == v.as_bool().unwrap_or(true),
            "text" | "text_gone" | "selector" => post.get(k).and_then(Value::as_bool).unwrap_or(false),
            "value" => match (post.get("value").and_then(Value::as_str), v.as_str()) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            },
            _ => continue,
        };
        out.insert(k.clone(), json!(met));
    }
    out
}

/// What visibly happened between `pre` and `post`, whether or not the caller
/// stated an expectation.
pub fn observed_effect(pre: &Value, post: Option<&Value>) -> Value {
    let Some(post) = post else {
        return json!({"navigating": true, "none_observed": false,
                      "note": "the page did not answer after the action; it is most likely mid-navigation"});
    };
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let navigated = s(pre, "gen") != s(post, "gen");
    let url_changed = s(pre, "url") != s(post, "url");
    let title_changed = s(pre, "title") != s(post, "title");
    let mutations = if navigated {
        Value::Null
    } else {
        json!(post.get("mc").and_then(Value::as_i64).unwrap_or(0) - pre.get("mc").and_then(Value::as_i64).unwrap_or(0))
    };
    let none = !navigated && !url_changed && !title_changed && mutations.as_i64() == Some(0);
    json!({"navigated": navigated, "url_changed": url_changed, "url": s(post, "url"),
           "title_changed": title_changed, "dom_mutations": mutations, "none_observed": none})
}

/// How often the page is read after an action, and how long it must have been
/// still for the step to be over.
const EFFECT_POLL_MS: u64 = 40;
const EFFECT_QUIET_MS: u64 = 120;

/// Has the page reacted and come to rest? `quiet_ms` is how long two reads have
/// agreed. A page that has shown nothing yet is not at rest: it may be about to.
fn came_to_rest(pre: &Value, post: &Value, quiet_ms: u64) -> bool {
    quiet_ms >= EFFECT_QUIET_MS
        && post["ready"] == "complete"
        && observed_effect(pre, Some(post))["none_observed"] == json!(false)
}

/// Read the post-action state until `expect` holds or the time runs out. With
/// no expectation it returns once the page has reacted and gone quiet, and
/// never later than 600 ms (it used to sleep all 600 on every click), so
/// `observed_effect` is still reported. Evals that fail (a navigation tears the context down) are
/// retried, never read as success.
pub async fn verify_effect(
    c: &mut CdpClient,
    pre: &Value,
    expect: Option<&Value>,
    index: Option<usize>,
) -> Value {
    let started = std::time::Instant::now();
    let empty = json!({});
    let exp = expect.unwrap_or(&empty);
    let budget_ms = if expect.is_some() {
        exp.get("timeout_ms").and_then(Value::as_u64).unwrap_or(3000).clamp(100, 15000)
    } else {
        600
    };
    let js = effect_post_js(exp, index);
    let mut post: Option<Value> = None;
    let mut results = serde_json::Map::new();
    let mut still_since = started;
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(EFFECT_POLL_MS)).await;
        if let Ok(v) = c.eval(&js, 5).await {
            if v.is_object() {
                results = expect_results(exp, pre, &v);
                if post.as_ref() != Some(&v) {
                    still_since = std::time::Instant::now();
                }
                post = Some(v);
            }
        }
        let done = if expect.is_some() {
            !results.is_empty() && results.values().all(|b| b == &json!(true))
        } else {
            post.as_ref().is_some_and(|p| came_to_rest(pre, p, still_since.elapsed().as_millis() as u64))
        };
        if done || started.elapsed().as_millis() as u64 >= budget_ms {
            break;
        }
    }
    let waited = started.elapsed().as_millis() as u64;
    let effect = observed_effect(pre, post.as_ref());
    let mut out = json!({"observed_effect": effect, "waited_ms": waited});
    if expect.is_some() {
        let unmet: Vec<&String> = results.iter().filter(|(_, v)| *v != &json!(true)).map(|(k, _)| k).collect();
        let met = post.is_some() && unmet.is_empty();
        out["expect"] = json!({"met": met, "results": results, "unmet": unmet, "timeout_ms": budget_ms,
            "timeout_reason": if met { Value::Null } else if post.is_none() {
                json!("the page never answered after the action (still navigating?)")
            } else {
                json!(format!("not met within {budget_ms}ms: {}", unmet.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")))
            }});
    }
    out
}

/// Grounded pointer click on /state element `index`. Returns `Ok(Err((status,
/// body)))` for a refusal the caller can act on, `Err` for a transport fault.
pub async fn click_grounded(
    c: &mut CdpClient,
    index: usize,
    observation_id: Option<&str>,
    force: bool,
    what: &str,
) -> anyhow::Result<Result<Value, (u16, Value)>> {
    let g = c.eval(&ground_js(index, observation_id), 20).await?;
    if let Some(refusal) = ground_refusal(&g, what) {
        return Ok(Err(refusal));
    }
    if let (Some(by), false) = (g.get("obscured_by").and_then(Value::as_str), force) {
        return Ok(Err((409, obscured_refusal(what, by))));
    }
    let (x, y) = (g["x"].as_f64().unwrap_or(0.0), g["y"].as_f64().unwrap_or(0.0));
    click_xy(c, x, y).await?;
    Ok(Ok(json!({"ref": format!("e{index}"), "tag": g["tag"], "name": g["name"],
                 "x": x.round(), "y": y.round(), "stable": g["stable"], "obscured_by": g["obscured_by"]})))
}

/// Navigate the page and wait (bounded) for `document.readyState` to reach
/// `complete`; a slow page degrades to "still loading", never a hang. Then
/// re-inject the capture shim (parity with Python `_bu_open` re-injecting
/// per navigation) and run the landing check.
/// Wait (bounded) until the launch tab has left about:blank and finished
/// loading. Logs `browser_start_settle_timeout` when the page is still loading
/// at the deadline, so a sweep sees starts that return early.
/// What [`settle_launch_tab`] saw at the end of its wait.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchSettle {
    pub landed: String,
    pub ready_state: String,
    pub settled: bool,
    pub waited_ms: u64,
}

async fn settle_launch_tab(port: u16, session: &str, url: &str) -> LaunchSettle {
    let budget = std::time::Duration::from_millis(
        std::env::var("AMUX_BROWSER_START_SETTLE_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000),
    );
    let began = std::time::Instant::now();
    let deadline = began + budget;
    let blank = |u: &str| u.is_empty() || u == "about:blank";
    let mut ws = None;
    let mut last_url = String::new();
    while std::time::Instant::now() < deadline {
        if let Ok(tabs) = cdp_list(port).await {
            if let Some(t) = tabs.as_array().and_then(|ts| ts.iter().find(|t| t.get("type").and_then(Value::as_str) == Some("page"))) {
                last_url = t.get("url").and_then(Value::as_str).unwrap_or("").to_string();
                if !blank(&last_url) {
                    ws = t.get("webSocketDebuggerUrl").and_then(Value::as_str).map(str::to_string);
                    break;
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    // The tab list shows a PENDING navigation's url, and the about:blank
    // document it replaces already reads readyState "complete". So ask the
    // document itself, and accept only a loaded document that is no longer
    // about:blank. Measured: checking the list and readyState alone returned
    // after 127 ms on a page that took 2 s, and the next read was still blank.
    let mut ready = String::new();
    if let Some(ws) = ws {
        if let Ok(mut c) = CdpClient::connect(&ws).await {
            while std::time::Instant::now() < deadline {
                if let Ok(v) = c.eval("JSON.stringify([location.href, document.readyState])", 3).await {
                    let pair: Vec<String> = v.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
                    if let [href, state] = pair.as_slice() {
                        last_url = href.clone();
                        ready = state.clone();
                        if !blank(href) && state == "complete" {
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
        }
    }
    let ready = if blank(&last_url) { String::new() } else { ready };
    let waited_ms = began.elapsed().as_millis() as u64;
    let settled = ready == "complete";
    if settled {
        tracing::info!(session, url, landed = %last_url, waited_ms, measured = true, n_considered = 1,
            verdict = "browser_start_settled", "browser start waited for the requested page to load");
    } else {
        tracing::warn!(session, url, landed = %last_url, ready_state = %ready, waited_ms, measured = true, n_considered = 1,
            verdict = "browser_start_settle_timeout",
            "browser start returned before the requested page finished loading; the first read may see a partial or blank page");
    }
    LaunchSettle { landed: last_url, ready_state: ready, settled, waited_ms }
}

/// The caller-facing sentence for a start whose page had not loaded. The
/// timeout used to reach only the server log, so the worker got `ok: true`,
/// read `about:blank` and had to discover the gap itself (2026-10-26, four
/// times in one NetSuite session).
pub fn unsettled_start_note(s: &LaunchSettle) -> Option<String> {
    if s.settled {
        return None;
    }
    let landed = if s.landed.is_empty() { "about:blank" } else { s.landed.as_str() };
    Some(format!(
        "the requested page had not finished loading after {}ms (tab is on {landed}, readyState {:?}); \
         run state again before acting, and do not treat this page as the target yet",
        s.waited_ms,
        if s.ready_state.is_empty() { "unknown" } else { s.ready_state.as_str() }
    ))
}

pub async fn navigate_and_settle(c: &mut CdpClient, url: &str) -> anyhow::Result<Value> {
    c.call(
        "Page.navigate",
        json!({ "url": url }),
        std::time::Duration::from_secs(20),
    )
    .await?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut ready = String::new();
    loop {
        if let Ok(v) = c.eval("document.readyState", 5).await {
            ready = v.as_str().unwrap_or("").to_string();
            if ready == "complete" {
                break;
            }
        }
        if std::time::Instant::now() > deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    let _ = c.eval(CAPTURE_JS, 10).await;
    // WHERE WE LANDED IS A TARGET FACT, NOT A PAGE FACT (AC-324).
    //
    // A cross-origin navigation SWAPS the renderer process, which invalidates
    // the execution context this CdpClient is bound to. `location.href` then
    // evaluates in the dead pre-swap context and returns the OLD url — for a
    // navigation that had briefly shown Chrome's error page, that is
    // `chrome-error://chromewebdata/`, so a page that loaded perfectly reports
    // nav_failed.
    //
    // Measured on cloud.amux.io: amux said `nav_failed: true, landed:
    // chrome-error://` while the tab read `https://cloud.amux.io/` at +0s, +3s
    // and +8s. That false verdict blocked all god-mode UI verification of
    // prospect envs and sent two sessions chasing DNS, certificates and a
    // "poisoned" browser profile — none of which were involved.
    //
    // `Page.getNavigationHistory` is answered by the BROWSER about the target,
    // not by a script inside a renderer that may no longer exist, so it
    // survives the swap. The eval stays as a fallback for the case where the
    // history call is unavailable.
    let landed = match c
        .call(
            "Page.getNavigationHistory",
            json!({}),
            std::time::Duration::from_secs(10),
        )
        .await
        .ok()
        .and_then(|v| {
            let idx = v.get("currentIndex")?.as_i64()?;
            let entries = v.get("entries")?.as_array()?;
            entries
                .get(idx as usize)?
                .get("url")?
                .as_str()
                .map(str::to_string)
        }) {
        Some(u) if !u.is_empty() => u,
        _ => c
            .eval("location.href", 10)
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default(),
    };
    let mut out = json!({ "ok": true, "url": landed, "ready_state": ready });
    // Landing check (Python `_bu_landing_check`): an open that cannot fail
    // sends the caller to debug the wrong layer — every later verb would run
    // against an error page or about:blank, not their page.
    if landed.starts_with("chrome-error://") {
        out["nav_failed"] = json!(true);
        out["landed"] = json!(landed);
        out["why"] = json!(format!(
            "Chromium refused to load {url}. For amux's own https://localhost this is the \
             self-signed certificate — the browser has no exception for it."
        ));
        out["hint"] = json!("every subsequent verb runs against the error page, not your page");
    } else if landed == "about:blank" && !url.is_empty() && url != "about:blank" {
        out["nav_failed"] = json!(true);
        out["landed"] = json!(landed);
        out["why"] = json!(format!("navigation to {url} left the page on about:blank"));
        out["hint"] = json!("every subsequent verb runs against a blank page, not your page");
    }
    Ok(out)
}

/// Page.captureScreenshot → PNG on disk, same output shape as Python's
/// driver screenshot (`~/.amux/browser-screenshots/<backend>-<session>.png`,
/// response carries `path`). Zero decoded bytes is an ERROR — a 0-byte file
/// reading as success is the lie ethos rule 7 exists for.
/// The window state Chrome reports for this target's window ("normal",
/// "minimized", "maximized", "fullscreen") with the window id, or `None` when
/// there is no window to ask about (headless) or the call is refused. Callers
/// read `None` as "not minimised" — the pre-AMUX-4357 behaviour.
pub async fn window_state(c: &mut CdpClient) -> Option<(u64, String)> {
    let w = c
        .call(
            "Browser.getWindowForTarget",
            json!({}),
            std::time::Duration::from_secs(5),
        )
        .await
        .ok()?;
    let id = w.get("windowId").and_then(Value::as_u64)?;
    let b = c
        .call(
            "Browser.getWindowBounds",
            json!({ "windowId": id }),
            std::time::Duration::from_secs(5),
        )
        .await
        .ok()?;
    let state = b.get("bounds")?.get("windowState")?.as_str()?.to_string();
    Some((id, state))
}

/// AMUX-4357 (owner, 2026-09-10: "when using amux browser, the browser keeps
/// overriding the screen on my macbook — make it minimized by default").
/// Chrome activates its window on launch, and a fleet that starts browsers
/// all day keeps taking the human's screen. Minimising over CDP needs no
/// Automation permission (an osascript would prompt on every rebuild, the
/// same re-prompt AMUX-3527 is about).
///
/// Measured 2026-09-11 on this box, the shape the screenshot path relies on:
/// the ACTIVE tab still renders and captures while minimised (20 KB PNG in
/// 67 ms); a BACKGROUND tab blocks on capture until restored; and BOTH
/// `Page.bringToFront` and `Target.activateTarget` restore the window, while
/// `Page.navigate` and a new tab leave it minimised.
pub async fn minimize_window(c: &mut CdpClient) -> anyhow::Result<u64> {
    let (id, _) = window_state(c).await.ok_or_else(|| {
        anyhow::anyhow!("Browser.getWindowForTarget reported no window for this target")
    })?;
    c.call(
        "Browser.setWindowBounds",
        json!({ "windowId": id, "bounds": { "windowState": "minimized" } }),
        std::time::Duration::from_secs(5),
    )
    .await?;
    Ok(id)
}

/// How long a page stays awake after the last amux action on it. Shorter than the
/// reaper's idle window, which reads a held page as one somebody is driving.
const AWAKE_S: u64 = 120;

/// Pages being kept awake, by socket, and until when.
static AWAKE: Mutex<std::collections::BTreeMap<String, std::time::Instant>> = Mutex::new(std::collections::BTreeMap::new());

/// Keep the page an action is about to drive awake while its window is minimized.
///
/// Chrome calls such a page hidden and stops drawing it, so anything waiting for a
/// frame waits forever: from 319c0c933, which minimized every Chrome-synced
/// profile, LinkedIn's editor held each video and never moved on (measured
/// 2026-12-24: hidden, 0 frames a second; held, visible, 51). The emulation ends
/// with the connection that asked for it, so one is held open.
pub fn keep_awake(ws_url: &str) {
    let until = std::time::Instant::now() + Duration::from_secs(AWAKE_S);
    if AWAKE.lock().unwrap_or_else(|e| e.into_inner()).insert(ws_url.to_string(), until).is_some() {
        return;
    }
    let ws = ws_url.to_string();
    tokio::spawn(async move {
        if let Err(e) = hold_awake(&ws, Duration::from_secs(1)).await {
            // The page closed, or its window cannot be asked about. The next action
            // on it starts over. On a normal end the hold removed its own entry.
            tracing::debug!(error = %e, "browser: a page is no longer kept awake");
            AWAKE.lock().unwrap_or_else(|e| e.into_inner()).remove(&ws);
        }
    });
}

/// Hold the page on `ws` awake while its window is minimized, until its time in
/// [`AWAKE`] runs out or it closes. A window somebody opens is left alone.
async fn hold_awake(ws: &str, poll: Duration) -> anyhow::Result<()> {
    let mut c = CdpClient::connect(ws).await?;
    let mut held = false;
    loop {
        let (_, state) = window_state(&mut c).await.ok_or_else(|| anyhow::anyhow!("the page closed or has no window"))?;
        let want = state == "minimized";
        if want != held {
            c.call("Emulation.setFocusEmulationEnabled", json!({ "enabled": want }), Duration::from_secs(5)).await?;
            held = want;
            if held {
                tracing::info!(target: "amux::browser", verdict = "browser_page_kept_awake", measured = true, n_considered = 1,
                    "a page in a minimized window is kept drawing while it is driven");
            }
        }
        tokio::time::sleep(poll).await;
        let mut leases = AWAKE.lock().unwrap_or_else(|e| e.into_inner());
        if leases.get(ws).is_none_or(|until| std::time::Instant::now() >= *until) {
            leases.remove(ws);
            return Ok(());
        }
    }
}

/// Default ON. `AMUX_BROWSER_START_MINIMIZED=0` (or `false`) in server.env
/// keeps a headed launch on screen, for a box whose owner wants to watch it.
pub fn start_minimized_by_default() -> bool {
    match std::env::var("AMUX_BROWSER_START_MINIMIZED") {
        Ok(v) => !(v.trim() == "0" || v.trim().eq_ignore_ascii_case("false")),
        Err(_) => true,
    }
}

/// Minimise the browser we JUST launched, addressed by its own CDP port. This
/// deliberately does NOT go through `connect_session`/`resolve_page`, which run
/// `adopt_if_orphaned` machine-wide and would disturb OTHER profiles' registry
/// entries (that reaped a peer's staged browser in a unit test — AMUX-4357).
/// Best-effort: a failure logs and returns false, never fails the start.
async fn minimize_launched(port: u16) -> bool {
    let ws = match cdp_list(port).await.ok().and_then(|tabs| {
        tabs.as_array().and_then(|ts| {
            ts.iter()
                .find(|t| t.get("type").and_then(Value::as_str) == Some("page"))
                .and_then(|t| t.get("webSocketDebuggerUrl").and_then(Value::as_str))
                .map(str::to_string)
        })
    }) {
        Some(ws) => ws,
        None => {
            tracing::warn!(
                port,
                "browser: no page target to minimise after launch (AMUX-4357)"
            );
            return false;
        }
    };
    match CdpClient::connect(&ws).await {
        Ok(mut cdp) => match minimize_window(&mut cdp).await {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(port, error = %e, "browser: minimise-after-launch failed (AMUX-4357)");
                false
            }
        },
        Err(e) => {
            tracing::warn!(port, error = %e, "browser: could not connect to minimise after launch (AMUX-4357)");
            false
        }
    }
}

fn write_screenshot(r: &Value, home: &Path, session: &str) -> anyhow::Result<(PathBuf, usize)> {
    let b64 = r
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Page.captureScreenshot returned no data"))?;
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| anyhow::anyhow!("screenshot base64 decode: {e}"))?;
    if bytes.is_empty() {
        anyhow::bail!("Page.captureScreenshot returned zero bytes");
    }
    let dir = home.join("browser-screenshots");
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(format!("native-{}.png", safe_file_component(session)));
    std::fs::write(&file, &bytes)?;
    Ok((file, bytes.len()))
}

pub async fn screenshot_to_file(
    c: &mut CdpClient,
    home: &Path,
    session: &str,
) -> anyhow::Result<(PathBuf, usize)> {
    // Capturing evidence must never activate a user's desktop. Headless is the
    // start API default; explicitly headed/minimized windows stay where they are.
    let r = c.call("Page.captureScreenshot", json!({"format":"png", "fromSurface":true}),
        std::time::Duration::from_secs(30)).await.map_err(|e| {
        tracing::warn!(session, error=%e, verdict="capture_failed_without_focus",
            "browser: background capture failed; window was not raised");
        anyhow::anyhow!("background capture failed without changing focus: {e}; use a headless browser or explicitly identify the window")
    })?;
    write_screenshot(&r, home, session)
}

/// Session names come from callers; a name is a FILE component here, so
/// anything path-shaped is flattened (Python interpolates the raw name —
/// deliberately not ported).
pub fn safe_file_component(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.trim_matches(['.', '_']).is_empty() {
        "amux".into()
    } else {
        cleaned
    }
}

// ---- profile registry writes (Python `_bu_registry_register` etc.) --------

fn registry_path(home: &Path) -> PathBuf {
    home.join("playwright-auth").join("profiles.json")
}

pub fn registry_save(home: &Path, reg: &serde_json::Map<String, Value>) -> anyhow::Result<()> {
    let path = registry_path(home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Write-then-rename, like Python: a torn write must not eat the registry.
    let tmp = path.with_file_name("profiles.json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_string_pretty(&Value::Object(reg.clone()))?,
    )?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Ensure a profile is registered; add `host` to its domains, set `label`
/// when given, bump `updated`. Returns the entry (Python
/// `_bu_registry_register`).
pub fn registry_register(
    home: &Path,
    name: &str,
    host: &str,
    label: &str,
) -> anyhow::Result<Value> {
    let mut reg = registry_load(home);
    let mut entry = match reg.get(name) {
        Some(Value::Object(m)) => m.clone(),
        _ => serde_json::Map::new(),
    };
    entry.entry("domains").or_insert_with(|| json!([]));
    entry.entry("label").or_insert_with(|| json!(""));
    if !host.is_empty() {
        if let Some(doms) = entry.get_mut("domains").and_then(Value::as_array_mut) {
            if !doms.iter().any(|d| d.as_str() == Some(host)) {
                doms.push(json!(host));
            }
        }
    }
    if !label.is_empty() {
        entry.insert("label".into(), json!(label));
    }
    entry.insert("updated".into(), json!(chrono::Utc::now().timestamp()));
    let entry_v = Value::Object(entry);
    reg.insert(name.to_string(), entry_v.clone());
    registry_save(home, &reg)?;
    Ok(entry_v)
}

/// Python's GET /api/browser/pw-profiles listing: profile DIRS under
/// `playwright-auth/profiles` plus `default` when the bare profile exists.
pub fn pw_profiles(home: &Path) -> Vec<String> {
    let mut out = std::collections::BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(home.join("playwright-auth").join("profiles")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_dir() && !name.starts_with('.') {
                out.insert(name);
            }
        }
    }
    if home.join("playwright-auth").join("profile").is_dir() {
        out.insert("default".into());
    }
    out.into_iter().collect()
}

/// DELETE /api/browser/profile/{name}. DELIBERATE deviation from Python:
/// Python resolves an unknown name into the REAL Chrome user-data-dir and
/// `rmtree`s it — deleting a human's actual Chrome profile directory. The
/// native port refuses anything outside amux-owned dirs, the rule every
/// other mutation in this module already follows (see module docs).
pub fn delete_profile(home: &Path, name: &str) -> Result<Value, (u16, Value)> {
    if name == "default" {
        return Err((
            400,
            json!({ "error": "refusing to delete the default profile" }),
        ));
    }
    let dir = resolve_profile_dir(home, &chrome_user_data_dir(), name);
    if !dir.is_dir() {
        return Err((404, json!({ "error": "no such profile" })));
    }
    if !is_amux_owned(home, &dir) {
        return Err((
            400,
            json!({
                "error": format!(
                    "profile {name:?} resolves into the real Chrome user-data-dir — refusing to \
                     delete a human's browser profile (native-only guard; amux-owned profiles \
                     live under playwright-auth/)"
                ),
                "path": dir.display().to_string(),
            }),
        ));
    }
    if let Err(e) = std::fs::remove_dir_all(&dir) {
        return Err((500, json!({ "error": e.to_string() })));
    }
    let mut reg = registry_load(home);
    if reg.remove(name).is_some() {
        let _ = registry_save(home, &reg);
    }
    Ok(json!({ "ok": true, "deleted": name }))
}

// ---- identify: which of these windows is the one amux drives? -------------
//
// AF-496. amux launches Chrome into its OWN --user-data-dir, so the window it
// opens is a second, visually identical Chrome beside the human's. Nothing in
// it says so. Measured in a live onboarding session (Doron + the owner, 2026-09-04):
// the user signed into HubSpot in the WRONG window, was corrected three times
// ("that browser was already open", "go into the browser window that was
// CREATED when it's trying to configure the profile"), and asked the question
// the product could not answer — "should I trust it, it does look like two
// different browsers?"
//
// amux HOLDS the answer the whole time: pid, CDP port, profile, and which lane
// started it. It just never puts it anywhere the human is looking, which is the
// window itself. `identify` does two independent things so a failure of either
// still leaves a signal:
//
//   1. draws a banner IN the page naming the profile and the lane, which is
//      visible without touching anything and labels EVERY amux window at once
//      when no profile is named;
//   2. raises that window, which answers "show me" when there is one to show.
//
// The unlabelled window is then the human's own, by elimination — the property
// that makes the no-profile form worth having.

/// How long the identify banner stays on screen.
pub fn identify_banner_ms() -> u64 {
    std::env::var("AMUX_BROWSER_IDENTIFY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(12_000)
}

/// The JS an identify injects into one page.
///
/// Pure, and every interpolated value goes through `serde_json::to_string` — a
/// profile name is caller-supplied and would otherwise be JS injected into the
/// page this banner is meant to make trustworthy.
///
/// Returns the number of banners it placed (1), so the caller can tell a page
/// that RAN the script from one that merely did not error.
pub fn identify_js(profile: &str, started_by: &str, ms: u64) -> String {
    let p = serde_json::to_string(profile).unwrap_or_else(|_| "\"?\"".into());
    let b = serde_json::to_string(started_by).unwrap_or_else(|_| "\"?\"".into());
    format!(
        r#"(() => {{
  const ID = 'amux-identify-banner';
  document.getElementById(ID)?.remove();
  const el = document.createElement('div');
  el.id = ID;
  el.setAttribute('data-amux', 'identify');
  el.style.cssText = [
    'position:fixed','top:0','left:0','right:0','z-index:2147483647',
    'background:#1f6feb','color:#fff','padding:10px 14px',
    'font:600 14px/1.4 -apple-system,BlinkMacSystemFont,Segoe UI,sans-serif',
    'box-shadow:0 2px 8px rgba(0,0,0,.35)','text-align:center',
    'pointer-events:none','white-space:normal'
  ].join(';');
  const started = {b} ? (' · started by ' + {b}) : '';
  el.textContent = 'This window is the amux browser · profile ' + {p} + started
    + ' — sign in HERE and the worker inherits the login. Any Chrome window without this bar is your own.';
  (document.body || document.documentElement).appendChild(el);
  setTimeout(() => document.getElementById(ID)?.remove(), {ms});
  return 1;
}})()"#
    )
}

/// What one browser's identify actually managed to do.
///
/// Every field is an OUTCOME, not an intention: `labeled` counts pages the
/// banner script returned from, `raise_supported` says whether raising is even
/// implemented on this platform, and both error strings are kept. A caller
/// reading `labeled: 0, raised: false` with no errors would be reading a lie,
/// so there is no path that produces it silently (ethos rule 4).
#[derive(Debug, Clone, serde::Serialize)]
pub struct IdentifiedBrowser {
    pub profile: String,
    pub started_by: String,
    pub pid: u32,
    pub cdp_port: u16,
    /// Page targets the banner was injected into.
    pub labeled: usize,
    /// Page targets CDP listed at all. `labeled < pages` means some tab refused.
    pub pages: usize,
    pub raised: bool,
    pub raise_supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raise_error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// Bring a running app to the front by pid.
///
/// macOS only, deliberately: `Page.bringToFront` raises the TAB within its
/// Chrome window but does not activate the application, and with two Chrome
/// processes (the human's and amux's) the one the user is staring at stays on
/// top. System Events activates by unix id, which is exactly the identity amux
/// already records. On any other platform this returns the reason rather than
/// a bare failure, so `raise_supported: false` and "it did not work" stay
/// distinguishable.
pub async fn raise_app_by_pid(pid: u32) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Err("raising a window by pid is implemented on macOS only".into());
    }
    let script = format!(
        "tell application \"System Events\" to set frontmost of (first process whose unix id is {pid}) to true"
    );
    // BOUNDED, because this can BLOCK INDEFINITELY and did (measured on the very
    // first live call of this endpoint, 2026-09-04: 2 minutes, then the client
    // gave up). macOS gates Automation between processes: the first System
    // Events call from a process that has not been granted it puts up a consent
    // dialog and `osascript` waits on the human. A "which window is it" button
    // that hangs the request is worse than one that says it could not tell you,
    // so the timeout is short and its message NAMES the likely cause rather
    // than reporting a generic timeout nobody can act on.
    //
    // kill_on_drop, per tests/kill_on_drop_guard.rs: a dropped timeout future
    // otherwise leaves the osascript child unreaped.
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        tokio::process::Command::new("osascript")
            .arg("-e")
            .arg(&script)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| {
        "osascript did not answer within 8s — macOS is most likely showing an Automation \
         consent dialog for System Events. Approve it once (System Settings > Privacy & \
         Security > Automation) and the raise works from then on."
            .to_string()
    })?
    .map_err(|e| format!("osascript: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if stderr.is_empty() {
        format!("osascript exited {}", out.status)
    } else {
        stderr
    })
}

/// Label every page of ONE running browser, and optionally raise its window.
pub async fn identify_one(
    profile: &str,
    started_by: &str,
    pid: u32,
    port: u16,
    raise: bool,
) -> IdentifiedBrowser {
    let mut out = IdentifiedBrowser {
        profile: profile.to_string(),
        started_by: started_by.to_string(),
        pid,
        cdp_port: port,
        labeled: 0,
        pages: 0,
        raised: false,
        raise_supported: cfg!(target_os = "macos"),
        raise_error: None,
        errors: Vec::new(),
    };
    let js = identify_js(profile, started_by, identify_banner_ms());
    match cdp_list(port).await {
        Ok(tabs) => {
            let pages: Vec<Value> = tabs
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            out.pages = pages.len();
            for t in &pages {
                let ws = t
                    .get("webSocketDebuggerUrl")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if ws.is_empty() {
                    out.errors
                        .push("a page target had no webSocketDebuggerUrl".into());
                    continue;
                }
                match CdpClient::connect(ws).await {
                    Ok(mut c) => match c.eval(&js, 10).await {
                        Ok(_) => out.labeled += 1,
                        Err(e) => out.errors.push(format!("banner: {e}")),
                    },
                    Err(e) => out.errors.push(format!("connect: {e}")),
                }
            }
        }
        Err(e) => out.errors.push(format!("cdp_list: {e}")),
    }
    if raise {
        match raise_app_by_pid(pid).await {
            Ok(()) => out.raised = true,
            Err(e) => out.raise_error = Some(e),
        }
    }
    out
}

#[cfg(test)]
mod identify_tests {
    use super::*;

    /// The banner has to say the thing that DISCRIMINATES, not just "amux".
    /// A bar reading "amux browser" on one window still leaves the human
    /// wondering what the other window is; the sentence about an unlabelled
    /// window is what closes it, and it is the sentence the owner had to say out
    /// loud three times.
    #[test]
    fn the_banner_names_the_profile_and_says_what_an_unlabelled_window_means() {
        let js = identify_js("hubspot", "gtm-engine", 12_000);
        assert!(
            js.contains("\"hubspot\""),
            "the profile is not in the banner: {js}"
        );
        assert!(
            js.contains("\"gtm-engine\""),
            "the starting lane is not in the banner: {js}"
        );
        assert!(
            js.contains("without this bar is your own"),
            "the banner never says what an UNLABELLED window is, which is the whole answer"
        );
        assert!(
            js.contains("12000"),
            "the self-removal timeout is not the one asked for"
        );
    }

    /// A profile name is caller-supplied (`POST /profile/create {name}`), and
    /// this script is injected into a page. Interpolating the name raw would
    /// let a profile named `"; fetch(...)` run arbitrary JS in whatever site
    /// the human is signed into — in the window whose entire purpose is to be
    /// the trustworthy one.
    #[test]
    fn a_profile_name_cannot_break_out_of_the_banner_string() {
        let hostile = "a\"; document.title='pwned'; //";
        let js = identify_js(hostile, "amux", 5);
        assert!(
            !js.contains(hostile),
            "the raw profile name reached the script unescaped: {js}"
        );
        assert!(
            js.contains(&serde_json::to_string(hostile).unwrap()),
            "the name is not present as a JSON-escaped literal either: {js}"
        );
    }

    /// The banner removes itself. A permanent overlay on a page the worker then
    /// drives would sit on top of the buttons it needs to click.
    #[test]
    fn the_banner_removes_itself() {
        let js = identify_js("default", "amux", 900);
        assert!(js.contains("setTimeout"), "nothing schedules the removal");
        assert!(js.contains("remove()"), "nothing removes it");
        assert!(
            js.contains("pointer-events:none"),
            "the banner can swallow clicks while it is up"
        );
    }

    #[test]
    fn the_banner_duration_is_configurable_and_a_zero_falls_back() {
        let key = "AMUX_BROWSER_IDENTIFY_MS";
        let prior = std::env::var(key).ok();
        // SAFETY: single-threaded test; restored below.
        unsafe { std::env::set_var(key, "3000") };
        assert_eq!(identify_banner_ms(), 3000);
        unsafe { std::env::set_var(key, "0") };
        assert_eq!(
            identify_banner_ms(),
            12_000,
            "0 would mean a banner nobody can read"
        );
        unsafe { std::env::set_var(key, "not-a-number") };
        assert_eq!(identify_banner_ms(), 12_000);
        match prior {
            Some(v) => unsafe { std::env::set_var(key, v) },
            None => unsafe { std::env::remove_var(key) },
        }
    }

    /// `raise_supported` is a claim about the PLATFORM, and it has to match
    /// what `raise_app_by_pid` will actually attempt — otherwise a Linux caller
    /// reads `raise_supported: true, raised: false` and goes looking for a
    /// window manager problem that does not exist.
    #[tokio::test]
    async fn a_platform_that_cannot_raise_says_so_rather_than_failing_silently() {
        if cfg!(target_os = "macos") {
            // pid 1 is launchd: System Events refuses it, which is the point —
            // the call is ATTEMPTED here, so the error is a real one.
            let r = raise_app_by_pid(1).await;
            assert!(r.is_err(), "raising launchd should not report success");
        } else {
            let r = raise_app_by_pid(1).await;
            assert_eq!(
                r.unwrap_err(),
                "raising a window by pid is implemented on macOS only"
            );
        }
    }
}

#[cfg(test)]
mod import_error_tests {
    use super::*;

    /// THE CELL THIS EXISTS FOR. A user clicked "import on first use", got one
    /// line, and neither they nor the person walking them through it could read
    /// it. Every message from this path must now name what was attempted, both
    /// paths, and a remedy.
    #[test]
    fn every_import_failure_names_the_step_both_paths_and_a_remedy() {
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::AlreadyExists,
            std::io::ErrorKind::StorageFull,
            std::io::ErrorKind::Other,
        ] {
            let m = import_failure_message(
                "the final rename into place",
                Path::new("/from/here"),
                Path::new("/to/there"),
                kind,
                "some raw error",
            );
            assert!(
                m.contains("the final rename into place"),
                "{kind:?}: no step: {m}"
            );
            assert!(m.contains("/from/here"), "{kind:?}: no source path: {m}");
            assert!(
                m.contains("/to/there"),
                "{kind:?}: no destination path: {m}"
            );
            assert!(
                m.contains("some raw error"),
                "{kind:?}: the raw error was swallowed: {m}"
            );
            assert!(
                m.contains("Most likely:"),
                "{kind:?}: no cause offered: {m}"
            );
        }
    }

    /// The remedy that actually resolves the common case on a fresh Mac, and the
    /// one nobody guesses from "Permission denied": Chrome's profile lives under
    /// ~/Library/Application Support, which is TCC-protected, so the server needs
    /// Full Disk Access. Two clicks, invisible from the errno.
    #[test]
    fn a_permission_error_points_at_full_disk_access_not_at_file_modes() {
        let m = import_failure_message(
            "the copy of the source profile",
            Path::new("/src"),
            Path::new("/dst"),
            std::io::ErrorKind::PermissionDenied,
            "Permission denied (os error 13)",
        );
        assert!(m.contains("Full Disk Access"), "{m}");
        assert!(m.contains("Privacy & Security"), "{m}");
        assert!(
            m.contains("Nothing needs to be deleted or recreated"),
            "the reader is left thinking they must start over: {m}"
        );
    }

    /// Each errno gets its OWN cause. A single generic sentence would be exactly
    /// as green against this suite's first cell while telling every reader the
    /// same useless thing.
    #[test]
    fn different_errnos_produce_different_causes() {
        let mk = |k, raw| import_failure_message("s", Path::new("/a"), Path::new("/b"), k, raw);
        let perm = mk(std::io::ErrorKind::PermissionDenied, "x");
        let nf = mk(std::io::ErrorKind::NotFound, "x");
        let ae = mk(std::io::ErrorKind::AlreadyExists, "x");
        let full = mk(std::io::ErrorKind::StorageFull, "x");
        let xdev = mk(std::io::ErrorKind::Other, "Cross-device link (os error 18)");
        let unknown = mk(std::io::ErrorKind::Other, "something nobody mapped");
        let all = [&perm, &nf, &ae, &full, &xdev, &unknown];
        for (i, a) in all.iter().enumerate() {
            for b in all.iter().skip(i + 1) {
                assert_ne!(a, b, "two errnos produced the same message");
            }
        }
        assert!(nf.contains("is NOT the directory name"), "{nf}");
        assert!(xdev.contains("different filesystems"), "{xdev}");
    }

    /// An unmapped errno says it is unmapped. Presenting a guess as the likely
    /// cause is how someone spends an hour on the wrong thing; saying "this is
    /// all amux knows, and that is worth reporting" costs nothing and is true.
    #[test]
    fn an_unmapped_errno_admits_it_rather_than_guessing() {
        let m = import_failure_message(
            "s",
            Path::new("/a"),
            Path::new("/b"),
            std::io::ErrorKind::Other,
            "errno 12345",
        );
        assert!(m.contains("no known-cause mapping"), "{m}");
        assert!(m.contains("errno 12345"), "{m}");
    }
}

// ---- tests ----------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // All tests run against TEMP dirs only — never the live Chrome profiles
    // (repo rule: tests must not touch real profile contents), and never
    // launch Chrome except the #[ignore]d gated tests at the bottom.

    /// AMUX-3708: a tab Chrome still LISTS can be unreachable, and only the
    /// caller that failed to open its socket knows.
    ///
    /// THE SPECIMEN is a pair of 502s 40 seconds apart on 2026-08-25, filed as
    /// one card because they share (status, method, family, target):
    ///   11:12:41  30,006ms  "CDP Page.captureScreenshot timed out after 30s"
    ///   11:13:21      24ms  "WebSocket protocol error: Connection reset
    ///                        without closing handshake"
    /// The first wedged the renderer. The second is its aftermath: the next
    /// request resolved to the SAME target, because `/json/list` still reported
    /// it and the pre-existing fall-through only triggers when a tab is GONE.
    /// Recovery came at 11:13:25 solely because Chrome had by then removed the
    /// target. Every request in that window 502s and nothing shortens it.
    ///
    /// FOUR CELLS, and the last two are the ones that keep this honest. Without
    /// the no-avoid cell, dropping every binding unconditionally would pass. Without
    /// the peer cell, avoiding a target by hijacking a peer's tab would pass.
    /// AMUX-3834 (tailspin): a rebind must not land on a blank tab while a
    /// real page is available, because a blank binding is PERMANENT.
    ///
    /// THE TRAP IS THE `KeepBound` ARM. Once the session is bound to an
    /// about:blank, that tab IS listed, so every later resolve keeps it — the
    /// binding never recovers on its own. Closing the blank tabs did not help
    /// the reporter, because Chrome respawns one and the next rebind takes it
    /// again.
    ///
    /// AND WHY IT LOOKED LIKE A SCREENSHOT BUG: screenshot, eval and action all
    /// resolve through this one rule, so all three showed the blank page. Only
    /// `navigate` escaped, because it passes a URL and re-targets. The reporter
    /// read that asymmetry as "screenshot resolves differently from action";
    /// their own follow-up disproved it when eval hit the blank origin too.
    #[test]
    fn a_profile_holding_copied_logins_never_starts_headless() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("playwright-auth");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("profiles.json"),
            r#"{"copied":{"sync":{"from":"chrome","sites":["linkedin.com"],"every_hours":1}},"plain":{}}"#).unwrap();
        let synced = crate::integrations::browser_login_sync::synced_from_chrome(&registry_load(home.path()), "copied");
        assert!(synced, "the fixture is a synced profile");
        assert!(keep_synced_logins(home.path(), "plain", true).unwrap(), "others start as asked");
        assert!(!keep_synced_logins(home.path(), "copied", false).unwrap());
        let r = keep_synced_logins(home.path(), "copied", true);
        if cfg!(target_os = "macos") {
            assert!(!matches!(r, Ok(true)), "never headless on a Mac: {r:?}");
        } else {
            assert!(r.unwrap(), "a headless Chrome reads them elsewhere");
        }
    }

    #[test]
    fn a_rebind_prefers_a_real_page_over_a_blank_one() {
        let t = |id: &str, url: &str| {
            json!({"id": id, "type": "page",
                   "webSocketDebuggerUrl": format!("ws://127.0.0.1:9/devtools/page/{id}"),
                   "url": url, "title": ""})
        };
        let none = std::collections::HashSet::new();

        // The reporter's shape: a blank tab listed FIRST, the real page after.
        // Chrome's /json/list order is Chrome's, not ours.
        let tabs = vec![
            t("BLANK", "about:blank"),
            t("STUDIO", "https://studio.mixpeek.com/x"),
        ];
        let (choice, _) = choose_target(&tabs, None, &none, None);
        assert_eq!(
            choice,
            TargetChoice::Rebind("STUDIO".into()),
            "a real page must win over a blank one regardless of list order"
        );

        // chrome:// internals are blank-equivalent: a new-tab page is not what
        // a caller means either.
        let tabs = vec![
            t("NEWTAB", "chrome://newtab/"),
            t("STUDIO", "https://studio.mixpeek.com/x"),
        ];
        assert_eq!(
            choose_target(&tabs, None, &none, None).0,
            TargetChoice::Rebind("STUDIO".into()),
            "chrome:// internals lose to a real page too"
        );

        // A PREFERENCE, NOT A FILTER. If blank is all there is, bind to it —
        // the alternative is opening tabs forever when the browser genuinely
        // has nothing else.
        let only_blank = vec![t("BLANK", "about:blank")];
        assert_eq!(
            choose_target(&only_blank, None, &none, None).0,
            TargetChoice::Rebind("BLANK".into()),
            "with nothing else, a blank tab is still usable"
        );

        // THE SECOND PASS (AMUX-3834). Preventing bad rebinds does nothing for
        // a session ALREADY bound to a blank tab: that tab is listed, so the
        // KeepBound arm held it forever and only an explicit navigate escaped.
        // tailspin walked back the first fix on exactly this, correctly — I
        // then reproduced it here, with screenshot and eval BOTH returning
        // about:blank, agreeing with each other and both wrong.
        let stuck = vec![
            t("BLANK", "about:blank"),
            t("STUDIO", "https://studio.mixpeek.com/x"),
        ];
        let (choice, stale) = choose_target(&stuck, Some("BLANK"), &none, None);
        assert_eq!(
            choice,
            TargetChoice::Rebind("STUDIO".into()),
            "a session stuck on blank must self-heal when a real page exists"
        );
        assert!(
            !stale,
            "self-healing off a blank tab is not the wedged-target case"
        );

        // AND IT MUST NOT CHURN. With nothing better available the blank
        // binding is KEPT, or every verb rebinds on every call and the session
        // never holds still.
        let only_blank = vec![t("BLANK", "about:blank"), t("OTHER", "about:blank")];
        assert_eq!(
            choose_target(&only_blank, Some("BLANK"), &none, None).0,
            TargetChoice::KeepBound("BLANK".into()),
            "with nothing better, a blank binding is kept rather than churned"
        );

        // A REAL binding is never disturbed. This rule only ever demotes BLANK.
        let two_real = vec![t("A", "https://a.com/"), t("B", "https://b.com/")];
        assert_eq!(
            choose_target(&two_real, Some("A"), &none, None).0,
            TargetChoice::KeepBound("A".into()),
            "a good binding must survive the presence of other pages"
        );

        // THE CONTROLS, so the preference cannot quietly override the rules it
        // sits inside. `avoid` still wins: a real page the caller just proved
        // unreachable must NOT be picked over a blank one.
        let tabs = vec![
            t("BLANK", "about:blank"),
            t("DEAD", "https://studio.mixpeek.com/x"),
        ];
        assert_eq!(
            choose_target(&tabs, Some("DEAD"), &none, Some("DEAD")).0,
            TargetChoice::Rebind("BLANK".into()),
            "an unreachable real page loses to a usable blank one"
        );
        // And a peer's claim still wins over the preference.
        let claimed: std::collections::HashSet<String> = ["STUDIO".to_string()].into();
        let tabs = vec![
            t("BLANK", "about:blank"),
            t("STUDIO", "https://studio.mixpeek.com/x"),
        ];
        assert_eq!(
            choose_target(&tabs, None, &claimed, None).0,
            TargetChoice::Rebind("BLANK".into()),
            "a real page claimed by a peer must not be hijacked for being real"
        );
    }

    #[test]
    fn a_listed_but_unreachable_target_is_abandoned_and_not_picked_up_again() {
        let tab = |id: &str| json!({"id": id, "type": "page", "webSocketDebuggerUrl": format!("ws://127.0.0.1:9/devtools/page/{id}"), "url": "about:blank", "title": ""});
        let none = std::collections::HashSet::new();

        // 1. The bound target is the one that just refused a socket. It must be
        //    abandoned, reported stale, and NOT handed back.
        let tabs = vec![tab("WEDGED"), tab("SPARE")];
        let (choice, stale) = choose_target(&tabs, Some("WEDGED"), &none, Some("WEDGED"));
        assert!(
            stale,
            "the binding names the unreachable target, so it is stale"
        );
        assert_eq!(
            choice,
            TargetChoice::Rebind("SPARE".into()),
            "must rebind away from the wedged tab, not hand it back"
        );

        // 2. ...and the rebind must not pick it up again. Dropping the binding
        //    makes WEDGED unclaimed, so a rebind that ignores `avoid` selects it
        //    right back: this is the cell that fails if the second filter is lost.
        let only_wedged = vec![tab("WEDGED")];
        let (choice, stale) = choose_target(&only_wedged, Some("WEDGED"), &none, Some("WEDGED"));
        assert!(stale);
        assert_eq!(
            choice,
            TargetChoice::NewTab,
            "with no other tab, open a fresh one rather than re-selecting the wedged target"
        );

        // 3. NO avoid: behaviour is unchanged, and the binding is not stale. A
        //    fix that unbound on every call would satisfy 1 and 2 and break every
        //    ordinary request.
        let (choice, stale) = choose_target(&tabs, Some("WEDGED"), &none, None);
        assert!(
            !stale,
            "an ordinary resolve must never report a stale binding"
        );
        assert_eq!(
            choice,
            TargetChoice::KeepBound("WEDGED".into()),
            "without a failed socket there is nothing to avoid: keep the binding"
        );

        // 4. Avoiding a target must not reach into a PEER's tab. AC-336 is the
        //    card that says one lane never adopts another's; a recovery path that
        //    forgets it would be a regression wearing a fix's clothes.
        let claimed: std::collections::HashSet<String> =
            ["SPARE".to_string()].into_iter().collect();
        let (choice, _) = choose_target(&tabs, Some("WEDGED"), &claimed, Some("WEDGED"));
        assert_eq!(
            choice,
            TargetChoice::NewTab,
            "SPARE belongs to another lane — open a new tab instead of hijacking it"
        );
    }

    /// AMUX-3689: an ANSWERED poll and a SILENT one must not read the same.
    ///
    /// THE SPECIMEN, and it is why this is a test rather than a comment: on
    /// 2026-08-24 `primer` got six `POST /api/browser/start` 502s at ~30.3s each
    /// saying "CDP on port 60005 never answered within 30s", with
    /// `DevTools listening on ws://127.0.0.1:60005/devtools/browser/e9edcb66-...`
    /// in the stderr embedded in the same message. Chrome had answered on that
    /// port about three seconds in. The message was not vague, it was wrong, and
    /// it sends an investigator to Chrome's startup instead of to the poll.
    ///
    /// The connect case is a REAL error object, produced by dialling a port
    /// nothing listens on, rather than a hand-built stand-in: `reqwest::Error`
    /// has no public constructor, and a stand-in would be testing my model of
    /// `is_connect()` rather than `is_connect()`.
    #[tokio::test]
    async fn an_answered_cdp_poll_never_reads_as_silence() {
        let answered: Result<reqwest::Response, reqwest::Error> =
            Ok(axum::http::Response::builder()
                .status(403)
                .body("")
                .unwrap()
                .into());
        let d = describe_cdp_probe(&answered, "http://127.0.0.1:60005");
        assert!(
            d.contains("403"),
            "the STATUS is the whole discriminator: {d}"
        );
        assert!(
            !d.to_lowercase().contains("never answered") && !d.to_lowercase().contains("refused"),
            "a 403 is Chrome answering — calling it silence is the AMUX-3689 defect: {d}"
        );

        // Port 1 on loopback: privileged, unbound, refuses immediately.
        let refused = reqwest::Client::new()
            .get("http://127.0.0.1:1/json/version")
            .timeout(std::time::Duration::from_secs(2))
            .send()
            .await;
        assert!(
            refused.is_err(),
            "premise: nothing may be listening on 127.0.0.1:1"
        );
        let d = describe_cdp_probe(&refused, "http://127.0.0.1:1");
        assert!(
            d.contains("refused") || d.contains("connection"),
            "a genuinely silent port must say so, or the two cells above collapse: {d}"
        );
    }

    /// AMUX-3689: a retry must not destroy the previous failure's stderr.
    ///
    /// `start()` opens the stderr path with `File::create`, which truncates, and
    /// a failing caller always retries. `primer` failed six times and five of the
    /// six stderr files were overwritten before anyone looked, leaving a 600-char
    /// tail as the whole record. The artifact you need most when a failure
    /// REPEATS was being deleted by the fact that it repeated.
    #[test]
    fn a_failed_launch_keeps_its_stderr_and_the_pile_stays_bounded() {
        let dir = std::env::temp_dir().join(format!("amux-stderr-keep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("amux-chrome-launch.stderr");

        std::fs::write(
            &live,
            "first failure\nDevTools listening on ws://127.0.0.1:1/x\n",
        )
        .unwrap();
        let note = preserve_failed_stderr(&live);
        assert!(
            note.contains("failed-"),
            "the message must NAME the kept file: {note:?}"
        );
        let kept: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("amux-chrome-launch.failed-"))
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        let body = std::fs::read_to_string(dir.join(&kept[0])).unwrap();
        assert!(
            body.contains("DevTools listening"),
            "the COPY must hold the evidence: {body:?}"
        );

        // Simulate the retry that used to erase it: truncate the live file and
        // preserve again. The first failure's copy must survive.
        std::fs::write(&live, "second failure\n").unwrap();
        preserve_failed_stderr(&live);
        assert!(
            std::fs::read_to_string(dir.join(&kept[0]))
                .unwrap()
                .contains("DevTools listening"),
            "the retry erased the first failure's evidence, which is the whole bug"
        );

        // BOUNDED: a profile that fails all day must not fill the disk with its
        // own evidence. Written directly rather than by repeated calls so the
        // prune is tested on a known set rather than on however many distinct
        // millisecond stamps the loop happened to produce.
        for i in 0..9 {
            std::fs::write(
                dir.join(format!("amux-chrome-launch.failed-{:010}.stderr", i)),
                "x",
            )
            .unwrap();
        }
        std::fs::write(&live, "another\n").unwrap();
        preserve_failed_stderr(&live);
        let n = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("amux-chrome-launch.failed-")
            })
            .count();
        assert_eq!(n, 5, "the pile must be pruned to the newest 5, found {n}");

        // A MISSING file must be silent, not a panic: a launch may fail before
        // the stderr file is ever created, and a browser start must never fail
        // because its diagnostic copy failed.
        assert_eq!(preserve_failed_stderr(&dir.join("nope.stderr")), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AMUX-3674, from the owner's report and the live `ps` output that explained
    /// it. Five Chromes were sharing one `--user-data-dir`, which is
    /// single-instance in Chrome, so all but the lock holder showed
    /// "Something went wrong when opening your profile."
    ///
    /// The dangerous half is the CONTROL, and it caught a bug in the first
    /// draft of this function before it shipped: `playwright-auth/profile` is a
    /// PREFIX of `playwright-auth/profiles/netsuite`, so a `contains` test on
    /// the flag matched 9 processes on the live machine including the netsuite
    /// browser holding a staged login. Cleaning the DEFAULT profile would have
    /// killed every NAMED profile's browser.
    #[test]
    fn stray_cotenants_match_the_dir_exactly_and_never_a_longer_one() {
        // Verbatim shape of `ps -ax -o pid=,command=` on this machine.
        let ps = "\
29637 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --remote-debugging-port=58242 --user-data-dir=/h/.amux/playwright-auth/profile --no-first-run
35866 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --remote-debugging-port=63713 --user-data-dir=/h/.amux/playwright-auth/profile --no-first-run
35459 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --remote-debugging-port=59100 --user-data-dir=/h/.amux/playwright-auth/profiles/netsuite --no-first-run
40001 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome Helper --type=renderer --user-data-dir=/h/.amux/playwright-auth/profile
  871 /Library/PrivilegedHelperTools/ChromeRemoteDesktopHost.app/Contents/MacOS/remoting_agent_process_broker";

        let default_dir = pids_on_dir(ps, "--user-data-dir=/h/.amux/playwright-auth/profile");
        assert_eq!(
            default_dir,
            vec![29637, 35866],
            "the default profile's co-tenants, and NOT profiles/netsuite: {default_dir:?}"
        );
        assert!(
            !default_dir.contains(&35459),
            "a longer path that merely STARTS with this one is a different profile — killing \
             it would take out another session's staged login"
        );
        assert!(
            !default_dir.contains(&40001),
            "helper processes die with their parent"
        );
        assert!(
            !default_dir.contains(&871),
            "unrelated processes are not candidates"
        );

        // The named profile finds only its own, which is the same rule read
        // from the other side.
        assert_eq!(
            pids_on_dir(
                ps,
                "--user-data-dir=/h/.amux/playwright-auth/profiles/netsuite"
            ),
            vec![35459]
        );

        // A dir nobody is on is empty, not everything.
        assert!(
            pids_on_dir(ps, "--user-data-dir=/h/.amux/playwright-auth/profiles/nope").is_empty()
        );
    }

    /// EVERY live-Chrome test must hold this for its whole body.
    ///
    /// `RUNNING` and `NATIVE_TARGETS` are process-global — one browser, one
    /// binding table — so two live tests running concurrently are two lanes
    /// fighting over one browser, which is the very bug this file's newest test
    /// is about. Concretely: `start` stops whatever is running and clears the
    /// binding table, so a peer test's launch wipes this test's claim mid-body
    /// and the assertion fails against CORRECT code. That is the worst kind of
    /// red — it accuses the fix.
    ///
    /// It is a tokio Mutex, not a std one, because these bodies await while
    /// holding it. `--test-threads=1` would also work but cannot be enforced
    /// from here, and a test that only passes under a flag someone has to
    /// remember is a test that will go red for the wrong reason.
    static LIVE_BROWSER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn fake_home() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn profile_resolution_matches_python_precedence() {
        let home = fake_home();
        let chrome = home.path().join("fake-chrome-udd");
        std::fs::create_dir_all(&chrome).unwrap();

        // default -> the bare playwright-auth/profile dir
        assert_eq!(
            resolve_profile_dir(home.path(), &chrome, "default"),
            home.path().join("playwright-auth/profile")
        );
        assert_eq!(
            resolve_profile_dir(home.path(), &chrome, "  "),
            home.path().join("playwright-auth/profile")
        );

        // a legacy dir that exists wins over the chrome location
        let legacy = home.path().join("playwright-auth/profiles/gh");
        std::fs::create_dir_all(&legacy).unwrap();
        assert_eq!(resolve_profile_dir(home.path(), &chrome, "gh"), legacy);

        // unknown names resolve into the chrome user-data-dir
        assert_eq!(
            resolve_profile_dir(home.path(), &chrome, "brandnew"),
            chrome.join("brandnew")
        );
    }

    #[test]
    fn launch_target_splits_chrome_dir_profiles() {
        let home = fake_home();
        let chrome = home.path().join("fake-chrome-udd");
        std::fs::create_dir_all(&chrome).unwrap();

        // amux-owned dir IS the user-data-dir
        let legacy = home.path().join("playwright-auth/profiles/gh");
        std::fs::create_dir_all(&legacy).unwrap();
        let t = launch_target(home.path(), &chrome, "gh");
        assert_eq!(t.user_data_dir, legacy);
        assert_eq!(t.profile_directory, None);

        // chrome-dir profile becomes --profile-directory under the parent
        let t = launch_target(home.path(), &chrome, "Work");
        assert_eq!(t.user_data_dir, chrome);
        assert_eq!(t.profile_directory.as_deref(), Some("Work"));
    }

    #[test]
    fn chrome_profile_import_is_atomic_isolated_and_cache_free() {
        let home = fake_home();
        let chrome = home.path().join("fake-chrome-udd");
        let source = chrome.join("owner-tailspin");
        std::fs::create_dir_all(source.join("Network")).unwrap();
        std::fs::create_dir_all(source.join("Cache")).unwrap();
        std::fs::write(source.join("Network/Cookies"), b"logged-in").unwrap();
        std::fs::write(source.join("Preferences"), b"prefs").unwrap();
        std::fs::write(source.join("Cache/disposable"), b"cache").unwrap();
        std::fs::write(source.join("LOCK"), b"held").unwrap();
        std::fs::write(
            chrome.join("Local State"),
            r#"{"os_crypt":{"encrypted_key":"keep-me"},"profile":{"last_used":"owner-tailspin","last_active_profiles":["owner-tailspin"],"info_cache":{"owner-tailspin":{"name":"Tailspin"},"Other":{"name":"Other"}}}}"#,
        )
        .unwrap();

        let imported = import_chrome_profile(home.path(), &chrome, "owner-tailspin")
            .unwrap()
            .expect("first use imports the Chrome profile");
        let dest = home
            .path()
            .join("playwright-auth/profiles/owner-tailspin");
        assert_eq!(imported.source, source);
        assert_eq!(imported.destination, dest);
        assert_eq!(
            std::fs::read(dest.join("Default/Network/Cookies")).unwrap(),
            b"logged-in"
        );
        assert_eq!(
            std::fs::read(dest.join("Default/Preferences")).unwrap(),
            b"prefs"
        );
        assert!(
            !dest.join("Default/Cache").exists(),
            "cache is recreated, not imported"
        );
        assert!(
            !dest.join("Default/LOCK").exists(),
            "a live profile's lock must not cross over"
        );

        let state: Value =
            serde_json::from_slice(&std::fs::read(dest.join("Local State")).unwrap()).unwrap();
        assert_eq!(state["os_crypt"]["encrypted_key"], "keep-me");
        assert_eq!(state["profile"]["last_used"], "Default");
        assert_eq!(state["profile"]["last_active_profiles"], json!(["Default"]));
        assert_eq!(
            state["profile"]["info_cache"]["Default"]["name"],
            "Tailspin"
        );
        assert!(state["profile"]["info_cache"].get("Other").is_none());

        let target = launch_target(home.path(), &chrome, "owner-tailspin");
        assert_eq!(target.user_data_dir, dest);
        assert!(is_amux_owned(home.path(), &target.user_data_dir));
        assert_eq!(target.profile_directory, None);
        let inventory = list_profiles(home.path(), false);
        assert!(
            inventory
                .iter()
                .any(|p| p.name == "owner-tailspin" && p.registered),
            "imported login state must be exempt from scratch-profile TTL cleanup"
        );
        assert!(
            import_chrome_profile(home.path(), &chrome, "owner-tailspin")
                .unwrap()
                .is_none(),
            "later starts reuse the durable isolated copy"
        );
    }

    #[test]
    fn chrome_profile_import_rejects_escape_and_missing_sources() {
        let home = fake_home();
        let chrome = home.path().join("fake-chrome-udd");
        std::fs::create_dir_all(&chrome).unwrap();
        let escape = import_chrome_profile(home.path(), &chrome, "../outside").unwrap_err();
        assert!(escape.to_string().contains("[A-Za-z0-9._-]+"));
        let missing = import_chrome_profile(home.path(), &chrome, "missing").unwrap_err();
        assert!(missing.to_string().contains("does not exist"));
        assert!(
            missing.downcast_ref::<ProfileMissing>().is_some(),
            "{missing}"
        );
        assert!(!home
            .path()
            .join("playwright-auth/profiles/missing")
            .exists());
    }

    #[test]
    fn inventory_lists_dirs_and_registry_metadata() {
        let home = fake_home();
        let profiles = home.path().join("playwright-auth/profiles");
        std::fs::create_dir_all(profiles.join("github")).unwrap();
        std::fs::write(profiles.join("github/Cookies"), vec![0u8; 2048]).unwrap();
        std::fs::create_dir_all(home.path().join("playwright-auth/profile")).unwrap();
        std::fs::write(
            home.path().join("playwright-auth/profiles.json"),
            r#"{"github":{"domains":["github.com"],"label":"GH"}}"#,
        )
        .unwrap();

        let list = list_profiles(home.path(), true);
        let names: Vec<&str> = list.iter().map(|p| p.name.as_str()).collect();
        assert!(
            names.contains(&"github"),
            "dir-backed profile listed: {names:?}"
        );
        assert!(
            names.contains(&"default"),
            "default profile listed: {names:?}"
        );

        let gh = list.iter().find(|p| p.name == "github").unwrap();
        assert!(gh.registered);
        assert_eq!(gh.domains, vec!["github.com"]);
        assert_eq!(gh.label, "GH");
        assert!(gh.last_used.is_some(), "mtime-derived last_used");
        assert!(
            gh.size_mb.unwrap() > 0.0,
            "walked size includes the 2KB cookie file"
        );

        // sizes are opt-in
        let slim = list_profiles(home.path(), false);
        assert!(slim.iter().all(|p| p.size_mb.is_none()));
    }

    /// AMUX-5020. `registered` and `last_used` together cannot express
    /// "the registry says this profile exists and the directory is gone".
    ///
    /// Measured live: 11 registry entries, 2 with no directory, and every field
    /// in the listing reads as a normal never-opened profile — including the
    /// `domains` the registry still carries, which is the part that lies. A
    /// lane that starts it gets a fresh empty profile and is logged out.
    #[test]
    fn a_registered_profile_whose_directory_is_gone_is_distinguishable() {
        let home = fake_home();
        let profiles = home.path().join("playwright-auth/profiles");
        std::fs::create_dir_all(profiles.join("present")).unwrap();
        std::fs::create_dir_all(home.path().join("playwright-auth/profile")).unwrap();
        std::fs::write(
            home.path().join("playwright-auth/profiles.json"),
            r#"{"present":{"domains":["a.example"],"label":"here"},
                "gone":{"domains":["us.posthog.com"],"label":"PostHog"}}"#,
        )
        .unwrap();

        let list = list_profiles(home.path(), false);
        let gone = list.iter().find(|p| p.name == "gone").expect("registry entry is listed");
        let present = list.iter().find(|p| p.name == "present").unwrap();

        assert!(gone.registered, "the registry entry is still what makes it visible");
        assert!(!gone.on_disk, "there is no directory behind it");
        assert!(present.registered && present.on_disk, "the control is both");

        // THE PART THAT LIES, asserted so nobody removes the field thinking
        // last_used already covers it: the absent profile still advertises a
        // domain it cannot be signed into.
        assert_eq!(gone.domains, vec!["us.posthog.com"]);
        assert!(gone.last_used.is_none());

        // `default` exists here, so a listing where everything is on_disk is
        // reachable and the field is not a constant.
        assert!(list.iter().any(|p| p.name == "default" && p.on_disk));
    }

    #[test]
    fn lock_cleanup_removes_singletons_including_dangling_symlinks() {
        let home = fake_home();
        let prof = home.path().join("playwright-auth/profiles/x");
        std::fs::create_dir_all(&prof).unwrap();
        // Real Chrome locks are symlinks at "<host>-<pid>" whose target does
        // not exist — the exact case exists() gets wrong and lstat gets right.
        #[cfg(unix)]
        std::os::unix::fs::symlink("nohost-99999", prof.join("SingletonLock")).unwrap();
        #[cfg(not(unix))]
        std::fs::write(prof.join("SingletonLock"), "x").unwrap();
        std::fs::write(prof.join("SingletonCookie"), "c").unwrap();
        std::fs::write(prof.join("Preferences"), "{}").unwrap();

        let present = locks_present(&prof);
        assert!(
            present.contains(&"SingletonLock".to_string()),
            "lstat sees the dangling symlink"
        );
        assert!(present.contains(&"SingletonCookie".to_string()));

        let cleaned = reconcile_locks_at_startup(home.path());
        assert_eq!(cleaned.len(), 1);
        let (dir, removed) = &cleaned[0];
        assert_eq!(dir, &prof);
        assert!(removed.contains(&"SingletonLock".to_string()));
        assert!(removed.contains(&"SingletonCookie".to_string()));
        assert!(locks_present(&prof).is_empty(), "locks actually gone");
        assert!(
            prof.join("Preferences").exists(),
            "profile CONTENTS untouched"
        );
    }

    /// MO-3146: a live lock on the HUMAN Chrome dir must be detected before
    /// spawn. Chrome's exit-0 delegation is not harmless — every attempted
    /// launch opens one more tab in the existing browser.
    #[cfg(unix)]
    #[test]
    fn live_human_chrome_lock_is_a_pre_spawn_conflict_but_a_stale_lock_is_not() {
        let home = fake_home();
        let human_chrome = home.path().join("human-chrome-data");
        std::fs::create_dir_all(&human_chrome).unwrap();
        let lock = human_chrome.join("SingletonLock");

        // SPECIMEN: the real lock on the incident machine was
        // `owner-m1-4.local-97230`; dashes in the hostname must not confuse
        // the pid parser.
        let me = std::process::id();
        std::os::unix::fs::symlink(format!("owner-m1-4.local-{me}"), &lock).unwrap();
        assert_eq!(singleton_lock_owner_pid(&human_chrome), Some(me));
        assert_eq!(
            unmanaged_live_lock_owner(home.path(), &human_chrome),
            Some(me),
            "a live non-amux owner must stop the launch before Chrome sees its URL"
        );

        // CONTROL 1: lock presence is not liveness. A crashed Chrome can leave
        // this symlink behind; treating every leftover as live would wedge the
        // human profile forever.
        std::fs::remove_file(&lock).unwrap();
        let mut exited = std::process::Command::new("true").spawn().unwrap();
        let stale_pid = exited.id();
        exited.wait().unwrap();
        std::os::unix::fs::symlink(format!("host-{stale_pid}"), &lock).unwrap();
        assert_eq!(unmanaged_live_lock_owner(home.path(), &human_chrome), None);

        // CONTROL 2: amux-owned dirs use the existing stale-lock cleanup and
        // tracked-browser replacement path. This guard must never turn that
        // ordinary path into a human-Chrome refusal.
        std::fs::remove_file(&lock).unwrap();
        let owned = home.path().join("playwright-auth/profiles/x");
        std::fs::create_dir_all(&owned).unwrap();
        std::os::unix::fs::symlink(format!("host-{me}"), owned.join("SingletonLock")).unwrap();
        assert_eq!(unmanaged_live_lock_owner(home.path(), &owned), None);
    }

    #[test]
    fn amux_owned_boundary() {
        let home = fake_home();
        assert!(is_amux_owned(
            home.path(),
            &home.path().join("playwright-auth/profiles/x")
        ));
        assert!(is_amux_owned(
            home.path(),
            &home.path().join("playwright-auth/profile")
        ));
        assert!(!is_amux_owned(home.path(), &chrome_user_data_dir()));
        assert!(!is_amux_owned(home.path(), Path::new("/tmp/elsewhere")));
    }

    // ---- CDP client + driver mechanics (hermetic — fake WS, temp dirs) ----

    /// A TIMEOUT IS NOT A VERB PROBLEM, so GET must not be tried for one.
    ///
    /// The fallback exists for pre-111 Chrome, which accepts GET and refuses
    /// PUT. Against anything newer GET can never succeed, so running it after a
    /// TIMEOUT converts a slow browser into a 405 that tells the reader to use
    /// the verb amux already used. Measured 2026-09-23: worst request 27.5s
    /// against a 5s PUT timeout. Reproduced on Chrome/153.0.8010.54: PUT 200,
    /// GET 405 with exactly that body.
    ///
    /// The fake Chrome here answers PUT with 500, which is a failure that says
    /// NOTHING about verbs, and then fails the test if a second request ever
    /// arrives.
    #[tokio::test]
    async fn a_put_failure_that_is_not_a_verb_refusal_does_not_try_get() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                counter.fetch_add(1, Ordering::SeqCst);
                // 500 on PUT: a real failure, and not a statement about verbs.
                let body = if req.starts_with("PUT") {
                    "boom"
                } else {
                    "GET SHOULD NEVER HAVE BEEN TRIED"
                };
                let resp = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let err = super::cdp_new_tab(port, "https://example.com")
            .await
            .expect_err("a 500 is still a failure");
        let msg = err.to_string();
        assert!(
            !msg.contains("GET SHOULD NEVER HAVE BEEN TRIED"),
            "the fallback ran on a non-verb failure: {msg}"
        );
        assert_eq!(
            seen.load(Ordering::SeqCst),
            1,
            "exactly one request: the PUT. A second means GET was tried for a \
             failure that says nothing about verbs."
        );
        assert!(
            msg.contains("(PUT)") || msg.contains("PUT"),
            "the error must name the verb that actually failed: {msg}"
        );
    }

    /// A FALLBACK THAT HIDES WHY IT RAN TURNS ONE FAULT INTO A WRONG FIX.
    ///
    /// `cdp_new_tab` leads with PUT (Chrome 111+) and falls back to GET for
    /// older builds. When BOTH fail, the caller used to see only GET's error,
    /// and Chrome's is `405 ... Using unsafe HTTP verb GET to invoke
    /// /json/new. This action supports only PUT verb` — an instruction to do
    /// the thing the function already does. Measured 2026-09-23: three 502s on
    /// GET /api/browser/screenshot carrying exactly that body (AMUX-5039).
    ///
    /// The fake Chrome here refuses both verbs, which is the only state in
    /// which the two errors can disagree about the cause.
    #[tokio::test]
    async fn a_failed_put_survives_into_the_error_the_caller_reads() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            // Two connections: the PUT attempt and the GET fallback.
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                // Chrome's real refusal, verbatim, for whichever verb asked.
                let verb = if req.starts_with("PUT") { "PUT" } else { "GET" };
                let body = format!(
                    "Using unsafe HTTP verb {verb} to invoke /json/new. \
                     This action supports only PUT verb."
                );
                let resp = format!(
                    "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
            }
        });

        let err = super::cdp_new_tab(port, "https://example.com")
            .await
            .expect_err("both verbs were refused");
        let msg = err.to_string();
        // THE PUT'S OUTCOME IS THE CAUSE and must be in what the caller reads.
        assert!(
            msg.contains("PUT answered HTTP 405"),
            "the PUT's failure is what explains the fallback, and it was dropped: {msg}"
        );
        assert!(
            msg.contains("fell back to GET"),
            "the caller cannot tell which verb produced the body without this: {msg}"
        );
        // The port still has to be there; it is how a reader finds the browser.
        assert!(msg.contains(&port.to_string()), "{msg}");
    }

    /// The client's one job: match responses by id THROUGH interleaved
    /// events, and surface CDP errors as errors. A fake Chrome answers every
    /// call with an event first — a client that read frames positionally
    /// would return the event as the result.
    #[tokio::test]
    async fn cdp_client_skips_events_matches_ids_and_surfaces_errors() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            use tokio_tungstenite::tungstenite::Message;
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(t) = msg {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    let id = v["id"].as_u64().unwrap();
                    let method = v["method"].as_str().unwrap_or("");
                    // Interleaved EVENT before every response.
                    ws.send(Message::Text(
                        json!({ "method": "Page.frameNavigated", "params": {} }).to_string(),
                    ))
                    .await
                    .unwrap();
                    let resp = if method == "Deliberate.fail" {
                        json!({ "id": id, "error": { "message": "boom" } })
                    } else {
                        json!({ "id": id, "result": { "echo": method } })
                    };
                    ws.send(Message::Text(resp.to_string())).await.unwrap();
                }
            }
        });
        let mut c = CdpClient::connect(&format!("ws://{addr}")).await.unwrap();
        let five = std::time::Duration::from_secs(5);
        let r = c.call("Page.navigate", json!({}), five).await.unwrap();
        assert_eq!(r["echo"], "Page.navigate");
        let r = c.call("Runtime.evaluate", json!({}), five).await.unwrap();
        assert_eq!(
            r["echo"], "Runtime.evaluate",
            "second call matches its own id"
        );
        let err = c
            .call("Deliberate.fail", json!({}), five)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("boom"), "{err}");
    }

    #[tokio::test]
    async fn capture_never_raises_a_window_even_when_the_renderer_fails() {
        use std::sync::{Arc, Mutex};
        for fail_capture in [false, true] {
            let seen = Arc::new(Mutex::new(Vec::<String>::new()));
            let calls = seen.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                use tokio_tungstenite::tungstenite::Message;
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    let method = v["method"].as_str().unwrap().to_string();
                    calls.lock().unwrap().push(method.clone());
                    let response = if method == "Page.captureScreenshot" && !fail_capture {
                        json!({"id":v["id"],"result":{"data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg=="}})
                    } else {
                        json!({"id":v["id"],"error":{"message":"controlled renderer failure"}})
                    };
                    ws.send(Message::Text(response.to_string())).await.unwrap();
                }
            });
            let mut c = CdpClient::connect(&format!("ws://{addr}")).await.unwrap();
            let home = fake_home();
            let shot = screenshot_to_file(&mut c, home.path(), "background-capture").await;
            if fail_capture {
                assert!(shot
                    .unwrap_err()
                    .to_string()
                    .contains("without changing focus"));
            } else {
                let (p, n) = shot.unwrap();
                assert!(p.exists() && n > 0);
            }
            assert_eq!(
                *seen.lock().unwrap(),
                vec!["Page.captureScreenshot".to_string()]
            );
            server.abort();
        }
    }

    /// The server-machine invariant, hermetically: a CDP endpoint that is
    /// not loopback is refused BEFORE any connection attempt — automation
    /// can only ever reach the Chrome this server launched.
    #[tokio::test]
    async fn cdp_client_refuses_non_loopback_endpoints() {
        for url in [
            "ws://192.168.1.50:9222/devtools/page/X",
            "ws://client.example.com:9222/devtools/page/X",
            "wss://example.com/devtools/page/X",
        ] {
            let err = match CdpClient::connect(url).await {
                Err(e) => e,
                Ok(_) => panic!("{url}: non-loopback endpoint must be refused"),
            };
            assert!(
                err.to_string().contains("refusing non-loopback"),
                "{url}: {err}"
            );
        }
    }

    #[test]
    fn obs_cap_truncates_and_says_so() {
        assert_eq!(obs_cap("short", 100), "short");
        let capped = obs_cap(&"x".repeat(50), 10);
        assert!(
            capped.starts_with("xxxxxxxxxx\n…[truncated at 10 chars"),
            "{capped}"
        );
        // Multibyte safety: a byte-index slice would panic here.
        let capped = obs_cap(&"é".repeat(50), 10);
        assert!(capped.contains("truncated at 10"), "{capped}");
    }

    /// AMUX-3062: the structured half. obs_truncation reports Some(full_len) on
    /// the same predicate obs_cap truncates on, and None otherwise, so the eval
    /// envelope can carry truncated=true + the original length instead of the
    /// caller substring-matching the notice out of an {ok:true} result.
    #[test]
    fn obs_truncation_reports_the_original_length_only_when_it_cut() {
        assert_eq!(obs_truncation("short", 100), None, "fits => no signal");
        assert_eq!(
            obs_truncation(&"x".repeat(10), 10),
            None,
            "exactly at the cap is not truncated"
        );
        assert_eq!(
            obs_truncation(&"x".repeat(50), 10),
            Some(50),
            "over the cap => full length"
        );
        // Counts CHARS, matching obs_cap, so a multibyte page is not mis-measured.
        assert_eq!(
            obs_truncation(&"é".repeat(50), 10),
            Some(50),
            "multibyte counted by char"
        );
    }

    #[test]
    fn click_outcome_discriminates() {
        let ok = click_outcome(&json!("OK|A|More information..."), "selector \"a\"", "h");
        assert_eq!(ok["ok"], json!(true));
        assert_eq!(ok["clicked"]["tag"], "A");
        for (raw, needle) in [
            ("NOMATCH", "no element matches"),
            ("NOELEMENT", "no element matches"),
            ("NOTVISIBLE", "zero size"),
            ("STALE", "stale"),
        ] {
            let v = click_outcome(&json!(raw), "x", "h");
            assert!(v["error"].as_str().unwrap().contains(needle), "{raw}: {v}");
        }
        // Garbage (page navigated mid-click) is an error, not a silent ok.
        assert!(click_outcome(&json!(null), "x", "h")["error"].is_string());
    }

    #[test]
    fn grounded_act_refs_and_expectations() {
        assert_eq!(parse_ref("e12"), Some(12));
        assert_eq!(parse_ref(" e0 "), Some(0));
        assert_eq!(parse_ref("12"), None);
        assert_eq!(parse_ref("ex"), None);
        // An unknown expect key is refused by name, so a typo can never read
        // as a met condition.
        assert!(validate_expect(&json!({"url_contains": "/done"})).is_ok());
        assert!(validate_expect(&json!({"urlcontains": "/done"})).unwrap_err().contains("urlcontains"));
        assert!(validate_expect(&json!({})).is_err());
        assert!(validate_expect(&json!("x")).is_err());
        let pre = json!({"url": "https://a/1", "title": "A", "gen": "g1", "mc": 5});
        // Same document, nothing changed: the one case that must say so.
        let same = json!({"url": "https://a/1", "title": "A", "gen": "g1", "mc": 5});
        let e = observed_effect(&pre, Some(&same));
        assert_eq!(e["none_observed"], json!(true));
        assert_eq!(e["dom_mutations"], json!(0));
        // DOM changed in place.
        let dom = json!({"url": "https://a/1", "title": "A", "gen": "g1", "mc": 9});
        let e = observed_effect(&pre, Some(&dom));
        assert_eq!((e["none_observed"].clone(), e["dom_mutations"].clone()), (json!(false), json!(4)));
        // New document: mutations are not comparable across documents.
        let nav = json!({"url": "https://a/2", "title": "B", "gen": "g2", "mc": 0});
        let e = observed_effect(&pre, Some(&nav));
        assert_eq!((e["navigated"].clone(), e["dom_mutations"].clone()), (json!(true), Value::Null));
        // No answer at all is "navigating", never "nothing happened".
        let e = observed_effect(&pre, None);
        assert_eq!((e["navigating"].clone(), e["none_observed"].clone()), (json!(true), json!(false)));
        let r = expect_results(&json!({"url_contains": "/2", "url_changed": true, "text": "hi", "timeout_ms": 5}), &pre,
            &json!({"url": "https://a/2", "text": false}));
        assert_eq!(r.get("url_contains"), Some(&json!(true)));
        assert_eq!(r.get("url_changed"), Some(&json!(true)));
        assert_eq!(r.get("text"), Some(&json!(false)));
        assert!(!r.contains_key("timeout_ms"));
        // Stale refs are 409s that point back at /state; OK is not a refusal.
        assert!(ground_refusal(&json!({"code": "OK"}), "ref e1").is_none());
        let (code, body) = ground_refusal(&json!({"code": "STALE_OBSERVATION", "current": "g.3"}), "ref e1").unwrap();
        assert_eq!((code, body["code"].clone(), body["current_observation_id"].clone()), (409, json!("stale_observation"), json!("g.3")));
        assert_eq!(ground_refusal(&json!({"code": "STALE_DOCUMENT"}), "ref e1").unwrap().0, 409);
        assert_eq!(ground_refusal(&Value::Null, "ref e1").unwrap().0, 502);
        let js = ground_js(3, Some("abc.2"));
        assert!(js.contains("[3]") && js.contains("\"abc.2\""), "{js}");
        assert!(ground_js(0, None).contains("var want = null"));
    }

    #[test]
    fn js_blob_substitution() {
        let js = inspect_js(300, true);
        assert!(js.contains("var L = 300;"));
        assert!(js.contains("if (true) {"));
        assert!(!js.contains("__LIMIT__") && !js.contains("__CLEAR__"));
        let js = state_js();
        assert!(!js.contains("__EL_LIMIT__") && !js.contains("__TEXT_CAP__"));
        assert!(js.contains("window.__amux_els"));
        // THE CAP MUST DISCLOSE ITSELF (AMUX-3721). The state surface renders
        // STATE_EL_LIMIT elements out of however many are visible, and it used
        // to say nothing about the difference — so a caller got a full-looking
        // list of exactly 120, could not find the element it wanted, and had
        // only one available conclusion: "it is not on the page". Measured live
        // on the amux dashboard: 158 visible, 120 returned, and the two elements
        // being looked for sat at indices 155 and 156 — addressable the whole
        // time, since click-by-index resolves against `seen`, not `els`.
        //
        // SCOPE, honestly: this asserts the disclosure is EMITTED, not that its
        // arithmetic is right — the arithmetic runs in a browser, and no
        // assertion in this process can execute it. It is a
        // deletion/regression guard. The arithmetic was verified against the
        // live dashboard instead, which is the only place it can be.
        for f in [
            "elements_total",
            "elements_shown",
            "elements_truncated",
            "elements_note",
            "seen.length > els.length",
            "observation_id",
            "frames_unreachable",
            "ref: 'e' + i",
        ] {
            assert!(
                js.contains(f),
                "state JS must disclose its cap, missing {f}: {js}"
            );
        }
        // Selector JSON-encodes through format!: quotes must survive.
        let js = selector_click_js("a[href=\"x\"]");
        assert!(js.contains("querySelector(\"a[href=\\\"x\\\"]\")"), "{js}");
        for js in [js, index_click_js(3)] {
            let focus = js.find("f.focus(").expect("a click moves focus, or typing after it goes nowhere");
            assert!(focus < js.find("e.click()").unwrap(), "{js}");
        }
    }

    #[test]
    fn registry_register_appends_domains_and_survives_reload() {
        let home = fake_home();
        let e = registry_register(home.path(), "gh", "github.com", "GH").unwrap();
        assert_eq!(e["domains"], json!(["github.com"]));
        assert_eq!(e["label"], "GH");
        // Second host appends; duplicate host does not; label sticks.
        registry_register(home.path(), "gh", "gist.github.com", "").unwrap();
        let e = registry_register(home.path(), "gh", "github.com", "").unwrap();
        assert_eq!(e["domains"], json!(["github.com", "gist.github.com"]));
        assert_eq!(e["label"], "GH");
        assert!(e["updated"].as_i64().unwrap() > 0);
        // And the listing path (registry_load) sees the same bytes.
        let reg = registry_load(home.path());
        assert_eq!(
            reg["gh"]["domains"],
            json!(["github.com", "gist.github.com"])
        );
    }

    #[test]
    fn pw_profiles_lists_dirs_plus_default() {
        let home = fake_home();
        std::fs::create_dir_all(home.path().join("playwright-auth/profiles/github")).unwrap();
        std::fs::create_dir_all(home.path().join("playwright-auth/profiles/.hidden")).unwrap();
        std::fs::create_dir_all(home.path().join("playwright-auth/profile")).unwrap();
        assert_eq!(
            pw_profiles(home.path()),
            vec!["default".to_string(), "github".to_string()]
        );
    }

    #[test]
    fn delete_profile_guards() {
        let home = fake_home();
        let dir = home.path().join("playwright-auth/profiles/x");
        std::fs::create_dir_all(&dir).unwrap();
        registry_register(home.path(), "x", "x.com", "").unwrap();

        assert_eq!(delete_profile(home.path(), "default").unwrap_err().0, 400);
        assert_eq!(
            delete_profile(home.path(), "amux-native-test-nonexistent-9f3a")
                .unwrap_err()
                .0,
            404
        );
        let ok = delete_profile(home.path(), "x").unwrap();
        assert_eq!(ok["deleted"], "x");
        assert!(!dir.exists());
        assert!(
            registry_load(home.path()).get("x").is_none(),
            "registry entry pruned"
        );
    }

    #[test]
    fn safe_file_component_flattens_path_shapes() {
        assert_eq!(safe_file_component("amux"), "amux");
        assert_eq!(safe_file_component("../../etc/passwd"), ".._.._etc_passwd");
        assert_eq!(safe_file_component(""), "amux");
        assert_eq!(safe_file_component(".."), "amux");
    }

    /// The reaper sees a driver amux never carried (NetSuite, 2026-10-26: a
    /// worker drove Chrome over raw CDP and lost the browser mid-report). Real
    /// Chrome, the real `tick`, a 5s activity window: a page navigated over a
    /// raw CDP socket every second keeps the browser open past the window,
    /// and once the driving stops it is released.
    #[tokio::test]
    #[ignore = "launches a real Chrome; run explicitly with -- --ignored"]
    async fn live_raw_cdp_driving_keeps_the_browser_open() {
        let _serial = LIVE_BROWSER.lock().await;
        if chrome_binary().is_none() {
            eprintln!("no Chrome binary on this machine; skipping");
            return;
        }
        let home = fake_home();
        let info = start(home.path(), "default", "about:blank", "raw-cdp", "raw-cdp", true).await.expect("start");
        let list = cdp_list(info.cdp_port).await.expect("list");
        let ws = list.as_array().unwrap().iter().find(|t| t["type"] == "page").unwrap()["webSocketDebuggerUrl"]
            .as_str().unwrap().to_string();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s2 = stop.clone();
        let driver = tokio::spawn(async move {
            let mut c = CdpClient::connect(&ws).await.expect("raw cdp");
            let mut i = 0;
            while !s2.load(std::sync::atomic::Ordering::Relaxed) {
                i += 1;
                let _ = c.call("Page.navigate", serde_json::json!({"url": format!("data:text/html,step{i}")}), Duration::from_secs(5)).await;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        // 12s of raw driving against a 5s window: never released.
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let reaped = crate::runtime_jobs::browser_reaper::tick_with_limits(home.path(), None, 0, 5, 0).await;
            assert!(reaped.is_empty(), "released while a raw CDP driver was working: {reaped:?}");
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = driver.await;
        // Driving stopped (socket closed): released within a few windows.
        let mut released = false;
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if !crate::runtime_jobs::browser_reaper::tick_with_limits(home.path(), None, 0, 5, 0).await.is_empty() {
                released = true;
                break;
            }
        }
        assert!(released, "a browser nobody drives must still be released");
        let _ = stop_profile_as(home.path(), "default", "raw-cdp").await;
    }

    /// Live-Chrome smoke test: launches a real Chrome on a THROWAWAY temp
    /// user-data-dir (never a saved profile), checks CDP answers, stops it.
    /// #[ignore]d: `cargo test -- --ignored` runs it only where a human asked.
    #[tokio::test]
    #[ignore = "launches a real Chrome; run explicitly with -- --ignored"]
    async fn live_chrome_start_stop() {
        let _serial = LIVE_BROWSER.lock().await;
        if chrome_binary().is_none() {
            eprintln!("no Chrome binary on this machine; skipping");
            return;
        }
        let home = fake_home();
        // Use a scratch profile name so the target dir is amux-owned + temp.
        let info = start(
            home.path(),
            "default",
            "about:blank",
            "live-smoke",
            "live-smoke",
            false,
        )
        .await
        .expect("start");
        assert!(info.cdp_port > 0);
        let tabs = cdp_list(info.cdp_port).await.expect("cdp /json/list");
        assert!(tabs.is_array());

        // Server-machine pin (owner directive): the page a driver verb
        // resolves is served by the LOOPBACK CDP port of the child THIS
        // process spawned — same port, same registry pid — and a round-trip
        // eval proves the automation executed there.
        let page = resolve_page("live-smoke", None)
            .await
            .map_err(|e| match e {
                DriverError::NotRunning => anyhow::anyhow!("not running"),
                DriverError::Cdp(e) => e,
            })
            .expect("resolve_page");
        assert_eq!(
            page.cdp_port, info.cdp_port,
            "verb port IS the spawned child's port"
        );
        assert!(
            page.ws_url
                .starts_with(&format!("ws://127.0.0.1:{}/", info.cdp_port))
                || page
                    .ws_url
                    .starts_with(&format!("ws://localhost:{}/", info.cdp_port)),
            "loopback CDP only: {}",
            page.ws_url
        );
        {
            let guard = RUNNING.lock().expect("browser registry poisoned");
            // `pid` rather than `child.id()`: an ADOPTED browser has no Child
            // (AC-325) and the registry must still name the process it is
            // acting on. Asserting through the Option would pass vacuously the
            // day adoption is exercised here.
            let reg_pid = guard.values().next().map(|r| r.pid);
            assert_eq!(reg_pid, info.pid, "acting Chrome is the registry's process");
            assert!(reg_pid.is_some());
            assert!(
                guard
                    .values()
                    .next()
                    .and_then(|r| r.child.as_ref())
                    .is_some(),
                "a browser this test SPAWNED must carry its Child handle"
            );
        }
        let mut c = CdpClient::connect(&page.ws_url)
            .await
            .expect("cdp ws connect");
        let v = c.eval("1+1", 10).await.expect("eval");
        assert_eq!(v, json!(2));

        NATIVE_TARGETS.lock().unwrap().remove("live-smoke");
        let report = stop(home.path()).await;
        assert!(report.stopped);
    }

    /// AC-336: one lane must not be handed the tab another lane launched.
    ///
    /// This is the incident rebuilt from its own artifact rather than a
    /// convenient case. The reported specimen was a peer's `/start {url}` tab
    /// being adopted by the next lane to call a driver verb — and it was
    /// adoptable for exactly one reason: the launch tab was never recorded in
    /// NATIVE_TARGETS, so `resolve_page` could not tell it from an unowned page.
    ///
    /// THE ORDERING IS THE WHOLE TEST, and getting it wrong made an earlier
    /// draft of this test non-discriminating. The hijack needs the PEER to
    /// resolve BEFORE the owner has ever driven its own tab — which is exactly
    /// what happened: a peer lane called `/start {url}` and never drove it, then
    /// I called a driver verb and was handed their page. If the owner resolves
    /// first it claims the launch tab under the old code too, so an
    /// owner-then-peer test passes against the bug and proves nothing.
    ///
    /// The launch tab is read from CDP, not from NATIVE_TARGETS, for the same
    /// reason: asserting on our own bookkeeping would make the test fail at the
    /// bookkeeping instead of at the behaviour, and the behaviour is the claim.
    ///
    /// Falsifiability CHECKED, not assumed: with `map.insert` in `start`
    /// removed, `peer` is handed the launch tab and the assert_ne below fires.
    #[tokio::test]
    #[ignore = "launches a real Chrome; run explicitly with -- --ignored"]
    async fn a_peers_launch_tab_is_not_adopted_by_another_lane() {
        let _serial = LIVE_BROWSER.lock().await;
        if chrome_binary().is_none() {
            eprintln!("no Chrome binary on this machine; skipping");
            return;
        }
        let home = fake_home();
        let info = start(
            home.path(),
            "default",
            "about:blank",
            "owner",
            "owner",
            false,
        )
        .await
        .expect("start");

        // The launch tab as CHROME reports it — the incident's artifact.
        let launch_tab = cdp_list(info.cdp_port)
            .await
            .expect("cdp /json/list")
            .as_array()
            .and_then(|ts| {
                ts.iter()
                    .find(|t| t.get("type").and_then(Value::as_str) == Some("page"))
                    .and_then(|t| t.get("id").and_then(Value::as_str))
                    .map(str::to_string)
            })
            .expect("a freshly launched Chrome has a page tab");

        // PEER RESOLVES FIRST — the owner has driven nothing yet.
        let peer_page = resolve_page("peer", None).await.expect("peer resolves");
        assert_ne!(
            peer_page.target_id, launch_tab,
            "peer was handed the tab the owner launched — this is AC-336"
        );
        assert_eq!(
            peer_page.cdp_port, info.cdp_port,
            "still one shared browser, per-lane tabs"
        );

        // The owner still gets the tab it launched, not the peer's new one.
        let owner_page = resolve_page("owner", None).await.expect("owner resolves");
        assert_eq!(
            owner_page.target_id, launch_tab,
            "owner keeps the tab it launched"
        );
        assert_ne!(
            owner_page.target_id, peer_page.target_id,
            "two lanes, two tabs"
        );

        for s in ["owner", "peer"] {
            NATIVE_TARGETS.lock().unwrap().remove(s);
        }
        let report = stop(home.path()).await;
        assert!(report.stopped);
    }
}

#[cfg(test)]
mod launch_args_tests {
    use super::*;

    fn owned_target() -> LaunchTarget {
        LaunchTarget {
            user_data_dir: PathBuf::from("/tmp/amux-launch-args-test/profile"),
            profile_directory: None,
        }
    }

    fn is_bad(arg: &str) -> bool {
        CHROME_BAD_FLAGS
            .iter()
            .any(|b| arg == *b || arg.starts_with(&format!("{b}=")))
    }

    /// MR-38: a kBadFlags entry without --test-type is the "unsupported
    /// command-line flag" infobar on every window. The CONTROL assertion comes
    /// first: if the pin is not actually in the list, the invariant is vacuous
    /// and this test pins nothing (ethos rule 7 — say what a positive looks
    /// like before believing the negative).
    #[test]
    fn bad_flags_never_launch_without_test_type() {
        let args = chrome_launch_args(1234, &owned_target(), false, Some("PIN="), "");
        let bad: Vec<&String> = args.iter().filter(|a| is_bad(a)).collect();
        assert_eq!(
            bad.len(),
            1,
            "control: the SPKI pin must be in the list: {args:?}"
        );
        assert!(
            args.iter().any(|a| a == "--test-type"),
            "a kBadFlags entry is passed without --test-type — Chrome will show the \
             unsupported-flag infobar (chrome/browser/ui/startup/infobar_utils.cc): {args:?}"
        );
        // --enable-automation would suppress the same bar but add its own
        // "controlled by automated test software" bar; it must not creep in.
        assert!(!args.iter().any(|a| a == "--enable-automation"), "{args:?}");
    }

    /// An unreadable cert means NO pin — never a blanket bypass in its place.
    #[test]
    fn no_pin_means_no_bad_flag_at_all() {
        let args = chrome_launch_args(1234, &owned_target(), false, None, "");
        assert!(!args.iter().any(|a| is_bad(a)), "{args:?}");
    }

    /// Shape Chrome depends on: the URL is the LAST positional, headless is
    /// `new`, a Chrome-dir profile gets --profile-directory, and the debug port
    /// and user-data-dir are the exact values the caller resolved.
    #[test]
    fn shape_is_what_chrome_expects() {
        let t = LaunchTarget {
            user_data_dir: PathBuf::from("/Users/x/Library/Application Support/Google/Chrome"),
            profile_directory: Some("Profile 11".into()),
        };
        let args = chrome_launch_args(4321, &t, true, Some("PIN="), "  https://example.com/  ");
        assert_eq!(args[0], "--remote-debugging-port=4321");
        assert_eq!(
            args[1],
            "--user-data-dir=/Users/x/Library/Application Support/Google/Chrome"
        );
        assert!(args.contains(&"--headless=new".to_string()), "{args:?}");
        assert!(
            args.contains(&"--profile-directory=Profile 11".to_string()),
            "{args:?}"
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some("https://example.com/"),
            "url is trimmed and last"
        );
        // An empty url adds no positional at all (Chrome would open a blank
        // window for "" — and the last arg must then be a flag).
        let none = chrome_launch_args(4321, &t, false, None, "   ");
        assert!(none.last().unwrap().starts_with("--"), "{none:?}");
    }
}

#[cfg(test)]
mod spki_pin_tests {
    use super::*;

    /// The pin must equal what OpenSSL computes for the same cert, because that
    /// is the value Chrome compares against. Generating a real keypair here and
    /// checking only "returns Some" would pass for any digest of any bytes — so
    /// this recomputes the expected answer by the independent path (public key
    /// DER -> sha256 -> base64) and, crucially, also asserts the helper does NOT
    /// simply hash the file contents, which is the plausible wrong implementation.
    #[test]
    fn spki_pin_matches_openssl_definition_and_is_not_a_file_hash() {
        use base64::Engine as _;
        use sha2::Digest as _;

        let dir = std::env::temp_dir().join(format!("amux-spki-test-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let tls = dir.join("tls");
        std::fs::create_dir_all(&tls).unwrap();

        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "amux");
        let key_pair = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key_pair).unwrap();
        std::fs::write(tls.join("cert.pem"), cert.pem()).unwrap();
        std::fs::write(tls.join("key.pem"), key_pair.serialize_pem()).unwrap();

        let got = amux_cert_spki_b64(&dir).expect("pin computed");

        // Independent recomputation of Chrome's documented input:
        // base64(sha256(DER SubjectPublicKeyInfo)).
        let want = base64::engine::general_purpose::STANDARD
            .encode(sha2::Sha256::digest(key_pair.public_key_der()));
        assert_eq!(got, want, "pin must be base64(sha256(SPKI DER))");

        // Counter-case: a digest of the PEM FILE would also be Some(...) and
        // would look correct in every "did it return a value" check, while
        // matching nothing Chrome ever computes.
        let file_hash = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(
            std::fs::read(tls.join("cert.pem")).unwrap(),
        ));
        assert_ne!(got, file_hash, "pin must not be a hash of the cert file");

        // Missing material must degrade to None (no flag), never to a guess.
        std::fs::remove_file(tls.join("key.pem")).unwrap();
        assert!(amux_cert_spki_b64(&dir).is_none(), "absent key -> no pin");

        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod last_exit_persistence_tests {
    use super::*;

    /// AF-378: the exit record survives the restart that erases the in-memory one.
    ///
    /// WHY THIS IS NOT PARANOIA. The commonest browser death is "killed alongside
    /// a server restart". The adopt path records that correctly in the NEW
    /// process, so the record does survive the restart that caused the death.
    /// What erases it is the NEXT restart, unrelated and usually minutes later,
    /// because this box swaps the server binary on every commit. Reported live by
    /// tailspin: two browsers dying minutes apart, and all they saw was
    /// ConnectionRefusedError on the CDP socket, with `last_exit: null` by the
    /// time anyone looked.
    /// The CALL SITE, not just the record shape (AF-161's rule).
    ///
    /// The test below pins what `exit_record` produces. It passed unchanged when
    /// the displacement call site was mutated back to the actor-less
    /// `stop_profile`, which is a check pinning the wrong layer: exactly as green
    /// as one pinning the right layer, and worth nothing. This reads the source
    /// and fails if `start()` goes back to dropping the actor.
    ///
    /// A source scan is the weaker kind of probe, so it is bounded to the one
    /// window that matters and asserts the positive rather than the absence.
    #[test]
    fn starts_displacement_stop_names_the_actor_in_the_source() {
        let src = include_str!("browser.rs");
        let at = src
            .find("// ONE BROWSER PER PROFILE, and only this profile (AMUX-3828)")
            .expect("the displacement block's anchor comment must exist");
        let window = &src[at..src.len().min(at + 1400)];
        assert!(
            window.contains("stop_profile_as_reason(home, profile, started_by,"),
            "start()'s displacement stop must pass the actor; window was:\n{window}"
        );
        assert!(
            !window.contains("stop_profile(home, profile)"),
            "start() must not use the actor-less stop, which records by: null"
        );
    }

    /// A DISPLACED browser names who displaced it, and does not call them the
    /// stopper (AF-378 follow-up).
    ///
    /// Found by reading a value rather than a field's presence: amux-homepage
    /// verified AF-378 by checking last_exit was populated, and the value they
    /// pasted back was `{by: None, reason: stopped, started_by: mixpeek-cicd}`.
    /// The record survived a restart, which is what AF-378 shipped, and the one
    /// field the card is about was null. The path was `start()` calling the
    /// actor-less `stop_profile` while the actor sat in its own `started_by`
    /// parameter.
    ///
    /// Both halves are asserted because passing the actor alone would be a WRONG
    /// attribution: nobody asked to stop that browser, somebody asked to start a
    /// new one, and "stopped by X" reads as X having stopped it.
    #[test]
    fn a_displaced_browser_names_the_displacer_and_says_it_was_displaced() {
        let v = super::exit_record(
            "displaced by a new start",
            "lane-b",
            "default",
            4242,
            "lane-a",
            1000,
        );
        assert_eq!(
            v["by"],
            serde_json::json!("lane-b"),
            "the displacer must be named: {v}"
        );
        assert_eq!(
            v["started_by"],
            serde_json::json!("lane-a"),
            "the displaced owner must survive: {v}"
        );
        assert_eq!(
            v["reason"],
            serde_json::json!("displaced by a new start"),
            "a displacement must not be recorded as a plain stop: {v}"
        );

        // A REAL stop still reads as one, so this did not just rename everything.
        let stopped =
            super::exit_record("stopped", "activity-reaper", "default", 1, "lane-a", 1000);
        assert_eq!(stopped["reason"], serde_json::json!("stopped"));
        assert_eq!(stopped["by"], serde_json::json!("activity-reaper"));

        // AND AN UNNAMED ACTOR IS STILL NULL, NOT "". The two read identically to
        // a consumer and telling them apart is what the record is for (AMUX-3063).
        let anon = super::exit_record("stopped", "", "default", 1, "lane-a", 1000);
        assert!(
            anon["by"].is_null(),
            "an unnamed actor must be null, not empty: {anon}"
        );
    }

    #[test]
    fn a_recorded_exit_outlives_the_process_that_recorded_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path();

        // CONTROL FIRST, and it is load-bearing: with nothing recorded the reader
        // must answer None. A function that returned Some(_) unconditionally
        // would pass the assertion below and mean nothing.
        assert!(
            persisted_last_exit(home).is_none(),
            "an empty home must report no persisted exit, not an invented one"
        );

        record_last_exit(
            home,
            serde_json::json!({ "reason": "found dead on adopt", "pid": 4242, "profile": "default" }),
        );

        // Reading it back is the whole point: this stands in for a LATER server
        // process, which has an empty LAST_EXIT and must still be able to say why.
        let got = persisted_last_exit(home).expect("the record must survive on disk");
        assert_eq!(got["reason"], serde_json::json!("found dead on adopt"));
        assert_eq!(got["pid"], serde_json::json!(4242));

        // TAGGED, so a record this server OBSERVED stays distinguishable from one
        // it INHERITED. Without the tag the two read identically, which is the
        // exact distinction the in-memory note was careful about.
        assert_eq!(
            got["from_disk"],
            serde_json::json!(true),
            "an inherited record must say so: {got}"
        );

        // And the in-memory copy is still set, so the fast path is unchanged.
        let mem = LAST_EXIT.lock().expect("last-exit poisoned").clone();
        assert!(
            mem.is_some(),
            "record_last_exit must still set the in-memory copy"
        );
        assert!(
            mem.expect("checked")["from_disk"].is_null(),
            "the in-memory copy must NOT claim it came from disk"
        );
    }
}

/// AMUX-4824: a CDP frame that will not parse must still say whose it was.
#[cfg(test)]
mod cdp_frame_attribution_tests {
    use super::*;

    /// The shape from the incident: GET /api/browser/state answered 502 four
    /// times in 16 seconds with "unexpected end of hex escape at line 1 column
    /// 2917" — serde's message for input that ENDS inside a \uXXXX, so the
    /// frame was truncated. The id is in the head, which survives that damage.
    #[test]
    fn a_truncated_response_still_yields_its_id() {
        let truncated =
            format!("{}{}", r#"{"id":7,"result":{"value":""#, "x".repeat(200)) + r"\u00";
        assert!(
            serde_json::from_str::<serde_json::Value>(&truncated).is_err(),
            "the fixture must actually be unparseable, or this test proves nothing"
        );
        assert_eq!(CdpClient::cdp_frame_id_hint(&truncated), Some(7));
    }

    /// An EVENT carries no `id`, so an unparseable event is unattributable and
    /// must not be mistaken for a response. This is the case that used to kill
    /// an unrelated command.
    #[test]
    fn an_event_has_no_id_so_it_can_never_be_claimed_as_a_response() {
        let ev = r#"{"method":"Runtime.consoleAPICalled","params":{"args":[{"value":"\u00"#;
        assert!(serde_json::from_str::<serde_json::Value>(ev).is_err());
        assert_eq!(
            CdpClient::cdp_frame_id_hint(ev),
            None,
            "no id means not a response; skipping it is what an id mismatch already does"
        );
    }

    /// A DIFFERENT command's malformed response is also not ours. Two calls can
    /// be in flight on one socket, and only the matching id may fail this call.
    #[test]
    fn another_commands_malformed_response_is_not_ours() {
        let other = r#"{"id":12,"result":{"value":"\u00"#;
        assert_eq!(CdpClient::cdp_frame_id_hint(other), Some(12));
        assert_ne!(
            CdpClient::cdp_frame_id_hint(other),
            Some(7),
            "id 12 is not id 7"
        );
    }

    /// Whitespace and key order are the parser's problem, not ours, but the id
    /// must still be found when CDP pretty-prints or puts `id` later.
    #[test]
    fn the_id_is_found_despite_spacing_and_ordering() {
        assert_eq!(
            CdpClient::cdp_frame_id_hint(r#"{"id": 42,"result":{"#),
            Some(42)
        );
        assert_eq!(
            CdpClient::cdp_frame_id_hint(r#"{"result":null,"id":99,"#),
            Some(99)
        );
        assert_eq!(CdpClient::cdp_frame_id_hint("{}"), None);
        assert_eq!(CdpClient::cdp_frame_id_hint(""), None);
    }

    /// THE SHIPPED DECISION, driven directly. `call`'s socket loop calls this
    /// exact function, so mutating the fatal-vs-skip rule reddens here. Inline
    /// it was a match arm only a live CDP connection could reach, which is a
    /// decision no mutation can get at.
    #[test]
    fn only_our_own_id_makes_an_unparseable_frame_fatal() {
        assert_eq!(
            CdpClient::unparseable_frame_verdict(Some(7), 7),
            FrameVerdict::Ours
        );
        assert_eq!(
            CdpClient::unparseable_frame_verdict(Some(12), 7),
            FrameVerdict::Skip,
            "another command's damaged response must not fail this call"
        );
        assert_eq!(
            CdpClient::unparseable_frame_verdict(None, 7),
            FrameVerdict::Skip,
            "an event carries no id; failing on it is the defect AMUX-4824 fixes"
        );
    }

    /// Only the head is scanned, so a huge malformed payload costs a bounded
    /// read. A frame whose id sits past the window is treated as unattributable
    /// rather than scanned for — skipping is the safe direction.
    #[test]
    fn only_the_head_is_scanned() {
        let far = format!("{{{}\"id\":5,", " ".repeat(600));
        assert_eq!(
            CdpClient::cdp_frame_id_hint(&far),
            None,
            "an id past the head window is not searched for; the frame is skipped, not claimed"
        );
    }
}

/// AMUX-4961: a Chrome that is still starting is neither absent nor dead.
#[cfg(test)]
mod startup_grace_tests {
    use super::*;
    use serde_json::json;

    /// BOTH kill branches read this predicate, and they fail in opposite
    /// directions without it: the stray sweep reaps a launch it cannot see in
    /// the in-memory registry, and the dead-CDP arm reaps one whose CDP has not
    /// answered YET. Registering early without this only moves the kill from
    /// the first branch to the second.
    #[test]
    fn a_launch_inside_its_grace_is_protected_and_one_past_it_is_not() {
        let now = 1_000_000i64;
        let starting = json!({"pid": 4242, "cdp_ready": false, "started_at": now - 5});
        assert!(
            record_is_starting(&starting, now, STARTUP_GRACE_S),
            "a Chrome 5s into a 30s CDP wait must not be reaped"
        );

        // THE CONTROL, and the half that must not rot: the grace EXPIRES, so a
        // launch that crashed without clearing its record becomes reclaimable
        // rather than protecting a dead pid forever.
        let expired = json!({"pid": 4242, "cdp_ready": false, "started_at": now - STARTUP_GRACE_S});
        assert!(!record_is_starting(&expired, now, STARTUP_GRACE_S));
        let long_gone = json!({"pid": 4242, "cdp_ready": false, "started_at": now - 86_400});
        assert!(!record_is_starting(&long_gone, now, STARTUP_GRACE_S));
    }

    /// Once CDP answered, ordinary reconciliation applies again.
    #[test]
    fn a_browser_that_reached_cdp_is_not_treated_as_starting() {
        let now = 1_000_000i64;
        let ready = json!({"pid": 7, "cdp_ready": true, "started_at": now - 1});
        assert!(!record_is_starting(&ready, now, STARTUP_GRACE_S));
    }

    /// A MISSING FIELD MEANS READY. Records written before `cdp_ready` existed
    /// keep their old meaning, or an upgrade hands every stale record a one-time
    /// 45s reprieve — a silent behaviour change on the very reconciliation path
    /// this exists to make predictable.
    #[test]
    fn a_legacy_record_without_the_field_keeps_its_old_meaning() {
        let now = 1_000_000i64;
        let legacy = json!({"pid": 9, "started_at": now - 1});
        assert!(!record_is_starting(&legacy, now, STARTUP_GRACE_S));
    }
}


#[cfg(test)]
mod query_js_tests {
    use super::query_js;

    #[test]
    fn css_selectors_still_go_to_query_selector() {
        assert_eq!(query_js("a[href=\"x\"]"), "document.querySelector(\"a[href=\\\"x\\\"]\")");
    }

    #[test]
    fn playwright_text_selectors_resolve_by_visible_text_not_query_selector() {
        for sel in ["text=Scheduler", "text=\"Scheduler\"", " text='Scheduler' "] {
            let js = query_js(sel);
            assert!(!js.contains("document.querySelector("), "{sel}: {js}");
            assert!(js.contains("\"Scheduler\""), "{sel}: {js}");
            assert!(js.contains("innerText"), "{sel}: {js}");
        }
    }
}

#[cfg(all(test, unix))]
mod exited_tests {
    use super::*;
    #[tokio::test]
    async fn an_exited_chrome_is_seen_at_once_though_nobody_waited_for_it() {
        let child = tokio::process::Command::new("sleep").arg("0.2").spawn().unwrap();
        let pid = child.id().unwrap();
        let mut b = RunningBrowser { profile: "p".into(), user_data_dir: PathBuf::new(), cdp_port: 1, started_at: 0,
            last_verb_at: 0, pid, started_by: "w".into(), headless: Some(true), child: Some(child) };
        assert!(!b.exited(), "still running");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(pid_alive(pid), "the kernel keeps it until it is waited for");
        assert!(b.exited());
    }
}

#[cfg(all(test, unix))]
mod pending_chrome_tests {
    use super::PendingChrome;
    #[tokio::test]
    async fn cancelled_start_releases_its_exact_child() {
        let child = tokio::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id().unwrap();
        let peer = tokio::process::Command::new("sleep").arg("30").spawn().unwrap();
        let mut peer = peer;
        drop(PendingChrome(Some(child)));
        for _ in 0..100 {
            if !super::pid_alive(pid) { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!super::pid_alive(pid), "unpublished child survived cancellation");
        assert!(peer.try_wait().unwrap().is_none(), "peer child was touched");
        peer.kill().await.unwrap();
    }
    #[tokio::test]
    async fn published_child_survives_for_server_readoption() {
        let child = tokio::process::Command::new("sleep").arg("30").spawn().unwrap();
        let mut published = PendingChrome(Some(child)).publish();
        assert!(published.try_wait().unwrap().is_none());
        published.kill().await.unwrap();
    }
}

#[cfg(test)]
mod adoption_activity_tests {
    use super::*;
    /// A browser adopted after a server restart is not "idle since it was
    /// launched": its activity clock starts at adoption (2026-10-16, three
    /// reaps of a driven browser right after deploys).
    #[tokio::test]
    async fn an_adopted_browser_gets_a_full_activity_window() {
        // A stand-in CDP endpoint: adoption only needs /json/list to answer.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let body = "[]";
                    let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).as_bytes()).await;
                });
            }
        });
        let home = tempfile::tempdir().unwrap();
        let started = now_secs_i64() - 7200;
        let record = serde_json::json!({
            "profile": "adopt-activity-test", "cdp_port": port, "pid": std::process::id(),
            "started_at": started, "started_by": "lane-x",
            "user_data_dir": home.path().join("p").display().to_string(),
        });
        assert!(adopt_one(home.path(), &record).await, "a live CDP endpoint is adoptable");
        let row = running_all().into_iter().find(|r| r.0 == "adopt-activity-test").expect("adopted");
        RUNNING.lock().unwrap().remove("adopt-activity-test");
        assert_eq!(row.2, started, "started_at keeps the launch time");
        assert!(now_secs_i64() - row.5 <= 2, "the activity clock starts at adoption, not at launch (since_verb {}s)", now_secs_i64() - row.5);
    }
}

#[cfg(test)]
mod running_file_ownership_tests {
    use super::*;
    #[test]
    fn session_cookies_are_kept_for_the_bounded_ttl_and_others_left_alone() {
        let rows = vec![
            serde_json::json!({"name": "JSESSIONID", "value": "v", "domain": ".netsuite.com", "path": "/", "session": true, "expires": -1}),
            serde_json::json!({"name": "pref", "value": "x", "domain": ".netsuite.com", "path": "/", "session": false, "expires": 2_000_000_000.0}),
        ];
        let kept = session_cookies_to_keep(&rows, 1_000);
        assert_eq!(kept.len(), 1, "only the session cookie needs keeping");
        assert_eq!(kept[0]["name"], "JSESSIONID");
        assert_eq!(kept[0]["session"], false);
        let ttl = crate::integrations::browser_login_sync::SESSION_TTL_DAYS * 86_400;
        assert_eq!(kept[0]["expires"], serde_json::json!(1_000 + ttl));
        // The CDP parameters carry the new expiry, so Chrome stores it on disk.
        let params = crate::integrations::computer::cookie_params(&kept);
        assert_eq!(params[0]["expires"], serde_json::json!((1_000 + ttl) as f64));
        assert!(session_cookies_to_keep(&rows[1..], 1_000).is_empty());
    }

    #[test]
    fn parallel_profile_updates_preserve_peer_restart_records() {
        let home = tempfile::tempdir().unwrap();
        let path = std::sync::Arc::new(home.path().to_path_buf());
        persist_running(&path, "keep", &path.join("keep"), 9000, 9001, 1, "peer", true);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(17));
        let mut threads = Vec::new();
        for i in 0..16 {
            let path = path.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                let profile = format!("worker-{i}");
                persist_running(&path, &profile, &path.join(&profile), 9100+i, 9101+u32::from(i), 1, &profile, true);
                barrier.wait();
                barrier.wait();
                clear_running_for(&path, &profile);
            }));
        }
        barrier.wait();
        let before = read_running_file(&path);
        barrier.wait();
        for thread in threads { thread.join().unwrap(); }
        assert_eq!(before.len(), 17, "a parallel start lost a profile's restart record");
        let after = read_running_file(&path);
        assert_eq!(after.len(), 1, "single-profile retirements changed their peer population");
        assert_eq!(after["keep"]["pid"], 9001);
        assert_eq!(after["keep"]["started_by"], "peer");
    }
}

#[cfg(test)]
mod keep_awake_tests {
    use super::*;

    /// A page whose window goes through `states`, one per look, and the
    /// emulation calls it gets.
    async fn page(states: &'static [&'static str]) -> (String, std::sync::Arc<Mutex<Vec<bool>>>) {
        use tokio_tungstenite::tungstenite::Message;
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws = format!("ws://127.0.0.1:{}/devtools/page/P", l.local_addr().unwrap().port());
        let calls = std::sync::Arc::new(Mutex::new(vec![]));
        let seen = calls.clone();
        tokio::spawn(async move {
            let mut sock = tokio_tungstenite::accept_async(l.accept().await.unwrap().0).await.unwrap();
            let mut look = 0;
            while let Some(Ok(Message::Text(t))) = sock.next().await {
                let m: Value = serde_json::from_str(&t).unwrap();
                let result = match m["method"].as_str().unwrap() {
                    "Browser.getWindowForTarget" => json!({"windowId": 1}),
                    "Browser.getWindowBounds" => {
                        look += 1;
                        json!({"bounds": {"windowState": states[(look - 1).min(states.len() - 1)]}})
                    }
                    "Emulation.setFocusEmulationEnabled" => {
                        seen.lock().unwrap().push(m["params"]["enabled"] == json!(true));
                        json!({})
                    }
                    other => panic!("unexpected {other}"),
                };
                sock.send(Message::Text(json!({"id": m["id"], "result": result}).to_string())).await.unwrap();
            }
        });
        (ws, calls)
    }

    fn lease(ws: &str, ms: u64) {
        AWAKE.lock().unwrap().insert(ws.into(), std::time::Instant::now() + Duration::from_millis(ms));
    }

    /// 2026-12-24: LinkedIn's editor never took a video in a minimized window.
    #[tokio::test]
    async fn a_minimized_page_is_held_awake_and_let_go_when_its_window_opens() {
        let (ws, calls) = page(&["normal", "minimized", "minimized", "normal"]).await;
        lease(&ws, 600);
        hold_awake(&ws, Duration::from_millis(40)).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), [true, false], "held once while minimized, released when shown");
        assert!(!AWAKE.lock().unwrap().contains_key(&ws), "the hold ends with its time, so an idle browser can close");
    }

    #[tokio::test]
    async fn a_window_on_screen_is_left_alone_and_the_next_action_renews_the_hold() {
        let (ws, calls) = page(&["normal"]).await;
        keep_awake(&ws);
        let first = AWAKE.lock().unwrap()[&ws];
        tokio::time::sleep(Duration::from_millis(30)).await;
        keep_awake(&ws);
        assert!(AWAKE.lock().unwrap()[&ws] > first, "a second action extends it");
        assert!(calls.lock().unwrap().is_empty());
        // A page that cannot be reached leaves nothing behind.
        let gone = "ws://127.0.0.1:9/devtools/page/gone";
        keep_awake(gone);
        for _ in 0..50 {
            if !AWAKE.lock().unwrap().contains_key(gone) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the unreachable page is still listed");
    }
}
