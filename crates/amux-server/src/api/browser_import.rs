//! Browser profile import: discover installed browsers on the local machine
//! and import their cookies into amux's Playwright-based browser profiles.
//!
//! Two endpoints, nested under `/api/browser/import`:
//!
//! - `GET  /discover` — scan for installed browsers and their profiles
//! - `POST /`         — import cookies from one or more browser profiles into
//!   an amux browser profile, new or existing (see [`merge`])
//!
//! Chrome/Chromium cookie decryption on macOS uses the keychain password
//! (via `security find-generic-password`), PBKDF2-SHA1 key derivation, and
//! AES-128-CBC. Firefox cookies are plaintext in `cookies.sqlite`.

use super::AppState;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tracing::warn;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/discover", get(discover))
        .route("/", post(import))
}

// ── Data types ──

#[derive(Serialize, Clone)]
struct BrowserSource {
    id: &'static str,
    name: &'static str,
    family: &'static str,
    profiles: Vec<SourceProfile>,
    cookie_support: &'static str,
}

#[derive(Serialize, Clone)]
struct SourceProfile {
    id: String,
    name: String,
    display_name: String,
    default: bool,
}

struct BrowserDescriptor {
    id: &'static str,
    name: &'static str,
    family: &'static str,
    root: &'static str,
    keychain_services: &'static [&'static str],
}

const BROWSERS: &[BrowserDescriptor] = &[
    BrowserDescriptor {
        id: "chrome",
        name: "Google Chrome",
        family: "chromium",
        root: "Google/Chrome",
        keychain_services: &["Chrome Safe Storage", "Google Chrome Safe Storage"],
    },
    BrowserDescriptor {
        id: "edge",
        name: "Microsoft Edge",
        family: "chromium",
        root: "Microsoft Edge",
        keychain_services: &["Microsoft Edge Safe Storage"],
    },
    BrowserDescriptor {
        id: "brave",
        name: "Brave",
        family: "chromium",
        root: "BraveSoftware/Brave-Browser",
        keychain_services: &["Brave Safe Storage", "Brave Browser Safe Storage"],
    },
    BrowserDescriptor {
        id: "chromium",
        name: "Chromium",
        family: "chromium",
        root: "Chromium",
        keychain_services: &["Chromium Safe Storage"],
    },
    BrowserDescriptor {
        id: "arc",
        name: "Arc",
        family: "chromium",
        root: "Arc/User Data",
        keychain_services: &["Arc Safe Storage"],
    },
    BrowserDescriptor {
        id: "firefox",
        name: "Firefox",
        family: "firefox",
        root: "Firefox",
        keychain_services: &[],
    },
];

fn browser_root(desc: &BrowserDescriptor) -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let base = if cfg!(target_os = "macos") {
        PathBuf::from(&home).join("Library/Application Support")
    } else {
        PathBuf::from(&home).join(".config")
    };
    let root = base.join(desc.root);
    if root.is_dir() {
        Some(root)
    } else {
        None
    }
}

fn discover_chromium_profiles(root: &Path) -> Vec<SourceProfile> {
    let mut profiles = Vec::new();

    // Read Local State for profile names
    let local_state_path = root.join("Local State");
    let display_names: std::collections::HashMap<String, String> = (|| {
        let data = std::fs::read_to_string(&local_state_path).ok()?;
        let parsed: Value = serde_json::from_str(&data).ok()?;
        let cache = parsed.get("profile")?.get("info_cache")?.as_object()?;
        Some(
            cache
                .iter()
                .filter_map(|(k, v)| {
                    let name = v.get("name")?.as_str()?;
                    Some((k.clone(), name.to_string()))
                })
                .collect(),
        )
    })()
    .unwrap_or_default();

    // Scan for profile directories
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return profiles,
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "Default" || name.starts_with("Profile ") {
            let dir = entry.path();
            // Must have a Cookies database
            let has_cookies =
                dir.join("Cookies").is_file() || dir.join("Network").join("Cookies").is_file();
            if !has_cookies {
                continue;
            }
            let display = display_names
                .get(&name)
                .cloned()
                .unwrap_or_else(|| name.clone());
            let is_default = name == "Default";
            profiles.push(SourceProfile {
                id: format!("{:x}", md5_hash(dir.to_string_lossy().as_bytes())),
                name: name.clone(),
                display_name: display,
                default: is_default,
            });
        }
    }

    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    profiles
}

