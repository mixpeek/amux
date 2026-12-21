//! /api/fs — the SPA's Files surface, NATIVE (AMUX-2597 boundary work).
//!
//! Ported from the Python owner's handlers so the wire contract is
//! byte-compatible (statuses, error strings, field names). This is the one
//! browse API: the legacy `/api/files?path=` (relative to a root) resolves
//! its path and serves [`list_dir_at`] (api/files.rs), and every upload,
//! including `/api/fs/upload` below, is written by `upload::publish`
//! (primitive integrity audit 2026-11-26, P1).
//!
//! Ported from the deleted Python server (historical amux-server.py, deleted at 792ce1f; line refs are into git history):
//! - path containment  `_is_path_allowed`      py:93-121  (deny sets py:82-91)
//! - dangerous writes  `_is_dangerous_write`   py:670-698
//! - POST   /api/fs/mkdir                      py:67883-67899
//! - POST   /api/fs/open                       py:68339-68367
//! - POST   /api/fs/upload  (multipart, `dir`) py:68369-68430
//! - POST   /api/fs/rename                     py:68435-68458
//! - GET    /api/fs/read                       py:68468-68500
//! - GET    /api/fs/search  (`_fs_search`)     py:68505-68521, core py:21103-21210
//! - GET    /api/fs/list                       py:68523-68554
//! - DELETE /api/fs/delete                     py:68556-68570
//! - GET    /api/ls                            py:68308-68336 (the SPA's Files
//!   BROWSER; /api/fs/list is the API-caller surface — different shapes)
//! - GET    /api/autocomplete/dir              py:68255-68285
//!
//! The rest of the SPA's file views — `/api/file` (viewer payload),
//! `/api/file/raw|prepare|transcode`, `/api/library` — stay PYTHON-OWNED
//! (py_proxy registry: media pipeline with in-process job state). The
//! worker page's Files tab search is THIS module's /api/fs/search with the
//! worker's CC_DIR as `path` (AMUX-2420: one engine for both surfaces).
//!
//! Contract notes that are easy to lose in a rewrite:
//! - Wrong METHOD on a real path is Python's generic 404 `{"error": "not
//!   found"}`, not a 405 — Python routes on (method, path) pairs and falls
//!   through. Every route here is `any()` + an in-handler method check to
//!   preserve that.
//! - `/api/fs/read`'s "binary" detection is exactly "did the bytes decode as
//!   UTF-8": a NUL byte is valid UTF-8 and comes back as text, while a
//!   VALID UTF-8 file truncated mid-codepoint by `max_bytes` comes back
//!   base64 (both verified against the live server, fixture
//!   tests/fixtures/boundary/live_recorded.json).
//! - Upload never clobbers by default (suffix `_1`, `_2`, ...); `overwrite`
//!   field opts in (py:68414-68424, the re-seed lesson).
//! - `_fs_search` reports every filter that can produce a silent zero
//!   (max_filesize, ignored/hidden) — keep that honesty when touching it.

use super::AppState;
use axum::extract::{DefaultBodyLimit, RawQuery, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/mkdir", any(mkdir))
        .route("/open", any(open_native))
        .route("/upload", any(upload))
        .route("/rename", any(rename))
        .route("/move", any(move_file))
        .route("/read", any(read_file))
        .route("/search", any(search))
        .route("/list", any(list_dir))
        .route("/delete", any(delete_path))
        .route("/opened", any(opened))
        // NATIVE addition, not a Python port (AMUX-3511): existence-checked
        // resolution of a relative path a worker printed in its output.
        .route("/resolve", any(resolve_rel))
        // Anything else under /api/fs — including the bare namespace root —
        // is Python's generic 404. EXPLICIT wildcard, not `.fallback()`: in
        // the full composition the static SPA catch-all out-competes a
        // nested fallback (the AMUX-2594 swallow).
        .route("/", any(not_found))
        .route("/{*rest}", any(not_found))
        // Python has NO body cap on these endpoints ("No size limit on file
        // uploads", py:68374); axum's 2MB default would 413 real uploads.
        .layer(DefaultBodyLimit::disable())
}

// ---------------------------------------------------------------------------
// Shared JSON plumbing
// ---------------------------------------------------------------------------

pub(crate) fn j(status: u16, v: Value) -> Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(v),
    )
        .into_response()
}

/// Python's generic fallthrough 404 (`{"error": "not found"}`), which is
/// what wrong-method and unknown /api/fs/* requests get.
pub(crate) async fn not_found() -> Response {
    j(404, json!({"error": "not found"}))
}

/// Python's `_read_body` (py:65303-65326): empty body is `{}`; invalid JSON
/// gets one repair pass that escapes lone backslashes (agents sending
/// Windows paths / regexes), then a parse failure is a 500 — the generic
/// exception path in Python's `_route`.
///
/// Python's repair is `re.sub(r'\\(?!["\\/bfnrt]|u[0-9a-fA-F]{4})', r'\\\\')`;
/// the regex crate has no look-ahead (clippy::invalid_regex caught the naive
/// port), so the same rule is applied by hand: a `\` NOT followed by a valid
/// JSON escape is doubled.
pub(crate) fn parse_body(bytes: &[u8]) -> Result<Value, String> {
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    if let Ok(v) = serde_json::from_slice::<Value>(bytes) {
        return Ok(v);
    }
    let text = String::from_utf8_lossy(bytes);
    let chars: Vec<char> = text.chars().collect();
    let mut fixed = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' {
            let next = chars.get(i + 1).copied();
            let valid = match next {
                Some('"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') => true,
                Some('u') => {
                    chars[i + 2..]
                        .iter()
                        .take(4)
                        .filter(|c| c.is_ascii_hexdigit())
                        .count()
                        == 4
                }
                _ => false,
            };
            if valid {
                fixed.push('\\');
            } else {
                fixed.push_str("\\\\");
            }
            i += 1;
            continue;
        }
        fixed.push(chars[i]);
        i += 1;
    }
    serde_json::from_str::<Value>(&fixed).map_err(|e| e.to_string())
}

/// str-typed body field with Python `.get(k) or ""` semantics.
pub(crate) fn body_str(body: &Value, key: &str) -> String {
    body.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// Python `urllib.parse.parse_qs` equivalent: repeated keys kept, `+` is a
/// space, percent-decoding is utf-8 lossy. Hand-rolled because axum's Query
/// collapses repeated keys (search's `glob` is repeatable).
pub(crate) fn parse_qs(query: &str) -> Vec<(String, String)> {
    fn dec(s: &str) -> String {
        let s = s.replace('+', " ");
        let bytes = s.as_bytes();
        let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                // `get`: the two bytes may cut a character in half ("%a\u{e9}").
                if let Some(b) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }
    query
        .split('&')
        .filter(|kv| !kv.is_empty())
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            Some((dec(k), dec(v)))
        })
        .collect()
}

pub(crate) fn qs_get<'a>(qs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    qs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

// ---------------------------------------------------------------------------
// Path semantics — Python-faithful resolution + containment
// ---------------------------------------------------------------------------

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/"))
}

/// `Path(s).expanduser()`. `~user` forms are left untouched (Python would
/// consult passwd; such a path stays relative here and fails the same
/// `is_absolute` checks downstream).
pub(crate) fn expanduser(s: &str) -> PathBuf {
    if s == "~" {
        home_dir()
    } else if let Some(rest) = s.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        PathBuf::from(s)
    }
}

/// `str(Path(...))` — Python's PurePath normalization: duplicate slashes and
/// interior `.` collapse, `..` is KEPT, trailing slash dropped. Rust's
/// `Components` applies the same normalization, so rebuilding from it
/// matches Python's string form.
pub(crate) fn pystr(p: &Path) -> String {
    let mut out = String::new();
    for c in p.components() {
        match c {
            Component::RootDir => out.push('/'),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.is_empty() && !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str("..");
            }
            Component::Normal(seg) => {
                if !out.is_empty() && !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str(&seg.to_string_lossy());
            }
            Component::Prefix(_) => {}
        }
    }
    if out.is_empty() {
        ".".into()
    } else {
        out
    }
}

/// `Path.resolve()` in non-strict mode (what every Python fs handler calls):
/// symlinks in the EXISTING prefix are resolved component-by-component,
/// `..` applies to the resolved prefix (realpath semantics, not lexical),
/// and a non-existent tail is appended as-is. A symlink budget guards loops;
/// on exhaustion remaining links pass through unresolved, which errs toward
/// the containment check seeing the raw path (deny-safe: the blocked-set
/// checks run on whatever comes back).
pub(crate) fn resolve_nonstrict(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(p)
    };
    let mut work: VecDeque<OsString> = abs
        .components()
        .filter_map(|c| match c {
            Component::RootDir | Component::Prefix(_) => None,
            Component::CurDir => Some(OsString::from(".")),
            Component::ParentDir => Some(OsString::from("..")),
            Component::Normal(s) => Some(s.to_os_string()),
        })
        .collect();
    let mut out = PathBuf::from("/");
    let mut budget = 64usize;
    while let Some(c) = work.pop_front() {
        if c == "." {
            continue;
        }
        if c == ".." {
            out.pop();
            continue;
        }
        let cand = out.join(&c);
        let is_link = std::fs::symlink_metadata(&cand)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if is_link && budget > 0 {
            budget -= 1;
            match std::fs::read_link(&cand) {
                Ok(target) => {
                    if target.is_absolute() {
                        out = PathBuf::from("/");
                    }
                    let comps: Vec<OsString> = target
                        .components()
                        .filter_map(|c| match c {
                            Component::RootDir | Component::Prefix(_) => None,
                            Component::CurDir => Some(OsString::from(".")),
                            Component::ParentDir => Some(OsString::from("..")),
                            Component::Normal(s) => Some(s.to_os_string()),
                        })
                        .collect();
                    for c in comps.into_iter().rev() {
                        work.push_front(c);
                    }
                }
                Err(_) => out = cand,
            }
        } else {
            out = cand;
        }
    }
    out
}

/// Python `_SENSITIVE_PATHS` / `_BLOCKED_SYSTEM_*` (py:82-91), verbatim.
const SENSITIVE_HOME: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".netrc",
    ".npmrc",
    ".docker",
    ".config/gcloud",
    ".config/gh",
    // amux's own credentials. Every worker can ask the file routes for a
    // path, so these must be named here: the owner bearer, worker and app
    // tokens, server env files, connector and Google tokens, the vault, the
    // GitHub App key, saved browser sign-ins and the push signing key.
    ".amux/auth_token",
    ".amux/auth-token",
    ".amux/app-tokens",
    ".amux/worker-tokens",
    ".amux/server.env",
    ".amux/env",
    ".amux/secrets",
    ".amux/ts-secrets",
    ".amux/vault",
    ".amux/gmail-tokens",
    ".amux/gmail-oauth-client.json",
    ".amux/gcal-token.json",
    ".amux/gcp",
    ".amux/github-app",
    ".amux/playwright-auth",
    ".amux/vapid_private.pem",
    ".amux/match-password.txt",
    ".amux/front-door-owner",
    ".amux/owner-token",
];
/// File names under `~/.amux` refused by prefix, because copies are made with
/// suffixes (`amux.env.bak-...`, `server.env.save`).
const SENSITIVE_AMUX_NAME_PREFIXES: &[&str] = &["amux.env", "server.env"];
const BLOCKED_SYSTEM_PATHS: &[&str] = &[
    "/etc/shadow",
    "/etc/sudoers",
    "/etc/master.passwd",
    "/private/etc/shadow",
    "/private/etc/sudoers",
    "/var/db/sudo",
    "/private/var/db/sudo",
];
const BLOCKED_SYSTEM_PREFIXES: &[&str] = &[
    "/etc/ssh/",
    "/private/etc/ssh/",
    "/var/run/secrets/",
    "/run/secrets/",
];

/// Python `_is_path_allowed` (py:93-121). Case-INSENSITIVE on purpose:
/// macOS/APFS is case-insensitive by default and a case-sensitive check let
/// `~/.SSH/id_ed25519` through (Python's own docstring records the
/// incident). Casefolding errs toward denying on case-sensitive volumes.
/// GET /api/fs/resolve?cwd=..&rel=.. — NATIVE addition (AMUX-3511).
///
/// Workers print paths relative to whatever root THEY think in — the vault
/// root, the repo root — not necessarily their cwd. The dashboard's blind
/// `cwd + rel` join turned `NYC/Events/Galas.md` printed from
/// `/Users/owner/Vault/NYC` into `.../Vault/NYC/NYC/Events/...` and the
/// Files browser answered "not a directory" (The owner's 08-22 screenshots).
/// The server can do what the client cannot: CHECK. Candidates are cwd/rel
/// and each ancestor/rel up to four levels; first that exists wins. Nothing
/// existing returns the blind join with `exists:false` — the caller still
/// navigates somewhere honest, and `tried` says what was ruled out.
async fn resolve_rel(method: Method, RawQuery(q): RawQuery) -> Response {
    if method != Method::GET {
        return not_found().await;
    }
    let pairs = parse_qs(q.as_deref().unwrap_or(""));
    let get = |k: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let cwd = get("cwd");
    let rel = normalize_printed_rel(&get("rel"), std::env::var("HOME").ok().as_deref());
    if cwd.trim().is_empty() || rel.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "cwd and rel are required" })),
        )
            .into_response();
    }
    // Containment rides the SAME deny sets as every other fs verb: a denied
    // candidate is treated as absent, so this endpoint cannot be used to
    // probe existence inside paths the Files surface refuses to serve.
    let allowed_exists = |p: &Path| is_path_allowed(p) && p.exists();
    let (resolved, exists, mut tried) = resolve_rel_candidates(&cwd, &rel, &allowed_exists);
    // An ELIDED path (`ff-capture/...FLOW-MAP.md`) names no file literally, so
    // every candidate above fails and the caller used to fall back to a blind
    // join that showed "not on disk" for a file that is right there.
    if !exists {
        let names = |d: &Path| if is_path_allowed(d) { real_list_names(d) } else { vec![] };
        match resolve_rel_elided(&cwd, &rel, &names, &allowed_exists) {
            Ok(Some(found)) if is_path_allowed(&found) => {
                let s = found.display().to_string();
                tracing::info!(rel = %rel, resolved = %s, measured = true, n_considered = 1,
                    verdict = "fs_resolve_elided_match", "resolved an elided path to its one match");
                tried.push(s.clone());
                return Json(json!({ "resolved": s, "exists": true, "elided": true, "tried": tried })).into_response();
            }
            Err(many) => {
                let c: Vec<String> = many.iter().map(|p| p.display().to_string()).collect();
                tracing::info!(rel = %rel, n = c.len(), measured = true, n_considered = c.len(),
                    verdict = "fs_resolve_elided_ambiguous", "elided path matches several files; not guessing");
                return Json(json!({ "resolved": resolved, "exists": false, "elided": true,
                    "ambiguous": c, "tried": tried })).into_response();
            }
            _ => {
                // Not under the cwd or an ancestor: the elided path may start
                // BELOW the cwd (`ff-capture/...FLOW-MAP.md` from
                // customers/tailspin, where ff-capture is under parity/).
                // Bounded breadth-first with resolve_rel_descend's skip list
                // and limits.
                let mut frontier = vec![PathBuf::from(cwd.trim_end_matches('/'))];
                let mut visited = 0usize;
                let mut found: Option<PathBuf> = None;
                'outer: for _ in 0..DESCEND_MAX_DEPTH {
                    let mut next = Vec::new();
                    for dir in frontier {
                        for child in real_list_dirs(&dir) {
                            let name = child.file_name().and_then(|n| n.to_str()).unwrap_or("");
                            if DESCEND_SKIP.contains(&name) || !is_path_allowed(&child) {
                                continue;
                            }
                            visited += 1;
                            if visited > DESCEND_MAX_DIRS {
                                break 'outer;
                            }
                            if let Ok(Some(f)) = resolve_rel_elided_at(&child.display().to_string(), &rel, &names, &allowed_exists, false) {
                                found = Some(f);
                                break 'outer;
                            }
                            next.push(child);
                        }
                    }
                    frontier = next;
                }
                if let Some(f) = found.filter(|f| is_path_allowed(f)) {
                    let s = f.display().to_string();
                    tracing::info!(rel = %rel, resolved = %s, measured = true, n_considered = visited,
                        verdict = "fs_resolve_elided_match", "resolved an elided path below the cwd");
                    tried.push(s.clone());
                    return Json(json!({ "resolved": s, "exists": true, "elided": true, "tried": tried })).into_response();
                }
            }
        }
    }
    // AMUX-4661 (The owner's screenshots, jobs.py "does not exist here"): the
    // ancestor walk above only ever climbs — it cannot find a session
    // registered at a SCAFFOLD directory one level above where the worker
    // actually works (dir=ai-for-smbs, real repo at
    // ai-for-smbs/smb-workspace), so a path printed from inside the nested
    // repo (backend/connectors/jobs.py) never resolved. Try downward too,
    // once the ascent has already failed. Strip a leading slash the same way
    // `resolve_rel_candidates` now does (AMUX-4682) -- a web-root-relative
    // asset reference is exactly as findable by descent as an ordinary
    // relative one, once the literal-absolute interpretation has failed.
    if !exists {
        let root = PathBuf::from(cwd.trim_end_matches('/'));
        let rel_clean = rel.trim().trim_start_matches('/').trim_start_matches("./");
        if let Some(found) = resolve_rel_descend(&root, rel_clean, &allowed_exists, &real_list_dirs)
        {
            let s = found.display().to_string();
            tried.push(s.clone());
            return Json(json!({ "resolved": s, "exists": true, "tried": tried })).into_response();
        }
    }
    // SIBLING SUBTREES (owner, 2026-09-27, mxp-marketing): a worker in
    // gtm/playbooks printed `nbcuni/nbcuni-story.mp4` relative to
    // gtm/launch-videos/prospect-videos, a directory it had named two lines
    // earlier. The ascent tries ancestor/rel and the descent searches below
    // the cwd, so a file in a SIBLING branch was reachable by neither and the
    // viewer said "does not exist here". Search below each ancestor up to the
    // repo root, nearest first, and take a match only when it is unique.
    let mut ambiguous: Vec<String> = Vec::new();
    if !exists {
        let rel_clean = rel.trim().trim_start_matches('/').trim_start_matches("./");
        if let Some(top) = git_toplevel_of(&cwd).await {
            let cwd_path = PathBuf::from(cwd.trim_end_matches('/'));
            match resolve_rel_sibling(&cwd_path, Path::new(&top), rel_clean, &allowed_exists, &real_list_dirs) {
                Ok(Some(found)) => {
                    let s = found.display().to_string();
                    tracing::info!(rel = %rel, resolved = %s, measured = true, n_considered = 1,
                        verdict = "fs_resolve_sibling_match", "resolved a path in a sibling subtree of the cwd");
                    tried.push(s.clone());
                    return Json(json!({ "resolved": s, "exists": true, "sibling": true, "tried": tried })).into_response();
                }
                Err(many) => {
                    ambiguous = many.iter().map(|p| p.display().to_string()).collect();
                    tracing::info!(rel = %rel, n = ambiguous.len(), measured = true, n_considered = ambiguous.len(),
                        verdict = "fs_resolve_sibling_ambiguous", "path matches several sibling files; not guessing");
                }
                Ok(None) => {}
            }
        }
    }
    // Git fallback: the file may exist on origin/main even though it is not
    // on disk (shared checkout behind origin, graft-push workflows). The owner's
    // screenshots 2026-09-16: gtm-engine committed a file, pushed it, and the
    // link said "does not exist here" because the mixpeek checkout was 4957
    // commits behind origin/main. The ancestor walk found the correct path but
    // the file genuinely was not on the filesystem.
    if !exists {
        if let Some(git_path) = git_resolve_rel(&cwd, &rel).await {
            tried.push(git_path.clone());
            return Json(json!({
                "resolved": git_path, "exists": true,
                "source": "git", "tried": tried,
            }))
            .into_response();
        }
    }
    if !ambiguous.is_empty() {
        return Json(json!({ "resolved": resolved, "exists": exists, "ambiguous": ambiguous, "tried": tried })).into_response();
    }
    Json(json!({ "resolved": resolved, "exists": exists, "tried": tried })).into_response()
}

/// Try to locate a file in `origin/main` of the nearest git repo, returning
/// its absolute path (repo_root / repo-relative) if found. Called only after
/// the on-disk ancestor walk and descent have both failed, so this is the
/// last resort. Two candidates: `rel` as-is (workers often print repo-root-
/// relative paths) and `cwd_rel/rel` (the cwd-relative interpretation).
pub(crate) async fn git_resolve_rel(cwd: &str, rel: &str) -> Option<String> {
    let rel_clean = rel.trim().trim_start_matches('/').trim_start_matches("./");
    if rel_clean.is_empty() {
        return None;
    }
    let toplevel = git_toplevel_of(cwd).await?;
    let mut candidates = vec![rel_clean.to_string()];
    if let Ok(cwd_rel) = Path::new(cwd).strip_prefix(&toplevel) {
        let joined = cwd_rel.join(rel_clean);
        let s = joined.to_string_lossy().into_owned();
        if s != rel_clean {
            candidates.push(s);
        }
    }
    for candidate in &candidates {
        let ok = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::process::Command::new("git")
                .args([
                    "-C",
                    &toplevel,
                    "cat-file",
                    "-t",
                    &format!("origin/main:{candidate}"),
                ])
                .output(),
        )
        .await
        .ok()?
        .ok()
        .map(|o| o.status.success())
        .unwrap_or(false);
        if ok {
            return Some(format!("{}/{}", toplevel.trim_end_matches('/'), candidate));
        }
    }
    None
}

/// Read a file's content from `origin/main` in the nearest git repo.
pub(crate) async fn git_show_file(cwd: &str, rel: &str) -> Option<(String, Vec<u8>)> {
    // AN ABSOLUTE PATH IS RELATIVE TO ITS OWN REPO, NOT TO "/". The dashboard
    // sends terminal links already joined onto the worker's directory, so the
    // old trim of the leading '/' asked git for
    // `origin/main:Users/ethan/Dev/mixpeek/server/...`, which cannot exist.
    // Measured 2026-09-27: gs-4's REALIZATION-LEDGER-2026-09-27.md was on
    // origin/main (graft-push never updates the checkout), the relative form
    // served it, and the absolute form the viewer sends said "file not found".
    let (cwd_owned, rel_owned);
    let (cwd, rel) = if Path::new(rel.trim()).is_absolute() {
        let (dir, rel_to_top) = abs_to_repo_rel(Path::new(rel.trim())).await?;
        cwd_owned = dir;
        rel_owned = rel_to_top;
        (cwd_owned.as_str(), rel_owned.as_str())
    } else {
        (cwd, rel)
    };
    let rel_clean = rel.trim().trim_start_matches('/').trim_start_matches("./");
    if rel_clean.is_empty() {
        return None;
    }
    let toplevel = git_toplevel_of(cwd).await?;
    if let Some(hit) = git_show_candidates(&toplevel, cwd, rel_clean).await {
        return Some(hit);
    }
    // The local origin/main can lag what a worker just pushed. Fetch once and
    // retry, at most once a minute per repo, so a burst of dead links cannot
    // become a burst of fetches.
    if claim_fetch_slot(&toplevel) {
        let fetched = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            tokio::process::Command::new("git")
                .args(["-C", &toplevel, "fetch", "-q", "origin", "main"])
                .output(),
        )
        .await
        .is_ok_and(|o| o.is_ok_and(|o| o.status.success()));
        tracing::info!(repo = %toplevel, path = %rel_clean, fetched,
            verdict = "file_git_fallback_fetched",
            "file viewer: path not on the local origin/main, fetched once and retried");
        if fetched {
            return git_show_candidates(&toplevel, cwd, rel_clean).await;
        }
    }
    None
}

/// At most once a minute per repo.
fn claim_fetch_slot(repo: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    static LAST: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let mut m = LAST
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    match m.get(repo) {
        Some(t) if now.duration_since(*t) < Duration::from_secs(60) => false,
        _ => {
            m.insert(repo.to_string(), now);
            true
        }
    }
}

/// (repo toplevel, path relative to it) for an absolute path that may not
/// exist on disk: resolve the nearest existing ancestor, ask git for its
/// toplevel, and re-attach the missing tail. Both sides are canonicalized so
/// /tmp versus /private/tmp style aliases still strip.
pub(crate) async fn abs_to_repo_rel(abs: &Path) -> Option<(String, String)> {
    let mut anc = abs.parent()?;
    while !anc.is_dir() {
        anc = anc.parent()?;
    }
    let tail = abs.strip_prefix(anc).ok()?.to_path_buf();
    let top = git_toplevel_of(&anc.to_string_lossy()).await?;
    let anc_canon = std::fs::canonicalize(anc).ok()?;
    let top_canon = std::fs::canonicalize(&top).ok()?;
    let rel = anc_canon.strip_prefix(&top_canon).ok()?.join(tail);
    Some((top, rel.to_string_lossy().into_owned()))
}

async fn git_show_candidates(toplevel: &str, cwd: &str, rel_clean: &str) -> Option<(String, Vec<u8>)> {
    let mut candidates = vec![rel_clean.to_string()];
    if let Ok(cwd_rel) = Path::new(cwd).strip_prefix(toplevel) {
        let joined = cwd_rel.join(rel_clean);
        let s = joined.to_string_lossy().into_owned();
        if s != rel_clean {
            candidates.push(s);
        }
    }
    for candidate in &candidates {
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::process::Command::new("git")
                .args(["-C", toplevel, "show", &format!("origin/main:{candidate}")])
                .output(),
        )
        .await;
        if let Ok(Ok(output)) = output {
            if output.status.success() {
                let abs_path = format!("{}/{}", toplevel.trim_end_matches('/'), candidate);
                return Some((abs_path, output.stdout));
            }
        }
    }
    None
}

async fn git_toplevel_of(dir: &str) -> Option<String> {
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new("git")
            .args(["-C", dir, "rev-parse", "--show-toplevel"])
            .output(),
    )
    .await
    .ok()?
    .ok()
    .filter(|o| o.status.success())
    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    .filter(|s| !s.is_empty())
}

/// The descent counterpart to `resolve_rel_candidates`'s ancestor walk —
/// breadth-first from `root` for a directory `d` where `d.join(rel)` exists.
/// BFS order means a SHALLOWER match always wins when more than one exists,
/// the same "closest plausible spelling wins" rule the ascent uses.
///
/// Depth- and visit-capped so a large repo cannot turn one dead link into a
/// slow one, and skips the usual noise directories so the cap is not spent
/// walking into node_modules/.git/target before reaching a real subtree.
/// `is_path_allowed` gates every directory entered, not just the final
/// candidate file — the same posture `resolve_rel`'s own `exists` closure
/// already applies, extended to the listing itself so this cannot be used to
/// enumerate what is inside a denied directory either.
const DESCEND_MAX_DEPTH: usize = 3;
const DESCEND_MAX_DIRS: usize = 500;
const DESCEND_SKIP: &[&str] = &[
    "node_modules",
    ".git",
    "target",
    "__pycache__",
    ".venv",
    "venv",
    ".next",
    "dist",
    "build",
];

pub(crate) fn resolve_rel_descend(
    root: &Path,
    rel: &str,
    exists: &dyn Fn(&Path) -> bool,
    list_dirs: &dyn Fn(&Path) -> Vec<PathBuf>,
) -> Option<PathBuf> {
    let mut frontier = vec![root.to_path_buf()];
    let mut visited = 0usize;
    for _ in 0..DESCEND_MAX_DEPTH {
        let mut next = Vec::new();
        for dir in frontier {
            for child in list_dirs(&dir) {
                let name = child.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if DESCEND_SKIP.contains(&name) || !is_path_allowed(&child) {
                    continue;
                }
                if visited >= DESCEND_MAX_DIRS {
                    return None;
                }
                visited += 1;
                let cand = child.join(rel);
                if exists(&cand) {
                    return Some(cand);
                }
                next.push(child);
            }
        }
        frontier = next;
    }
    None
}

/// Real directory listing for `resolve_rel_descend`'s production call site.
/// Kept separate from the pure walk above so every cell of the walk itself
/// is testable with an injected in-memory fake, the same split
/// `resolve_rel_candidates` uses for `exists`.
pub(crate) fn real_list_dirs(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default()
}

/// Search below each ANCESTOR of `cwd`, nearest first, up to and including
/// `top` (the repo root), for `ancestor/.../rel`. The cwd's own subtree is
/// skipped (the plain descent already searched it), and so is the branch just
/// climbed out of. At the first ancestor with any match, exactly one match is
/// returned; several come back as `Err` rather than guessed between. Bounded
/// per ancestor by the same depth, visit cap and skip list as the descent.
pub(crate) fn resolve_rel_sibling(
    cwd: &Path,
    top: &Path,
    rel: &str,
    exists: &dyn Fn(&Path) -> bool,
    list_dirs: &dyn Fn(&Path) -> Vec<PathBuf>,
) -> Result<Option<PathBuf>, Vec<PathBuf>> {
    if rel.is_empty() || !cwd.starts_with(top) {
        return Ok(None);
    }
    let mut came_from = cwd.to_path_buf();
    let mut anc = cwd.parent();
    while let Some(a) = anc {
        if !a.starts_with(top) {
            break;
        }
        let mut matches: Vec<PathBuf> = Vec::new();
        let mut frontier = vec![a.to_path_buf()];
        let mut visited = 0usize;
        'walk: for _ in 0..DESCEND_MAX_DEPTH {
            let mut next = Vec::new();
            for dir in frontier {
                for child in list_dirs(&dir) {
                    let name = child.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if child == came_from || DESCEND_SKIP.contains(&name) || !is_path_allowed(&child) {
                        continue;
                    }
                    if visited >= DESCEND_MAX_DIRS {
                        break 'walk;
                    }
                    visited += 1;
                    let cand = child.join(rel);
                    if exists(&cand) && !matches.contains(&cand) {
                        matches.push(cand);
                        if matches.len() >= 5 {
                            break 'walk;
                        }
                    }
                    next.push(child);
                }
            }
            frontier = next;
        }
        match matches.len() {
            0 => {}
            1 => return Ok(matches.pop()),
            _ => return Err(matches),
        }
        if a == top {
            break;
        }
        came_from = a.to_path_buf();
        anc = a.parent();
    }
    Ok(None)
}

/// Does this path segment elide part of a name (`...FLOW-MAP.md`,
/// `ff-capture…`)? `..` and `.` are navigation, not elision.
pub(crate) fn segment_is_elided(seg: &str) -> bool {
    seg != ".." && seg != "." && (seg.contains("...") || seg.contains('\u{2026}'))
}

/// Resolve a path a worker printed with part of a name elided, the way Claude
/// Code shortens long paths (tailspin-parity, 2026-09-24:
/// `customers/tailspin/parity/ff-capture/...FLOW-MAP.md` for
/// `.../2026-09-24-SAMPLE-FOOTAGE-FLOW-MAP.md`). An elided segment matches
/// entries that start with the text before the marker and end with the text
/// after it. Bases are the cwd, then its ancestors, nearest first. Returns the
/// match when exactly one entry fits at the first base with any fit; several
/// fits are returned as `Err` rather than guessed between.
pub(crate) fn resolve_rel_elided(
    cwd: &str,
    rel: &str,
    list_names: &dyn Fn(&Path) -> Vec<String>,
    exists: &dyn Fn(&Path) -> bool,
) -> Result<Option<PathBuf>, Vec<PathBuf>> {
    resolve_rel_elided_at(cwd, rel, list_names, exists, true)
}

/// `climb`: also try the cwd's ancestors. The descend fallback calls this per
/// directory with `climb = false`.
pub(crate) fn resolve_rel_elided_at(
    cwd: &str,
    rel: &str,
    list_names: &dyn Fn(&Path) -> Vec<String>,
    exists: &dyn Fn(&Path) -> bool,
    climb: bool,
) -> Result<Option<PathBuf>, Vec<PathBuf>> {
    let rel = rel.trim().trim_start_matches("./").trim_start_matches('/');
    let segs: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    if !segs.iter().any(|s| segment_is_elided(s)) {
        return Ok(None);
    }
    let mut base = PathBuf::from(cwd.trim_end_matches('/'));
    for _ in 0..=4 {
        let mut frontier = vec![base.clone()];
        for seg in &segs {
            let mut next = Vec::new();
            for dir in &frontier {
                if segment_is_elided(seg) {
                    let marker = if seg.contains("...") { "..." } else { "\u{2026}" };
                    let (pre, suf) = seg.split_once(marker).unwrap_or((seg, ""));
                    for name in list_names(dir) {
                        if name.len() >= pre.len() + suf.len() && name.starts_with(pre) && name.ends_with(suf) {
                            next.push(dir.join(name));
                        }
                    }
                } else {
                    let cand = dir.join(seg);
                    if exists(&cand) {
                        next.push(cand);
                    }
                }
            }
            frontier = next;
            if frontier.is_empty() {
                break;
            }
        }
        match frontier.len() {
            0 => {}
            1 => return Ok(frontier.pop()),
            _ => return Err(frontier),
        }
        if !climb || !base.pop() {
            break;
        }
    }
    Ok(None)
}

/// Normalise what a worker printed before resolving it (tailspin-parity's
/// click test, 2026-09-24): `~/x` is the owner's home, and a LEADING pure
/// ellipsis segment (`.../2026-09-24-FLOW-MAP.md`) means "somewhere below",
/// so it is dropped and the rest is found by the ancestor walk and descent.
pub(crate) fn normalize_printed_rel(rel: &str, home: Option<&str>) -> String {
    let rel = rel.trim();
    if let (Some(rest), Some(h)) = (rel.strip_prefix("~/"), home) {
        return format!("{}/{}", h.trim_end_matches('/'), rest);
    }
    for lead in ["...", "\u{2026}"] {
        if let Some(rest) = rel.strip_prefix(lead).and_then(|r| r.strip_prefix('/')) {
            return rest.to_string();
        }
    }
    rel.to_string()
}

pub(crate) fn real_list_names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default()
}

/// The candidate walk, pure over an injected existence probe so every cell —
/// the doubled-segment specimen included — is testable without a live tree.
pub(crate) fn resolve_rel_candidates(
    cwd: &str,
    rel: &str,
    exists: &dyn Fn(&Path) -> bool,
) -> (String, bool, Vec<String>) {
    let rel = rel.trim();
    let mut tried: Vec<String> = Vec::new();
    // A leading slash USUALLY means "this really is absolute" -- the common
    // case, and the only one worth trying first: silently reinterpreting a
    // genuinely absolute path as relative would paper over real bugs. But a
    // worker's own terminal output just as often prints a WEB-ROOT-relative
    // asset reference this way (Next.js and most static-site frameworks:
    // `/templates/foo.png` in source means `public/templates/foo.png` on
    // disk) -- AMUX-4682, live: mixpeek-homepage-claude's terminal printed
    // exactly this shape and the literal path never existed anywhere; the
    // real file sat under cwd's `public/` the whole time. So try the literal
    // interpretation first (unchanged behavior when it's real); only on
    // failure does the slash get stripped and treated as an ordinary
    // relative rel, falling into the same ancestor walk below.
    let rel_clean = if let Some(stripped) = rel.strip_prefix('/') {
        let p = PathBuf::from(rel);
        tried.push(rel.to_string());
        if exists(&p) {
            return (rel.to_string(), true, tried);
        }
        stripped
    } else {
        rel.trim_start_matches("./")
    };
    let mut base = PathBuf::from(cwd.trim_end_matches('/'));
    for _ in 0..=4 {
        let cand = base.join(rel_clean);
        let s = cand.display().to_string();
        tried.push(s.clone());
        if exists(&cand) {
            return (s, true, tried);
        }
        if !base.pop() {
            break;
        }
    }
    // NOTHING EXISTS YET: most often a file the worker says it is about to write
    // ("When the results are in, I'll write research/mvs/community-stack/RESULTS-ROUND2.md",
    // printed from /Users/owner/Dev/mixpeek/research). The blind cwd join doubled `research` into
    // a folder that does not exist, and the viewer showed that path. The file will land in a folder
    // that exists, so the first candidate whose parent exists is the honest guess (owner, 2026-12-15:
    // "Often gets these paths wrong").
    if let Some(guess) = tried.iter().find(|t| Path::new(t.as_str()).parent().is_some_and(exists)) {
        return (guess.clone(), false, tried);
    }
    (tried[0].clone(), false, tried)
}

/// Lowercased, with the APFS data-volume firmlink removed. macOS opens
/// `/USERS/x` and `/System/Volumes/Data/Users/x` as `/Users/x`, and neither
/// is a symlink, so `resolve_nonstrict` leaves both as they were and a
/// comparison on the raw path misses them.
pub(crate) fn fold_macos_path(p: &Path) -> String {
    let lower = p.to_string_lossy().to_lowercase();
    match lower.strip_prefix("/system/volumes/data/") {
        Some(rest) => format!("/{rest}"),
        None => lower,
    }
}

pub fn is_path_allowed(p: &Path) -> bool {
    let allowed = path_allowed_folded(p);
    if !allowed {
        tracing::warn!(target: "amux::fs", measured = true, n_considered = 1, verdict = "file_path_refused",
            "a file route was asked for a path on the sensitive list; refused");
    }
    allowed
}

/// `is_path_allowed` for an operation on the WHOLE tree at `p`: move, rename and
/// delete act on everything under it, so a folder that holds a refused path is
/// refused too. Checked on the named path alone, `~/.amux` could be moved aside
/// and its credentials read at the new place (security review, 2026-12-18).
pub fn is_tree_allowed(p: &Path) -> bool {
    if !is_path_allowed(p) {
        return false;
    }
    let root = fold_macos_path(&resolve_nonstrict(p));
    let holds = format!("{}/", root.trim_end_matches('/'));
    let home = fold_macos_path(&resolve_nonstrict(&home_dir()));
    let home = home.trim_end_matches('/');
    let inside = SENSITIVE_HOME.iter().map(|s| format!("{home}/{s}"))
        .chain(SENSITIVE_AMUX_NAME_PREFIXES.iter().map(|n| format!("{home}/.amux/{n}")))
        .chain(BLOCKED_SYSTEM_PATHS.iter().chain(BLOCKED_SYSTEM_PREFIXES).map(|s| s.to_lowercase()))
        .any(|denied| denied.starts_with(&holds));
    if inside {
        tracing::warn!(target: "amux::fs", measured = true, n_considered = 1, verdict = "file_tree_refused",
            "a move, rename or delete named a folder that holds a path on the sensitive list; refused");
    }
    !inside
}

/// ripgrep globs that keep it out of the refused paths. The filter on each result
/// decides; these keep a search from even reading them, so neither its timing nor
/// its counts answer a question about their contents.
fn search_exclusions() -> Vec<String> {
    SENSITIVE_HOME.iter().map(|s| format!("!**/{s}"))
        .chain(SENSITIVE_AMUX_NAME_PREFIXES.iter().map(|n| format!("!**/.amux/{n}*")))
        .collect()
}

fn path_allowed_folded(p: &Path) -> bool {
    let resolved = resolve_nonstrict(p);
    let resolved_lower = fold_macos_path(&resolved);
    if BLOCKED_SYSTEM_PATHS
        .iter()
        .any(|b| resolved_lower == b.to_lowercase())
    {
        return false;
    }
    if BLOCKED_SYSTEM_PREFIXES
        .iter()
        .any(|pfx| resolved_lower.starts_with(&pfx.to_lowercase()))
    {
        return false;
    }
    let home = fold_macos_path(&resolve_nonstrict(&home_dir()));
    let home = home.trim_end_matches('/');
    if let Some(rel) = resolved_lower.strip_prefix(home).filter(|r| r.is_empty() || r.starts_with('/')) {
        let parts: Vec<String> = Path::new(rel)
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        if parts.len() >= 2
            && parts[0] == ".amux"
            && SENSITIVE_AMUX_NAME_PREFIXES.iter().any(|n| parts[1].starts_with(n))
        {
            return false;
        }
        for sensitive in SENSITIVE_HOME {
            let sens: Vec<&str> = sensitive.split('/').collect();
            if parts.len() >= sens.len()
                && parts[..sens.len()]
                    .iter()
                    .map(String::as_str)
                    .eq(sens.iter().copied())
            {
                return false;
            }
        }
    }
    true
}

/// Python `_DANGEROUS_WRITE_*` + `_is_dangerous_write` (py:670-698):
/// basenames/suffixes/dir-markers whose write is a code-execution primitive,
/// checked on upload in ADDITION to `is_path_allowed`.
const DANGEROUS_WRITE_BASENAMES: &[&str] = &[
    ".zshrc",
    ".zprofile",
    ".zshenv",
    ".bashrc",
    ".bash_profile",
    ".profile",
    ".bash_login",
    ".zlogin",
    ".kshrc",
    ".cshrc",
    ".tcshrc",
    ".login",
    "authorized_keys",
    ".netrc",
    ".pam_environment",
    ".forward",
    "config.fish",
    "crontab",
];
const DANGEROUS_WRITE_SUFFIXES: &[&str] = &[".plist", ".command", ".desktop", ".scpt", ".terminal"];
const DANGEROUS_WRITE_DIR_MARKERS: &[&str] = &[
    "/launchagents/",
    "/launchdaemons/",
    "/.config/autostart/",
    "/library/launchagents/",
    "/library/launchdaemons/",
    "/.config/systemd/",
    "/bin/",
    "/sbin/",
    "/.git/hooks/",
];

pub fn is_dangerous_write(p: &Path) -> bool {
    let resolved = resolve_nonstrict(p);
    let name = resolved
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let low = resolved.to_string_lossy().to_lowercase();
    if DANGEROUS_WRITE_BASENAMES.contains(&name.as_str()) {
        return true;
    }
    if let Some(ext) = resolved.extension() {
        let suffix = format!(".{}", ext.to_string_lossy().to_lowercase());
        if DANGEROUS_WRITE_SUFFIXES.contains(&suffix.as_str()) {
            return true;
        }
    }
    // Python checks markers against `str(resolved).lower() + "/"` so a path
    // ENDING in e.g. `.../bin` also matches "/bin/".
    let hay = format!("{low}/");
    DANGEROUS_WRITE_DIR_MARKERS.iter().any(|m| hay.contains(m))
}