fn discover_firefox_profiles(root: &Path) -> Vec<SourceProfile> {
    let mut profiles = Vec::new();
    let profiles_dir = root.join("Profiles");
    let scan_dir = if profiles_dir.is_dir() {
        &profiles_dir
    } else {
        root
    };

    let entries = match std::fs::read_dir(scan_dir) {
        Ok(e) => e,
        Err(_) => return profiles,
    };

    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        if !dir.join("cookies.sqlite").is_file() {
            continue;
        }
        let dirname = entry.file_name().to_string_lossy().to_string();
        // Firefox profile dirs are like "abc123.default-release"
        let display = dirname
            .find('.')
            .map(|i| dirname[i + 1..].to_string())
            .unwrap_or_else(|| dirname.clone());
        let is_default = display.contains("default") || display.contains("release");
        profiles.push(SourceProfile {
            id: format!("{:x}", md5_hash(dir.to_string_lossy().as_bytes())),
            name: dirname.clone(),
            display_name: display,
            default: is_default,
        });
    }

    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    profiles
}

fn md5_hash(data: &[u8]) -> u128 {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(data);
    let bytes: [u8; 16] = hash[..16].try_into().unwrap_or([0; 16]);
    u128::from_be_bytes(bytes)
}

// ── Discover endpoint ──

async fn discover() -> Response {
    let result = tokio::task::spawn_blocking(|| {
        let mut sources = Vec::new();
        for desc in BROWSERS {
            let root = match browser_root(desc) {
                Some(r) => r,
                None => continue,
            };
            let profiles = if desc.family == "chromium" {
                discover_chromium_profiles(&root)
            } else {
                discover_firefox_profiles(&root)
            };
            if profiles.is_empty() {
                continue;
            }
            let cookie_support = if desc.family == "chromium" && !cfg!(target_os = "macos") {
                "partial"
            } else {
                "supported"
            };
            sources.push(BrowserSource {
                id: desc.id,
                name: desc.name,
                family: desc.family,
                profiles,
                cookie_support,
            });
        }
        sources
    })
    .await;

    match result {
        Ok(sources) => Json(json!({ "sources": sources })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("{e:#}") })),
        )
            .into_response(),
    }
}

// ── Import endpoint ──

#[derive(Deserialize)]
struct ImportRequest {
    #[serde(default)]
    browser_id: String,
    #[serde(default)]
    profile_name: String,
    /// Several profiles into one, the first chosen first. Empty: the one named above.
    #[serde(default)]
    sources: Vec<Source>,
    destination: String,
    /// Only these sites' cookies (Athena imports per chosen site): a cookie
    /// is kept when its domain is the site, a subdomain of it, or a parent
    /// domain that the site's pages also receive. Empty: every cookie.
    #[serde(default)]
    sites: Vec<String>,
}

#[derive(Deserialize)]
struct Source {
    browser_id: String,
    profile_name: String,
}

/// Does a cookie set for `domain` reach pages of `site`?
pub(crate) fn cookie_for_site(domain: &str, site: &str) -> bool {
    let d = domain.trim().trim_start_matches('.').to_ascii_lowercase();
    let s = site
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("")
        .trim_start_matches('.')
        .to_ascii_lowercase();
    if d.is_empty() || s.is_empty() {
        return false;
    }
    // The site itself or a subdomain of it, or a parent domain whose cookie
    // the site's pages also receive (but never a bare public suffix like "com").
    d == s || d.ends_with(&format!(".{s}")) || (s.ends_with(&format!(".{d}")) && d.contains('.'))
}

#[derive(Serialize)]
struct ImportResult {
    profile: String,
    imported_cookies: usize,
    skipped_cookies: usize,
    /// The profile was there already, and this added to it.
    added_to_existing: bool,
    /// Sites more than one of them is signed in to, and whose sign-in was taken.
    both: Vec<Both>,
    /// Sites that end a copied session: sign in to them once in amux.
    sign_in_again: Vec<String>,
    warnings: Vec<String>,
}

#[derive(Serialize, Debug)]
struct Both {
    site: String,
    used: String,
    left: Vec<String>,
}