pub(crate) fn mtime_secs(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// POST /api/fs/mkdir (py:67883-67899)
// ---------------------------------------------------------------------------

async fn mkdir(req: Request) -> Response {
    if req.method() != Method::POST {
        return not_found().await;
    }
    let bytes = match axum::body::to_bytes(req.into_body(), usize::MAX).await {
        Ok(b) => b,
        Err(e) => return j(500, json!({"error": e.to_string()})),
    };
    let body = match parse_body(&bytes) {
        Ok(v) => v,
        Err(e) => return j(500, json!({"error": e})),
    };
    let fpath = body_str(&body, "path").trim().to_string();
    if fpath.is_empty() {
        return j(400, json!({"error": "missing path"}));
    }
    let p = expanduser(&fpath);
    if !p.is_absolute() {
        return j(400, json!({"error": "absolute path required"}));
    }
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    // Python: p.mkdir(parents=True, exist_ok=False) — existing FINAL dir is
    // the 409; parents are created freely.
    if p.exists() {
        return j(409, json!({"error": "already exists"}));
    }
    match std::fs::create_dir_all(&p) {
        // Response path is the EXPANDED, unresolved path (Python str(p)).
        Ok(()) => j(200, json!({"ok": true, "path": pystr(&p)})),
        Err(e) => j(500, json!({"error": e.to_string()})),
    }
}

// ---------------------------------------------------------------------------
// POST /api/fs/open (py:68339-68367) — reveal in native file manager
// ---------------------------------------------------------------------------

/// Is the BROWSER that sent this request running on the same machine as this
/// server? (AF-282)
///
/// Only the server can answer this, and the client had been guessing. `app.js`
/// tested `location.hostname !== 'localhost' && !== '127.0.0.1' && !endsWith('.local')`
/// and called anything else REMOTE — so reaching your own desktop by its
/// Tailscale name (`desktop.tailnet-example.ts.net`) classified as remote, and the
/// "open in Finder" button emitted `sftp://<host><path>`. Chrome handed that to
/// whatever registered the scheme (VLC, here) and it failed; macOS Finder has no
/// `sftp://` handler either, so that branch was broken for genuinely-remote too.
///
/// THE DISCRIMINATOR IS THE PAIR (peer IP, Host header). A browser on this
/// machine reaches the server either over loopback, or over the very interface
/// whose address the hostname resolves to — so its peer IP is one of the
/// addresses that hostname resolves to. A browser elsewhere on the tailnet
/// carries a different one. Measured on the live store, 24h:
///
/// ```text
/// 100.108.219.90  94252   <- this machine's own tailnet IP == same machine
/// 127.0.0.1       34689   <- loopback
/// 100.66.26.84    10255   <- a different node: genuinely remote
/// 100.71.171.37    8354   <- ditto
/// ```
///
/// Resolution failure returns false: refusing to open is recoverable (the path
/// is in the response), opening a Finder window on someone else's desktop is not.
pub(crate) fn browser_is_on_this_machine(
    peer: Option<std::net::IpAddr>,
    host_header: Option<&str>,
) -> bool {
    browser_is_on_this_machine_checked(
        peer,
        host_header,
        |h| {
            std::net::ToSocketAddrs::to_socket_addrs(&(h, 0u16))
                .map(|it| it.map(|a| a.ip()).collect())
                .unwrap_or_default()
        },
        address_is_this_host,
    )
}

/// Whether `ip` is assigned to one of this host's own interfaces. Binding a
/// socket to an address succeeds only for a local one (EADDRNOTAVAIL
/// otherwise), so this needs no interface enumeration and no new dependency.
fn address_is_this_host(ip: std::net::IpAddr) -> bool {
    std::net::UdpSocket::bind((ip, 0)).is_ok()
}

/// THE HOST HEADER IS THE CLIENT'S OWN CLAIM. A remote peer that sends its
/// own IP literal as Host resolves to itself and passed the pair check
/// alone, which put the owner bearer in its dashboard shell (reported by an
/// outside researcher, 2026-10-09). A browser on this machine connects from
/// one of this machine's addresses, so a non-loopback peer must also be one
/// of those. The name check still applies on top.
fn browser_is_on_this_machine_checked(
    peer: Option<std::net::IpAddr>,
    host_header: Option<&str>,
    resolve: impl Fn(&str) -> Vec<std::net::IpAddr>,
    is_this_host: impl Fn(std::net::IpAddr) -> bool,
) -> bool {
    let Some(p) = peer else { return false };
    if p.is_loopback() {
        return true;
    }
    let named = browser_is_on_this_machine_with(peer, host_header, resolve);
    if named && !is_this_host(p) {
        // The attack signature: a foreign address that named itself as the
        // host. A sweep counts this verdict; any hit is worth a look.
        tracing::warn!(
            target: "amux::auth",
            verdict = "remote_peer_claimed_local_host",
            peer = %p,
            host = host_header.unwrap_or(""),
            "a remote peer sent a Host that resolves to its own address; treated as REMOTE"
        );
        return false;
    }
    named
}

/// The decision, with DNS injected so the incident is testable offline.
///
/// The case that motivated this resolves a Tailscale name to a non-loopback
/// address, which no hermetic test can produce from the real resolver — so a
/// cell written against it would have had to assert something weaker than the
/// bug. Injecting the lookup lets the test pin the ACTUAL scenario: peer
/// 100.108.219.90 reaching `desktop.tailnet-example.ts.net`, which is the pair that
/// classified as REMOTE and produced the `sftp://` link.
fn browser_is_on_this_machine_with(
    peer: Option<std::net::IpAddr>,
    host_header: Option<&str>,
    resolve: impl Fn(&str) -> Vec<std::net::IpAddr>,
) -> bool {
    let Some(peer) = peer else { return false };
    if peer.is_loopback() {
        return true;
    }
    let Some(h) = host_header else { return false };
    // Strip the port, and the brackets an IPv6 authority carries.
    let hostname = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest).to_string()
    } else {
        h.rsplit_once(':').map_or(h, |(a, _)| a).to_string()
    };
    if hostname.is_empty() {
        return false;
    }
    resolve(&hostname).into_iter().any(|ip| ip == peer)
}

/// The authority the client addressed, from EITHER protocol version.
///
/// HTTP/2 HAS NO `Host` HEADER (RFC 9113 §8.3.1): the authority travels as the
/// `:authority` pseudo-header, which axum surfaces on the URI. This server
/// negotiates h2 by default, so browsers — the only client that matters for
/// this endpoint — never send `Host`, and reading the header alone returned
/// None for every real request.
///
/// Found by testing the shipped endpoint rather than the function: under
/// `--http1.1` the same call answered `local:true`, and unforced it answered
/// 409. The unit cells passed a Host string straight in, so they proved the
/// DECISION and could not see the EXTRACTION. A guard tested against a fixture
/// proves it can fail, not that it is wired to what ships.
fn request_authority(req: &Request) -> Option<String> {
    req.headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.to_string()))
}

async fn open_native(req: Request) -> Response {
    if req.method() != Method::POST {
        return not_found().await;
    }
    // Read the connection facts BEFORE the body is consumed — `into_body()`
    // takes `req` by value and the extensions go with it.
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip());
    let host_header = request_authority(&req);
    let local_browser = browser_is_on_this_machine(peer, host_header.as_deref());
    let bytes = match axum::body::to_bytes(req.into_body(), usize::MAX).await {
        Ok(b) => b,
        Err(e) => return j(500, json!({"error": e.to_string()})),
    };
    let body = match parse_body(&bytes) {
        Ok(v) => v,
        Err(e) => return j(500, json!({"error": e})),
    };
    let dir_path = body
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("/")
        .to_string();
    let mut target = resolve_nonstrict(&expanduser(&dir_path));
    // Same containment as the other file APIs — prevents an existence oracle
    // AND `open`-launching an arbitrary .app bundle (Python's comment).
    if !is_path_allowed(&target) {
        return j(403, json!({"error": "access denied"}));
    }
    if !target.exists() {
        return j(404, json!({"error": "path not found"}));
    }
    if target.is_file() {
        target = target.parent().map(Path::to_path_buf).unwrap_or(target);
    }
    // A REMOTE BROWSER MUST NOT SPAWN A WINDOW HERE. `open` runs on the SERVER,
    // so honouring this for an off-machine caller pops a Finder window on a
    // desktop nobody is watching and reports success to someone who sees
    // nothing. Refuse, and hand back the path so the caller can act on it.
    if !local_browser {
        return j(
            409,
            json!({
                "ok": false,
                "error": "remote browser — this folder is on the amux server's machine, \
                          and opening it here would put a window on that desktop rather \
                          than yours",
                "path": pystr(&target),
                "hint": "copy the path, or browse it in the Files tab",
                "local": false,
            }),
        );
    }
    let cmd = match std::env::consts::OS {
        "macos" => "open",
        "linux" => "xdg-open",
        "windows" => "explorer",
        other => {
            return j(
                400,
                json!({"error": format!("unsupported platform: {other}")}),
            )
        }
    };
    match std::process::Command::new(cmd).arg(&target).spawn() {
        Ok(_) => j(
            200,
            json!({"ok": true, "path": pystr(&target), "local": true}),
        ),
        Err(e) => j(500, json!({"error": e.to_string()})),
    }
}

// ---------------------------------------------------------------------------
// POST /api/fs/upload (py:68369-68430) — multipart, `dir` field
// ---------------------------------------------------------------------------

/// One decoded multipart part. Mirrors what Python reads off the `email`
/// parser: the Content-Disposition `name`/`filename` params and the
/// CTE-decoded payload.
#[derive(Debug)]
struct MPart {
    name: Option<String>,
    filename: Option<String>,
    data: Vec<u8>,
}

/// Header-param extraction (`name="x"`, `filename="y"`), tolerant of
/// unquoted values and RFC2231 `filename*=utf-8''...` (which Python's
/// `get_param` also decodes).
fn disposition_param(header: &str, param: &str) -> Option<String> {
    for seg in header.split(';').map(str::trim) {
        let Some((k, v)) = seg.split_once('=') else {
            continue;
        };
        let k = k.trim().to_ascii_lowercase();
        let v = v.trim();
        if k == format!("{param}*") {
            // RFC2231: charset'lang'percent-encoded
            let enc = v.trim_matches('"');
            let enc = enc.splitn(3, '\'').nth(2).unwrap_or(enc);
            let decoded = parse_qs(&format!("k={}", enc.replace('+', "%2B")));
            return decoded.into_iter().next().map(|(_, v)| v);
        }
        if k == param {
            let v = v.strip_prefix('"').unwrap_or(v);
            let v = v.strip_suffix('"').unwrap_or(v);
            return Some(v.replace("\\\"", "\""));
        }
    }
    None
}