async fn import(
    State(state): State<AppState>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: HeaderMap,
    Json(body): Json<ImportRequest>,
) -> Response {
    // The import decrypts the owner's browser cookies with the server's
    // keychain access and writes them to a profile the caller names, so only
    // the owner starts one (amux-security, 2026-11-23). The dashboard's import
    // dialog sends the owner bearer; a worker, a member, or a caller with
    // neither is refused and logged as browser_import_refused.
    if let Err(r) = super::land_approvals::owner_only(&state, &headers, &uri, "browser_import_refused", "import browser sign-ins") {
        return *r;
    }
    let sources = if body.sources.is_empty() {
        vec![Source { browser_id: body.browser_id, profile_name: body.profile_name }]
    } else {
        body.sources
    };
    let destination = body.destination.trim().to_string();

    if destination.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "destination profile name is required" })),
        )
            .into_response();
    }

    // Reject path traversal in destination name
    if destination.contains('/') || destination.contains('\\') || destination.contains("..") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid destination name" })),
        )
            .into_response();
    }

    let sites: Vec<String> = body.sites.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let result = tokio::task::spawn_blocking(move || {
        do_import(&sources, &destination, &sites)
    })
    .await;

    match result {
        Ok(Ok(r)) => Json(json!(r)).into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("{e:#}") })),
        )
            .into_response(),
    }
}

/// One browser profile's cookies, and what to call it.
fn read_source(browser_id: &str, profile_name: &str) -> Result<(String, Vec<ImportedCookie>), String> {
    let desc = BROWSERS
        .iter()
        .find(|b| b.id == browser_id)
        .ok_or_else(|| format!("unknown browser: {browser_id}"))?;

    let root =
        browser_root(desc).ok_or_else(|| format!("{} not found on this machine", desc.name))?;

    let profile_dir = if desc.family == "chromium" {
        let dir = root.join(profile_name);
        if !dir.is_dir() {
            return Err(format!("profile directory not found: {profile_name}"));
        }
        dir
    } else {
        let profiles_dir = root.join("Profiles");
        let dir = if profiles_dir.is_dir() {
            profiles_dir.join(profile_name)
        } else {
            root.join(profile_name)
        };
        if !dir.is_dir() {
            return Err(format!("profile directory not found: {profile_name}"));
        }
        dir
    };

    // Containment check: profile must be under the browser root
    let canonical_root = root
        .canonicalize()
        .map_err(|e| format!("cannot canonicalize root: {e}"))?;
    let canonical_profile = profile_dir
        .canonicalize()
        .map_err(|e| format!("cannot canonicalize profile: {e}"))?;
    if !canonical_profile.starts_with(&canonical_root) {
        return Err("profile path escapes browser root".to_string());
    }

    let cookies = if desc.family == "chromium" {
        read_chromium_cookies(&profile_dir, desc)?
    } else {
        read_firefox_cookies(&profile_dir)?
    };

    Ok((format!("{} / {}", desc.name, profile_name), cookies))
}

/// What the destination is called where a site was in it already.
const ALREADY: &str = "the amux profile";

/// Which site a cookie belongs to; a bare host (localhost, an address) is its own.
fn site_key(domain: &str) -> String {
    crate::integrations::browser_logins::site_of(domain)
        .unwrap_or_else(|| domain.trim().trim_start_matches('.').to_ascii_lowercase())
}

/// Several profiles' cookies as one jar. A site comes whole from ONE of them, since half of
/// one account's cookies and half of another's is signed in to neither: the first that is
/// signed in there, else the first that has it. `kept` are sites the destination is signed
/// in to already; nothing replaces those.
fn merge(sources: Vec<(String, Vec<ImportedCookie>)>, kept: &[String]) -> (Vec<ImportedCookie>, Vec<Both>) {
    use crate::integrations::browser_logins::is_login_cookie;
    // site -> the sources holding it, in the order chosen, and whether each is signed in
    let mut holders: std::collections::BTreeMap<String, Vec<(usize, bool)>> = Default::default();
    for (i, (_, cookies)) in sources.iter().enumerate() {
        for c in cookies {
            let site = site_key(&c.domain);
            let login = is_login_cookie(&site, &c.name);
            let at = holders.entry(site).or_default();
            match at.iter_mut().find(|(n, _)| *n == i) {
                Some(h) => h.1 |= login,
                None => at.push((i, login)),
            }
        }
    }
    let mut both = Vec::new();
    let mut from: std::collections::HashMap<String, Option<usize>> = Default::default();
    for (site, at) in holders {
        let signed: Vec<usize> = at.iter().filter(|h| h.1).map(|h| h.0).collect();
        let used = if kept.contains(&site) { None } else { signed.first().copied().or(at.first().map(|h| h.0)) };
        // Only sign-ins are worth telling a person about; every profile holds the same trackers.
        let left: Vec<String> = signed.iter().filter(|i| Some(**i) != used).map(|i| sources[*i].0.clone()).collect();
        if !left.is_empty() {
            both.push(Both { site: site.clone(), used: used.map_or(ALREADY.into(), |i| sources[i].0.clone()), left });
        }
        from.insert(site, used);
    }
    let mut jar = Vec::new();
    for (i, (_, cookies)) in sources.into_iter().enumerate() {
        jar.extend(cookies.into_iter().filter(|c| from.get(&site_key(&c.domain)).copied().flatten() == Some(i)));
    }
    (jar, both)
}