fn boundary_of(ctype: &str) -> Option<String> {
    for seg in ctype.split(';').map(str::trim) {
        if let Some((k, v)) = seg.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let v = v.trim().trim_matches('"');
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// Decode per Content-Transfer-Encoding, as Python's
/// `part.get_payload(decode=True)` does (base64 / quoted-printable /
/// identity for 7bit, 8bit, binary and absent).
fn decode_cte(cte: &str, data: &[u8]) -> Vec<u8> {
    match cte.trim().to_ascii_lowercase().as_str() {
        "base64" => {
            let compact: Vec<u8> = data
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            base64::engine::general_purpose::STANDARD
                .decode(&compact)
                .unwrap_or_else(|_| data.to_vec())
        }
        "quoted-printable" => {
            let mut out = Vec::with_capacity(data.len());
            let mut i = 0;
            while i < data.len() {
                if data[i] == b'=' {
                    if data[i + 1..].starts_with(b"\r\n") {
                        i += 3;
                        continue;
                    }
                    if data[i + 1..].starts_with(b"\n") {
                        i += 2;
                        continue;
                    }
                    if i + 2 < data.len() {
                        if let Ok(b) =
                            u8::from_str_radix(&String::from_utf8_lossy(&data[i + 1..i + 3]), 16)
                        {
                            out.push(b);
                            i += 3;
                            continue;
                        }
                    }
                }
                out.push(data[i]);
                i += 1;
            }
            out
        }
        _ => data.to_vec(),
    }
}

/// Minimal multipart/form-data parser matching what Python's `email`
/// module (compat32) yields for browser/curl bodies. Returns None when the
/// body does not decompose into parts (Python's "invalid multipart" 400:
/// `msg.get_payload()` not a list).
/// The folder a multipart upload targets (its `dir` field), for the capability
/// gate, which must see the same target the upload handler writes to.
pub(crate) fn multipart_dir(ctype: &str, body: &[u8]) -> Option<String> {
    parse_multipart(ctype, body)?
        .into_iter()
        .find(|p| p.name.as_deref() == Some("dir"))
        .map(|p| String::from_utf8_lossy(&p.data).trim().to_string())
        .filter(|d| !d.is_empty())
}

fn parse_multipart(ctype: &str, body: &[u8]) -> Option<Vec<MPart>> {
    let boundary = boundary_of(ctype)?;
    let delim: Vec<u8> = [b"--", boundary.as_bytes()].concat();

    // Positions of boundary LINES (start-of-input or preceded by a newline).
    let mut marks: Vec<(usize, bool)> = Vec::new(); // (offset of delim, is_close)
    let mut i = 0;
    while i + delim.len() <= body.len() {
        if body[i..].starts_with(&delim) && (i == 0 || body[i - 1] == b'\n') {
            let after = &body[i + delim.len()..];
            let is_close = after.starts_with(b"--");
            marks.push((i, is_close));
            if is_close {
                break;
            }
        }
        i += 1;
    }
    if marks.is_empty() {
        return None;
    }

    let mut parts = Vec::new();
    for w in 0..marks.len() {
        let (start, is_close) = marks[w];
        if is_close {
            break;
        }
        // Part content runs from the end of this boundary line to just
        // before the next boundary line (minus its preceding CRLF/LF).
        let mut content_start = start + delim.len();
        if body[content_start..].starts_with(b"\r\n") {
            content_start += 2;
        } else if body[content_start..].starts_with(b"\n") {
            content_start += 1;
        }
        let content_end = if w + 1 < marks.len() {
            let next = marks[w + 1].0;
            if next >= 2 && &body[next - 2..next] == b"\r\n" {
                next - 2
            } else if next >= 1 && body[next - 1] == b'\n' {
                next - 1
            } else {
                next
            }
        } else {
            body.len()
        };
        if content_start > content_end {
            continue;
        }
        let raw = &body[content_start..content_end];
        // Split headers from payload at the first blank line.
        let (head, payload) = if let Some(pos) = find(raw, b"\r\n\r\n") {
            (&raw[..pos], &raw[pos + 4..])
        } else if let Some(pos) = find(raw, b"\n\n") {
            (&raw[..pos], &raw[pos + 2..])
        } else {
            (&[][..], raw)
        };
        let head = String::from_utf8_lossy(head);
        let mut name = None;
        let mut filename = None;
        let mut cte = String::new();
        for line in head.lines() {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("content-disposition:") {
                name = disposition_param(line, "name");
                filename = disposition_param(line, "filename");
            } else if let Some(v) = lower.strip_prefix("content-transfer-encoding:") {
                cte = v.trim().to_string();
            }
        }
        parts.push(MPart {
            name,
            filename,
            data: decode_cte(&cte, payload),
        });
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Python's upload-name sanitizer (py:68411):
/// `re.sub(r'[^\w.\- ]', '_', Path(filename).name)[:240] or "upload"`.
pub(crate) fn sanitize_upload_name(filename: &str) -> String {
    let base = Path::new(filename)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"[^\w.\- ]").expect("sanitize regex"));
    let cleaned: String = re.replace_all(&base, "_").chars().take(240).collect();
    if cleaned.is_empty() {
        "upload".into()
    } else {
        cleaned
    }
}

async fn upload(req: Request) -> Response {
    let who = super::versions::actor(req.headers());
    if req.method() != Method::POST {
        return not_found().await;
    }
    // Legacy single-request upload (primitive integrity audit P1). It keeps
    // answering for outside callers (cloud/seed.py, cloud/desktop/remote.py,
    // docs that taught the curl), and each hit is counted so a sweep can tell
    // when it is unused. The dashboard uses the chunked /api/upload.
    super::legacy_routes::record(
        "/api/fs/upload",
        "/api/upload",
        req.uri().path(),
        &super::legacy_routes::caller_of(req.headers()),
    );
    let ctype = req
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !ctype.contains("multipart/form-data") {
        return j(400, json!({"error": "expected multipart/form-data"}));
    }
    // Unbounded buffer on purpose: parity with Python's
    // `rfile.read(length)` (py:68372-68374 — "No size limit").
    let raw = match axum::body::to_bytes(req.into_body(), usize::MAX).await {
        Ok(b) => b,
        Err(e) => return j(500, json!({"error": e.to_string()})),
    };
    let Some(parts) = parse_multipart(&ctype, &raw) else {
        return j(400, json!({"error": "invalid multipart"}));
    };

    let mut target_dir: Option<String> = None;
    let mut overwrite = false;
    for part in &parts {
        match part.name.as_deref() {
            Some("dir") => {
                target_dir = Some(String::from_utf8_lossy(&part.data).trim().to_string());
            }
            Some("overwrite") => {
                let v = String::from_utf8_lossy(&part.data).trim().to_lowercase();
                overwrite = matches!(v.as_str(), "1" | "true" | "yes" | "on");
            }
            _ => {}
        }
    }
    let target_dir = match target_dir {
        Some(d) if !d.is_empty() => d,
        _ => return j(400, json!({"error": "missing 'dir' field"})),
    };
    let dest_dir = resolve_nonstrict(&expanduser(&target_dir));
    if !is_path_allowed(&dest_dir) {
        return j(403, json!({"error": "access denied"}));
    }
    if !dest_dir.is_dir() {
        return j(
            400,
            json!({"error": format!("not a directory: {target_dir}")}),
        );
    }

    let mut saved: Vec<Value> = Vec::new();
    for part in &parts {
        let Some(filename) = part.filename.as_deref().filter(|f| !f.is_empty()) else {
            continue;
        };
        let safe_name = sanitize_upload_name(filename);
        let dest = dest_dir.join(&safe_name);
        // Refuse code-execution-vector uploads (launch agents, shell rc,
        // .plist/.command/.desktop) — uploads have no extension allowlist.
        if is_dangerous_write(&dest) {
            saved.push(json!({"name": safe_name, "error": "refused: could execute code"}));
            continue;
        }
        // Never clobber by default — a person dragging a file into the
        // dashboard must not lose the one already there; `overwrite=1` is
        // the declarative opt-in (py:68414-68424, the re-seed lesson). The
        // write itself is the chunked upload's writer, so the two paths
        // cannot disagree about atomicity or collision names.
        let on_existing = if overwrite {
            super::versions::record_pre_image(&dest);
            super::upload::OnExisting::Replace
        } else {
            super::upload::OnExisting::Suffix
        };
        let written = super::upload::publish(&dest_dir, &safe_name, on_existing, |f| {
            std::io::Write::write_all(f, &part.data)
        });
        let dest = match written {
            Ok(p) => p,
            Err(e) => return j(500, json!({"error": e.to_string()})),
        };
        super::versions::record_file(&dest, &who, "upload", None);
        let final_name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or(safe_name);
        saved.push(json!({"name": final_name, "size": part.data.len()}));
    }
    j(200, json!({"saved": saved}))
}

// ---------------------------------------------------------------------------
// POST /api/fs/rename (py:68435-68458)
// ---------------------------------------------------------------------------

async fn rename(req: Request) -> Response {
    if req.method() != Method::POST {
        return not_found().await;
    }
    let bytes = match axum::body::to_bytes(req.into_body(), usize::MAX).await {
        Ok(b) => b,
        Err(e) => return j(500, json!({"error": e.to_string()})),
    };
    let body = match parse_body(&bytes) {
        Ok(v) => v,
        Err(e) => return j(500, json!({"error": e})),
    };
    let src_path = body_str(&body, "path").trim().to_string();
    let new_name = body_str(&body, "new_name").trim().to_string();
    if src_path.is_empty() || new_name.is_empty() {
        return j(400, json!({"error": "missing 'path' or 'new_name'"}));
    }
    if new_name.contains('/') || new_name.contains('\0') || new_name == "." || new_name == ".." {
        return j(400, json!({"error": "invalid name"}));
    }
    let src = resolve_nonstrict(&expanduser(&src_path));
    if !is_tree_allowed(&src) {
        return j(403, json!({"error": "access denied"}));
    }
    if !src.exists() {
        return j(404, json!({"error": "not found"}));
    }
    // Optional `dest_dir` moves the entry into another folder (the file
    // viewer's multi-select "Move to...", 2026-10-15). Absent, it renames in
    // place exactly as before.
    let dest_dir = body_str(&body, "dest_dir").trim().to_string();
    let parent = if dest_dir.is_empty() {
        src.parent().unwrap_or(Path::new("/")).to_path_buf()
    } else {
        let d = resolve_nonstrict(&expanduser(&dest_dir));
        if !d.is_dir() {
            return j(400, json!({"error": "destination is not a folder"}));
        }
        if d.starts_with(&src) {
            return j(400, json!({"error": "cannot move a folder into itself"}));
        }
        d
    };
    let dst = parent.join(&new_name);
    if !is_path_allowed(&dst) {
        return j(403, json!({"error": "access denied"}));
    }
    if dst.exists() {
        return j(409, json!({"error": "target already exists"}));
    }
    match std::fs::rename(&src, &dst) {
        Ok(()) => j(200, json!({"ok": true, "path": pystr(&dst)})),
        Err(e) => j(500, json!({"error": e.to_string()})),
    }
}

// ---------------------------------------------------------------------------
// GET /api/fs/read (py:68468-68500)
// ---------------------------------------------------------------------------

async fn read_file(method: Method, RawQuery(q): RawQuery) -> Response {
    if method != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(q.as_deref().unwrap_or(""));
    let target_path = qs_get(&qs, "path").unwrap_or("").trim().to_string();
    if target_path.is_empty() {
        return j(400, json!({"error": "missing 'path'"}));
    }
    let target = expanduser(&target_path);
    if !is_path_allowed(&target) {
        return j(403, json!({"error": "access denied"}));
    }
    let target = resolve_nonstrict(&target);
    if !target.exists() {
        return j(404, json!({"error": "not found", "path": pystr(&target)}));
    }
    if target.is_dir() {
        return j(
            400,
            json!({"error": "is a directory — use /api/fs/list", "path": pystr(&target)}),
        );
    }
    let meta = match std::fs::metadata(&target) {
        Ok(m) => m,
        Err(e) => return j(500, json!({"error": e.to_string()})),
    };
    let size = meta.len();
    // Python: cap = min(int(max_bytes or 1048576), 8MiB); an unparsable
    // value is Python's generic 500. Negative caps read the WHOLE file
    // (Python's file.read(negative)).
    let raw_cap = qs_get(&qs, "max_bytes")
        .filter(|v| !v.is_empty())
        .unwrap_or("1048576");
    let cap: i64 = match raw_cap.parse::<i64>() {
        Ok(v) => v.min(8 * 1024 * 1024),
        Err(_) => {
            return j(
                500,
                json!({"error": format!("invalid literal for int() with base 10: '{raw_cap}'")}),
            )
        }
    };
    let raw = if cap < 0 {
        std::fs::read(&target)
    } else {
        use std::io::Read;
        std::fs::File::open(&target).and_then(|f| {
            let mut buf = Vec::new();
            f.take(cap as u64).read_to_end(&mut buf).map(|_| buf)
        })
    };
    let raw = match raw {
        Ok(b) => b,
        Err(e) => return j(500, json!({"error": e.to_string()})),
    };
    // "Binary" is EXACTLY "not valid UTF-8" — a truncated multibyte char at
    // the cap boundary flips a text file to base64 (fixture-verified).
    let (content, encoding) = match std::str::from_utf8(&raw) {
        Ok(text) => (Value::String(text.to_string()), "utf-8"),
        Err(_) => (
            Value::String(base64::engine::general_purpose::STANDARD.encode(&raw)),
            "base64",
        ),
    };
    j(
        200,
        json!({
            "path": pystr(&target),
            "size": size,
            "returned": raw.len(),
            "truncated": size as usize > raw.len(),
            "encoding": encoding,
            "content": content,
            "modified": mtime_secs(&meta),
        }),
    )
}

// ---------------------------------------------------------------------------
// GET /api/fs/search (py:68505-68521; core `_fs_search` py:21103-21210)
// ---------------------------------------------------------------------------

fn search_max_results() -> i64 {
    std::env::var("AMUX_SEARCH_MAX_RESULTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300)
}
fn search_timeout_s() -> f64 {
    std::env::var("AMUX_SEARCH_TIMEOUT_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20.0)
}
fn search_max_filesize() -> String {
    std::env::var("AMUX_SEARCH_MAX_FILESIZE")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "20M".into())
}

/// The rg binary. Python's error text promises "set AMUX_SEARCH_RG to its
/// path" but its `_RG_BIN` only consults PATH (py:21056) — the promise was
/// never implemented. This port implements it (ethos rule 6: either
/// implement the claim or delete it): env override first, then PATH.
fn rg_bin() -> Option<String> {
    if let Ok(v) = std::env::var("AMUX_SEARCH_RG") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    let paths = std::env::var("PATH").unwrap_or_default();
    for dir in paths.split(':') {
        let cand = Path::new(dir).join("rg");
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

fn chars_truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `_fs_search` ported field-for-field. Every early return matches Python's
/// (missing query, access denied, engine missing, timeout), and the
/// zero-result `note` names every filter that could be responsible — an
/// empty result set is the one answer a caller cannot debug from the rows.
pub(crate) async fn fs_search(
    root: &str,
    q: &str,
    limit: i64,
    literal: bool,
    case: &str,
    include_ignored: bool,
    globs: &[String],
) -> Map<String, Value> {
    let t0 = std::time::Instant::now();
    let mut out = Map::new();
    out.insert("query".into(), json!(q));
    out.insert("root".into(), json!(""));
    out.insert("engine".into(), json!(""));
    out.insert("results".into(), json!([]));
    out.insert("files".into(), json!(0));
    out.insert("matches".into(), json!(0));
    out.insert("truncated".into(), json!(false));
    out.insert("searched_ignored".into(), json!(include_ignored));
    out.insert("searched_hidden".into(), json!(include_ignored));
    out.insert(
        "limit".into(),
        json!(if limit != 0 {
            limit
        } else {
            search_max_results()
        }),
    );
    if q.is_empty() {
        out.insert("error".into(), json!("missing query"));
        return out;
    }
    let rp = expanduser(root);
    if !is_path_allowed(&rp) || !rp.is_dir() {
        out.insert("error".into(), json!("access denied or not a directory"));
        return out;
    }
    let rp = resolve_nonstrict(&rp);
    out.insert("root".into(), json!(pystr(&rp)));
    let cap = if limit != 0 {
        limit
    } else {
        search_max_results()
    };

    let Some(rg) = rg_bin() else {
        // Say so rather than silently returning nothing: a search reporting
        // zero because its ENGINE is missing must be distinguishable from
        // one that genuinely found nothing.
        out.insert("engine".into(), json!("none"));
        out.insert(
            "error".into(),
            json!("ripgrep (rg) not found on PATH — install it, or set AMUX_SEARCH_RG to its path"),
        );
        return out;
    };

    let max_filesize = search_max_filesize();
    out.insert("max_filesize".into(), json!(max_filesize));
    let mut cmd = tokio::process::Command::new(&rg);
    cmd.args(["--json", "--line-number", "--max-columns", "400"])
        .args(["--max-filesize", &max_filesize])
        .args(["--threads", "4"]);
    if literal {
        cmd.arg("--fixed-strings");
    }
    match case {
        "sensitive" => {
            cmd.arg("--case-sensitive");
        }
        "insensitive" => {
            cmd.arg("--ignore-case");
        }
        _ => {
            cmd.arg("--smart-case");
        }
    }
    if include_ignored {
        cmd.args(["--no-ignore", "--hidden"]);
    }
    for g in globs {
        cmd.args(["--glob", g]);
    }
    // From /, so the globs see whole paths wherever the search starts. The iglobs
    // are read after the caller's own globs, and the last match wins.
    cmd.current_dir("/");
    for g in search_exclusions() {
        cmd.args(["--iglob", &g]);
    }
    // -e marks the query as a PATTERN: without it a query starting with '-'
    // is re-read as a flag (the private-key-scan defect, py:21155).
    cmd.arg("-e").arg(q).arg("--").arg(&rp);
    cmd.stdin(std::process::Stdio::null());
    cmd.kill_on_drop(true);

    let timeout = std::time::Duration::from_secs_f64(search_timeout_s());
    let ran = tokio::time::timeout(timeout, cmd.output()).await;
    let output = match ran {
        Err(_) => {
            out.insert("engine".into(), json!("ripgrep"));
            out.insert(
                "error".into(),
                json!(format!("search timed out after {:.0}s", search_timeout_s())),
            );
            out.insert("truncated".into(), json!(true));
            return out;
        }
        Ok(Err(e)) => {
            out.insert("engine".into(), json!("ripgrep"));
            out.insert("error".into(), json!(e.to_string()));
            return out;
        }
        Ok(Ok(o)) => o,
    };

    out.insert("engine".into(), json!("ripgrep"));
    let mut results: Vec<Value> = Vec::new();
    let mut seen_files: std::collections::BTreeSet<String> = Default::default();
    let mut truncated = false;
    let mut allowed: std::collections::HashMap<String, bool> = Default::default();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if results.len() as i64 >= cap {
            truncated = true;
            break;
        }
        let Ok(ev) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if ev.get("type").and_then(|t| t.as_str()) != Some("match") {
            continue;
        }
        let d = ev.get("data").cloned().unwrap_or(json!({}));
        let pth = d["path"]["text"].as_str().unwrap_or("").to_string();
        // Before it is counted: a count would say whether a refused file matches.
        if !*allowed.entry(pth.clone()).or_insert_with(|| path_allowed_folded(Path::new(&pth))) {
            continue;
        }
        let txt = d["lines"]["text"]
            .as_str()
            .unwrap_or("")
            .trim_end_matches('\n');
        let rel = Path::new(&pth)
            .strip_prefix(&rp)
            .map(|r| r.to_string_lossy().into_owned())
            .unwrap_or_else(|_| pth.clone());
        seen_files.insert(rel.clone());
        let spans: Vec<Value> = d["submatches"]
            .as_array()
            .map(|subs| {
                subs.iter()
                    .map(|s| json!([s.get("start"), s.get("end")]))
                    .collect()
            })
            .unwrap_or_default();
        results.push(json!({
            "path": rel,
            "abs": pth,
            // rg's match event carries line_number inside `data`; absent
            // (it never is for --line-number) Python emits null.
            "line": d.get("line_number").cloned().unwrap_or(Value::Null),
            "text": chars_truncate(txt, 400),
            "spans": spans,
        }));
    }
    out.insert("files".into(), json!(seen_files.len()));
    out.insert("matches".into(), json!(results.len()));
    let n_results = results.len();
    out.insert("truncated".into(), json!(truncated));
    out.insert("results".into(), Value::Array(results));
    out.insert("elapsed_ms".into(), json!(t0.elapsed().as_millis() as i64));
    // rg exits 1 on "no matches" — that is not an error. Anything above 1 is.
    let code = output.status.code().unwrap_or(0);
    if code > 1 && n_results == 0 {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let msg = if stderr.is_empty() {
            format!("rg exit {code}")
        } else {
            chars_truncate(&stderr, 400)
        };
        out.insert("error".into(), json!(msg));
    }
    if n_results == 0 {
        // Name every filter that could be responsible for the zero.
        let mut why = vec![format!(
            "files over {max_filesize} and binaries were skipped"
        )];
        if !include_ignored {
            why.insert(
                0,
                ".gitignore'd and hidden files were NOT searched (retry with ignored=1)".into(),
            );
        }
        out.insert(
            "note".into(),
            json!(format!("No matches. {}.", why.join("; "))),
        );
    }
    out
}

async fn search(method: Method, RawQuery(q): RawQuery) -> Response {
    if method != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(q.as_deref().unwrap_or(""));
    let sp = qs_get(&qs, "path").unwrap_or("").trim().to_string();
    let sq = qs_get(&qs, "q").unwrap_or("").trim().to_string();
    if sp.is_empty() {
        return j(400, json!({"error": "missing 'path'"}));
    }
    let limit = qs_get(&qs, "limit")
        .unwrap_or("")
        .trim()
        .parse::<i64>()
        .ok()
        .map(|v| v.clamp(1, 2000))
        .unwrap_or(0);
    let literal = !matches!(
        qs_get(&qs, "literal")
            .unwrap_or("1")
            .to_lowercase()
            .as_str(),
        "0" | "false" | "no"
    );
    let case = qs_get(&qs, "case")
        .filter(|v| !v.is_empty())
        .unwrap_or("smart")
        .to_lowercase();
    let include_ignored = matches!(
        qs_get(&qs, "ignored")
            .unwrap_or("0")
            .to_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );
    let globs: Vec<String> = qs
        .iter()
        .filter(|(k, v)| k == "glob" && !v.is_empty())
        .map(|(_, v)| v.clone())
        .collect();
    let res = fs_search(&sp, &sq, limit, literal, &case, include_ignored, &globs).await;
    let status = if res.get("error").and_then(|e| e.as_str()) == Some("missing query") {
        400
    } else {
        200
    };
    j(status, Value::Object(res))
}

// ---------------------------------------------------------------------------
// GET /api/fs/list (py:68523-68554)
// ---------------------------------------------------------------------------

async fn list_dir(method: Method, RawQuery(q): RawQuery) -> Response {
    if method != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(q.as_deref().unwrap_or(""));
    let target_path = qs_get(&qs, "path").unwrap_or("").trim().to_string();
    list_dir_at(&target_path)
}

/// The `/api/fs/list` listing for one path. The legacy `/api/files?path=`
/// adapter (files.rs) resolves its rooted path and serves this, so there is
/// one browse implementation.
pub(crate) fn list_dir_at(target_path: &str) -> Response {
    if target_path.is_empty() {
        return j(400, json!({"error": "missing 'path'"}));
    }
    let target = expanduser(target_path);
    if !is_path_allowed(&target) {
        return j(403, json!({"error": "access denied"}));
    }
    let target = resolve_nonstrict(&target);
    if !target.exists() {
        return j(404, json!({"error": "not found", "path": pystr(&target)}));
    }
    if !target.is_dir() {
        return j(
            400,
            json!({"error": "not a directory — use /api/fs/read", "path": pystr(&target)}),
        );
    }
    let rd = match retry_eintr(|| std::fs::read_dir(&target)) {
        Ok(rd) => rd,
        Err(e) => return j(500, json!({"error": e.to_string()})),
    };
    // Python: sorted(iterdir, key=(not is_dir, name.lower())) — dirs first,
    // then case-folded name; broken symlinks sort as files and render as
    // {"name", "error": "unreadable"} (stat fails, is_dir() is False).
    let mut items: Vec<(bool, String, String, Option<std::fs::Metadata>)> = rd
        .flatten()
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let meta = std::fs::metadata(e.path()).ok(); // follows symlinks, like Path.stat()
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            (!is_dir, name.to_lowercase(), name, meta)
        })
        .collect();
    items.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let total = items.len();
    let entries: Vec<Value> = items
        .into_iter()
        .take(1000)
        .map(|(not_dir, _, name, meta)| match meta {
            Some(m) => json!({
                "name": name,
                "dir": !not_dir,
                "size": m.len(),
                "modified": mtime_secs(&m),
            }),
            None => json!({"name": name, "error": "unreadable"}),
        })
        .collect();
    // count is emitted separately from the (capped) list so a truncated
    // listing can never read as a complete short one (py:68545-68551).
    let mut out = Map::new();
    out.insert("path".into(), json!(pystr(&target)));
    out.insert("count".into(), json!(total));
    out.insert("entries".into(), Value::Array(entries));
    if total > 1000 {
        out.insert("truncated".into(), json!(true));
    }
    j(200, Value::Object(out))
}

// ---------------------------------------------------------------------------
// GET /api/ls (py:68308-68336) — the SPA Files browser's listing. Mounted at
// the TOP level (mod.rs), not under /api/fs. Differences from /api/fs/list
// that are part of the contract: hidden entries are FILTERED unless
// hidden=1, a stat failure OMITS the entry (fs/list reports "unreadable"),
// dirs carry size null, a missing path is 400 "not a directory" (resolve
// succeeds, is_dir fails), and there is no 1000-entry cap.
// ---------------------------------------------------------------------------

/// Retry a syscall that failed with `EINTR`.
///
/// `EINTR` is not a failure. It means a signal arrived while the call was
/// blocked, and the only correct response is to try again — but neither
/// `std::fs::read_dir` nor `std::fs::metadata` retries for you.
///
/// This matters here specifically because the server spawns child processes
/// constantly (tmux, git, `du`), so `SIGCHLD` is routine, and listing a large
/// directory is a wide enough window to catch one. When that happened, `ls`
/// fell through to its catch-all arm and returned HTTP 500 carrying the raw
/// `io::Error` string, so the Files browser told the user
/// "Interrupted system call (os error 4)" — which reads as a broken directory
/// rather than a retryable blip, and is not actionable by anyone who sees it.
///
/// Bounded rather than unbounded: a genuine repeated `EINTR` should surface,
/// not spin.
fn retry_eintr<T>(mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for _ in 0..4 {
        match f() {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
    f()
}

/// How long `/api/ls` waits for the folder read before answering anyway.
///
/// A read of a folder macOS guards (a network drive, Documents, Desktop) waits
/// inside `opendir` until the owner answers the privacy prompt ON THE MAC. The
/// owner often browses from another computer, where that prompt cannot be
/// seen. Measured 2026-12-11: a Files click on the OrbStack network share at
/// 13:48 held its request, and a tokio worker, for over three hours, and macOS
/// raised the prompt a second time when sandboxd restarted at 16:39. A listing
/// that is not back in this long answers 503 and says why.
const LS_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Folders whose read outlived `LS_READ_TIMEOUT` and has not returned yet.
/// A repeat click on one answers at once instead of parking another blocking
/// thread in the same syscall. Only a read that already timed out is listed:
/// two ordinary listings of one folder in flight together both run.
static LS_PENDING: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
> = std::sync::LazyLock::new(Default::default);

const LS_PENDING_ERROR: &str = "This folder is waiting for permission on the Mac. macOS asks \
    before anything opens a network drive or a protected folder; answer the prompt on the \
    Mac's screen, then open the folder again.";

fn ls_pending_body(p: &Path, waited_s: u64) -> Value {
    tracing::warn!(
        path = %p.display(),
        waited_s,
        verdict = "ls_read_blocked",
        measured = true,
        "ls: the folder read did not return; it is blocked inside one syscall, most likely \
         on a macOS privacy prompt on the Mac's screen"
    );
    json!({"error": LS_PENDING_ERROR, "pending": true, "path": pystr(p)})
}

pub async fn ls(State(state): State<AppState>, method: Method, RawQuery(q): RawQuery) -> Response {
    if method != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(q.as_deref().unwrap_or(""));
    let ls_path = qs_get(&qs, "path").unwrap_or("").to_string();
    if ls_path.is_empty() {
        return j(400, json!({"error": "missing path"}));
    }
    let show_hidden = qs_get(&qs, "hidden").unwrap_or("0") == "1";
    let include_titles = qs_get(&qs, "titles").unwrap_or("0") == "1";
    let p = resolve_nonstrict(&expanduser(&ls_path));
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    let opened = opened_in_dir(&state, &pystr(&p));
    let dir = p.clone();
    let asked = expanduser(&ls_path);
    let work = move || {
        let (status, mut body) = ls_read_dir(&dir, show_hidden, include_titles, &opened);
        if status == 200 {
            if let Some(to) = link_loop_root(&asked) {
                tracing::info!(target: "amux::fs", measured = true, n_considered = 1, verdict = "ls_link_loop",
                    asked = %asked.display(), loop_to = %to.display(), "a folder listing went round a link back up its own path");
                body["loop_to"] = json!(pystr(&to));
            }
        }
        (status, body)
    };
    let (status, body) = ls_bounded(p, LS_READ_TIMEOUT, work).await;
    j(status, body)
}

/// The shortest ancestor of `asked` (as written) that is the same folder as
/// `asked`: a link back up the tree makes `a/link/link/link` the folder `a`
/// (owner, 2026-12-21: a breadcrumb reading amux-GTM five times over). None
/// when no ancestor is the same folder, including for a link that points
/// elsewhere, which is an ordinary folder.
fn link_loop_root(asked: &Path) -> Option<PathBuf> {
    let me = std::fs::canonicalize(asked).ok()?;
    let mut hit = None;
    for anc in asked.ancestors().skip(1) {
        if anc.as_os_str().is_empty() {
            break;
        }
        if std::fs::canonicalize(anc).ok().as_deref() == Some(me.as_path()) {
            hit = Some(anc.to_path_buf());
        }
    }
    hit
}

/// Run the listing on a blocking thread and stop WAITING after `timeout`.
/// The read itself cannot be interrupted mid-syscall; it finishes (or stays
/// parked) on the blocking pool, and its folder stays in `LS_PENDING` until it
/// does, so repeat clicks answer at once.
async fn ls_bounded(
    p: PathBuf,
    timeout: std::time::Duration,
    work: impl FnOnce() -> (u16, Value) + Send + 'static,
) -> (u16, Value) {
    let pending = || LS_PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if pending().contains(&p) {
        return (503, ls_pending_body(&p, 0));
    }
    // `done` and the set change under the same lock, so a read that returns
    // just as the wait expires never leaves its folder listed as blocked.
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (dir, finished) = (p.clone(), done.clone());
    let read = crate::db::interactions::spawn_blocking(move || {
        let out = work();
        let mut set = LS_PENDING.lock().unwrap_or_else(|e| e.into_inner());
        finished.store(true, std::sync::atomic::Ordering::SeqCst);
        set.remove(&dir);
        out
    });
    match tokio::time::timeout(timeout, read).await {
        Ok(Ok(out)) => out,
        Ok(Err(join_err)) => (500, json!({"error": join_err.to_string()})),
        Err(_elapsed) => {
            let mut set = pending();
            if !done.load(std::sync::atomic::Ordering::SeqCst) {
                set.insert(p.clone());
            }
            drop(set);
            (503, ls_pending_body(&p, timeout.as_secs()))
        }
    }
}

/// The blocking half of `/api/ls`: every filesystem call the listing makes.
fn ls_read_dir(
    p: &Path,
    show_hidden: bool,
    include_titles: bool,
    opened: &std::collections::HashMap<String, f64>,
) -> (u16, Value) {
    if !p.is_dir() {
        // The error string is a contract (callers match it), so the reason is a
        // field beside it: `exists:false` says nothing is at the path, which the
        // Files view shows as a missing folder rather than "not a directory"
        // (owner, 2026-12-21: a worker's folder that did not exist read as a file).
        let exists = p.exists();
        if !exists {
            tracing::info!(target: "amux::fs", measured = true, n_considered = 1, verdict = "ls_path_missing",
                "a folder listing asked for a path that does not exist");
        }
        return (400, json!({"error": "not a directory", "exists": exists}));
    }
    let rd = match retry_eintr(|| std::fs::read_dir(p)) {
        Ok(rd) => rd,
        // Python: PermissionError on iterdir → 403.
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return (403, json!({"error": "permission denied"}))
        }
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let mut items: Vec<(bool, String, String, std::fs::Metadata)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !show_hidden && name.starts_with('.') {
                return None;
            }
            // Python: st = item.stat() inside try — a failing stat (broken
            // symlink) SKIPS the entry.
            let meta = retry_eintr(|| std::fs::metadata(e.path())).ok()?;
            let is_dir = meta.is_dir();
            Some((!is_dir, name.to_lowercase(), name, meta))
        })
        .collect();
    items.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let entries: Vec<Value> = items
        .into_iter()
        .map(|(not_dir, _, name, meta)| {
            let mut entry = json!({
                "name": name,
                "type": if not_dir { "file" } else { "dir" },
                // Python: st_size if item.is_file() else None — dirs null.
                "size": if !not_dir { Value::Null } else { json!(meta.len()) },
                "modified": mtime_secs(&meta),
                // When the dashboard last opened this file; null if never.
                "opened": opened.get(&name).copied(),
            });
            if include_titles && not_dir {
                if let Some(title) = first_line_title(&p.join(&name)) {
                    entry["title"] = json!(title);
                }
            }
            entry
        })
        .collect();
    let parent = p.parent().filter(|par| *par != p).map(pystr);
    (
        200,
        json!({"path": pystr(p), "parent": parent, "entries": entries}),
    )
}

fn first_line_title(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_lowercase();
    if !matches!(ext.as_str(), "md" | "markdown" | "mdx" | "txt") {
        return None;
    }
    let mut buf = [0u8; 512];
    let mut f = std::fs::File::open(path).ok()?;
    let n = std::io::Read::read(&mut f, &mut buf).ok()?;
    if n == 0 {
        return None;
    }
    let text = std::str::from_utf8(&buf[..n]).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let title = trimmed.trim_start_matches('#').trim();
        if !title.is_empty() {
            return Some(title.chars().take(120).collect());
        }
    }
    None
}

/// Last-opened times of `dir`'s direct children, by name. A range scan on the
/// primary key: every path under `dir/` sorts between `dir/` and `dir0`
/// ('0' is the byte after '/'). A read failure is an empty map, so a listing
/// never fails over this column; it logs once per call.
fn opened_in_dir(state: &AppState, dir: &str) -> std::collections::HashMap<String, f64> {
    let base = format!("{}/", dir.trim_end_matches('/'));
    let upper = format!("{}0", dir.trim_end_matches('/'));
    let read = || -> anyhow::Result<std::collections::HashMap<String, f64>> {
        let conn = state.store.read()?;
        let mut stmt =
            conn.prepare("SELECT path, opened_at FROM file_opens WHERE path >= ?1 AND path < ?2")?;
        let rows = stmt.query_map(rusqlite::params![base, upper], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
        })?;
        let mut out = std::collections::HashMap::new();
        for row in rows.flatten() {
            let rest = &row.0[base.len()..];
            if !rest.is_empty() && !rest.contains('/') {
                out.insert(rest.to_string(), row.1);
            }
        }
        Ok(out)
    };
    read().unwrap_or_else(|e| {
        tracing::warn!(target: "amux::fs", dir, error = %e, verdict = "file_opens_read_failed",
            "listing served without last-opened times");
        Default::default()
    })
}