/// A file only its owner reads, whole or not at all.
fn write_private(file: &Path, v: &impl Serialize) -> Result<(), String> {
    use std::io::Write;
    let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let dir = file.parent().ok_or("no folder to write in")?;
    // Made private from the start (0600), and removed by itself if anything fails.
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| format!("cannot write {name}: {e}"))?;
    let bytes = serde_json::to_vec_pretty(v).map_err(|e| format!("cannot write {name}: {e}"))?;
    tmp.write_all(&bytes).map_err(|e| format!("cannot write {name}: {e}"))?;
    tmp.persist(file).map(|_| ()).map_err(|e| format!("cannot write {name}: {e}"))
}

fn do_import(sources: &[Source], destination: &str, sites: &[String]) -> Result<ImportResult, String> {
    let read = sources.iter().map(|s| read_source(&s.browser_id, &s.profile_name)).collect::<Result<Vec<_>, _>>()?;
    into_profile(&crate::config::amux_home(), read, destination, sites)
}

fn into_profile(home: &Path, mut read: Vec<(String, Vec<ImportedCookie>)>, destination: &str, sites: &[String]) -> Result<ImportResult, String> {
    let names = read.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ");
    let found: usize = read.iter().map(|(_, c)| c.len()).sum();
    if !sites.is_empty() {
        for (_, cookies) in &mut read {
            cookies.retain(|c| sites.iter().any(|s| cookie_for_site(&c.domain, s)));
        }
    }
    let dest = home.join("playwright-auth").join("profiles").join(destination);
    let pending = dest.join("cookies.json");
    let existed = dest.exists();
    // What the profile has: the sign-ins in its browser's jar, and an import that has not
    // been opened yet, which joins this one as the first choice.
    let kept = if existed {
        super::browser::kept_sites(&dest).ok_or("this profile's own sign-ins could not be read, so nothing was added to it; try again, or use a new name")?
    } else {
        Vec::new()
    };
    let mut waiting = 0;
    if pending.is_file() {
        let old: Vec<ImportedCookie> = std::fs::read(&pending)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
            .map_err(|e| format!("the last import into this profile could not be read: {e}"))?;
        waiting = old.len();
        read.insert(0, (ALREADY.into(), old));
    }
    let (cookies, both) = merge(read, &kept);
    let imported = cookies.len().saturating_sub(waiting);
    let bound: std::collections::BTreeSet<String> =
        cookies.iter().map(|c| site_key(&c.domain)).filter(|s| crate::integrations::browser_login_sync::is_session_bound(s)).collect();

    // A new profile is built beside its place and moved in, so a failed import leaves none.
    let stage = (!existed).then(|| dest.with_file_name(format!(".{destination}-import-{}", ulid::Ulid::new())));
    match &stage {
        None => write_private(&pending, &cookies)?,
        Some(stage) => {
            let made = std::fs::create_dir_all(stage)
                .map_err(|e| format!("cannot create destination profile: {e}"))
                .and_then(|_| write_private(&stage.join("cookies.json"), &cookies))
                .and_then(|_| std::fs::rename(stage, &dest).map_err(|e| format!("publishing cookie import: {e}")));
            if let Err(e) = made {
                if let Err(left) = std::fs::remove_dir_all(stage) {
                    warn!(error = %left, "browser import: a half-made profile was left behind");
                }
                return Err(e);
            }
        }
    }
    // An existing profile keeps the name a person gave it.
    let label = if existed { String::new() } else { format!("Imported from {names}; pending first-launch validation") };
    crate::integrations::browser::registry_register(home, destination, "", &label).map_err(|e| format!("registering imported profile: {e}"))?;

    let mut warnings = vec!["Cookies are installed and verified the next time this profile opens. This import does not include localStorage or IndexedDB; use a full Chrome profile snapshot for those logins.".to_string()];
    if imported == 0 && both.is_empty() {
        let what = if sites.is_empty() { String::new() } else { format!(" for {}", sites.join(", ")) };
        warnings.push(format!("no new cookies{what} found in {names}"));
    }
    tracing::info!(
        from = %names, destination, imported_count = imported, skipped = found.saturating_sub(imported),
        added_to_existing = existed, sites_in_both = both.len(), sites = %sites.join(","),
        verdict = "browser_import_done", "browser profile import complete"
    );
    Ok(ImportResult {
        profile: destination.to_string(),
        imported_cookies: imported,
        skipped_cookies: found.saturating_sub(imported),
        added_to_existing: existed,
        both,
        sign_in_again: bound.into_iter().collect(),
        warnings,
    })
}

// ── Cookie structures ──

/// Written to a profile's cookies.json and read back when another import joins it.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportedCookie {
    name: String,
    value: String,
    domain: String,
    path: String,
    expires: f64,
    http_only: bool,
    secure: bool,
    same_site: String,
}

// ── Chromium cookie reading ──

fn read_chromium_cookies(
    profile_dir: &Path,
    desc: &BrowserDescriptor,
) -> Result<Vec<ImportedCookie>, String> {
    // Find the Cookies database (moved to Network/ subdirectory in newer Chrome)
    let cookies_db = {
        let network = profile_dir.join("Network").join("Cookies");
        if network.is_file() {
            network
        } else {
            let direct = profile_dir.join("Cookies");
            if direct.is_file() {
                direct
            } else {
                return Err("no Cookies database found in profile".to_string());
            }
        }
    };

    // Copy to a temp file to avoid locking the live database
    let tmp =
        tempfile::NamedTempFile::new().map_err(|e| format!("cannot create temp file: {e}"))?;
    std::fs::copy(&cookies_db, tmp.path())
        .map_err(|e| format!("cannot copy Cookies database: {e}"))?;
    // Also copy WAL/SHM if present (for consistency)
    for ext in &["-wal", "-shm"] {
        let src = cookies_db.with_extension(
            cookies_db
                .extension()
                .map(|e| format!("{}{ext}", e.to_string_lossy()))
                .unwrap_or_else(|| ext[1..].to_string()),
        );
        if src.is_file() {
            let dst_name = format!("{}{}", tmp.path().to_string_lossy(), ext);
            let _ = std::fs::copy(&src, &dst_name);
        }
    }

    // Get decryption key on macOS
    let decrypt_key = if cfg!(target_os = "macos") {
        get_chromium_key_macos(desc).ok()
    } else {
        None
    };

    let conn = rusqlite::Connection::open_with_flags(
        tmp.path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("cannot open Cookies DB: {e}"))?;

    let _ = conn.execute_batch("PRAGMA query_only = ON;");

    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as f64;

    let mut stmt = conn
        .prepare(
            "SELECT host_key, name, value, encrypted_value, path, \
             expires_utc, is_secure, is_httponly, samesite, \
             COALESCE(top_frame_site_key, '') as top_frame \
             FROM cookies \
             ORDER BY last_access_utc DESC \
             LIMIT 50000",
        )
        .map_err(|e| format!("SQL prepare failed: {e}"))?;

    let mut cookies = Vec::new();
    let mut skipped_encrypted = 0usize;
    let mut skipped_partitioned = 0usize;

    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,  // host_key
                row.get::<_, String>(1)?,  // name
                row.get::<_, String>(2)?,  // value (plaintext, often empty in newer Chrome)
                row.get::<_, Vec<u8>>(3)?, // encrypted_value
                row.get::<_, String>(4)?,  // path
                row.get::<_, i64>(5)?,     // expires_utc (Chromium epoch)
                row.get::<_, bool>(6)?,    // is_secure
                row.get::<_, bool>(7)?,    // is_httponly
                row.get::<_, i32>(8)?,     // samesite
                row.get::<_, String>(9)?,  // top_frame_site_key
            ))
        })
        .map_err(|e| format!("SQL query failed: {e}"))?;

    for row in rows {
        let (
            host,
            name,
            plaintext_value,
            encrypted_value,
            path,
            expires_utc,
            secure,
            http_only,
            samesite,
            top_frame,
        ) = match row {
            Ok(r) => r,
            Err(_) => continue,
        };

        // Skip partitioned cookies
        if !top_frame.is_empty() {
            skipped_partitioned += 1;
            continue;
        }

        // Chromium timestamps: microseconds since 1601-01-01
        let expires_unix = if expires_utc == 0 {
            0.0
        } else {
            (expires_utc as f64 / 1_000_000.0) - 11_644_473_600.0
        };

        // Skip expired cookies
        if expires_unix > 0.0 && expires_unix < now_unix {
            continue;
        }

        // Decrypt value
        let value = if !plaintext_value.is_empty() {
            plaintext_value
        } else if !encrypted_value.is_empty() {
            match decrypt_chromium_cookie(&encrypted_value, decrypt_key.as_deref(), &host) {
                Some(v) => v,
                None => {
                    skipped_encrypted += 1;
                    continue;
                }
            }
        } else {
            String::new()
        };

        let same_site = match samesite {
            0 => "None",
            1 => "Lax",
            2 => "Strict",
            _ => "Lax",
        };

        cookies.push(ImportedCookie {
            name,
            value,
            domain: host,
            path,
            expires: expires_unix,
            http_only,
            secure,
            same_site: same_site.to_string(),
        });
    }

    if skipped_encrypted > 0 {
        warn!(
            count = skipped_encrypted,
            "skipped cookies that could not be decrypted"
        );
    }
    if skipped_partitioned > 0 {
        tracing::debug!(count = skipped_partitioned, "skipped partitioned cookies");
    }

    Ok(cookies)
}