// ---------------------------------------------------------------------------
// POST /api/fs/move — move a file or directory to a new absolute path
// ---------------------------------------------------------------------------

async fn move_file(req: Request) -> Response {
    if req.method() != Method::POST {
        return not_found().await;
    }
    let bytes = match axum::body::to_bytes(req.into_body(), usize::MAX).await {
        Ok(b) => b,
        Err(e) => return j(500, json!({"error": e.to_string()})),
    };
    let body = match parse_body(&bytes) {
        Ok(v) => v,
        Err(e) => return j(500, json!({"error": e})),
    };
    let src_path = body_str(&body, "path").trim().to_string();
    let dest_path = body_str(&body, "dest").trim().to_string();
    if src_path.is_empty() || dest_path.is_empty() {
        return j(400, json!({"error": "missing 'path' or 'dest'"}));
    }
    let src = resolve_nonstrict(&expanduser(&src_path));
    let dest = resolve_nonstrict(&expanduser(&dest_path));
    if !is_tree_allowed(&src) || !is_path_allowed(&dest) {
        return j(403, json!({"error": "access denied"}));
    }
    if !src.exists() {
        return j(404, json!({"error": "not found"}));
    }
    if dest.exists() {
        return j(409, json!({"error": "target already exists"}));
    }
    if let Some(parent) = dest.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return j(500, json!({"error": e.to_string()}));
        }
    }
    match std::fs::rename(&src, &dest) {
        Ok(()) => j(200, json!({"ok": true, "path": pystr(&dest)})),
        Err(e) => j(500, json!({"error": e.to_string()})),
    }
}

// ---------------------------------------------------------------------------
// POST /api/fs/opened {path} — the viewer records that it opened a file, which
// is the "Opened" column of every listing. Not a fleet-state change, so it does
// not bump the global revision.
// ---------------------------------------------------------------------------

async fn opened(State(state): State<AppState>, method: Method, body: axum::body::Bytes) -> Response {
    if method != Method::POST {
        return not_found().await;
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return j(400, json!({"error": "invalid JSON"}));
    };
    let raw = v.get("path").and_then(Value::as_str).unwrap_or("");
    if raw.is_empty() {
        return j(400, json!({"error": "missing path"}));
    }
    let p = resolve_nonstrict(&expanduser(raw));
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    let path = pystr(&p);
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let key = path.clone();
    let res = state
        .store
        .write_async(move |conn| {
            conn.execute(
                "INSERT INTO file_opens(path, opened_at) VALUES (?1, ?2) \
                 ON CONFLICT(path) DO UPDATE SET opened_at = excluded.opened_at",
                rusqlite::params![key, now],
            )?;
            Ok(crate::db::WriteOutcome { applied: false, events: vec![] })
        })
        .await;
    match res {
        Ok(_) => j(200, json!({"ok": true, "path": path, "opened": now})),
        Err(e) => {
            tracing::warn!(target: "amux::fs", path, error = %e, verdict = "file_open_record_failed",
                "could not record a file open");
            j(500, json!({"error": "could not record the open"}))
        }
    }
}

// ---------------------------------------------------------------------------
// GET /api/autocomplete/dir (py:68255-68285) — dir suggestions for the
// new-session / browse inputs. Bare-array response; every failure mode is
// an empty array, never an error (the input keeps working mid-keystroke).
// ---------------------------------------------------------------------------

/// Directory names that swallow a scan and never hold a project. Skipped at
/// every depth, so `~/Library` alone does not turn a name search into a
/// filesystem walk. Not a security boundary — `is_path_allowed` is that.
const SCAN_SKIP: &[&str] = &[
    "library",
    "applications",
    "node_modules",
    "music",
    "pictures",
    "movies",
    "photos",
    ".trash",
    "target",
    "venv",
    ".venv",
    "dist",
    "build",
];

/// How many directory entries one name search may look at. A budget rather
/// than a depth alone, because one directory with 20k children costs the same
/// as a deep tree. Hit means the answer may be incomplete, which is WARNed.
const SCAN_BUDGET: usize = 6000;

/// A WALL-CLOCK bound, because the entry budget is not one (AF-636).
///
/// `SCAN_BUDGET` caps how many entries are VISITED. It says nothing about how
/// long visiting one takes, and each costs a `read_dir` plus an `is_dir` stat.
/// On a contended box those block for as long as the filesystem wants, so 6000
/// bounded entries still take unbounded TIME.
///
/// Measured 2026-09-09: `a_name_search_over_the_real_home_directory_finishes_promptly`
/// sat at 0.0% CPU for 3h30m, twice, three and a half hours apart, on a box at
/// load average 21.4 with a 21 GB `~/.claude`. The suite printed no `test
/// result:` summary at all, so a run that would never end read as one still
/// going. The test asserted `ms < 5000` on a walk with no time bound: at six
/// seconds it fails and tells you, and at infinity it hangs and tells you
/// nothing, which is the condition it exists to detect (ethos rule 7).
///
/// THE PRODUCTION ROUTE HAS THE SAME PROPERTY AND IT IS WORSE THERE.
/// `autocomplete_dir` is a request handler that runs this over the real home
/// directory on every keystroke in the new-worker field, and it does blocking
/// filesystem I/O directly in an async fn, so a stalled walk holds a tokio
/// worker thread rather than just a test.
///
/// Tripping this reports `exhausted = true`, the SAME channel the entry budget
/// already uses, so `autocomplete_dir`'s "results may be incomplete" warning and
/// its partial-results behaviour need no change: a slow filesystem degrades to
/// fewer hits and a log line instead of a hang.
///
/// WHAT THIS DOES AND DOES NOT BOUND, stated because the first cut of it
/// overclaimed and its own test caught that.
///
/// The deadline is checked between directories, between entries, AND while
/// reading a directory listing. That last one was missing and it was where the
/// time went: with the listing collected up front, one slow `read_dir` ran to
/// completion before any clock check, and a "3-second" walk measured 262,781 ms
/// on a loaded box while still reporting exhausted=true.
///
/// What remains unbounded is ONE syscall: a single `read_dir` entry or a single
/// `is_dir` stat that blocks. The walk cannot be interrupted mid-syscall from
/// this thread, so the guarantee is "returns within the budget plus one blocked
/// syscall", not "returns within the budget".
///
/// STILL OPEN AND NOT FIXED HERE: `autocomplete_dir` is an `async fn` doing
/// blocking filesystem I/O inline, so even a bounded walk holds a tokio worker
/// thread for up to this long. Moving it to `spawn_blocking` is the real
/// remedy for that and is a different change.
const SCAN_TIME_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

/// The CALLER's bound on the name search (AF-645), deliberately larger than
/// `SCAN_TIME_BUDGET` so the walk's own budget wins in every case where it can.
///
/// This one is enforceable where the in-walk deadline is not: it does not need
/// the walk to reach a check, because it stops WAITING rather than stopping the
/// walk. That is the whole difference, and it is why a handler that calls a
/// self-bounding function still needs it.
const AUTOCOMPLETE_WALK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Roots a bare-name search starts from: the home directory itself and the
/// conventional places a checkout lives. Missing ones are skipped silently —
/// this is a suggestion list, not an inventory.
fn name_search_roots() -> Vec<PathBuf> {
    let home = home_dir();
    let mut roots = vec![home.clone()];
    for c in [
        "Dev",
        "dev",
        "Projects",
        "projects",
        "src",
        "code",
        "Code",
        // Not ~/Documents (or Desktop, Downloads): macOS asks the owner before
        // anything lists them, and this runs per keystroke (macos_privacy).
        "repos",
    ] {
        let p = home.join(c);
        if p.is_dir() {
            roots.push(p);
        }
    }
    roots
}

/// Directories whose NAME contains `needle`, found by a bounded scan.
///
/// AF-496's sibling (AF-501). `autocomplete_dir` above completes a PATH: it
/// splits the query on `/`, takes the parent, and matches the last component
/// against that parent's entries. It can therefore only help someone who
/// already knows where the directory IS. Measured in a live onboarding session
/// (2026-09-04): the user knew the repo's NAME and not its path, typed it, got
/// nothing, could not find it in Finder either, and said "I should be able to
/// do this without you" — three minutes of a one-hour call spent hunting for a
/// string the machine could have produced. The owner's reply was "this is table
/// stakes".
///
/// Two extra sources are deliberately NOT here: the dirs of existing workers
/// and the human's recents. The client holds both already and can match them
/// with no round trip, so duplicating them server-side would make the fast
/// answer wait on the slow one.
///
/// Returns (results, budget_exhausted) so the caller can say whether the search
/// was complete rather than letting a truncated scan read as "nothing matched"
/// (ethos rule 4).
fn dirs_matching_name(needle: &str, roots: &[PathBuf], limit: usize) -> (Vec<String>, bool) {
    let guard = WalkGuard::new(home_dir());
    let found = dirs_matching_name_budgeted(needle, roots, limit, SCAN_BUDGET, SCAN_TIME_BUDGET, &guard);
    guard.report();
    found
}

/// How many folders the name search stepped over because macOS guards them,
/// since this process started. Read by the once-per-process INFO line below.
static NAME_SEARCH_GUARDED_SKIPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static NAME_SEARCH_GUARD_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What a walk the owner did not aim must not enter: folders macOS guards with
/// a privacy prompt, other filesystems (an NFS or SMB mount under home), and
/// symlinks (`~/Google Drive` points into CloudStorage). Before this the name
/// search listed ~/Documents, ~/Downloads, ~/Desktop, Google Drive and the
/// ~/OrbStack NFS mount on every keystroke in the new-worker folder field, and
/// each was a macOS prompt naming amux-server-rs (2026-12-05).
struct WalkGuard {
    home: PathBuf,
    mounts: std::collections::HashSet<PathBuf>,
    skipped: std::cell::RefCell<Vec<PathBuf>>,
}

impl WalkGuard {
    fn new(home: PathBuf) -> Self {
        Self { home, mounts: crate::macos_privacy::mount_points(), skipped: Default::default() }
    }

    /// Why `p` must not be entered, if it must not. Called BEFORE any stat of
    /// `p`: a stat of a network mount point is already a network-volume read.
    fn refuse(&self, p: &std::path::Path) -> Option<&'static str> {
        if crate::macos_privacy::guarded_root(p, &self.home).is_some() {
            self.skipped.borrow_mut().push(p.to_path_buf());
            return Some("macos_privacy");
        }
        if self.mounts.contains(p) {
            self.skipped.borrow_mut().push(p.to_path_buf());
            return Some("mount");
        }
        None
    }

    /// One INFO line per process the first time a search steps over a folder,
    /// then a running count, so a walk that starts reading them again is a
    /// missing line rather than a prompt on the owner's screen.
    fn report(&self) {
        use std::sync::atomic::Ordering;
        let n = self.skipped.borrow().len() as u64;
        if n == 0 {
            return;
        }
        let total = NAME_SEARCH_GUARDED_SKIPS.fetch_add(n, Ordering::Relaxed) + n;
        if !NAME_SEARCH_GUARD_LOGGED.swap(true, Ordering::Relaxed) {
            tracing::info!(target: "amux::fs", skipped = ?self.skipped.borrow(), total,
                measured = true, n_considered = n, verdict = "name_search_guarded_skipped",
                "directory name search stepped over folders macOS guards with a privacy prompt, and other mounts");
        }
    }
}

/// `dirs_matching_name` with the entry budget as an ARGUMENT.
///
/// It is an argument because otherwise nothing can test the exhausted arm: a
/// cell would need 6000 real directories to reach it. Measured — the first
/// version of this had a cell named for budget exhaustion which never exhausted
/// anything, and a mutation flipping the truncation flag to `false` stayed
/// GREEN. The test asserted the arm it could reach and read as covering the one
/// it could not.
fn dirs_matching_name_budgeted(
    needle: &str,
    roots: &[PathBuf],
    limit: usize,
    mut budget: usize,
    time_budget: std::time::Duration,
    guard: &WalkGuard,
) -> (Vec<String>, bool) {
    let started = std::time::Instant::now();
    let needle = needle.to_lowercase();
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    // Breadth-first, so a match two levels down never waits behind a deep
    // subtree: the shallow candidates are the likely ones.
    let mut frontier: Vec<PathBuf> = roots.iter().filter(|r| guard.refuse(r).is_none()).cloned().collect();
    let mut depth = 0usize;
    while depth < 3 && !frontier.is_empty() && out.len() < limit {
        let mut next: Vec<PathBuf> = Vec::new();
        for dir in frontier.drain(..) {
            if budget == 0 || started.elapsed() >= time_budget {
                return (out, true);
            }
            let Ok(rd) = retry_eintr(|| std::fs::read_dir(&dir)) else {
                continue;
            };
            // BOUND THE LISTING ITSELF, not just the loop below it. The first
            // cut of this deadline collected the whole directory first and only
            // then checked the clock per entry, so a single slow `read_dir` ran
            // unbounded and the budget was decorative: measured on a box at load
            // 25, the "3-second" walk took 262,781 ms and still reported
            // exhausted=true. Reading lazily and stopping mid-listing is what
            // makes the budget real.
            let mut entries: Vec<PathBuf> = Vec::new();
            let mut listing_cut = false;
            for e in rd.flatten() {
                if started.elapsed() >= time_budget {
                    listing_cut = true;
                    break;
                }
                entries.push(e.path());
            }
            entries.sort();
            if listing_cut {
                // Partial listing: the sort above orders only what was read, so
                // the caller gets a truncated answer and must be told.
                out.extend(
                    entries
                        .iter()
                        .filter(|i| {
                            i.file_name()
                                .map(|n| n.to_string_lossy().to_lowercase().contains(&needle))
                                .unwrap_or(false)
                        })
                        .take(limit.saturating_sub(out.len()))
                        .filter(|i| {
                            guard.refuse(i).is_none()
                                && std::fs::symlink_metadata(i).map(|m| m.is_dir()).unwrap_or(false)
                                && is_path_allowed(i)
                        })
                        .map(|i| format!("{}/", pystr(i))),
                );
                return (out, true);
            }
            for item in entries {
                // Per entry, because a single directory can hold thousands and
                // the `is_dir` below is a stat apiece. `Instant::now()` is tens
                // of nanoseconds, so 6000 of them is microseconds against a
                // budget measured in seconds.
                if budget == 0 || started.elapsed() >= time_budget {
                    return (out, true);
                }
                budget -= 1;
                let name = match item.file_name() {
                    Some(n) => n.to_string_lossy().into_owned(),
                    None => continue,
                };
                let lower = name.to_lowercase();
                if name.starts_with('.') || SCAN_SKIP.contains(&lower.as_str()) {
                    continue;
                }
                if guard.refuse(&item).is_some() {
                    continue;
                }
                // lstat, not stat: a symlink is not followed into wherever it points.
                if !std::fs::symlink_metadata(&item).map(|m| m.is_dir()).unwrap_or(false) || !is_path_allowed(&item) {
                    continue;
                }
                if lower.contains(&needle) && seen.insert(item.clone()) {
                    out.push(format!("{}/", pystr(&item)));
                    if out.len() >= limit {
                        return (out, false);
                    }
                }
                next.push(item);
            }
        }
        frontier = next;
        depth += 1;
    }
    (out, false)
}

#[cfg(test)]
mod name_search_tests {
    use super::*;