/// Retrieve the Chromium Safe Storage password from the macOS Keychain.
fn get_chromium_key_macos(desc: &BrowserDescriptor) -> Result<Vec<u8>, String> {
    for service in desc.keychain_services {
        let output = std::process::Command::new("security")
            .args(["find-generic-password", "-w", "-s", service])
            .output();

        match output {
            Ok(o) if o.status.success() => {
                let password = String::from_utf8_lossy(&o.stdout).trim().to_string();
                return derive_chromium_key(password.as_bytes());
            }
            _ => continue,
        }
    }
    Err("could not retrieve keychain password for any known service name".to_string())
}

/// PBKDF2-SHA1 key derivation for Chrome cookie decryption on macOS.
/// Salt: "saltysalt", iterations: 1003, key length: 16 bytes.
fn derive_chromium_key(password: &[u8]) -> Result<Vec<u8>, String> {
    use hmac::Hmac;
    use pbkdf2::pbkdf2;
    use sha1::Sha1;

    let salt = b"saltysalt";
    let mut key = [0u8; 16];
    pbkdf2::<Hmac<Sha1>>(password, salt, 1003, &mut key)
        .map_err(|e| format!("PBKDF2 failed: {e}"))?;
    Ok(key.to_vec())
}

/// Decrypt a single Chromium cookie value using AES-128-CBC.
/// IV: 16 bytes of 0x20 (space). Prefix: "v10" or "v11" (3 bytes, stripped).
fn decrypt_chromium_cookie(encrypted: &[u8], key: Option<&[u8]>, host: &str) -> Option<String> {
    let key = key?;

    // Must start with v10 or v11
    if encrypted.len() < 4 {
        return None;
    }
    let prefix = &encrypted[..3];
    if prefix != b"v10" && prefix != b"v11" {
        return None;
    }
    let ciphertext = &encrypted[3..];
    if ciphertext.is_empty() {
        return None;
    }

    use aes::cipher::{BlockDecryptMut, KeyIvInit};

    type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

    let iv = [0x20u8; 16];
    let mut buf = ciphertext.to_vec();

    let decrypted = Aes128CbcDec::new_from_slices(key, &iv)
        .ok()?
        .decrypt_padded_mut::<aes::cipher::block_padding::Pkcs7>(&mut buf)
        .ok()?;

    let plaintext = decrypted.to_vec();

    // Chromium v24+: plaintext may be prefixed with SHA-256(host_key).
    // If the first 32 bytes match the hash, strip them.
    if plaintext.len() >= 32 {
        use sha2::{Digest, Sha256};
        let host_hash = Sha256::digest(host.as_bytes());
        if plaintext[..32] == host_hash[..] {
            return String::from_utf8(plaintext[32..].to_vec()).ok();
        }
    }

    String::from_utf8(plaintext).ok()
}

// ── Firefox cookie reading ──

fn read_firefox_cookies(profile_dir: &Path) -> Result<Vec<ImportedCookie>, String> {
    let cookies_db = profile_dir.join("cookies.sqlite");
    if !cookies_db.is_file() {
        return Err("cookies.sqlite not found".to_string());
    }

    // Copy to temp to avoid locking the live browser's DB
    let tmp =
        tempfile::NamedTempFile::new().map_err(|e| format!("cannot create temp file: {e}"))?;
    std::fs::copy(&cookies_db, tmp.path())
        .map_err(|e| format!("cannot copy cookies.sqlite: {e}"))?;

    let conn = rusqlite::Connection::open_with_flags(
        tmp.path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("cannot open cookies.sqlite: {e}"))?;

    let _ = conn.execute_batch("PRAGMA query_only = ON;");

    // Check for originAttributes column (container-tab support)
    let has_origin_attrs = conn
        .prepare("SELECT originAttributes FROM moz_cookies LIMIT 0")
        .is_ok();
    // Check for sameSite column
    let has_samesite = conn
        .prepare("SELECT sameSite FROM moz_cookies LIMIT 0")
        .is_ok();

    let origin_filter = if has_origin_attrs {
        "WHERE COALESCE(originAttributes, '') = ''"
    } else {
        ""
    };

    let samesite_col = if has_samesite { "sameSite" } else { "-1" };

    let sql = format!(
        "SELECT host, name, value, path, expiry, isSecure, isHttpOnly, {samesite_col} \
         FROM moz_cookies {origin_filter} \
         ORDER BY rowid DESC \
         LIMIT 50000"
    );

    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("SQL prepare failed: {e}"))?;

    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as f64;

    let mut cookies = Vec::new();

    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?, // host
                row.get::<_, String>(1)?, // name
                row.get::<_, String>(2)?, // value
                row.get::<_, String>(3)?, // path
                row.get::<_, i64>(4)?,    // expiry (unix seconds)
                row.get::<_, bool>(5)?,   // isSecure
                row.get::<_, bool>(6)?,   // isHttpOnly
                row.get::<_, i32>(7)?,    // sameSite
            ))
        })
        .map_err(|e| format!("SQL query failed: {e}"))?;

    for row in rows {
        let (host, name, value, path, expiry, secure, http_only, samesite) = match row {
            Ok(r) => r,
            Err(_) => continue,
        };

        let expires = expiry as f64;

        // Skip expired
        if expires > 0.0 && expires < now_unix {
            continue;
        }

        let same_site = match samesite {
            0 => "None",
            1 => "Lax",
            2 => "Strict",
            _ => "Lax",
        };

        cookies.push(ImportedCookie {
            name,
            value,
            domain: host,
            path,
            expires,
            http_only,
            secure,
            same_site: same_site.to_string(),
        });
    }

    Ok(cookies)
}

#[cfg(test)]
mod site_filter_tests {
    use super::cookie_for_site;

    use super::{into_profile, merge, ImportedCookie, ALREADY};