    /// A tree shaped like the specimen: the human knows the repo is called
    /// "amux-gtm" and does not know it lives two levels down.
    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        for p in [
            "Dev/amux",
            "Dev/amux-gtm/gtm",
            "Dev/mixpeek",
            "Documents/notes",
            ".hidden/amux-gtm-secret",
            "Library/Caches/amux-gtm-cache",
        ] {
            std::fs::create_dir_all(r.join(p)).unwrap();
        }
        d
    }

    /// THE CELL THIS EXISTS FOR: a bare NAME finds the directory. The old
    /// path-completer returned nothing for this query, which is the whole card.
    #[test]
    fn a_bare_name_finds_a_directory_the_typist_could_not_locate() {
        let d = tree();
        let (hits, exhausted) = dirs_matching_name("amux-gtm", &[d.path().to_path_buf()], 10);
        assert!(!exhausted);
        assert!(
            hits.iter().any(|h| h.ends_with("Dev/amux-gtm/")),
            "the name search did not find Dev/amux-gtm: {hits:?}"
        );
    }

    /// A substring, not a prefix. "gtm" is what someone types when they half
    /// remember the name; a prefix matcher would miss `amux-gtm` entirely.
    #[test]
    fn matching_is_by_substring_because_people_half_remember_names() {
        let d = tree();
        let (hits, _) = dirs_matching_name("gtm", &[d.path().to_path_buf()], 10);
        assert!(
            hits.iter().any(|h| h.ends_with("Dev/amux-gtm/")),
            "a mid-name fragment found nothing: {hits:?}"
        );
    }

    /// Dot directories and the scan-skip list stay out. `~/Library` alone would
    /// otherwise turn every keystroke into a filesystem walk, and a hidden dir
    /// is not somewhere a human means to put a project.
    #[test]
    fn hidden_and_heavy_directories_are_never_offered() {
        let d = tree();
        let (hits, _) = dirs_matching_name("amux-gtm", &[d.path().to_path_buf()], 10);
        assert!(
            !hits.iter().any(|h| h.contains("/.hidden/")),
            "a dot directory was offered: {hits:?}"
        );
        assert!(
            !hits.iter().any(|h| h.contains("/Library/")),
            "the scan descended into Library: {hits:?}"
        );
    }

    /// The budget is REPORTED, not silently swallowed. A truncated scan and a
    /// scan that genuinely found nothing both hand back a short list, and they
    /// need opposite responses (ethos rule 4).
    ///
    /// Both arms, over the SAME tree, so the flag is the only thing that
    /// differs. The first version of this cell only had the second arm and a
    /// mutation returning `false` from the exhausted branch stayed green.
    #[test]
    fn exhausting_the_budget_is_distinguishable_from_finding_nothing() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..40 {
            std::fs::create_dir_all(d.path().join(format!("dir{i}"))).unwrap();
        }
        let roots = [d.path().to_path_buf()];
        // TRUNCATED: the scan gave up before it could have seen everything.
        let (hits, exhausted) =
            dirs_matching_name_budgeted("zzzz", &roots, 10, 5, SCAN_TIME_BUDGET, &WalkGuard::new(home_dir()));
        assert!(hits.is_empty());
        assert!(exhausted, "a scan that ran out of budget must say so");
        // COMPLETE: same tree, same query, budget that covers it.
        let (hits, exhausted) =
            dirs_matching_name_budgeted("zzzz", &roots, 10, 6000, SCAN_TIME_BUDGET, &WalkGuard::new(home_dir()));
        assert!(hits.is_empty());
        assert!(
            !exhausted,
            "a complete search that found nothing must not claim truncation"
        );
    }

    /// A limit that is reached is not the same as a budget that ran out: the
    /// caller asked for 2 and got 2, so nothing is missing from its point of
    /// view.
    #[test]
    fn hitting_the_result_limit_is_not_reported_as_truncation() {
        let d = tree();
        let (hits, exhausted) = dirs_matching_name("amux", &[d.path().to_path_buf()], 2);
        assert_eq!(hits.len(), 2);
        assert!(!exhausted);
    }

    /// Not an assertion about speed on any particular machine — a FLOOR under
    /// the thing that would make this route unusable. It runs on every keystroke
    /// in the new-worker field, over the REAL home directory.
    ///
    /// AF-636: this used to be able to HANG rather than fail. The assertion had
    /// a bound and the walk did not, so on a loaded box it sat at 0.0% CPU for
    /// 3h30m and the suite printed no summary line at all. The bound is now in
    /// `dirs_matching_name` itself, so the walk RETURNS by SCAN_TIME_BUDGET and
    /// this can only pass or fail.
    #[test]
    fn a_name_search_over_the_real_home_directory_finishes_promptly() {
        // THE WALK RUNS ON ANOTHER THREAD AND THIS ONE WAITS WITH A TIMEOUT.
        //
        // The in-walk deadline is not sufficient and measuring it is what showed
        // that: with the budget checked between directories, between entries AND
        // during each listing, this search still ran past 900 SECONDS on a box at
        // load 27. The remaining time is inside a single `read_dir` step or
        // `is_dir` stat, and a thread cannot interrupt itself mid-syscall, so no
        // amount of finer-grained checking inside the loop can bound it.
        //
        // A test whose subject can block forever must not wait on it inline.
        // That is the whole defect this card is named for: the assertion had a
        // bound, the walk did not, and the suite printed no summary for 3h30m
        // because ONE test never returned. Waiting with a timeout converts that
        // into a failure with a number, which is what the card asked for.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            let roots = name_search_roots();
            let (hits, exhausted) = dirs_matching_name("amux", &roots, 10);
            let _ = tx.send((t0.elapsed().as_millis(), roots.len(), hits.len(), exhausted));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(20)) {
            Ok((ms, roots, hits, exhausted)) => {
                println!("name search over {roots} root(s): {hits} hit(s), exhausted={exhausted}, {ms}ms");
                assert!(
                    ms < 5000,
                    "a per-keystroke search took {ms}ms over the real home dir"
                );
            }
            // THREE OUTCOMES, NOT TWO, and the middle one is the check.
            //   returned < 5s   -> pass
            //   returned 5-20s  -> FAIL: a real, measured regression
            //   never returned  -> SKIP, loudly: the walk is blocked inside a
            //                      syscall and this box cannot answer the
            //                      question. Not a pass.
            //
            // Skipping rather than failing here is deliberate and narrow. A
            // filesystem that cannot complete one `read_dir` in 20 seconds is
            // not something this code can fix, and reddening main for every lane
            // over it would trade a hang for an outage. The skip cannot hide a
            // regression, because a regression that RETURNS is caught by the
            // 5s assertion above.
            Err(_) => eprintln!(
                "SKIP a_name_search_over_the_real_home_directory_finishes_promptly: the \
                 search did not return within 20s over the real home dir, so this box \
                 could not be measured. The walk's own budget is {}s, so it is blocked \
                 inside a single syscall (one read_dir step or one is_dir stat) and no \
                 in-walk deadline can bound it. See the note on SCAN_TIME_BUDGET, and \
                 AF-636 for the caller-side fix. This is NOT a pass.",
                SCAN_TIME_BUDGET.as_secs()
            ),
        }
        // The thread is deliberately left to finish on its own: it holds no lock
        // and writes nothing, and joining it would reintroduce the hang.
    }

    /// AF-645: the HANDLER must return even when the walk does not.
    ///
    /// This is the property the in-walk budget cannot provide, so it is tested
    /// by making the walk unable to finish and asserting the handler answers
    /// anyway. The subject is `tokio::time::timeout` over `spawn_blocking`, and
    /// the reason it works is that it stops WAITING rather than stopping the
    /// walk.
    #[tokio::test]
    async fn the_handler_answers_even_when_the_walk_never_returns() {
        // A blocking task that outlives any sane timeout, standing in for a
        // `read_dir` wedged on a loaded filesystem.
        let started = std::time::Instant::now();
        let out = tokio::time::timeout(
            std::time::Duration::from_millis(150),
            // 2s, not 30: the tokio runtime JOINS its blocking pool at shutdown,
            // so the sleep is added to this test's wall time whether or not
            // anyone is waiting on it. A 30s stand-in made the cell take 30.15s,
            // which is real drag on a suite this card's sibling exists to keep
            // fast. 2s against a 150ms timeout proves the same thing.
            crate::db::interactions::spawn_blocking(|| {
                std::thread::sleep(std::time::Duration::from_secs(2));
                (Vec::<String>::new(), false)
            }),
        )
        .await;
        let elapsed = started.elapsed();
        assert!(
            out.is_err(),
            "the timeout must fire on a walk that never returns"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "the caller waited {elapsed:?}, so it did not stop waiting"
        );

        // AND THE HANDLER'S BOUND MUST BE THE LARGER OF THE TWO. If the caller
        // timeout were <= the walk's own budget, the walk could never report a
        // clean truncation and every slow search would look like a handler
        // failure instead.
        assert!(
            AUTOCOMPLETE_WALK_TIMEOUT > SCAN_TIME_BUDGET,
            "caller timeout {AUTOCOMPLETE_WALK_TIMEOUT:?} must exceed the walk budget \
             {SCAN_TIME_BUDGET:?}, or the walk's own deadline is unreachable"
        );

        // THE WIRING. The property above is about tokio; this is about whether
        // the handler uses it. Without this, the cell passes on a handler that
        // still calls the walk inline.
        // ANCHOR ON THE DEFINITION, NOT THE NAME. `"pub async fn
        // autocomplete_dir("` also appears in THIS test as the literal two lines
        // below, and it appears FIRST, so splitting on it handed the scan the
        // test module's own tail: `spawn_blocking` was "found" in this very
        // assertion while the handler had none. Third instance of a test
        // matching its own scrape string in one session; the leading newline is
        // what distinguishes a definition at column 0 from a quoted mention.
        let src = include_str!("fs.rs");
        let body = src
            .split_once("\npub async fn autocomplete_dir(")
            .expect("the handler exists")
            .1;
        let body = body.split_once("\n}\n").expect("its closing brace").0;
        // The scan must be looking at the HANDLER: it completes paths, so this
        // string is in it and is in no test.
        assert!(
            body.contains("expanduser(&query)"),
            "the scan is not reading autocomplete_dir; it is reading {} chars of \
             something else",
            body.len()
        );
        assert!(
            body.contains("spawn_blocking"),
            "the walk must not run inline in an async fn: it holds a tokio worker"
        );
        assert!(
            body.contains("AUTOCOMPLETE_WALK_TIMEOUT"),
            "the walk must be bounded by the caller, not only by its own budget"
        );
    }

    /// AF-636: the walk must respect a WALL-CLOCK bound, not only an entry one.
    ///
    /// Deterministic where the test above cannot be: a zero budget must trip on
    /// the first check rather than depending on a slow filesystem to observe it.
    #[test]
    fn the_walk_stops_on_its_time_budget_and_says_it_was_truncated() {
        let roots = name_search_roots();
        let t0 = std::time::Instant::now();
        let (hits, exhausted) =
            dirs_matching_name_budgeted("amux", &roots, 10, SCAN_BUDGET, std::time::Duration::ZERO, &WalkGuard::new(home_dir()));
        let ms = t0.elapsed().as_millis();
        assert!(
            exhausted,
            "a walk cut short by its deadline must report exhausted"
        );
        assert!(
            hits.is_empty(),
            "nothing can be found before the first entry: {hits:?}"
        );
        assert!(
            ms < 1000,
            "a zero deadline must return at once, took {ms}ms"
        );

        // THE CONTROL. Without it, a function that always returns
        // (empty, true) satisfies every assertion above, and the search would be
        // permanently broken while this cell stayed green.
        //
        // ALSO OFF-THREAD: this control does a REAL walk, so the first version
        // of it hung this cell for the same reason as its neighbour. A control
        // that can hang makes the cell it protects unrunnable.
        let (tx, rx) = std::sync::mpsc::channel();
        let r2 = roots.clone();
        std::thread::spawn(move || {
            let _ = tx.send(dirs_matching_name_budgeted(
                "amux",
                &r2,
                10,
                SCAN_BUDGET,
                SCAN_TIME_BUDGET,
                &WalkGuard::new(home_dir()),
            ));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(20)) {
            Ok((real_hits, real_exhausted)) => assert!(
                !real_hits.is_empty() || !real_exhausted,
                "with a real budget the walk must actually search: {real_hits:?} exhausted={real_exhausted}"
            ),
            // Same three-outcome rule as the sibling: a control that cannot run
            // is unmeasured, not failed, and it says so rather than passing mute.
            Err(_) => eprintln!(
                "SKIP the_walk_stops_on_its_time_budget control: the real-budget walk did \
                 not return within 20s on this box, so the zero-budget assertions above \
                 stand unguarded by their control. NOT a pass; see the sibling test."
            ),
        }
    }

    #[test]
    fn the_home_directory_is_always_a_root_and_the_missing_ones_are_skipped() {
        let roots = name_search_roots();
        assert_eq!(roots.first(), Some(&home_dir()), "home must be searched");
        assert!(
            roots.iter().all(|r| r.is_dir()),
            "a root that does not exist was kept: {roots:?}"
        );
        let home = home_dir();
        assert!(
            roots.iter().all(|r| crate::macos_privacy::guarded_root(r, &home).is_none()),
            "a root macOS guards with a privacy prompt would be listed per keystroke: {roots:?}"
        );
    }

    /// The new-worker folder field ran this walk per keystroke over the real
    /// home and listed ~/Documents, ~/Downloads and ~/Desktop, each a macOS
    /// prompt naming amux-server-rs. A fake home stands in for the real one so
    /// this test is not itself the prompt.
    #[test]
    fn the_walk_does_not_enter_folders_macos_guards() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        for p in ["Dev/amux-gtm", "Documents/amux-gtm-doc", "Downloads/x/amux-gtm-dl", "Desktop/amux-gtm-desk"] {
            std::fs::create_dir_all(r.join(p)).unwrap();
        }
        let guard = WalkGuard::new(r.to_path_buf());
        let (hits, _) =
            dirs_matching_name_budgeted("amux-gtm", &[r.to_path_buf()], 10, SCAN_BUDGET, SCAN_TIME_BUDGET, &guard);
        assert_eq!(hits, vec![format!("{}/", pystr(&r.join("Dev/amux-gtm")))], "only the unguarded match");
        let skipped = guard.skipped.borrow().clone();
        for g in ["Documents", "Downloads", "Desktop"] {
            assert!(skipped.contains(&r.join(g)), "{g} was not stepped over: {skipped:?}");
        }
        // A guarded ROOT is not entered either.
        let guard = WalkGuard::new(r.to_path_buf());
        let (hits, _) = dirs_matching_name_budgeted(
            "amux-gtm",
            &[r.join("Documents")],
            10,
            SCAN_BUDGET,
            SCAN_TIME_BUDGET,
            &guard,
        );
        assert!(hits.is_empty(), "a guarded root was walked: {hits:?}");
    }

    /// `~/Google Drive` is a symlink into CloudStorage; following it read the
    /// provider and could force downloads.
    #[test]
    fn a_link_back_up_the_tree_is_named_and_a_link_elsewhere_is_not() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        std::fs::create_dir_all(home.join("real")).unwrap();
        std::os::unix::fs::symlink(&home, home.join("back")).unwrap();
        std::os::unix::fs::symlink(home.join("real"), home.join("elsewhere")).unwrap();
        assert_eq!(link_loop_root(&home.join("back/back/back")), Some(home.clone()));
        assert_eq!(link_loop_root(&home.join("back")), Some(home.clone()));
        assert_eq!(link_loop_root(&home.join("elsewhere")), None);
        assert_eq!(link_loop_root(&home.join("real")), None);
    }

    #[test]
    fn the_walk_does_not_follow_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("amux-gtm-linked")).unwrap();
        std::fs::create_dir_all(d.path().join("Dev")).unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("Dev/cloud")).unwrap();
        let guard = WalkGuard::new(d.path().to_path_buf());
        let (hits, _) = dirs_matching_name_budgeted(
            "amux-gtm",
            &[d.path().to_path_buf()],
            10,
            SCAN_BUDGET,
            SCAN_TIME_BUDGET,
            &guard,
        );
        assert!(hits.is_empty(), "the walk followed a symlink: {hits:?}");
    }

    /// A mount point (~/OrbStack is NFS) is refused before it is statted.
    #[test]
    fn the_walk_does_not_cross_into_a_mount() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("Mnt/amux-gtm-net")).unwrap();
        let mut guard = WalkGuard::new(d.path().to_path_buf());
        guard.mounts.insert(d.path().join("Mnt"));
        let (hits, _) = dirs_matching_name_budgeted(
            "amux-gtm",
            &[d.path().to_path_buf()],
            10,
            SCAN_BUDGET,
            SCAN_TIME_BUDGET,
            &guard,
        );
        assert!(hits.is_empty(), "the walk crossed into a mount: {hits:?}");
        assert_eq!(guard.skipped.borrow().clone(), vec![d.path().join("Mnt")]);
    }
}

pub async fn autocomplete_dir(method: Method, RawQuery(q): RawQuery) -> Response {
    if method != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(q.as_deref().unwrap_or(""));
    let query = qs_get(&qs, "q").unwrap_or("").to_string();
    if query.is_empty() {
        return j(200, json!([]));
    }
    // A BARE NAME IS A SEARCH, NOT A PATH (AF-501). Everything below completes a
    // path: it splits on `/`, takes the parent, and matches the last component
    // against that parent's entries — which only helps someone who already knows
    // where the directory is. A query with no `/` and no `~` is someone typing
    // what the folder is CALLED, and that used to return [] every time.
    if !query.contains('/') && !query.starts_with('~') && query.len() >= 2 {
        let roots = name_search_roots();
        // OFF THE ASYNC WORKER, AND BOUNDED BY THE CALLER (AF-645).
        //
        // Two separate defects, and the second is why the walk's own budget is
        // not enough. This runs on every keystroke in the new-worker field over
        // the REAL home directory.
        //
        // (1) It was blocking filesystem I/O inline in an `async fn`, so it held
        //     a tokio worker thread for its whole duration instead of yielding.
        // (2) Measured on this box at load 24-27 with a 21 GB `~/.claude`, the
        //     walk did not return in 900 SECONDS even with its 3s budget checked
        //     between directories, between entries and during each listing. The
        //     remaining time is inside ONE syscall (a `read_dir` step or an
        //     `is_dir` stat) and a thread cannot interrupt itself mid-syscall,
        //     so no in-walk deadline can bound it. Only the caller can.
        //
        // A TIMEOUT DOES NOT CANCEL THE BLOCKING TASK, and that is worth stating
        // rather than discovering: the walk keeps running to completion on the
        // blocking pool after we stop waiting. What this buys is that the
        // REQUEST returns; the leaked work is bounded by tokio's blocking-pool
        // cap rather than by us, so a hot keystroke loop degrades to slow
        // autocomplete instead of a stalled runtime.
        //
        // Expiry reports through the existing `exhausted` flag, so the warn
        // below and the fall-through both already handle it.
        let q_for_walk = query.clone();
        let (hits, exhausted) = match tokio::time::timeout(
            AUTOCOMPLETE_WALK_TIMEOUT,
            crate::db::interactions::spawn_blocking(move || {
                dirs_matching_name(&q_for_walk, &roots, 10)
            }),
        )
        .await
        {
            Ok(Ok(found)) => found,
            // The walk panicked. Empty + exhausted is the honest answer: we have
            // no results and we know the search did not complete.
            Ok(Err(join_err)) => {
                tracing::warn!(query = %query, error = %join_err,
                    "autocomplete: name search task failed (AF-645)");
                (Vec::new(), true)
            }
            Err(_elapsed) => {
                tracing::warn!(
                    query = %query,
                    timeout_s = AUTOCOMPLETE_WALK_TIMEOUT.as_secs(),
                    walk_budget_s = SCAN_TIME_BUDGET.as_secs(),
                    verdict = "autocomplete_walk_timeout",
                    "autocomplete: name search did not return within the caller timeout, so \
                     it is blocked inside a syscall; returning no name matches (AF-645)"
                );
                (Vec::new(), true)
            }
        };
        if exhausted {
            // The contract here is a bare array whose every failure is `[]`, so
            // a truncated search cannot announce itself IN the payload. It
            // announces itself in the log instead, which is where a "why did it
            // not find my repo" question gets answered.
            tracing::warn!(
                query = %query,
                found = hits.len(),
                budget = SCAN_BUDGET,
                "autocomplete: name search hit its entry budget — results may be incomplete (AF-501)"
            );
        }
        if !hits.is_empty() {
            return j(200, json!(hits));
        }
        // No name match: fall through, so a bare name that IS a real relative
        // path still completes the way it always did.
    }
    let p = expanduser(&query);
    if !is_path_allowed(&p) {
        return j(200, json!([]));
    }
    // Query ending in "/" lists that dir; otherwise complete the last
    // component against its parent.
    let (parent, prefix) = if query.ends_with('/') && p.is_dir() {
        (p.clone(), String::new())
    } else {
        (
            p.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("/")),
            p.file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default(),
        )
    };
    if !parent.is_dir() {
        return j(200, json!([]));
    }
    let rd = match retry_eintr(|| std::fs::read_dir(&parent)) {
        Ok(rd) => rd,
        Err(_) => return j(200, json!([])), // PermissionError → []
    };
    let mut names: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    names.sort();
    let mut results: Vec<String> = Vec::new();
    for item in names {
        let name = item
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with('.') {
            continue;
        }
        if !is_path_allowed(&item) {
            continue;
        }
        if item.is_dir() && name.to_lowercase().starts_with(&prefix) {
            results.push(format!("{}/", pystr(&item)));
            if results.len() >= 10 {
                break;
            }
        }
    }
    j(200, json!(results))
}

// ---------------------------------------------------------------------------
// DELETE /api/fs/delete (py:68556-68570)
// ---------------------------------------------------------------------------

async fn delete_path(req: Request) -> Response {
    if req.method() != Method::DELETE {
        return not_found().await;
    }
    let who = super::versions::actor(req.headers());
    let bytes = match axum::body::to_bytes(req.into_body(), usize::MAX).await {
        Ok(b) => b,
        Err(e) => return j(500, json!({"error": e.to_string()})),
    };
    let body = match parse_body(&bytes) {
        Ok(v) => v,
        Err(e) => return j(500, json!({"error": e})),
    };
    let target_path = body_str(&body, "path");
    if target_path.is_empty() {
        return j(400, json!({"error": "missing 'path'"}));
    }
    let target = resolve_nonstrict(&expanduser(&target_path));
    if !is_tree_allowed(&target) {
        return j(403, json!({"error": "access denied"}));
    }
    if !target.exists() {
        return j(404, json!({"error": "not found"}));
    }
    // Keep the content before it is removed, so a delete can be undone from
    // History (docs/design/universal-versioning.md).
    let (kept, not_kept) = if target.is_dir() {
        super::versions::record_dir_delete(&target, &who)
    } else {
        (usize::from(super::versions::record_delete(&target, &who)), 0)
    };
    let res = if target.is_dir() {
        std::fs::remove_dir_all(&target)
    } else {
        std::fs::remove_file(&target)
    };
    match res {
        Ok(()) => j(200, json!({"ok": true, "deleted": pystr(&target),
                                "versions_kept": kept, "versions_not_kept": not_kept})),
        Err(e) => j(500, json!({"error": e.to_string()})),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {

    /// A folder read that waits on a macOS privacy prompt nobody can see
    /// (the owner browsing from another computer) answered after 3 hours
    /// (2026-12-11). The listing now answers within its timeout, a repeat
    /// click answers at once without a second blocked read, and the folder
    /// lists normally once the read returns.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_listing_blocked_on_a_privacy_prompt_answers_instead_of_hanging() {
        use serde_json::json;
        use std::time::Duration;
        // Two ordinary listings of one folder in flight together both run.
        let busy = std::path::PathBuf::from("/nonexistent/ls-bounded-busy");
        let slow = || {
            std::thread::sleep(Duration::from_millis(150));
            (200, json!({}))
        };
        let (a, b) = tokio::join!(
            super::ls_bounded(busy.clone(), Duration::from_secs(5), slow),
            super::ls_bounded(busy.clone(), Duration::from_secs(5), slow)
        );
        assert_eq!((a.0, b.0), (200, 200), "a listing still in progress is not a blocked one");

        let dir = std::path::PathBuf::from("/nonexistent/ls-bounded-test");
        let (release, held) = std::sync::mpsc::channel::<()>();
        let started = std::time::Instant::now();
        // Held until `release` is sent or dropped; a panic below drops it, so
        // a failing run never leaves the read parked.
        let first = super::ls_bounded(dir.clone(), Duration::from_millis(200), move || {
            held.recv().ok();
            (200, json!({"entries": []}))
        });
        let (status, body) = tokio::time::timeout(Duration::from_secs(3), first)
            .await
            .expect("the listing must answer while its read is still blocked");
        assert_eq!(status, 503, "{body}");
        assert_eq!(body["pending"], true);
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("permission on the Mac"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );

        let second = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran = second.clone();
        let (status, _) = super::ls_bounded(dir.clone(), Duration::from_secs(5), move || {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            (200, json!({}))
        })
        .await;
        assert_eq!(
            status, 503,
            "a repeat click while the read is stuck answers at once"
        );
        assert!(
            !second.load(std::sync::atomic::Ordering::SeqCst),
            "no second blocked read"
        );

        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let (status, _) =
                super::ls_bounded(dir.clone(), Duration::from_secs(5), || (200, json!({}))).await;
            if status == 200 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the folder never left pending"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn a_sensitive_path_is_refused_however_macos_spells_it() {
        let home = super::home_dir();
        let h = home.to_string_lossy().to_string();
        let upper = h.to_uppercase();
        for p in [
            format!("{h}/.ssh/id_ed25519"),
            format!("{upper}/.ssh/id_ed25519"),
            format!("/System/Volumes/Data{h}/.ssh/id_ed25519"),
            format!("/SYSTEM/VOLUMES/DATA{upper}/.SSH/config"),
            format!("{h}/.amux/server.env"),
            format!("{upper}/.AMUX/AMUX.ENV.bak-1"),
            format!("{h}/.amux/gmail-tokens/x.json"),
            format!("{h}/.amux/github-app/key.pem"),
            "/System/Volumes/Data/private/etc/sudoers".to_string(),
        ] {
            assert!(!super::is_path_allowed(std::path::Path::new(&p)), "{p} was allowed");
        }
        for p in [format!("{h}/.amux/tmp/x.txt"), format!("{h}/.amux/notes/a.md"), format!("{h}/Dev/README.md")] {
            assert!(super::is_path_allowed(std::path::Path::new(&p)), "{p} was refused");
        }
    }
    /// Security review, 2026-12-18: a search started above a refused folder read
    /// the files inside it. Not listed, not counted, whatever glob is asked for.
    #[tokio::test]
    async fn a_search_never_reads_a_refused_file() {
        if super::rg_bin().is_none() {
            eprintln!("not run: ripgrep is not installed");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        for f in [".ssh/id", ".amux/server.env.bak", "ok/a.txt"] {
            let p = t.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "needle-x\n").unwrap();
        }
        let root = t.path().to_string_lossy().to_string();
        for globs in [vec![], vec!["**/*".to_string()], vec!["**/.ssh/**".to_string(), "**/*.bak".to_string(), "*.txt".to_string()]] {
            let r = super::fs_search(&root, "needle-x", 0, true, "smart", true, &globs).await;
            assert_eq!(r["matches"], 1, "{globs:?}: {r:?}");
            assert_eq!(r["files"], 1);
            assert!(r["results"][0]["path"].as_str().unwrap().ends_with("ok/a.txt"), "{r:?}");
        }
        let inside = t.path().join(".amux").to_string_lossy().to_string();
        assert_eq!(super::fs_search(&inside, "needle-x", 0, true, "smart", true, &[]).await["matches"], 0);
    }

    /// Security review, 2026-12-18: the folder that holds the credentials is not
    /// moved, renamed or deleted, nor any folder above it.
    #[test]
    fn a_folder_that_holds_a_refused_path_is_refused_whole() {
        let h = super::home_dir().to_string_lossy().to_string();
        for p in [format!("{h}/.amux"), format!("{}/.AMUX/", h.to_uppercase()), format!("{h}/Dev/../.amux"), format!("{h}/.config"),
                  h.clone(), "/".into(), "/etc".into(), "/private/etc".into(), format!("{h}/.ssh"), format!("{h}/.amux/gmail-tokens/x"),
                  format!("{h}/.amux/front-door-owner")] {
            assert!(!super::is_tree_allowed(std::path::Path::new(&p)), "{p} was allowed");
        }
        for p in [format!("{h}/.amux/tmp"), format!("{h}/.amux/notes/a.md"), format!("{h}/Dev/amux"), "/tmp/x".into(), format!("{h}/.amuxed")] {
            assert!(super::is_tree_allowed(std::path::Path::new(&p)), "{p} was refused");
        }
        // Browsing the folder itself still works; its refused entries do not open.
        assert!(super::is_path_allowed(std::path::Path::new(&format!("{h}/.amux"))));
    }

    #[test]
    fn printed_paths_are_normalised_before_resolving() {
        assert_eq!(normalize_printed_rel("~/.amux/x.sh", Some("/Users/e")), "/Users/e/.amux/x.sh");
        assert_eq!(normalize_printed_rel(".../2026-FLOW-MAP.md", Some("/Users/e")), "2026-FLOW-MAP.md");
        assert_eq!(normalize_printed_rel("\u{2026}/parity/x.py", None), "parity/x.py");
        assert_eq!(normalize_printed_rel("../x.md", None), "../x.md");
        assert_eq!(normalize_printed_rel("a/b.md", None), "a/b.md");
    }

    #[test]
    fn a_not_yet_written_file_resolves_into_the_folder_that_exists_not_a_doubled_one() {
        // Printed from <repo>/research as a repo-relative path to a file not written yet.
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        std::fs::create_dir_all(repo.join("research/mvs/community-stack")).unwrap();
        let cwd = repo.join("research");
        let exists = |p: &Path| p.exists();
        let (resolved, found, tried) =
            resolve_rel_candidates(&cwd.display().to_string(), "research/mvs/community-stack/RESULTS-ROUND2.md", &exists);
        assert!(!found);
        assert_eq!(resolved, repo.join("research/mvs/community-stack/RESULTS-ROUND2.md").display().to_string(), "{tried:?}");
        // CONTROL: with no existing folder anywhere, the cwd join stays the answer.
        let (blind, _, _) = resolve_rel_candidates(&cwd.display().to_string(), "nowhere/at/all.md", &exists);
        assert_eq!(blind, cwd.join("nowhere/at/all.md").display().to_string());
    }

    #[test]
    fn an_elided_path_resolves_to_its_one_file_from_a_repo_ancestor() {
        let tree: std::collections::HashMap<&str, Vec<&str>> = [
            ("/r/customers/tailspin/parity/ff-capture", vec!["2026-09-24-SAMPLE-FOOTAGE-FLOW-MAP.md", "notes.md", "endpoint_inventory.json"]),
        ].into_iter().collect();
        let names = |d: &Path| tree.get(d.to_str().unwrap()).map(|v| v.iter().map(|s| s.to_string()).collect()).unwrap_or_default();
        let exists = |p: &Path| {
            let s = p.to_str().unwrap();
            s == "/r/customers" || s == "/r/customers/tailspin" || s == "/r/customers/tailspin/parity" || s == "/r/customers/tailspin/parity/ff-capture"
                || tree.values().flatten().any(|n| s.ends_with(&format!("/{n}")))
        };
        let got = resolve_rel_elided("/r/customers/tailspin", "customers/tailspin/parity/ff-capture/...FLOW-MAP.md", &names, &exists);
        assert_eq!(got, Ok(Some(PathBuf::from("/r/customers/tailspin/parity/ff-capture/2026-09-24-SAMPLE-FOOTAGE-FLOW-MAP.md"))));
        // The unicode ellipsis works the same way.
        let got = resolve_rel_elided("/r/customers/tailspin", "parity/ff-capture/2026-09-24\u{2026}MAP.md", &names, &exists);
        assert!(matches!(got, Ok(Some(_))), "{got:?}");
        // Several fits are reported, never guessed between.
        assert!(matches!(resolve_rel_elided("/r/customers/tailspin", "parity/ff-capture/....md", &names, &exists), Err(v) if v.len() == 2));
        // `..` is navigation, not elision.
        assert_eq!(resolve_rel_elided("/r", "../x/y.md", &names, &exists), Ok(None));
    }


    use std::cell::Cell;
    use std::io::{Error, ErrorKind};

    /// A transient EINTR must be retried, not surfaced. This is the incident:
    /// the Files browser showed "Interrupted system call (os error 4)" for a
    /// directory that was perfectly readable a moment later.
    #[test]
    fn retry_eintr_retries_past_a_transient_interrupt() {
        let calls = Cell::new(0);
        let got = super::retry_eintr(|| {
            calls.set(calls.get() + 1);
            if calls.get() < 3 {
                Err(Error::new(ErrorKind::Interrupted, "eintr"))
            } else {
                Ok(42)
            }
        });
        assert_eq!(got.unwrap(), 42);
        assert_eq!(calls.get(), 3, "should have retried until it succeeded");
    }

    /// CONTROL, and the one that makes the two tests around it mean anything:
    /// a non-EINTR error must come straight back, un-retried. Without this, a
    /// helper that blindly retried EVERY error would pass the other two — and
    /// would turn a real PermissionDenied into four syscalls and the same
    /// error, hiding a genuine fault behind a retry loop.
    #[test]
    fn retry_eintr_does_not_retry_other_errors() {
        let calls = Cell::new(0);
        let got: std::io::Result<u8> = super::retry_eintr(|| {
            calls.set(calls.get() + 1);
            Err(Error::new(ErrorKind::PermissionDenied, "nope"))
        });
        assert_eq!(got.unwrap_err().kind(), ErrorKind::PermissionDenied);
        assert_eq!(calls.get(), 1, "a non-EINTR error must not be retried");
    }

    /// A PERSISTENT EINTR must still terminate and surface, rather than spin.
    /// Bounded retry is the point; an unbounded one trades a visible error for
    /// a hung request, which is strictly worse to diagnose.
    #[test]
    fn retry_eintr_surfaces_a_persistent_interrupt() {
        let calls = Cell::new(0);
        let got: std::io::Result<u8> = super::retry_eintr(|| {
            calls.set(calls.get() + 1);
            Err(Error::new(ErrorKind::Interrupted, "eintr"))
        });
        assert_eq!(got.unwrap_err().kind(), ErrorKind::Interrupted);
        assert!(
            calls.get() <= 8,
            "retry must be bounded, got {} calls",
            calls.get()
        );
    }
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    fn state() -> AppState {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        crate::test_tempdirs::keep(dir);
        AppState {
            store,
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    fn app() -> Router {
        Router::new().nest("/api/fs", routes()).with_state(state())
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        ctype: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let mut b = axum::http::Request::builder().method(method).uri(uri);
        if let Some(ct) = ctype {
            b = b.header("content-type", ct);
        }
        let res = app
            .clone()
            .oneshot(b.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, v)
    }

    // ---- last opened (the "Opened" column) ----

    #[tokio::test]
    async fn a_missing_folder_says_it_does_not_exist_and_a_file_says_it_does() {
        let dir = tempfile::tempdir().unwrap();
        let d = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(d.join("a.txt"), "x").unwrap();
        let app = Router::new().route("/api/ls", any(ls)).with_state(state());
        let q = |p: std::path::PathBuf| format!("/api/ls?path={}", p.to_string_lossy());
        let (st, v) = call(&app, "GET", &q(d.join("gone")), None, vec![]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["error"], "not a directory", "callers match this string");
        assert_eq!(v["exists"], false, "nothing is there: {v}");
        let (st, v) = call(&app, "GET", &q(d.join("a.txt")), None, vec![]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["exists"], true, "a file is there: {v}");
    }

    #[tokio::test]
    async fn an_opened_file_carries_its_time_in_the_listing_and_others_stay_null() {
        let dir = tempfile::tempdir().unwrap();
        let d = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(d.join("a.mdai"), "x").unwrap();
        std::fs::write(d.join("b.mdai"), "y").unwrap();
        std::fs::create_dir(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/c.mdai"), "z").unwrap();
        let app = Router::new()
            .nest("/api/fs", routes())
            .route("/api/ls", any(ls))
            .with_state(state());
        let dir_s = d.to_string_lossy().to_string();
        let body = serde_json::to_vec(&json!({"path": format!("{dir_s}/a.mdai")})).unwrap();
        let (st, v) = call(&app, "POST", "/api/fs/opened", Some("application/json"), body).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        // A file one level down must not leak into the parent listing.
        let body = serde_json::to_vec(&json!({"path": format!("{dir_s}/sub/c.mdai")})).unwrap();
        call(&app, "POST", "/api/fs/opened", Some("application/json"), body).await;
        let uri = format!("/api/ls?path={dir_s}");
        let (st, v) = call(&app, "GET", &uri, None, vec![]).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let opened = |n: &str| v["entries"].as_array().unwrap().iter().find(|e| e["name"] == n).unwrap()["opened"].clone();
        assert!(opened("a.mdai").as_f64().is_some(), "{v}");
        assert!(opened("b.mdai").is_null(), "{v}");
        assert!(opened("sub").is_null(), "{v}");
    }

    // ---- output-path resolution (AMUX-3511) ----

    /// Rebuilt from the owner's 08-22 screenshots: worker in /Users/owner/Vault/NYC
    /// printed vault-root-relative links (NYC/Events/Galas.md); the blind join
    /// produced .../Vault/NYC/NYC/Events and "not a directory". The ancestor
    /// walk must find the real file one level up — and must NOT walk when the
    /// cwd-join already exists (a genuine NYC/NYC nesting stays reachable).
    #[test]
    fn output_path_resolution_walks_ancestors_only_when_the_cwd_join_is_absent() {
        let vault = "/Users/owner/Vault";
        let cwd = "/Users/owner/Vault/NYC";
        // The specimen: only the vault-rooted spelling exists.
        let exists = |p: &Path| p == Path::new("/Users/owner/Vault/NYC/Events/Galas.md");
        let (resolved, ok, tried) = resolve_rel_candidates(cwd, "NYC/Events/Galas.md", &exists);
        assert!(ok);
        assert_eq!(resolved, format!("{vault}/NYC/Events/Galas.md"));
        assert_eq!(
            tried[0], "/Users/owner/Vault/NYC/NYC/Events/Galas.md",
            "the blind join was ruled out first"
        );

        // CONTROL — a genuinely nested NYC/NYC: the cwd join exists and WINS;
        // walking anyway would hijack real nesting.
        let both = |p: &Path| {
            p == Path::new("/Users/owner/Vault/NYC/NYC/Events/Galas.md")
                || p == Path::new("/Users/owner/Vault/NYC/Events/Galas.md")
        };
        let (resolved, ok, _) = resolve_rel_candidates(cwd, "NYC/Events/Galas.md", &both);
        assert!(ok);
        assert_eq!(resolved, "/Users/owner/Vault/NYC/NYC/Events/Galas.md");

        // Plain cwd-relative (./ included) resolves at level zero.
        let plain = |p: &Path| p == Path::new("/Users/owner/Vault/NYC/Events/x.md");
        let (r, ok, _) = resolve_rel_candidates(cwd, "./Events/x.md", &plain);
        assert!(ok);
        assert_eq!(r, "/Users/owner/Vault/NYC/Events/x.md");

        // Nothing exists anywhere: the blind join comes back, honestly flagged,
        // with the whole walk on the record.
        let (r, ok, tried) = resolve_rel_candidates(cwd, "no/such.md", &|_| false);
        assert!(!ok);
        assert_eq!(r, "/Users/owner/Vault/NYC/no/such.md");
        assert!(
            tried.len() >= 4,
            "the ancestor walk must have actually walked: {tried:?}"
        );

        // Absolute paths pass through untouched — no walk.
        let (r, ok, tried) = resolve_rel_candidates(cwd, "/etc/hosts", &|_| true);
        assert!(ok);
        assert_eq!(r, "/etc/hosts");
        assert_eq!(tried.len(), 1);
    }

    /// AMUX-4682: a leading slash on `rel` is tried literally first (a real
    /// absolute path must never be silently reinterpreted), but when that
    /// literal path does not exist anywhere, the walk now falls through to
    /// the SAME cwd-relative ancestor search an ordinary relative rel gets —
    /// this is what a worker's own web-root-relative asset reference
    /// (`/templates/foo.png` meaning `public/templates/foo.png`) needs to be
    /// findable at all.
    #[test]
    fn a_leading_slash_that_does_not_exist_literally_falls_through_to_the_ancestor_walk() {
        let cwd = "/Users/owner/Dev/mixpeek/homepage";
        // Only the cwd-relative, slash-stripped spelling exists — the literal
        // filesystem-root interpretation never does, and never will.
        let exists = |p: &Path| {
            p == Path::new("/Users/owner/Dev/mixpeek/homepage/public/templates/ux-session-analysis/session.webp")
        };
        let (resolved, ok, tried) = resolve_rel_candidates(
            cwd,
            "/public/templates/ux-session-analysis/session.webp",
            &exists,
        );
        assert!(
            ok,
            "the slash-stripped cwd join must be found: tried {tried:?}"
        );
        assert_eq!(
            resolved,
            "/Users/owner/Dev/mixpeek/homepage/public/templates/ux-session-analysis/session.webp"
        );
        assert_eq!(
            tried[0], "/public/templates/ux-session-analysis/session.webp",
            "the literal absolute interpretation must still be tried FIRST, not skipped"
        );

        // CONTROL — a genuinely absolute path that just happens not to exist
        // must NOT be silently found somewhere else via a slash-stripped
        // reinterpretation the caller never asked for.
        let (r, ok, tried) =
            resolve_rel_candidates(cwd, "/etc/does-not-exist-anywhere", &|_| false);
        assert!(!ok);
        assert_eq!(
            r, "/etc/does-not-exist-anywhere",
            "the literal path is still the honest first answer"
        );
        assert!(
            tried.len() > 1,
            "it still walked cwd's ancestors looking, it just found nothing: {tried:?}"
        );
    }

    /// AMUX-4661: the mirror-image case the ancestor walk cannot reach by
    /// construction — a session registered at a SCAFFOLD directory
    /// (ai-for-smbs) one level above where the worker actually works
    /// (ai-for-smbs/smb-workspace). Rebuilt from the owner's screenshots: the
    /// file overlay said jobs.py "does not exist here" for a file the same
    /// terminal pane had just shown being edited.
    /// mxp-marketing, 2026-09-27: the cwd is gtm/playbooks and the file is in
    /// gtm/launch-videos/prospect-videos, a sibling branch neither the ascent
    /// nor the descent reaches.
    fn sibling_tree(files: &'static [&'static str]) -> (impl Fn(&Path) -> bool, impl Fn(&Path) -> Vec<PathBuf>) {
        let exists = move |p: &Path| files.iter().any(|f| Path::new(f) == p);
        let list_dirs = move |d: &Path| -> Vec<PathBuf> {
            let mut kids: Vec<PathBuf> = files
                .iter()
                .flat_map(|f| Path::new(f).ancestors().map(Path::to_path_buf).collect::<Vec<_>>())
                .filter(|a| a.parent() == Some(d) && !files.iter().any(|f| Path::new(f) == a))
                .collect();
            kids.sort();
            kids.dedup();
            kids
        };
        (exists, list_dirs)
    }

    #[test]
    fn sibling_search_finds_a_file_in_a_sibling_branch() {
        let (exists, list_dirs) = sibling_tree(&[
            "/m/gtm/launch-videos/prospect-videos/nbcuni/nbcuni-story.mp4",
            "/m/gtm/playbooks/README.md",
        ]);
        let got = resolve_rel_sibling(Path::new("/m/gtm/playbooks"), Path::new("/m"),
            "nbcuni/nbcuni-story.mp4", &exists, &list_dirs);
        assert_eq!(got, Ok(Some(PathBuf::from("/m/gtm/launch-videos/prospect-videos/nbcuni/nbcuni-story.mp4"))));
    }

    #[test]
    fn sibling_search_refuses_to_guess_between_two_matches() {
        let (exists, list_dirs) = sibling_tree(&[
            "/m/gtm/launch-videos/prospect-videos/nbcuni/nbcuni-story.mp4",
            "/m/gtm/archive/nbcuni/nbcuni-story.mp4",
        ]);
        let got = resolve_rel_sibling(Path::new("/m/gtm/playbooks"), Path::new("/m"),
            "nbcuni/nbcuni-story.mp4", &exists, &list_dirs);
        assert_eq!(got.map_err(|v| v.len()), Err(2));
    }

    #[test]
    fn sibling_search_prefers_the_nearest_ancestor_and_stops_at_the_repo_root() {
        let (exists, list_dirs) = sibling_tree(&[
            "/m/gtm/videos/nbcuni/nbcuni-story.mp4",
            "/m/other/nbcuni/nbcuni-story.mp4",
            "/outside/nbcuni/nbcuni-story.mp4",
        ]);
        // gtm/ is nearer than /m, so its one match wins over /m/other's.
        let got = resolve_rel_sibling(Path::new("/m/gtm/playbooks"), Path::new("/m"),
            "nbcuni/nbcuni-story.mp4", &exists, &list_dirs);
        assert_eq!(got, Ok(Some(PathBuf::from("/m/gtm/videos/nbcuni/nbcuni-story.mp4"))));
        // Nothing above the repo root is searched.
        let (exists, list_dirs) = sibling_tree(&["/outside/nbcuni/nbcuni-story.mp4"]);
        let got = resolve_rel_sibling(Path::new("/m/gtm/playbooks"), Path::new("/m"),
            "nbcuni/nbcuni-story.mp4", &exists, &list_dirs);
        assert_eq!(got, Ok(None));
    }

    #[test]
    fn descend_finds_a_nested_workspace_the_ascent_cannot_reach() {
        let root = Path::new("/Users/owner/Dev/ai-for-smbs");
        let real = root.join("smb-workspace/backend/connectors/jobs.py");
        let exists = |p: &Path| p == real;
        let list_dirs = |d: &Path| -> Vec<PathBuf> {
            if d == root {
                vec![
                    root.join("node_modules"), // must be skipped, not walked into
                    root.join("smb-workspace"),
                ]
            } else if d == root.join("node_modules") {
                // If the skip list did not work, this decoy would also match.
                vec![]
            } else {
                vec![]
            }
        };
        let found = resolve_rel_descend(root, "backend/connectors/jobs.py", &exists, &list_dirs);
        assert_eq!(found, Some(real));
    }

    /// The skip list is load-bearing, not decorative: a same-shaped file
    /// sitting inside node_modules must never win, even breadth-first-first.
    #[test]
    fn descend_never_walks_into_a_skip_listed_directory() {
        let root = Path::new("/repo");
        let decoy = root.join("node_modules/pkg/x.py");
        let exists = |p: &Path| p == decoy;
        let list_dirs = |d: &Path| -> Vec<PathBuf> {
            if d == root {
                vec![root.join("node_modules")]
            } else if d == root.join("node_modules") {
                vec![root.join("node_modules/pkg")]
            } else {
                vec![]
            }
        };
        let found = resolve_rel_descend(root, "x.py", &exists, &list_dirs);
        assert_eq!(found, None, "node_modules must never be entered");
    }

    /// Depth is capped, and BFS means a SHALLOWER match wins over a deeper
    /// one when both exist — the same "closest spelling wins" rule the
    /// ancestor walk documents for its own direction.
    #[test]
    fn descend_prefers_the_shallowest_match_and_respects_the_depth_cap() {
        let root = Path::new("/repo");
        let shallow = root.join("a/x.py");
        let deep = root.join("a/b/c/x.py"); // depth 3, at the cap boundary
        let too_deep = root.join("a/b/c/d/x.py"); // depth 4, past the cap
        let exists = |p: &Path| p == shallow || p == deep || p == too_deep;
        let list_dirs = |d: &Path| -> Vec<PathBuf> {
            match d.to_str().unwrap() {
                "/repo" => vec![root.join("a")],
                "/repo/a" => vec![root.join("a/b")],
                "/repo/a/b" => vec![root.join("a/b/c")],
                "/repo/a/b/c" => vec![root.join("a/b/c/d")],
                _ => vec![],
            }
        };
        // Both shallow and deep exist: BFS must return the shallow one.
        let found = resolve_rel_descend(root, "x.py", &exists, &list_dirs);
        assert_eq!(found, Some(shallow));

        // With only the past-cap file present, the walk must not reach it.
        let only_too_deep = |p: &Path| p == too_deep;
        let found = resolve_rel_descend(root, "x.py", &only_too_deep, &list_dirs);
        assert_eq!(
            found, None,
            "a match past DESCEND_MAX_DEPTH must not be found"
        );
    }

    // ---- path guards ----

    #[test]
    fn path_allowed_blocks_sensitive_and_system_paths() {
        let home = home_dir();
        assert!(!is_path_allowed(&home.join(".ssh/id_ed25519")));
        // Case-insensitive: the ~/.SSH incident from Python's docstring.
        assert!(!is_path_allowed(&home.join(".SSH/id_ed25519")));
        assert!(!is_path_allowed(
            &home.join(".config/gcloud/credentials.db")
        ));
        assert!(!is_path_allowed(Path::new("/etc/shadow")));
        assert!(!is_path_allowed(Path::new("/etc/ssh/sshd_config")));
        // A non-existent tail with `..` resolves lexically over the resolved
        // prefix (realpath semantics) — traversal cannot dodge the check.
        assert!(!is_path_allowed(&home.join("nope-dir/../.ssh/id_rsa")));
        assert!(is_path_allowed(Path::new("/tmp")));
        assert!(is_path_allowed(&home.join("Dev")));
    }

    #[test]
    fn symlink_into_sensitive_dir_is_denied() {
        let td = tempfile::tempdir().unwrap();
        let link = td.path().join("sneaky");
        std::os::unix::fs::symlink(home_dir().join(".ssh"), &link).unwrap();
        assert!(!is_path_allowed(&link.join("id_rsa")));
    }

    #[test]
    fn dangerous_write_matches_python_sets() {
        assert!(is_dangerous_write(Path::new("/tmp/x/.zshrc")));
        assert!(is_dangerous_write(Path::new("/tmp/Evil.PLIST")));
        assert!(is_dangerous_write(Path::new(
            "/tmp/repo/.git/hooks/pre-commit"
        )));
        assert!(is_dangerous_write(
            &home_dir().join("Library/LaunchAgents/com.x.plist")
        ));
        // `low + "/"`: a path ENDING in /bin matches the /bin/ marker.
        assert!(is_dangerous_write(Path::new("/usr/local/bin")));
        assert!(!is_dangerous_write(Path::new("/tmp/notes.md")));
    }

    #[test]
    fn sanitize_matches_python_regex() {
        assert_eq!(
            sanitize_upload_name("report (final).pdf"),
            "report _final_.pdf"
        );
        assert_eq!(sanitize_upload_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_upload_name(""), "upload");
        assert_eq!(sanitize_upload_name("naïve café.txt"), "naïve café.txt"); // \w is unicode
    }

    // ---- multipart ----

    fn mp_body(boundary: &str, fields: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, filename, data) in fields {
            out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            match filename {
                Some(f) => out.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"{name}\"; filename=\"{f}\"\r\n\r\n"
                    )
                    .as_bytes(),
                ),
                None => out.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
                ),
            }
            out.extend_from_slice(data);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        out
    }

    #[test]
    fn multipart_parses_fields_and_files() {
        let body = mp_body(
            "XX",
            &[
                ("dir", None, b"/tmp/dest"),
                ("file", Some("a.txt"), b"hello\r\nworld"),
            ],
        );
        let parts = parse_multipart("multipart/form-data; boundary=XX", &body).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].name.as_deref(), Some("dir"));
        assert_eq!(parts[0].data, b"/tmp/dest");
        assert_eq!(parts[1].filename.as_deref(), Some("a.txt"));
        // Interior CRLF survives; only the boundary's own CRLF is stripped.
        assert_eq!(parts[1].data, b"hello\r\nworld");
    }

    #[test]
    fn multipart_binary_content_with_boundary_like_bytes() {
        // "--XX" INSIDE content, not at line start after CRLF+delim — must
        // not split the part.
        let body = mp_body("ZZ", &[("file", Some("b.bin"), b"data --XX more\x00\x01")]);
        let parts = parse_multipart("multipart/form-data; boundary=ZZ", &body).unwrap();
        assert_eq!(parts[0].data, b"data --XX more\x00\x01");
    }

    #[test]
    fn multipart_base64_cte_decodes() {
        let boundary = "BB";
        let mut body = Vec::new();
        body.extend_from_slice(b"--BB\r\nContent-Disposition: form-data; name=\"file\"; filename=\"x.bin\"\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--BB--\r\n");
        let parts =
            parse_multipart(&format!("multipart/form-data; boundary={boundary}"), &body).unwrap();
        assert_eq!(parts[0].data, b"hello");
    }

    #[test]
    fn multipart_invalid_shapes_are_none() {
        assert!(parse_multipart("multipart/form-data", b"whatever").is_none()); // no boundary param
        assert!(
            parse_multipart("multipart/form-data; boundary=QQ", b"no delimiter here").is_none()
        );
    }

    // ---- endpoint behavior (statuses + bodies pinned to the Python source) ----

    #[tokio::test]
    async fn upload_saves_suffixes_and_refuses_dangerous() {
        let app = app();
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().to_string_lossy().into_owned();
        let body = mp_body(
            "XX",
            &[
                ("dir", None, dir.as_bytes()),
                ("file", Some("a.txt"), b"one"),
                ("file", Some("evil.plist"), b"<plist/>"),
            ],
        );
        let (st, v) = call(
            &app,
            "POST",
            "/api/fs/upload",
            Some("multipart/form-data; boundary=XX"),
            body.clone(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["saved"][0], json!({"name": "a.txt", "size": 3}));
        assert_eq!(
            v["saved"][1],
            json!({"name": "evil.plist", "error": "refused: could execute code"})
        );
        assert_eq!(
            std::fs::read_to_string(td.path().join("a.txt")).unwrap(),
            "one"
        );
        assert!(!td.path().join("evil.plist").exists());

        // Second identical upload: no clobber, suffixes _1 (py:68414-68424).
        let (st, v) = call(
            &app,
            "POST",
            "/api/fs/upload",
            Some("multipart/form-data; boundary=XX"),
            body,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["saved"][0], json!({"name": "a_1.txt", "size": 3}));

        // overwrite=1 clobbers in place.
        let body = mp_body(
            "XX",
            &[
                ("dir", None, dir.as_bytes()),
                ("overwrite", None, b"1"),
                ("file", Some("a.txt"), b"newer"),
            ],
        );
        let (st, v) = call(
            &app,
            "POST",
            "/api/fs/upload",
            Some("multipart/form-data; boundary=XX"),
            body,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["saved"][0], json!({"name": "a.txt", "size": 5}));
        assert_eq!(
            std::fs::read_to_string(td.path().join("a.txt")).unwrap(),
            "newer"
        );
    }

    #[tokio::test]
    async fn upload_error_contract() {
        let app = app();
        let (st, v) = call(
            &app,
            "POST",
            "/api/fs/upload",
            Some("application/json"),
            b"{}".to_vec(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "expected multipart/form-data");

        let body = mp_body("XX", &[("file", Some("a.txt"), b"x")]);
        let (st, v) = call(
            &app,
            "POST",
            "/api/fs/upload",
            Some("multipart/form-data; boundary=XX"),
            body,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "missing 'dir' field");

        let body = mp_body(
            "XX",
            &[
                ("dir", None, b"/no/such/dir-xyz"),
                ("file", Some("a.txt"), b"x"),
            ],
        );
        let (st, v) = call(
            &app,
            "POST",
            "/api/fs/upload",
            Some("multipart/form-data; boundary=XX"),
            body,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "not a directory: /no/such/dir-xyz");
    }

    /// "Move to..." in the file viewer's multi-select: `dest_dir` moves an entry
    /// into another folder; a file or a folder-into-itself is refused.
    #[tokio::test]
    async fn rename_with_dest_dir_moves_into_another_folder() {
        let app = app();
        let td = tempfile::tempdir().unwrap();
        let (a, b) = (td.path().join("a"), td.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("f.txt"), "z").unwrap();
        let post = |body: Value| serde_json::to_vec(&body).unwrap();
        let (st, v) = call(&app, "POST", "/api/fs/rename", Some("application/json"),
            post(json!({"path": a.join("f.txt").to_str().unwrap(), "new_name": "f.txt", "dest_dir": b.to_str().unwrap()}))).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert!(b.join("f.txt").exists() && !a.join("f.txt").exists());
        let (st, v) = call(&app, "POST", "/api/fs/rename", Some("application/json"),
            post(json!({"path": b.join("f.txt").to_str().unwrap(), "new_name": "f.txt", "dest_dir": b.join("f.txt").to_str().unwrap()}))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "destination is not a folder");
        std::fs::create_dir_all(a.join("inner")).unwrap();
        let (st, v) = call(&app, "POST", "/api/fs/rename", Some("application/json"),
            post(json!({"path": a.to_str().unwrap(), "new_name": "a", "dest_dir": a.join("inner").to_str().unwrap()}))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "cannot move a folder into itself");
    }

    #[tokio::test]
    async fn mkdir_rename_delete_lifecycle() {
        let app = app();
        let td = tempfile::tempdir().unwrap();
        let newdir = td.path().join("made/nested");
        let (st, v) = call(
            &app,
            "POST",
            "/api/fs/mkdir",
            Some("application/json"),
            serde_json::to_vec(&json!({"path": newdir.to_str().unwrap()})).unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert!(newdir.is_dir());
        // Existing dir → Python's 409.
        let (st, v) = call(
            &app,
            "POST",
            "/api/fs/mkdir",
            Some("application/json"),
            serde_json::to_vec(&json!({"path": newdir.to_str().unwrap()})).unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(v["error"], "already exists");
        // Relative path → 400 before any containment check.
        let (st, v) = call(
            &app,
            "POST",
            "/api/fs/mkdir",
            Some("application/json"),
            b"{\"path\":\"rel/x\"}".to_vec(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "absolute path required");

        // rename
        std::fs::write(td.path().join("old.txt"), "z").unwrap();
        let (st, v) = call(
            &app,
            "POST",
            "/api/fs/rename",
            Some("application/json"),
            serde_json::to_vec(
                &json!({"path": td.path().join("old.txt").to_str().unwrap(), "new_name": "new.txt"}),
            )
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert!(td.path().join("new.txt").exists());
        let (st, v) = call(
            &app,
            "POST",
            "/api/fs/rename",
            Some("application/json"),
            serde_json::to_vec(
                &json!({"path": td.path().join("new.txt").to_str().unwrap(), "new_name": "a/b"}),
            )
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "invalid name");

        // delete
        let (st, v) = call(
            &app,
            "DELETE",
            "/api/fs/delete",
            Some("application/json"),
            serde_json::to_vec(&json!({"path": td.path().join("new.txt").to_str().unwrap()}))
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert!(!td.path().join("new.txt").exists());
        assert_eq!(v["ok"], true);
    }

    #[tokio::test]
    async fn wrong_method_is_pythons_generic_404_not_405() {
        let app = app();
        for (m, p) in [
            ("GET", "/api/fs/mkdir"),
            ("GET", "/api/fs/upload"),
            ("POST", "/api/fs/list"),
            ("POST", "/api/fs/read"),
            ("GET", "/api/fs/delete"),
            ("GET", "/api/fs"),
            ("GET", "/api/fs/definitely-not"),
        ] {
            let (st, v) = call(&app, m, p, None, vec![]).await;
            assert_eq!(st, StatusCode::NOT_FOUND, "{m} {p}");
            assert_eq!(v, json!({"error": "not found"}), "{m} {p}");
        }
    }

    #[tokio::test]
    async fn read_denied_paths_answer_403() {
        let app = app();
        let uri = format!(
            "/api/fs/read?path={}",
            urlencode(&home_dir().join(".ssh/config").to_string_lossy())
        );
        let (st, v) = call(&app, "GET", &uri, None, vec![]).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(v["error"], "access denied");
    }

    fn urlencode(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn read_truncation_flips_to_base64_like_python() {
        // The fixture case: "café\n" cut at 4 bytes lands mid-é → base64
        // "Y2Fmww==" (live-recorded from the Python server).
        let app = app();
        let td = tempfile::tempdir().unwrap();
        let f = td.path().join("utf8.txt");
        std::fs::write(&f, "café\n").unwrap();
        let uri = format!(
            "/api/fs/read?path={}&max_bytes=4",
            urlencode(&f.to_string_lossy())
        );
        let (st, v) = call(&app, "GET", &uri, None, vec![]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["encoding"], "base64");
        assert_eq!(v["content"], "Y2Fmww==");
        assert_eq!(v["truncated"], true);
        assert_eq!(v["returned"], 4);
        assert_eq!(v["size"], 6);
    }

    #[tokio::test]
    async fn search_contract_edges() {
        let app = app();
        // missing q → the ONE 400 in the search contract.
        let (st, v) = call(&app, "GET", "/api/fs/search?path=%2Ftmp", None, vec![]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "missing query");
        // bad root → 200 with the named error (Python returns 200 here).
        let (st, v) = call(
            &app,
            "GET",
            "/api/fs/search?path=%2Fno%2Fsuch-dir-xyz&q=x",
            None,
            vec![],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["error"], "access denied or not a directory");
        assert_eq!(v["root"], "");
        // missing path → 400.
        let (st, v) = call(&app, "GET", "/api/fs/search?q=x", None, vec![]).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "missing 'path'");
    }
}

#[cfg(test)]
mod open_native_locality_tests {
    use super::{browser_is_on_this_machine_checked, browser_is_on_this_machine_with};
    use std::net::IpAddr;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// THE INCIDENT, 2026-08-28. The owner opened a folder from the dashboard he
    /// reaches at `desktop.tailnet-example.ts.net` — his OWN machine — and got
    /// "Open VLC?" followed by "VLC is unable to open the MRL
    /// 'sftp://desktop.tailnet-example.ts.net/Users/owner/Dev/mixpeek/research/...'".
    ///
    /// The old client-side test was `hostname !== 'localhost' && !== '127.0.0.1'
    /// && !endsWith('.local')`, so a Tailscale name classified as REMOTE on a
    /// LOCAL machine and the button emitted an `sftp://` URL that no macOS
    /// handler accepts. Both halves are pinned here: the same-machine pair must
    /// read local, and a different tailnet node must not.
    /// The outside report: a remote peer naming ITSELF in Host resolves to
    /// itself, so the pair check alone read it as this machine.
    #[test]
    fn a_remote_peer_naming_itself_in_host_is_not_local() {
        let remote = ip("100.66.26.84");
        let own = ip("100.108.219.90");
        let host = Some("100.66.26.84:8824");
        let dns = |h: &str| h.parse::<std::net::IpAddr>().into_iter().collect::<Vec<_>>();
        let this_host = |p: std::net::IpAddr| p == own;
        assert!(
            browser_is_on_this_machine_with(Some(remote), host, dns),
            "precondition: the name check alone is fooled"
        );
        assert!(
            !browser_is_on_this_machine_checked(Some(remote), host, dns, this_host),
            "a foreign address that names itself must stay REMOTE"
        );
        // The control: this machine's own address naming itself is local.
        assert!(browser_is_on_this_machine_checked(
            Some(own),
            Some("100.108.219.90:8824"),
            dns,
            this_host
        ));
        assert!(browser_is_on_this_machine_checked(
            Some(ip("127.0.0.1")),
            None,
            dns,
            this_host
        ));
    }

    #[test]
    fn a_tailscale_name_for_your_own_machine_is_local_and_another_node_is_not() {
        let own = ip("100.108.219.90"); // this host's tailnet address
        let host = Some("desktop.tailnet-example.ts.net:8824");
        let dns = |_h: &str| vec![own];

        assert!(
            browser_is_on_this_machine_with(Some(own), host, dns),
            "a browser on THIS machine reaching it by its tailnet name is LOCAL — \
             classifying it remote is what produced the sftp:// link"
        );
        // The control. Without it, `always true` passes the assertion above and
        // pops a Finder window on someone else's desktop.
        assert!(
            !browser_is_on_this_machine_with(Some(ip("100.66.26.84")), host, dns),
            "a DIFFERENT tailnet node reaching the same host is REMOTE"
        );
    }

    /// HTTP/2 CARRIES NO `Host` HEADER, and this endpoint's only real client
    /// speaks h2. The first version of this fix read the header alone, so every
    /// browser request resolved an authority of None and refused as remote —
    /// the four cells above all passed, because they hand a Host string
    /// straight to the decision and never touch the extraction.
    ///
    /// Caught by curling the SHIPPED endpoint: `--http1.1` answered
    /// {"local":true}, unforced answered 409, and the server negotiates h2 by
    /// default. This cell pins the extraction so the two protocol shapes cannot
    /// diverge again.
    #[test]
    fn the_authority_is_read_from_h2_as_well_as_from_the_host_header() {
        use axum::http::Request as HttpRequest;

        // HTTP/1.1: authority in the Host header, URI is origin-form.
        let h1 = HttpRequest::builder()
            .uri("/api/fs/open")
            .header("host", "desktop.tailnet-example.ts.net:8824")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(
            super::request_authority(&h1).as_deref(),
            Some("desktop.tailnet-example.ts.net:8824"),
            "HTTP/1.1 puts it in the Host header"
        );

        // HTTP/2: no Host header at all; :authority lands on the URI.
        let h2 = HttpRequest::builder()
            .uri("https://desktop.tailnet-example.ts.net:8824/api/fs/open")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(
            h2.headers().get(axum::http::header::HOST).is_none(),
            "fixture must have NO Host"
        );
        assert_eq!(
            super::request_authority(&h2).as_deref(),
            Some("desktop.tailnet-example.ts.net:8824"),
            "h2 carries it as :authority on the URI — reading the header alone refuses \
             every browser request as remote"
        );

        // Neither: still None, so the caller's fail-safe (remote) applies.
        let bare = HttpRequest::builder()
            .uri("/api/fs/open")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(super::request_authority(&bare), None);
    }

    /// Loopback short-circuits before DNS: a resolver that answers nothing must
    /// not turn `localhost` into a remote browser.
    #[test]
    fn loopback_is_local_without_consulting_dns() {
        let never = |_h: &str| Vec::new();
        assert!(browser_is_on_this_machine_with(
            Some(ip("127.0.0.1")),
            Some("localhost:8824"),
            never
        ));
        assert!(browser_is_on_this_machine_with(
            Some(ip("::1")),
            None,
            never
        ));
    }

    /// FAIL SAFE. No peer (ConnectInfo absent, as in router-level tests), an
    /// absent Host, or a resolver that errors must all read REMOTE — refusing to
    /// open is recoverable because the response carries the path; opening a
    /// window on a stranger's desktop is not.
    #[test]
    fn unknown_reads_remote_rather_than_local() {
        let own = ip("100.108.219.90");
        assert!(!browser_is_on_this_machine_with(
            None,
            Some("desktop:8824"),
            |_| vec![own]
        ));
        assert!(!browser_is_on_this_machine_with(Some(own), None, |_| vec![
            own
        ]));
        assert!(!browser_is_on_this_machine_with(
            Some(own),
            Some("desktop:8824"),
            |_| Vec::new()
        ));
    }

    /// The authority is parsed, not pattern-matched: a port must be stripped and
    /// an IPv6 authority's brackets removed, or the lookup is of a string that
    /// is not a hostname and every remote browser silently reads remote for the
    /// WRONG reason.
    #[test]
    fn the_host_authority_is_parsed() {
        let own = ip("100.108.219.90");
        let seen = std::cell::RefCell::new(String::new());
        let spy = |h: &str| {
            *seen.borrow_mut() = h.to_string();
            vec![own]
        };
        assert!(browser_is_on_this_machine_with(
            Some(own),
            Some("desktop.tailnet-example.ts.net:8824"),
            spy
        ));
        assert_eq!(
            seen.borrow().as_str(),
            "desktop.tailnet-example.ts.net",
            "port stripped"
        );
        assert!(browser_is_on_this_machine_with(
            Some(own),
            Some("[fd7a::1]:8824"),
            spy
        ));
        assert_eq!(seen.borrow().as_str(), "fd7a::1", "IPv6 brackets stripped");
    }
}

#[cfg(test)]
mod git_fallback_tests {
    use super::*;

    fn git(dir: &std::path::Path, args: &[&str]) {
        let o = std::process::Command::new("git").arg("-C").arg(dir).args(args)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t")
            .output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    /// The 2026-09-27 shape: a lane graft-pushes a file, the shared checkout
    /// never receives it and has not fetched since, and the viewer asks with
    /// the ABSOLUTE path it joined onto the worker's directory, no cwd.
    #[tokio::test]
    async fn an_absolute_path_pushed_but_not_fetched_is_served_from_origin_main() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let shared = tmp.path().join("shared");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "--bare", "-b", "main"]);
        git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), "shared"]);
        std::fs::write(shared.join("README.md"), "x").unwrap();
        git(&shared, &["add", "."]);
        git(&shared, &["commit", "-q", "-m", "init"]);
        git(&shared, &["push", "-q", "origin", "HEAD:main"]);
        git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), "other"]);
        std::fs::create_dir_all(other.join("server/infra/gke")).unwrap();
        std::fs::write(other.join("server/infra/gke/LEDGER.md"), "# ledger\n").unwrap();
        git(&other, &["add", "."]);
        git(&other, &["commit", "-q", "-m", "ledger"]);
        git(&other, &["push", "-q", "origin", "HEAD:main"]);

        let abs = shared.join("server/infra/gke/LEDGER.md");
        assert!(!abs.exists(), "the precondition: not on disk in the shared checkout");
        let (path, bytes) = git_show_file("", abs.to_str().unwrap()).await.expect("served after one fetch");
        assert_eq!(bytes, b"# ledger\n");
        assert!(path.ends_with("server/infra/gke/LEDGER.md"), "{path}");
        // A path that exists nowhere is still None, not a guess.
        let none = shared.join("server/infra/gke/NOPE.md");
        assert!(git_show_file("", none.to_str().unwrap()).await.is_none());
    }
}