    fn c(domain: &str, name: &str, value: &str) -> ImportedCookie {
        ImportedCookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            path: "/".into(),
            expires: 4_000_000_000.0,
            http_only: true,
            secure: true,
            same_site: "Lax".into(),
        }
    }
    fn value(jar: &[ImportedCookie], name: &str) -> Vec<String> {
        jar.iter().filter(|x| x.name == name).map(|x| x.value.clone()).collect()
    }

    #[test]
    fn profiles_merge_a_whole_site_at_a_time_and_the_signed_in_one_wins() {
        let work = ("work".to_string(), vec![c("github.com", "_octo", "w"), c(".linear.app", "session", "w"), c("app.linear.app", "prefs", "w")]);
        let home = (
            "home".to_string(),
            vec![c("github.com", "user_session", "h"), c(".linear.app", "session", "h"), c("app.linear.app", "extra", "h"), c(".notion.so", "session_v2", "h")],
        );
        let (jar, both) = merge(vec![work, home], &[]);
        assert_eq!(value(&jar, "user_session"), ["h"], "the profile signed in to GitHub is the one used for it");
        assert!(value(&jar, "_octo").is_empty(), "and the other one's GitHub cookies do not mix in");
        assert_eq!(value(&jar, "session"), ["w"], "both signed in: the first chosen");
        assert!(value(&jar, "extra").is_empty(), "a subdomain goes with its site");
        assert_eq!(value(&jar, "session_v2"), ["h"], "a site only one has comes along");
        assert_eq!(both.len(), 1, "only a sign-in left out is told: {both:?}");
        assert_eq!((both[0].site.as_str(), both[0].used.as_str(), both[0].left[0].as_str()), ("linear.app", "work", "home"));

        let (jar, both) = merge(vec![("home".into(), vec![c(".notion.so", "session_v2", "h")])], &["notion.so".into()]);
        assert!(jar.is_empty() && both[0].used == ALREADY, "a sign-in the profile has is never replaced");
    }

    #[test]
    fn a_second_import_into_the_same_name_adds_to_it() {
        let d = tempfile::tempdir().unwrap();
        let one = into_profile(d.path(), vec![("A".into(), vec![c("github.com", "user_session", "a")])], "mine", &[]).unwrap();
        assert!(!one.added_to_existing && one.imported_cookies == 1);
        let second = vec![c("github.com", "user_session", "b"), c(".google.com", "SID", "b")];
        let two = into_profile(d.path(), vec![("B".into(), second)], "mine", &[]).unwrap();
        assert!(two.added_to_existing && two.imported_cookies == 1 && two.skipped_cookies == 1, "{}", serde_json::to_string(&two).unwrap());
        assert_eq!(two.sign_in_again, ["google.com"], "a copied session Google ends is said, not counted as signed in");
        let file = d.path().join("playwright-auth/profiles/mine/cookies.json");
        let jar: Vec<ImportedCookie> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!((value(&jar, "user_session"), value(&jar, "SID")), (vec!["a".to_string()], vec!["b".to_string()]));
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions()) & 0o777, 0o600);
    }

    /// Found on a real browser, 2026-12-27: importing again replaced the sign-in at localhost.
    #[test]
    fn a_sign_in_the_opened_profile_has_is_kept_with_a_domain_or_without() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("playwright-auth/profiles/mine/Default");
        std::fs::create_dir_all(&dir).unwrap();
        let jar = rusqlite::Connection::open(dir.join("Cookies")).unwrap();
        jar.execute_batch("CREATE TABLE cookies (host_key TEXT, name TEXT, expires_utc INTEGER, is_persistent INTEGER);
            INSERT INTO cookies VALUES ('github.com','user_session',0,0), ('localhost','session',0,0), ('10.0.0.5','sid',0,0);").unwrap();
        for n in 0..40 {
            jar.execute("INSERT INTO cookies VALUES (?1,'theme',0,0), (?1,'lang',0,0)", [format!("site{n}.example")]).unwrap();
        }
        drop(jar);
        let more = vec![c("github.com", "user_session", "b"), c("localhost", "session", "b"), c("10.0.0.5", "sid", "b"), c(".notion.so", "session_v2", "b")];
        let r = into_profile(d.path(), vec![("B".into(), more)], "mine", &[]).unwrap();
        assert_eq!((r.imported_cookies, r.both.len()), (1, 3), "{}", serde_json::to_string(&r).unwrap());
        assert!(r.both.iter().all(|b| b.used == ALREADY));
    }

    #[test]
    fn a_site_takes_its_own_its_subdomains_and_its_parents_cookies() {
        assert!(cookie_for_site(".google.com", "accounts.google.com"), "a parent's cookie reaches the site");
        assert!(cookie_for_site("accounts.google.com", "google.com"), "a subdomain's cookie is the site's");
        assert!(cookie_for_site("github.com", "https://github.com/login"), "a URL works as a site");
        assert!(!cookie_for_site("github.com", "google.com"));
        assert!(!cookie_for_site("evilgoogle.com", "google.com"), "a suffix match is not a subdomain");
        assert!(!cookie_for_site("com", "google.com"), "never a bare public suffix");
        assert!(!cookie_for_site("", "google.com"));
    }
}

#[cfg(test)]
mod owner_tests {
    #[tokio::test]
    async fn only_the_owner_imports_browser_sign_ins() {
        use crate::api::standing_approvals::tests::{call, test_state};
        use axum::http::StatusCode;
        let dir = tempfile::tempdir().unwrap();
        let _g = crate::api::settings::test_env::set_home(dir.path());
        let mut state = test_state();
        state.auth_token = Some("owner-secret".into());
        let app = super::routes().with_state(state);
        let body = serde_json::json!({"browser_id": "chrome", "profile_name": "Default", "destination": "", "sites": []});
        for (h, why) in [
            (vec![("x-amux-session", "lane-t"), ("authorization", "Bearer owner-secret")], "a worker with the bearer"),
            (vec![("x-amux-worker", "lane-t")], "a worker"),
            (vec![], "a caller with no identity and no bearer"),
        ] {
            let (st, _) = call(&app, "POST", "/", &h, Some(body.clone())).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{why} must not import sign-ins");
        }
        // The owner passes the check and reaches validation (no destination).
        let (st, v) = call(&app, "POST", "/", &[("authorization", "Bearer owner-secret")], Some(body)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    }
}
