//! /api/file (+ /raw /vtt /prepare /transcode) + /api/library — the SPA's
//! file VIEWER + media pipeline, NATIVE (AMUX-2598 cutover of the
//! PROXIED_FAMILIES row "/api/file (+ /raw /prepare /transcode) +
//! /api/library").
//!
//! Ported from the deleted Python server (historical amux-server.py, deleted at 792ce1f; line refs are into git history):
//! - GET  /api/file (viewer payload)        py:67956-68067
//! - PUT  /api/file (text write-back)       py:67901-67935
//! - GET  /api/file/vtt (SRT → WebVTT)      py:67858-67877
//! - GET  /api/file/raw (range streaming)   py:68069-68140
//!   (`_media_keepalive` py:64934, `_stream_file_body` py:64951)
//! - GET  /api/file/prepare                 py:68146-68186
//!   (`_media_prepare_job` py:64543-64607, `_MEDIA_PREP_JOBS` py:64540)
//! - GET  /api/file/transcode               py:68188-68253
//! - GET  /api/library                      py:67940-67954
//!   (`_lib_index` py:655, `_lib_calibre` py:516, `_lib_opf_scan` py:589,
//!   `_lib_facets` py:634, `_LIB_EBOOK_EXTS`/`_LIB_FMT_RANK` py:507-508)
//! - image inline cap `_IMG_INLINE_MAX`     py:20623 (AMUX_IMG_INLINE_MAX)
//! - ebook sets `EBOOK_RENDERABLE` etc.     py:156-158
//!
//! Path guards are IMPORTED from api/fs.rs (`is_path_allowed`,
//! `is_dangerous_write`) — one port of the containment rules, not two.
//!
//! Deliberate differences from the python origin, all named:
//! - **Durable prepare jobs.** Python held remux job state in process memory,
//!   so a restart orphaned every in-flight job invisibly. Jobs now live in
//!   the shared DB (`_amux_media_jobs`, migration 0009): a 'running' row
//!   whose heartbeat went stale — or a 'done' row whose output file is gone —
//!   is detected at the next poll and restarted instead of being reported as
//!   progressing/ready forever. The cache KEY derivation is byte-identical to
//!   python's (sha1 of "path|mtime|size", first 24 hex), so copies already in
//!   ~/.amux/media-cache keep being found.
//! - **Ebook → HTML is an honest 501.** Python renders EPUB/FB2/CBZ/MOBI/AZW
//!   to inline HTML with ~320 lines of stdlib (zipfile+deflate, ElementTree,
//!   PalmDOC/MOBI record decoding). None of that is in this crate's
//!   dependency tree; a half-faithful re-render would fake success (ethos
//!   rule 3), so a renderable ebook answers 501 naming exactly what is
//!   missing. Non-renderable/oversize ebooks get the same download-card
//!   payload python serves.
//! - **Keep-alive is the transport default here.** Python had to hand-roll
//!   HTTP/1.1 keep-alive per media response (`_media_keepalive`, AMUX-1820:
//!   scrubbing = hundreds of Range requests, each paying TCP+TLS on a
//!   close-per-response server). axum/hyper connections are persistent by
//!   default, which IS that semantic; no per-response header dance exists to
//!   port.
//! - A malformed Range whose start lies past end streams 0 bytes with
//!   `Content-Length: 0`; python emits a NEGATIVE Content-Length there
//!   (68105: end-start+1 unchecked), which hyper cannot express. Sane
//!   requests are byte-identical.
//! - ffmpeg/ffprobe are found via ABSOLUTE candidate paths before $PATH:
//!   under launchd there is no shell PATH (the restic lesson), and python's
//!   shutil.which quietly fails there.

use super::fs::{
    abs_to_repo_rel, expanduser, git_show_file, is_dangerous_write, is_path_allowed, j, mtime_secs, not_found,
    parse_body, parse_qs, pystr, qs_get, real_list_dirs, resolve_rel_candidates,
    resolve_rel_descend,
};
use super::AppState;
use crate::db::WriteOutcome;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, RawQuery, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use base64::Engine as _;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use sha1::Digest as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

mod preview;
mod zipdir;

pub fn routes() -> Router<AppState> {
    Router::new()
        // Python routes on (method, path) pairs and falls through to its
        // generic 404 on a method mismatch — any() + in-handler checks keep
        // that contract (same convention as api/fs.rs).
        .route("/", any(file_root))
        .route("/raw", any(raw))
        .route("/raw-path/{*rest}", any(raw_path))
        .route("/xlsx", any(xlsx))
        .route("/vtt", any(vtt))
        .route("/hls", any(hls))
        .route("/prepare", any(prepare))
        .route("/transcode", any(transcode))
        .route("/history", any(history))
        .route("/creator", any(creator))
        // Previews of files a browser cannot show itself (file_viewer/preview.rs).
        .route("/preview-image", any(preview::image))
        .route("/archive", any(preview::archive))
        // A folder downloaded as one streamed zip (file_viewer/zipdir.rs).
        .route("/zip", any(zipdir::zip))
        .route("/sqlite", any(preview::sqlite))
        .route("/{*rest}", any(not_found))
        // Python has no body cap on PUT /api/file; axum's 2MB default would
        // 413 a large markdown save the python origin accepts.
        .layer(DefaultBodyLimit::disable())
}

// ---------------------------------------------------------------------------
// Creator (who a file's comments go to by default, owner 2026-11-29)
// ---------------------------------------------------------------------------

/// The worker that made a file: the first worker whose Write or Edit of this
/// path amux recorded (`_amux_tool_events`), else the `Amux-Session` trailer
/// of the commit that added it. `worker` is null when neither knows, with
/// `measured` saying whether the lookups ran.
async fn creator(State(state): State<AppState>, req: Request) -> Response {
    if req.method() != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    let p = match qpath(&qs) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    let path = p.to_string_lossy().to_string();
    let (path2, store) = (path.clone(), state.store.clone());
    let recorded: Result<Option<(String, String)>, String> = tokio::task::spawn_blocking(move || {
        let c = store.read().map_err(|e| e.to_string())?;
        c.query_row(
            // INDEXED BY (0187): with statistics, SQLite scans the whole table
            // for this IN list, 17 s on the live Mac; the index reads only the
            // Write and Edit rows.
            "SELECT worker_id, tool FROM _amux_tool_events INDEXED BY idx_amux_tool_events_tool \
             WHERE tool IN ('Write','Edit','MultiEdit','write_file','replace') \
             AND instr(detail, ?2) > 0 AND json_extract(detail, '$.input') = ?1 ORDER BY id LIMIT 1",
            rusqlite::params![path2, serde_json::to_string(&path2).unwrap_or_default()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match &recorded {
        Ok(Some((w, tool))) => {
            return j(200, json!({"measured": true, "n_considered": 1, "worker": w, "source": "tool_events", "tool": tool}));
        }
        Ok(None) => {}
        Err(e) => tracing::warn!(path = %path, error = %e, measured = false, verdict = "file_creator_events_unread",
            "could not read the tool events for a file's creator"),
    }
    // Committed by a worker: the commit that added the file names it.
    let mut git_ran = false;
    if let Some((top, rel)) = abs_to_repo_rel(&p).await {
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tokio::process::Command::new("git").arg("-C").arg(&top)
                .args(["log", "--all", "--diff-filter=A", "--format=%x1e%(trailers:key=Amux-Session,valueonly)", "--", &rel])
                .output(),
        )
        .await
        .ok()
        .and_then(|r| r.ok())
        .filter(|o| o.status.success());
        if let Some(o) = out {
            git_ran = true;
            // Newest first: the last record is the commit that first added it.
            let text = String::from_utf8_lossy(&o.stdout).to_string();
            if let Some(w) = text.trim_end().rsplit('\x1e').next()
                .and_then(|r| r.lines().map(str::trim).find(|l| !l.is_empty())) {
                return j(200, json!({"measured": true, "n_considered": 1, "worker": w, "source": "git"}));
            }
        }
    }
    let measured = recorded.is_ok();
    j(200, json!({"measured": measured, "n_considered": 0, "worker": null, "source": null, "git_checked": git_ran,
                  "why_unmeasured": if measured { Value::Null } else { json!("the tool events could not be read") }}))
}

// ---------------------------------------------------------------------------
// History (the markdown editor's History tab, owner 2026-10-29)
// ---------------------------------------------------------------------------

/// A file's git history: the commits that touched it, newest first, and
/// whether it has edits not committed yet. With `sha=<commit>`, the file as it
/// was in that commit. A file outside a git repository answers `in_repo:
/// false`, measured, so "no history" and "could not look" stay different.
async fn history(req: Request) -> Response {
    if req.method() != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    let p = match qpath(&qs) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    let Some((top, rel)) = abs_to_repo_rel(&p).await else {
        return j(200, json!({"measured": true, "n_considered": 0, "in_repo": false, "commits": [],
                             "why": "not in a git repository"}));
    };
    let git = |args: Vec<String>| {
        let top = top.clone();
        async move {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                tokio::process::Command::new("git").arg("-C").arg(&top).args(&args).output(),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
        }
    };
    if let Some(sha) = qs_get(&qs, "sha") {
        if sha.len() < 4 || sha.len() > 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return j(400, json!({"error": "sha must be a commit id"}));
        }
        return match git(vec!["show".into(), format!("{sha}:{rel}")]).await {
            Some(o) if o.status.success() => j(200, json!({"measured": true, "n_considered": 1, "in_repo": true, "sha": sha,
                                                           "content": String::from_utf8_lossy(&o.stdout)})),
            Some(o) => j(404, json!({"measured": true, "n_considered": 0, "in_repo": true, "error": "not in that commit",
                                     "detail": String::from_utf8_lossy(&o.stderr).trim()})),
            None => j(503, json!({"measured": false, "n_considered": 0, "why_unmeasured": "git did not answer in 10 s"})),
        };
    }
    let limit = qs_get(&qs, "limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(50).clamp(1, 200);
    // HEAD AND WHERE THE WORK LANDS (owner, 2026-11-19: "the history is just
    // not right neither is diffs"). A shared checkout's HEAD stays behind its
    // remote while work lands through `amux land` / graft-push: the amux
    // checkout read 0 commits for a file with dozens on origin/main. The log
    // reads HEAD, its upstream and the remote's default branch together.
    let mut refs = vec!["HEAD".to_string()];
    for spec in ["@{upstream}", "refs/remotes/origin/HEAD"] {
        if let Some(o) = git(vec!["rev-parse".into(), "--abbrev-ref".into(), "--symbolic-full-name".into(), spec.into()]).await {
            let r = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if o.status.success() && !r.is_empty() && r != "HEAD" && !refs.contains(&r) {
                refs.push(r);
            }
        }
    }
    // --topo-order: newer before older even when commits share a second or a
    // clock was off, which date order across two tips does not promise.
    let mut args: Vec<String> = vec!["log".into(), "--follow".into(), "--topo-order".into(), format!("-n{limit}"),
                                     "--format=%H%x1f%h%x1f%an%x1f%at%x1f%s".into()];
    args.extend(refs.iter().cloned());
    args.extend(["--".into(), rel.clone()]);
    let log = git(args).await;
    let Some(log) = log.filter(|o| o.status.success()) else {
        return j(503, json!({"measured": false, "n_considered": 0, "in_repo": true, "why_unmeasured": "git log failed or timed out"}));
    };
    let commits: Vec<Value> = String::from_utf8_lossy(&log.stdout)
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\x1f').collect();
            (f.len() == 5).then(|| json!({"sha": f[0], "short": f[1], "author": f[2],
                                          "at": f[3].parse::<i64>().unwrap_or(0), "subject": f[4]}))
        })
        .collect();
    // Uncommitted means the file differs from the newest commit listed, not
    // from a HEAD that may be far behind it.
    let dirty = match commits.first().and_then(|c| c["sha"].as_str()) {
        Some(sha) => {
            let disk = git(vec!["hash-object".into(), "--".into(), rel.clone()]).await;
            let committed = git(vec!["rev-parse".into(), format!("{sha}:{rel}")]).await;
            match (disk, committed) {
                (Some(d), Some(c)) if d.status.success() && c.status.success() => Some(d.stdout != c.stdout),
                _ => None,
            }
        }
        None => git(vec!["status".into(), "--porcelain".into(), "--".into(), rel.clone()]).await.map(|o| !o.stdout.is_empty()),
    };
    tracing::debug!(rel = %rel, refs = ?refs, commits = commits.len(), measured = true, n_considered = commits.len(),
        verdict = "file_history_read", "file history read across HEAD and the remote branch");
    j(200, json!({"measured": true, "n_considered": commits.len(), "in_repo": true, "repo": top, "rel": rel,
                  "commits": commits, "uncommitted": dirty, "refs": refs}))
}

// ---------------------------------------------------------------------------
// Shared plumbing
// ---------------------------------------------------------------------------

/// MIME tables, verbatim from the python handlers (py:67966-67981 viewer,
/// py:68082-68093 raw).
const IMAGE_MIMES: &[(&str, &str)] = &[
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
    (".svg", "image/svg+xml"),
    (".bmp", "image/bmp"),
    (".ico", "image/x-icon"),
];
const VIDEO_MIMES: &[(&str, &str)] = &[
    (".mp4", "video/mp4"),
    (".mov", "video/quicktime"),
    (".webm", "video/webm"),
    (".avi", "video/x-msvideo"),
    (".mkv", "video/x-matroska"),
    (".m4v", "video/mp4"),
];
const AUDIO_MIMES: &[(&str, &str)] = &[
    (".mp3", "audio/mpeg"),
    (".wav", "audio/wav"),
    (".ogg", "audio/ogg"),
    (".m4a", "audio/mp4"),
    // An audiobook (.m4b) is AAC in an MP4 container, the same as .m4a; without
    // it the viewer fell through to the binary "Download" card (2026-10-11).
    (".m4b", "audio/mp4"),
    (".aac", "audio/aac"),
    (".flac", "audio/flac"),
];
const PDF_MIME: &[(&str, &str)] = &[(".pdf", "application/pdf")];

/// Text / web types the browser renders in place. Python's raw table
/// (py:68082-68093) had ONLY media + pdf and fell straight to octet-stream for
/// these, so navigating the dashboard's file viewer to an HTML report (or .svg,
/// .json, .csv) DOWNLOADED it and the page stayed about:blank instead of
/// rendering (amax-gtm, 2026-08-13, Contoso deliverable). This is a native
/// improvement over the deleted python contract, not a parity port. Code/markdown
/// go out as text/plain so a direct navigation shows the SOURCE rather than
/// letting a browser try to execute or reflow it; .html/.json/.csv get their
/// real types so they render. charset=utf-8 because bytes are served as-is.
const TEXT_MIMES: &[(&str, &str)] = &[
    (".html", "text/html; charset=utf-8"),
    (".htm", "text/html; charset=utf-8"),
    (".json", "application/json; charset=utf-8"),
    (".csv", "text/csv; charset=utf-8"),
    (".tsv", "text/tab-separated-values; charset=utf-8"),
    (".xml", "text/xml; charset=utf-8"),
    (".txt", "text/plain; charset=utf-8"),
    (".md", "text/plain; charset=utf-8"),
    (".markdown", "text/plain; charset=utf-8"),
    (".log", "text/plain; charset=utf-8"),
    (".yml", "text/plain; charset=utf-8"),
    (".yaml", "text/plain; charset=utf-8"),
    (".toml", "text/plain; charset=utf-8"),
    (".css", "text/plain; charset=utf-8"),
    (".js", "text/plain; charset=utf-8"),
];

/// Ebook sets (py:156-158).
const EBOOK_RENDERABLE: &[&str] = &[".epub", ".fb2", ".cbz", ".mobi", ".azw"];
const EBOOK_DOWNLOAD_ONLY: &[&str] = &[".azw3", ".azw4", ".kfx", ".cbr", ".djvu", ".lit", ".pdb"];


/// The most of a text file /api/file returns, in characters. It was 200,000
/// (the Python server's limit), which silently cut a 410 KB course note in half
/// in the viewer: everything after its Lesson 10 was missing (owner,
/// 2026-10-20). A note that size renders in about half a second, so text now
/// gets the 5,000,000 CSV files already had, and a cut says so in
/// `truncated` and `total_chars` as well as in the appended marker.
pub(crate) const TEXT_VIEW_LIMIT: usize = 5_000_000;

/// Cap `text` at [`TEXT_VIEW_LIMIT`] characters. Returns (cut?, original length).
pub(crate) fn cap_text(text: &mut String, is_csv: bool) -> (bool, usize) {
    let total = text.chars().count();
    if total <= TEXT_VIEW_LIMIT {
        return (false, total);
    }
    let cut = text.char_indices().nth(TEXT_VIEW_LIMIT).map(|(i, _)| i).unwrap_or(text.len());
    text.truncate(cut);
    text.push_str(if is_csv { "\n... (truncated at 5MB)" } else { "\n\n... (truncated at 5MB)" });
    tracing::info!(total_chars = total, limit = TEXT_VIEW_LIMIT, measured = true, n_considered = 1,
        verdict = "file_view_truncated", "a file was cut to the viewer limit");
    (true, total)
}

fn mime_of<'a>(table: &[(&'a str, &'a str)], ext: &str) -> Option<&'a str> {
    table.iter().find(|(e, _)| *e == ext).map(|(_, m)| *m)
}

/// Python `Path.suffix.lower()`: extension of the final component,
/// dot-prefixed; leading-dot names (".gitignore") have NO suffix — Rust's
/// `extension()` agrees.
fn py_suffix(p: &Path) -> String {
    match p.extension() {
        Some(e) if !e.is_empty() => format!(".{}", e.to_string_lossy().to_lowercase()),
        _ => String::new(),
    }
}

/// `urllib.parse.quote` with the default safe set (`/` plus unreserved) —
/// what python uses for the viewer's raw_url (py:68009).
fn py_quote(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The shared `path`+`cwd` resolution of every GET /api/file* handler
/// (py:67957-67964 et al): relative path + cwd joins; relative without cwd
/// is a 400; the path is used UNRESOLVED (only the containment check
/// resolves internally).
fn qpath(qs: &[(String, String)]) -> Result<PathBuf, Box<Response>> {
    let fpath = qs_get(qs, "path").unwrap_or("");
    let cwd = qs_get(qs, "cwd").unwrap_or("");
    if fpath.is_empty() {
        return Err(Box::new(j(400, json!({"error": "missing path"}))));
    }
    let p = expanduser(fpath);
    if p.is_absolute() {
        Ok(p)
    } else if !cwd.is_empty() {
        Ok(expanduser(cwd).join(p))
    } else {
        Err(Box::new(j(
            400,
            json!({"error": "relative path without cwd"}),
        )))
    }
}

/// A READ-ONLY fallback for `qpath`'s naive result, used by `view()` only.
/// `qpath` itself stays exactly as it was: a PUT must land at the literal
/// target the caller named, never a fuzzy-matched existing file elsewhere,
/// so `put_file` (and every other write path) keeps calling bare `qpath`
/// unchanged.
///
/// A worker's own terminal output often prints a WEB-ROOT-relative asset
/// reference WITH a leading slash (Next.js and most static-site frameworks:
/// `/templates/foo.png` in source means `public/templates/foo.png` on disk)
/// or a bare relative path from a scaffold directory one level above where
/// the worker actually works. `qpath` reads the former as a literal
/// filesystem-absolute path (never exists anywhere) and the latter with no
/// fallback at all if the single naive join misses. AMUX-4682, live: the owner's
/// screenshots showed exactly the first shape — mixpeek-homepage-claude
/// printed `/templates/ux-session-analysis/session.webp`, the literal path
/// never existed, and the real file sat under cwd's `public/` the whole
/// time. Reuses the SAME ancestor-then-descend search `/api/fs/resolve`
/// already does (AMUX-3511 / AMUX-4661 / AMUX-4682), so both surfaces agree
/// on what "findable from cwd" means, and returns the ORIGINAL naive path
/// unchanged when nothing is found — the "file not found" error the caller
/// sees still names the path it actually asked for, not a phantom one.
fn resolve_viewable_fallback(fpath: &str, cwd: &str, naive: &Path) -> PathBuf {
    if naive.exists() || cwd.is_empty() {
        return naive.to_path_buf();
    }
    let allowed_exists = |p: &Path| is_path_allowed(p) && p.exists();
    let (resolved, found, _tried) = resolve_rel_candidates(cwd, fpath, &allowed_exists);
    if found {
        return PathBuf::from(resolved);
    }
    let root = PathBuf::from(cwd.trim_end_matches('/'));
    let rel_clean = fpath
        .trim()
        .trim_start_matches('/')
        .trim_start_matches("./");
    if let Some(found) = resolve_rel_descend(&root, rel_clean, &allowed_exists, &real_list_dirs) {
        return found;
    }
    // The client joins a printed relative path onto the worker's directory
    // before asking, so `fpath` arrives absolute under cwd: take it relative
    // again for the scratchpad search.
    let under_cwd = Path::new(fpath).strip_prefix(&root).ok().map(|r| r.to_string_lossy().into_owned());
    let rel = under_cwd.as_deref().unwrap_or(rel_clean);
    if let Some(found) = find_in_scratchpads(&tmp_claude_root(), &root, rel, &allowed_exists) {
        tracing::info!(target: "file_viewer", verdict = "file_resolved_from_scratchpad",
            path = %fpath, resolved = %found.display(), measured = true, n_considered = 1,
            "file link resolved to the worker's Claude Code scratchpad");
        return found;
    }
    naive.to_path_buf()
}

/// `/private/tmp/claude-<uid>`: where Claude Code keeps each session's
/// scratchpad, as `<project-slug>/<session-id>/scratchpad`.
fn tmp_claude_root() -> PathBuf {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/private/tmp/claude-{uid}"))
}

/// A file a worker drafted in its Claude Code scratchpad and then named by a
/// path relative to its draft folder (owner, 2026-10-06: mixpeek-general wrote
/// `scratchpad/ideas/research/ideas/iab-tech-lab-defacto.md`, printed
/// `research/ideas/iab-tech-lab-defacto.md`, and the viewer said "not on
/// disk" because it only looked under ~/Dev/mixpeek). Searches the
/// scratchpads of the project whose directory is `cwd`, newest session first,
/// at the scratchpad root and up to two folders below it. Read-only, like the
/// rest of this fallback.
fn find_in_scratchpads(
    tmp_root: &Path,
    cwd: &Path,
    rel: &str,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if rel.is_empty() || rel.split('/').any(|c| c == "..") {
        return None;
    }
    // Claude Code's project slug: every `/` and `.` in the path becomes `-`.
    let slug: String = cwd.to_string_lossy().trim_end_matches('/').chars()
        .map(|c| if c == '/' || c == '.' { '-' } else { c }).collect();
    let mut sessions: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(tmp_root.join(&slug))
        .ok()?
        .flatten()
        .filter_map(|e| {
            let pad = e.path().join("scratchpad");
            let t = std::fs::metadata(&pad).and_then(|m| m.modified()).ok()?;
            Some((t, pad))
        })
        .collect();
    sessions.sort_by_key(|s| std::cmp::Reverse(s.0));
    let subdirs = |d: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(d).map(|it| it.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
    };
    for (_, pad) in sessions {
        let mut bases = vec![pad.clone()];
        for a in subdirs(&pad) {
            bases.extend(subdirs(&a));
            bases.push(a);
        }
        if let Some(hit) = bases.iter().map(|b| b.join(rel)).find(|c| c.is_file() && exists(c)) {
            return Some(hit);
        }
    }
    None
}

/// `_IMG_INLINE_MAX` (py:20623): inline an image as base64 up to this size,
/// stream anything larger via /api/file/raw. Config, not a constant — the
/// hard 5MB refusal it replaced is the AMUX-2344 incident.
fn img_inline_max() -> u64 {
    std::env::var("AMUX_IMG_INLINE_MAX")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000_000)
}

const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

// ---------------------------------------------------------------------------
// GET /api/file — viewer payload (py:67956-68067) · PUT — write-back
// ---------------------------------------------------------------------------

/// A filesystem error as the status it really is (AMUX-6437). Every read and
/// write here answered 500, so an OS refusal ("Permission denied (os error
/// 13)" on a file the server user cannot read) read as amux failing and
/// autofix filed it as a server fault. Permission denied is 403 and a file
/// that vanished between the stat and the read is 404; anything else is
/// still a 500.
fn io_fail(e: &std::io::Error) -> Response {
    let code = match e.kind() {
        std::io::ErrorKind::PermissionDenied => 403,
        std::io::ErrorKind::NotFound => 404,
        _ => 500,
    };
    j(code, json!({"error": e.to_string()}))
}

async fn file_root(state: State<AppState>, req: Request) -> Response {
    match *req.method() {
        Method::GET if credentials_env(&req) => env_view(&state, &req),
        Method::GET => {
            // An owner view (workers send X-Amux-Session) feeds the Cmd-K
            // palette's visited files (api/file_visits.rs).
            let owner_path = (!req.headers().contains_key("x-amux-session"))
                .then(|| {
                    let qs = parse_qs(req.uri().query().unwrap_or(""));
                    qs_get(&qs, "path").filter(|p| p.starts_with('/')).map(str::to_string)
                })
                .flatten();
            let resp = view(req).await;
            if let Some(path) = owner_path.filter(|_| resp.status().is_success()) {
                let at = crate::config::now_f64();
                if let Err(e) = state.store.write_async(move |c| {
                    crate::api::file_visits::record(c, &path, at)?;
                    Ok(crate::db::WriteOutcome { applied: true, events: vec![] })
                }).await {
                    tracing::warn!(target: "amux::file_visits", error = %e, measured = false, n_considered = 1,
                        verdict = "file_visit_unrecorded", "a file view was not recorded for the palette");
                }
            }
            resp
        }
        Method::PUT => put_file(req).await,
        _ => not_found().await,
    }
}

// ---------------------------------------------------------------------------
// amux's own credentials file (owner, 2026-12-21: server.env opened to
// "Error: access denied" on the owner's phone, "this shouldn't be happening").
// The file routes refuse it for every caller because any worker can ask them
// for a path (fs.rs SENSITIVE_AMUX_NAME_PREFIXES). The owner may read it here:
// read-only, every value hidden until they ask for them (`reveal=1`), never
// cached on the device. Saving, raw download and search still refuse it.
// ---------------------------------------------------------------------------

/// The path names ~/.amux/server.env or amux.env (or a variant of either).
fn credentials_env_path(p: &Path) -> bool {
    // amux's home, and ~/.amux, which is where the file routes refuse it (fs.rs).
    let fold = |q: &Path| super::fs::fold_macos_path(&super::fs::resolve_nonstrict(q));
    let r = fold(p);
    let Some((dir, name)) = r.rsplit_once('/') else { return false };
    let homes = [fold(&crate::config::amux_home()), fold(&expanduser("~/.amux"))];
    homes.iter().any(|h| dir == h.trim_end_matches('/')) && (name.starts_with("server.env") || name.starts_with("amux.env"))
}

fn credentials_env(req: &Request) -> bool {
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    qs_get(&qs, "path").map(|p| credentials_env_path(&expanduser(p))).unwrap_or(false)
}

/// Each `KEY=value` with its value replaced by a dot run and its length; comments,
/// blank lines and names kept, so the owner sees what is set without the values.
fn mask_env(text: &str) -> String {
    text.lines()
        .map(|l| {
            let t = l.trim_start();
            match l.split_once('=') {
                Some((k, v)) if !t.starts_with('#') && !k.trim().is_empty() => {
                    let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
                    if v.is_empty() { format!("{k}=") } else { format!("{k}=\u{2022}\u{2022}\u{2022}\u{2022} ({} characters)", v.chars().count()) }
                }
                _ => l.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn env_view(state: &AppState, req: &Request) -> Response {
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    let p = expanduser(qs_get(&qs, "path").unwrap_or(""));
    if super::land_approvals::owner_only(state, req.headers(), req.uri(), "server_env_view_refused", "open amux's credentials file").is_err() {
        return j(403, json!({"error": "this file holds amux's credentials: only the owner can open it"}));
    }
    let raw = match std::fs::read(&p) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => return io_fail(&e),
    };
    let reveal = qs_get(&qs, "reveal") == Some("1");
    let keys = raw.lines().filter(|l| !l.trim_start().starts_with('#') && l.contains('=')).count();
    tracing::info!(target: "amux::fs", measured = true, n_considered = keys, reveal,
        verdict = if reveal { "server_env_revealed" } else { "server_env_viewed" }, "the owner opened amux's credentials file");
    j(200, json!({
        "path": pystr(&p), "content": if reveal { raw } else { mask_env(&raw) },
        "is_markdown": false, "is_csv": false, "is_html": false, "truncated": false,
        "credentials": true, "masked": !reveal, "read_only": true, "no_cache": true,
    }))
}

#[cfg(test)]
mod credentials_env_tests {
    use super::*;
    use tower::ServiceExt;

    #[test]
    fn values_are_hidden_and_names_kept() {
        let m = mask_env("# keys\nA_KEY=sk-123456\nexport B=\"two words\"\nEMPTY=\n\nnot a line");
        assert_eq!(m, "# keys\nA_KEY=\u{2022}\u{2022}\u{2022}\u{2022} (9 characters)\nexport B=\u{2022}\u{2022}\u{2022}\u{2022} (9 characters)\nEMPTY=\n\nnot a line");
        assert!(!m.contains("sk-123456") && !m.contains("two words"));
    }

    #[tokio::test]
    async fn a_worker_is_refused_and_told_why() {
        let p = crate::config::amux_home().join("server.env.unit-test-never-read");
        let uri = format!("/api/file?path={}", super::py_quote(&p.to_string_lossy()));
        let r = tests::app_for_env()
            .oneshot(axum::http::Request::builder().uri(uri).header("x-amux-session", "some-worker").body(Body::empty()).unwrap())
            .await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let b = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
        assert!(String::from_utf8_lossy(&b).contains("only the owner"), "{}", String::from_utf8_lossy(&b));
    }

    #[test]
    fn only_amuxs_own_env_files_take_this_path() {
        let home = crate::config::amux_home();
        assert!(credentials_env_path(&home.join("server.env")));
        assert!(credentials_env_path(&home.join("amux.env")));
        assert!(!credentials_env_path(&home.join("notes/server.env")), "a file of that name elsewhere is an ordinary file");
        assert!(!credentials_env_path(Path::new("/tmp/server.env")));
    }
}

async fn view(req: Request) -> Response {
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    let p = match qpath(&qs) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    // AMUX-4682: this is the read-only fallback (see resolve_viewable_fallback's
    // own doc) -- everything else in this handler is unchanged, so a path that
    // already resolves correctly today behaves identically.
    let p = resolve_viewable_fallback(
        qs_get(&qs, "path").unwrap_or(""),
        qs_get(&qs, "cwd").unwrap_or(""),
        &p,
    );
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    let meta = match std::fs::metadata(&p) {
        Ok(m) if m.is_file() => m,
        _ => {
            // Git fallback: the file may have been committed and pushed but
            // the local checkout is behind origin/main (graft-push workflow).
            let cwd_qs = qs_get(&qs, "cwd").unwrap_or("");
            let fpath_qs = qs_get(&qs, "path").unwrap_or("");
            if !fpath_qs.is_empty() && (!cwd_qs.is_empty() || Path::new(fpath_qs).is_absolute()) {
                if let Some(resp) = view_from_git(cwd_qs, fpath_qs).await {
                    return resp;
                }
            }
            return j(404, json!({"error": "file not found"}));
        }
    };
    let ext = py_suffix(&p);

    if let Some(mime) = mime_of(IMAGE_MIMES, &ext) {
        // Large images STREAM instead of being refused (AMUX-2344): small
        // ones inline as a data_url (instant render + offline IDB cache),
        // larger get a raw_url the browser fetches itself.
        let sz = meta.len();
        let mut out = json!({"path": pystr(&p), "is_image": true, "mime": mime, "size": sz});
        if sz <= img_inline_max() {
            let bytes = match std::fs::read(&p) {
                Ok(b) => b,
                Err(e) => return io_fail(&e),
            };
            out["data_url"] = json!(format!("data:{mime};base64,{}", B64.encode(&bytes)));
        } else {
            out["raw_url"] = json!(format!("/api/file/raw?path={}", py_quote(&pystr(&p))));
        }
        return j(200, out);
    }

    if ext == ".pdf" {
        // A PDF over the inline cap STREAMS from /api/file/raw (Range-capable,
        // no disposition) instead of being refused: "PDF too large (>10 MB)"
        // blocked a 24 MB book outright (2026-10-11). Small ones still inline
        // for the offline cache. The size comes from metadata, so a large file
        // is never read into memory just to be turned away.
        let raw_url = format!("/api/file/raw?path={}", py_quote(&pystr(&p)));
        let sz = meta.len();
        let mut out = json!({"path": pystr(&p), "is_pdf": true, "size": sz, "raw_url": raw_url});
        if sz <= 10_000_000 {
            let raw = match std::fs::read(&p) {
                Ok(b) => b,
                Err(e) => return io_fail(&e),
            };
            out["data_url"] = json!(format!("data:application/pdf;base64,{}", B64.encode(&raw)));
        }
        return j(200, out);
    }

    if let Some(mime) = mime_of(VIDEO_MIMES, &ext) {
        let srt = p.with_extension("srt");
        let meta_file = p.with_extension("json");
        let side = std::fs::read_to_string(&meta_file)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .unwrap_or(Value::Null);
        let mut out = json!({
            "path": pystr(&p), "is_video": true, "mime": mime,
            "size": meta.len(), "modified": mtime_secs(&meta),
            "srt": if srt.exists() { json!(pystr(&srt)) } else { Value::Null },
            "profile": side.get("profile").cloned().unwrap_or(Value::Null),
            "task": side.get("task").cloned().unwrap_or(Value::Null),
        });
        add_stream_urls(&mut out, &p, &ext);
        return j(200, out);
    }

    if let Some(mime) = mime_of(AUDIO_MIMES, &ext) {
        let mut out = json!({"path": pystr(&p), "is_audio": true, "mime": mime, "size": meta.len()});
        add_stream_urls(&mut out, &p, &ext);
        return j(200, out);
    }

    let renderable = EBOOK_RENDERABLE.contains(&ext.as_str());
    if renderable || EBOOK_DOWNLOAD_ONLY.contains(&ext.as_str()) {
        let fsize = meta.len();
        let kind = ext.trim_start_matches('.');
        let cap: u64 = if ext == ".cbz" {
            60_000_000
        } else {
            25_000_000
        };
        if renderable && fsize <= cap {
            // Python renders these to inline HTML (`ebook_to_html`, py:491)
            // with stdlib zip/deflate + ElementTree + MOBI/PalmDOC decoding.
            // No rust port exists; faking a download card here would silently
            // degrade a book python renders, so: honest 501 naming the gap.
            return j(
                501,
                json!({
                    "error": "ebook rendering not implemented on this origin: \
                              EPUB/FB2/CBZ/MOBI/AZW → HTML conversion runs on \
                              python stdlib (zipfile/deflate, ElementTree XML, \
                              PalmDOC/MOBI record decoding) and has no rust port \
                              yet — the python origin renders these",
                    "path": pystr(&p), "is_ebook": true, "ebook_kind": kind, "size": fsize,
                }),
            );
        }
        // Too big or proprietary → download card, same shape as python.
        return j(
            200,
            json!({
                "path": pystr(&p), "is_binary": true, "is_ebook": true,
                "ebook_kind": kind, "size": fsize, "ext": ext,
            }),
        );
    }

    // Binary sniff: NUL byte in the first 8KB (py:68041).
    {
        use std::io::Read;
        let mut sample = [0u8; 8192];
        if let Ok(mut f) = std::fs::File::open(&p) {
            let mut got = 0usize;
            while got < sample.len() {
                match f.read(&mut sample[got..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got += n,
                }
            }
            if sample[..got].contains(&0) {
                // Which previewer fits, so no binary is only a Download button.
                let kind = preview::magic_kind(&sample[..got]);
                return j(
                    200,
                    json!({"path": pystr(&p), "is_binary": true, "size": meta.len(), "ext": ext,
                           "kind": kind, "preview": preview::preview_for(&ext, kind)}),
                );
            }
        }
    }

    // Text. Python read_text(errors="replace") vs from_utf8_lossy: both
    // substitute U+FFFD; python replaces per-byte where lossy replaces
    // per-sequence — divergence only inside already-mangled bytes.
    let raw = match std::fs::read(&p) {
        Ok(b) => b,
        Err(e) => return io_fail(&e),
    };
    let mut content = String::from_utf8_lossy(&raw).into_owned();
    let is_md = matches!(ext.as_str(), ".md" | ".markdown" | ".mdx");
    let is_csv = matches!(ext.as_str(), ".csv" | ".tsv");
    let is_html = matches!(ext.as_str(), ".html" | ".htm");
    // Python limits are in CHARACTERS (str slicing), not bytes.
    let (truncated, total_chars) = cap_text(&mut content, is_csv);
    j(
        200,
        json!({
            "path": pystr(&p), "content": content,
            "is_markdown": is_md, "is_csv": is_csv, "is_html": is_html,
            "truncated": truncated, "total_chars": total_chars,
            // The version this content is, sent back with a save.
            "etag": current_etag(&p),
        }),
    )
}

/// MP4-family extensions: the only ones `media_hls` can slice.
const MP4_FAMILY: &[&str] = &[".mp4", ".m4a", ".m4b", ".m4v", ".mov"];

/// `raw_url` always, and `hls_url` when the file is a FRAGMENTED MP4 that
/// `GET /api/file/hls` can serve as byte-range HLS (api/media_hls.rs).
/// `stream.hls_checked` says whether the probe ran at all, so a missing
/// `hls_url` on a non-MP4 reads as "not applicable", never as "probed, no".
fn add_stream_urls(out: &mut Value, p: &Path, ext: &str) {
    let q = py_quote(&pystr(p));
    out["raw_url"] = json!(format!("/api/file/raw?path={q}"));
    let checked = MP4_FAMILY.contains(&ext);
    let fragmented = checked && super::media_hls::is_fragmented(p);
    if fragmented {
        out["hls_url"] = json!(format!("/api/file/hls?path={q}"));
    }
    out["stream"] = json!({"hls_checked": checked, "fragmented": fragmented});
}

/// `GET /api/file/hls?path=...`: a VOD playlist over a fragmented MP4, with
/// every segment a byte range of `/api/file/raw` (api/media_hls.rs has the
/// why). A `_token` the request carried is echoed into the segment URIs so a
/// native player, which cannot add headers, can fetch them; nothing new is
/// minted, and the request log records the path without the query.
async fn hls(req: Request) -> Response {
    if req.method() != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    let p = match qpath(&qs) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    let meta = match std::fs::metadata(&p) {
        Ok(m) if m.is_file() => m,
        _ => return j(404, json!({"error": "file not found"})),
    };
    let ext = py_suffix(&p);
    if !MP4_FAMILY.contains(&ext.as_str()) {
        return j(
            422,
            json!({"error": "HLS is only built for MP4-family media", "hls": false,
                   "measured": true, "n_considered": 0}),
        );
    }
    let t0 = std::time::Instant::now();
    let (idx, cache_hit) = match super::media_hls::index(&p, mtime_secs(&meta), meta.len()) {
        Ok(v) => v,
        Err(why) => {
            tracing::info!(path = %pystr(&p), size = meta.len(), verdict = "hls_unavailable",
                reason = %why.reason(), "media hls: no playlist for this file");
            return j(
                422,
                json!({"error": why.reason(), "hls": false, "measured": true, "n_considered": 1}),
            );
        }
    };
    let segs = super::media_hls::segments(&idx.fragments, super::media_hls::segment_target_secs());
    let token = req
        .uri()
        .query()
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("_token=")))
        .map(|t| format!("&_token={t}"))
        .unwrap_or_default();
    let seg_uri = format!("raw?path={}{token}", pct_encode_query(&pystr(&p)));
    let body = super::media_hls::playlist(&idx, &segs, &seg_uri);
    if !cache_hit {
        let total: f64 = segs.iter().map(|s| s.secs).sum();
        tracing::info!(path = %pystr(&p), size = meta.len(), fragments = idx.fragments.len(),
            segments = segs.len(), boxes = idx.boxes_scanned, duration_s = total,
            ms = t0.elapsed().as_millis() as u64, verdict = "hls_indexed",
            "media hls: indexed fragmented MP4");
    }
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/vnd.apple.mpegurl")
        .header("cache-control", "private, max-age=60")
        .header("x-amux-hls-fragments", idx.fragments.len().to_string())
        .header("x-amux-hls-segments", segs.len().to_string())
        .header("x-amux-hls-cache", if cache_hit { "hit" } else { "miss" })
        .body(Body::from(body))
        .expect("hls response")
}

/// Serve a file's content from `origin/main` when it does not exist on disk.
/// Handles text and image types (the common cases for worker-committed files
/// that the local checkout has not received yet).
async fn view_from_git(cwd: &str, fpath: &str) -> Option<Response> {
    let (abs_path, content) = git_show_file(cwd, fpath).await?;
    let git_path = Path::new(&abs_path);
    if !is_path_allowed(git_path) {
        return None;
    }
    let ext = py_suffix(git_path);

    if let Some(mime) = mime_of(IMAGE_MIMES, &ext) {
        let data_url = format!("data:{mime};base64,{}", B64.encode(&content));
        return Some(j(
            200,
            json!({
                "path": abs_path, "is_image": true, "mime": mime,
                "size": content.len(), "data_url": data_url,
                "source": "git",
            }),
        ));
    }

    if content[..content.len().min(8192)].contains(&0) {
        return Some(j(
            200,
            json!({
                "path": abs_path, "is_binary": true,
                "size": content.len(), "ext": ext,
                "source": "git",
            }),
        ));
    }

    let mut text = String::from_utf8_lossy(&content).into_owned();
    let is_md = matches!(ext.as_str(), ".md" | ".markdown" | ".mdx");
    let is_csv = matches!(ext.as_str(), ".csv" | ".tsv");
    let is_html = matches!(ext.as_str(), ".html" | ".htm");
    let (truncated, total_chars) = cap_text(&mut text, is_csv);
    Some(j(
        200,
        json!({
            "path": abs_path, "content": text,
            "truncated": truncated, "total_chars": total_chars,
            "is_markdown": is_md, "is_csv": is_csv, "is_html": is_html,
            "source": "git",
        }),
    ))
}

/// Python's writable-extension allowlist for PUT /api/file (py:67909-67918).
/// Entries like ".env"/".gitignore" are reachable only as real suffixes
/// ("foo.env") — a FILE named ".env" has no suffix and passes the
/// extensionless branch, exactly as in python.
/// Formats that are bytes, never text: a text save over one would corrupt it.
/// Every other file may be saved as text from the viewer (owner, 2026-10-26:
/// "make sure we have a file editor for every file, i cannot edit html
/// files"), unless the file on disk is itself not text (`existing_is_text`),
/// which catches a binary under an extension this list does not name.
const TEXT_UNWRITABLE_EXTS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".ico", ".icns", ".tif", ".tiff", ".heic", ".avif",
    ".pdf", ".zip", ".gz", ".tgz", ".bz2", ".xz", ".7z", ".rar", ".tar", ".dmg", ".iso", ".pkg",
    ".mp3", ".mp4", ".m4a", ".m4v", ".mov", ".wav", ".flac", ".ogg", ".webm", ".mkv", ".avi", ".aac",
    ".woff", ".woff2", ".ttf", ".otf", ".eot",
    ".exe", ".dll", ".so", ".dylib", ".a", ".o", ".class", ".jar", ".wasm", ".pyc", ".node", ".bin",
    ".sqlite", ".sqlite3", ".db", ".parquet", ".arrow", ".npy", ".pt", ".onnx", ".safetensors",
    ".xlsx", ".xls", ".docx", ".doc", ".pptx", ".ppt", ".odt", ".ods", ".key", ".numbers", ".pages",
    ".epub", ".mobi", ".psd", ".sketch", ".fig",
];

/// Whether the file already at `p` reads as text (UTF-8, no NUL in its first
/// 64 KB). A missing file is a new one and counts as text.
fn existing_is_text(p: &std::path::Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(p) else { return true };
    let mut buf = vec![0u8; 65536];
    let n = f.read(&mut buf).unwrap_or(0);
    let head = &buf[..n];
    if head.contains(&0) {
        return false;
    }
    // A multi-byte character cut at the 64 KB edge is still text.
    match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    }
}

async fn put_file(req: Request) -> Response {
    let who = super::versions::actor(req.headers());
    let bytes = match axum::body::to_bytes(req.into_body(), usize::MAX).await {
        Ok(b) => b,
        Err(e) => return j(500, json!({"error": e.to_string()})),
    };
    let body = match parse_body(&bytes) {
        Ok(v) => v,
        Err(e) => return j(500, json!({"error": e})),
    };
    let fpath = body.get("path").and_then(|v| v.as_str()).unwrap_or("");
    if fpath.is_empty() {
        return j(400, json!({"error": "missing path"}));
    }
    let p = expanduser(fpath);
    if !p.is_absolute() {
        return j(400, json!({"error": "absolute path required"}));
    }
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    let ext = py_suffix(&p);
    // A spreadsheet saved from the viewer arrives as bytes (content_base64);
    // only formats on BINARY_WRITABLE_EXTS may be written that way.
    let binary = body.get("content_base64").and_then(|v| v.as_str());
    if binary.is_some() {
        if !BINARY_WRITABLE_EXTS.contains(&ext.as_str()) && !crate::api::tools::writable_exts().contains(&ext) {
            return j(
                400,
                json!({"error": format!("binary content not writable for: {ext}")}),
            );
        }
    } else if TEXT_UNWRITABLE_EXTS.contains(&ext.as_str()) || !existing_is_text(&p) {
        tracing::info!(path = %p.display(), ext = %ext, verdict = "file_text_write_refused_binary",
            measured = true, n_considered = 1, "text save refused: the file is binary");
        return j(
            400,
            json!({"error": format!("file type not writable: {}", if ext.is_empty() { "binary file".to_string() } else { ext.clone() })}),
        );
    }
    // Code-execution-vector writes are refused even when extensionless
    // (shell rc files, launch agents, git hooks) — py:67924.
    if is_dangerous_write(&p) {
        return j(
            403,
            json!({"error": "refused: writing this file could execute code"}),
        );
    }
    if let Some(parent) = p.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return io_fail(&e);
        }
    }
    // A save based on an older copy must not overwrite a newer one. The
    // viewer sends the ETag it loaded the file with (the same mtime+size ETag
    // GET /api/file/raw serves); a worker that rewrote the file since gets its
    // version kept and the viewer a 409 to reload from.
    // A NEW file must not land on an existing one. A scratchpad note is named
    // by the second it was started, and two notes started in the same second
    // (phone and desktop, two tabs) were both saved to that name, the second
    // silently replacing the first (2026-10-16, "scratchpad is dropping data").
    if body.get("create_only").and_then(Value::as_bool) == Some(true) && p.exists() {
        tracing::warn!(target: "amux::file", path = %pystr(&p), measured = true, n_considered = 1,
            verdict = "file_create_exists", "new-file save refused: that path already exists");
        return j(409, json!({"error": "a file with that name already exists", "code": "file_exists"}));
    }
    if let Some(want) = body.get("expected_etag").and_then(|v| v.as_str()) {
        if let Some(have) = current_etag(&p) {
            if have != want {
                tracing::warn!(target: "amux::file", path = %pystr(&p), expected = want, current = %have,
                    measured = true, n_considered = 1, verdict = "file_save_conflict",
                    "file save refused: the file changed on disk since it was opened");
                return j(
                    409,
                    json!({"error": "file changed on disk since it was opened; reload to see the current version",
                           "code": "file_changed", "current_etag": have}),
                );
            }
        }
    }
    // Keep what is on disk before replacing it (docs/design/universal-versioning.md).
    super::versions::record_pre_image(&p);
    let written = match binary {
        Some(b64) => match base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
            Ok(bytes) => write_atomic(&p, &bytes),
            Err(e) => return j(400, json!({"error": format!("content_base64 is not base64: {e}")})),
        },
        None => {
            // Atomic like the binary path: std::fs::write truncates then writes,
            // so a reader could get a half-written file (draw-tab.spec.ts:777 read
            // Draw's recents mid-save and failed to parse it, rust run 38993495666).
            let content = body.get("content").and_then(|v| v.as_str()).unwrap_or("");
            write_atomic(&p, content.as_bytes())
        }
    };
    match written {
        Ok(()) => {
            let version = super::versions::record_file(&p, &who, "viewer", None);
            j(
                200,
                json!({"ok": true, "path": pystr(&p), "etag": current_etag(&p).unwrap_or_default(),
                       "version_id": version.as_ref().map(|v| v.id), "version_seq": version.as_ref().map(|v| v.seq),
                       "version_new": version.as_ref().map(|v| v.new)}),
            )
        }
        Err(e) => io_fail(&e),
    }
}

/// Formats the viewer may write as bytes. Kept separate from TEXT_UNWRITABLE_EXTS:
/// those are text the editor round-trips as a string. An installed outside
/// app's browser build adds the extensions it saves (api/tools.rs).
const BINARY_WRITABLE_EXTS: &[&str] = &[".xlsx"];

/// The same ETag GET /api/file/raw serves for this path, or None when absent.
/// The file's version, for a save to say which one it edited. mtime+size alone
/// cannot tell two saves in the same second of the same length apart, which
/// two people editing one note do (owner, 2026-10-29: "proper collision
/// reconciliation ... for multiple users in a workspace"), so a text-sized
/// file adds a hash of its bytes.
pub(crate) fn current_etag(p: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(p).ok().filter(|m| m.is_file())?;
    if meta.len() <= 4 * 1024 * 1024 {
        if let Ok(bytes) = std::fs::read(p) {
            use sha2::Digest;
            let h = sha2::Sha256::digest(&bytes);
            return Some(format!("\"{}-{}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}\"", mtime_secs(&meta), meta.len(), h[0], h[1], h[2], h[3], h[4], h[5]));
        }
    }
    Some(format!("\"{}-{}\"", mtime_secs(&meta), meta.len()))
}

/// Write via a sibling temp file and rename, so a reader (or a worker opening
/// the workbook) never sees a half-written spreadsheet.
fn write_atomic(p: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let tmp = p.with_file_name(format!(".{name}.amux-save-{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, p).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

// ---------------------------------------------------------------------------
// GET /api/file/vtt — SRT → WebVTT for <track> elements (py:67858-67877)
// ---------------------------------------------------------------------------

/// GET /api/file/xlsx?path=... — parse a spreadsheet (.xlsx/.xls/.ods) and return
/// its sheets as JSON rows, so the Files viewer renders it as a table instead of
/// forcing a download (AMUX-3343). Caps sheets/rows/cols/cell-length so a huge
/// workbook cannot blow the payload; `truncated` says when a cap was hit. Parsing
/// is blocking IO, so it runs on a blocking thread.
async fn xlsx(req: Request) -> Response {
    use calamine::{open_workbook_auto, DataType, Reader};
    if req.method() != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    let p = match qpath(&qs) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    if !std::fs::metadata(&p).map(|m| m.is_file()).unwrap_or(false) {
        return j(404, json!({"error": "file not found"}));
    }
    const MAX_SHEETS: usize = 30;
    const MAX_ROWS: usize = 1000;
    const MAX_COLS: usize = 60;
    const MAX_CELL: usize = 500;
    let parsed = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
        let mut wb = open_workbook_auto(&p).map_err(|e| e.to_string())?;
        let names = wb.sheet_names().to_owned();
        let mut truncated = names.len() > MAX_SHEETS;
        let mut sheets = Vec::new();
        for name in names.into_iter().take(MAX_SHEETS) {
            let range = match wb.worksheet_range(&name) {
                Ok(r) => r,
                Err(_) => continue,
            };
            if range.rows().count() > MAX_ROWS {
                truncated = true;
            }
            let mut rows = Vec::new();
            for row in range.rows().take(MAX_ROWS) {
                if row.len() > MAX_COLS {
                    truncated = true;
                }
                let cells: Vec<String> = row
                    .iter()
                    .take(MAX_COLS)
                    .map(|c| {
                        let s = if c.is_empty() {
                            String::new()
                        } else {
                            c.to_string()
                        };
                        if s.chars().count() > MAX_CELL {
                            s.chars().take(MAX_CELL).collect::<String>() + "…"
                        } else {
                            s
                        }
                    })
                    .collect();
                rows.push(cells);
            }
            sheets.push(json!({ "name": name, "rows": rows }));
        }
        Ok(json!({ "sheets": sheets, "truncated": truncated }))
    })
    .await;
    match parsed {
        Ok(Ok(v)) => j(200, v),
        Ok(Err(e)) => j(
            422,
            json!({"error": format!("could not parse spreadsheet: {e}")}),
        ),
        Err(e) => j(500, json!({"error": format!("parse task failed: {e}")})),
    }
}

async fn vtt(method: Method, RawQuery(q): RawQuery) -> Response {
    if method != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(q.as_deref().unwrap_or(""));
    let srt_p = qs_get(&qs, "path").unwrap_or("");
    if srt_p.is_empty() {
        return j(400, json!({"error": "missing path"}));
    }
    let srt_file = expanduser(srt_p);
    if !is_path_allowed(&srt_file) {
        return j(403, json!({"error": "access denied"}));
    }
    let raw = match std::fs::metadata(&srt_file) {
        Ok(m) if m.is_file() => std::fs::read(&srt_file),
        _ => return j(404, json!({"error": "not found"})),
    };
    let raw = match raw {
        Ok(b) => b,
        Err(e) => return io_fail(&e),
    };
    let srt_text = String::from_utf8_lossy(&raw);
    static TS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = TS.get_or_init(|| {
        regex::Regex::new(r"(\d{2}:\d{2}:\d{2}),(\d{3})").expect("vtt timestamp regex")
    });
    let body = format!("WEBVTT\n\n{}", re.replace_all(&srt_text, "$1.$2"));
    (
        StatusCode::OK,
        [
            ("content-type", "text/vtt; charset=utf-8"),
            ("cache-control", "no-store"),
        ],
        body,
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// GET /api/file/raw — range streaming (py:68069-68140)
// ---------------------------------------------------------------------------

/// The union MIME table of the raw endpoint. Extended beyond python's
/// media-only table (py:68082-68093) with TEXT_MIMES so renderable files serve
/// with a real content-type instead of octet-stream (amax-gtm, 2026-08-13);
/// octet-stream stays the fallback for genuine binaries only.
fn raw_mime(ext: &str) -> &'static str {
    mime_of(IMAGE_MIMES, ext)
        .or_else(|| mime_of(PDF_MIME, ext))
        .or_else(|| mime_of(VIDEO_MIMES, ext))
        .or_else(|| mime_of(AUDIO_MIMES, ext))
        .or_else(|| mime_of(TEXT_MIMES, ext))
        .unwrap_or("application/octet-stream")
}

/// Stream `length` bytes of `path` from `start` in 1MB chunks. Player aborts
/// (seeks, quality probes, teardown) just end the stream quietly — python's
/// `_stream_file_body` contract.
pub(crate) fn stream_file(path: PathBuf, start: u64, length: u64) -> Body {
    struct St {
        path: PathBuf,
        start: u64,
        remaining: u64,
        file: Option<tokio::fs::File>,
    }
    let init = St {
        path,
        start,
        remaining: length,
        file: None,
    };
    let stream = futures::stream::unfold(init, |mut st| async move {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        if st.remaining == 0 {
            return None;
        }
        if st.file.is_none() {
            let mut f = tokio::fs::File::open(&st.path).await.ok()?;
            f.seek(std::io::SeekFrom::Start(st.start)).await.ok()?;
            st.file = Some(f);
        }
        let want = st.remaining.min(1 << 20) as usize;
        let mut buf = vec![0u8; want];
        match st
            .file
            .as_mut()
            .expect("file opened above")
            .read(&mut buf)
            .await
        {
            Ok(0) | Err(_) => None, // early EOF / client teardown: end quietly
            Ok(n) => {
                buf.truncate(n);
                st.remaining -= n as u64;
                Some((Ok::<_, std::io::Error>(Bytes::from(buf)), st))
            }
        }
    });
    // Compression may poll again after EOF while flushing its encoder. Unfold
    // panics on that second poll unless fused (aborted gzip upload downloads).
    Body::from_stream(futures::StreamExt::fuse(stream))
}

/// `GET /api/file/raw-path/<absolute path>`: the same bytes as `raw?path=`,
/// addressed by PATH so a document's relative links resolve.
///
/// The dashboard previews an HTML file in a sandboxed `srcdoc` iframe with
/// `<base href="/api/file/raw-path/<its dir>/">`. Without a path-shaped URL a
/// relative link ("page2.html", "img/x.png") resolved against the DASHBOARD's
/// URL instead: on sandbox.amux.io it landed on the sign-in page, locally on
/// the SPA (owner, /home/amux/lakeshore/index.html, 2026-10-07). Everything `raw`
/// enforces still applies: this rewrites the request and calls it.
///
/// HTML answers carry `Content-Security-Policy: sandbox ...`, so a page opened
/// from here, even in a top-level tab, runs as an opaque origin and cannot act
/// as the signed-in user on the amux origin.
/// %XX-decode a URL path segment. Unlike a query, a path keeps '+' literal.
fn pct_decode_path(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// %XX-encode everything but unreserved bytes, so `parse_qs` (which turns '+'
/// into a space) gives back exactly this string.
fn pct_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for &c in s.as_bytes() {
        if c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
    }
    out
}

async fn raw_path(req: Request) -> Response {
    let rest = req
        .uri()
        .path()
        .split_once("/raw-path/")
        .map(|(_, r)| r.to_string())
        .unwrap_or_default();
    let decoded = pct_decode_path(&rest);
    let abs = format!("/{}", decoded.trim_start_matches('/'));
    let enc = pct_encode_query(&abs);
    let (mut parts, body) = req.into_parts();
    let uri = format!("/api/file/raw?path={enc}");
    parts.uri = match uri.parse() {
        Ok(u) => u,
        Err(_) => return j(400, json!({"error": "bad path"})),
    };
    let mut resp = raw(Request::from_parts(parts, body)).await;
    let is_html = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/html"));
    if is_html {
        resp.headers_mut().insert(
            axum::http::header::CONTENT_SECURITY_POLICY,
            axum::http::HeaderValue::from_static("sandbox allow-scripts allow-popups allow-forms allow-popups-to-escape-sandbox"),
        );
    }
    resp
}

/// GET one file exactly as `/api/file/raw` does (MIME, ETag, Range, inline or
/// download), for a caller that has already decided the path may be served
/// (public file links, static_files/public_links.rs).
pub(crate) async fn serve_file(path: &Path, headers: &axum::http::HeaderMap) -> Response {
    let uri = format!("/api/file/raw?path={}", pct_encode_query(&path.to_string_lossy()));
    let mut b = Request::builder().method(Method::GET).uri(uri);
    for k in ["range", "if-none-match", "if-range"] {
        if let Some(v) = headers.get(k) {
            b = b.header(k, v);
        }
    }
    match b.body(Body::empty()) {
        Ok(req) => raw(req).await,
        Err(_) => (StatusCode::BAD_REQUEST, "bad path").into_response(),
    }
}

pub(crate) async fn raw(req: Request) -> Response {
    if req.method() != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    let p = match qpath(&qs) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    let meta = match std::fs::metadata(&p) {
        Ok(m) if m.is_file() => m,
        _ => return j(404, json!({"error": "file not found"})),
    };
    let mime = raw_mime(&py_suffix(&p));
    let file_size = meta.len();
    // ETag from mtime+size (py:68097), plus a content hash for a text-sized
    // file — If-None-Match short-circuits to 304. The same value a save checks
    // (current_etag): the spreadsheet and Draw editors save with this header.
    let etag = current_etag(&p).unwrap_or_else(|| format!("\"{}-{}\"", mtime_secs(&meta), file_size));
    if req
        .headers()
        .get("if-none-match")
        .and_then(|v| v.to_str().ok())
        == Some(etag.as_str())
    {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
            .expect("static 304");
    }
    // A client revalidating a copy it holds of an older version: the file
    // changed under an open viewer. Logged so a stale-copy report can be
    // checked against whether the browser asked at all.
    if req.headers().contains_key("if-none-match") {
        tracing::info!(path = %p.display(), measured = true, n_considered = 1, verdict = "file_raw_changed_since_cached",
            "a file was revalidated by a client holding an older version; the new version was sent");
    }
    // Render in place for anything the browser can display; force download only
    // for true binaries — or when ?download=1 is explicitly requested. Before
    // this, everything except video/audio got `attachment`, so an HTML report,
    // image, or PDF served by amux DOWNLOADED instead of rendering and the page
    // stayed about:blank (amax-gtm, 2026-08-13).
    let kind = mime.split('/').next().unwrap_or("");
    let force_dl = matches!(qs_get(&qs, "download").unwrap_or(""), "1" | "true" | "yes");
    let renderable = matches!(kind, "video" | "audio" | "image" | "text")
        || mime == "application/pdf"
        || mime.starts_with("application/json");
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let range_header = req
        .headers()
        .get("range")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    // Content-Disposition is a DOWNLOAD directive — emit it ONLY to force a
    // download (attachment). For an inline render we send NO disposition at all:
    // a `Content-Disposition` header (even `inline`, even one that only carries a
    // filename=) sends Chrome-over-CDP down a download path on navigation, which
    // commits the tab to a download and leaves it documentless — body null,
    // ready_state stuck "loading", Page.captureScreenshot times out (amux-gtm,
    // 2026-08-13, verified: same bytes render over file:// but not via this route
    // until the header was dropped). With no disposition present the browser
    // chooses render-vs-download from Content-Type alone, which is exactly what a
    // renderable type wants. Streamable media stays inline the same way (py:68103
    // wanted inline so iOS Safari streams a 3GB video instead of downloading it).
    let mut common: Vec<(&str, String)> = vec![
        ("content-type", mime.to_string()),
        ("accept-ranges", "bytes".to_string()),
        ("etag", etag),
        // REVALIDATE EVERY TIME, never `immutable`. This URL is keyed by PATH,
        // and the file at a path changes: `max-age=3600, immutable` let the
        // browser reuse an hour-old copy without asking, so a regenerated HTML
        // page reopened in the file viewer kept showing its first version
        // (owner, 2026-12-01, a design page rewritten four times in 70
        // minutes). The ETag above makes the revalidation a 304 when nothing
        // changed, so an unchanged video or image costs one round trip.
        ("cache-control", "private, no-cache".to_string()),
    ];
    if force_dl || !renderable {
        common.push((
            "content-disposition",
            format!("attachment; filename=\"{name}\""),
        ));
    }
    if !range_header.is_empty() {
        // Python `re.match(r'bytes=(\d*)-(\d*)')`: absent groups default to
        // 0 / EOF; an UNPARSABLE Range still answers 206 over the full file
        // (m is None → the same defaults). Suffix ranges ("bytes=-500") are
        // therefore full-file-from-0 — python's (non-RFC) behavior, kept.
        static RANGE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re =
            RANGE_RE.get_or_init(|| regex::Regex::new(r"^bytes=(\d*)-(\d*)").expect("range regex"));
        let (mut start, mut end): (i128, i128) = (0, file_size as i128 - 1);
        if let Some(c) = re.captures(&range_header) {
            if let Ok(v) = c[1].parse::<i128>() {
                start = v;
            }
            if let Ok(v) = c[2].parse::<i128>() {
                end = v;
            }
        }
        end = end.min(file_size as i128 - 1);
        let length = (end - start + 1).max(0) as u64;
        let mut b = Response::builder().status(StatusCode::PARTIAL_CONTENT);
        for (k, v) in common {
            b = b.header(k, v);
        }
        b.header("content-range", format!("bytes {start}-{end}/{file_size}"))
            .header("content-length", length.to_string())
            .body(stream_file(p, start.max(0) as u64, length))
            .expect("206 response")
    } else {
        // Non-range full-file. Serve small files IN-MEMORY rather than streamed:
        // a streamed Body::from_stream over HTTP/2 leaves Chrome-over-CDP
        // navigation stuck at ready_state="loading" — the body commits but never
        // signals completion, so captureScreenshot times out at 30s and the tab
        // renders nothing (amux-gtm, 2026-08-13: the identical bytes render over
        // `python -m http.server` and via the dashboard's own in-memory responses,
        // and fail ONLY on this streamed route; header delta ruled out). Large
        // files (media fetched WITHOUT a Range) stay streamed so a 3GB video is
        // never read into RAM — players always send a Range and take the 206 path
        // above, so they never reach here.
        const INMEM_MAX: u64 = 16 * 1024 * 1024;
        let mut b = Response::builder().status(StatusCode::OK);
        for (k, v) in common {
            b = b.header(k, v);
        }
        b = b.header("content-length", file_size.to_string());
        if file_size <= INMEM_MAX {
            match std::fs::read(&p) {
                Ok(bytes) => b.body(Body::from(bytes)).expect("200 response"),
                Err(e) => io_fail(&e),
            }
        } else {
            b.body(stream_file(p, 0, file_size)).expect("200 response")
        }
    }
}

// ---------------------------------------------------------------------------
// ffmpeg plumbing shared by prepare + transcode
// ---------------------------------------------------------------------------

/// Absolute candidates FIRST — launchd has no shell PATH, so a bare `which`
/// lookup reports ffmpeg missing on the machine it is installed on — then a
/// $PATH scan for everything else.
pub(crate) fn find_bin(name: &str) -> Option<PathBuf> {
    for d in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/opt/local/bin",
    ] {
        let c = Path::new(d).join(name);
        if c.is_file() {
            return Some(c);
        }
    }
    for d in std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|s| !s.is_empty())
    {
        let c = Path::new(d).join(name);
        if c.is_file() {
            return Some(c);
        }
    }
    None
}

/// Best-effort free-disk probe via `df -Pk` (std has no statvfs; python wraps
/// its check in try/except the same way — a probe failure skips the check,
/// never fails the request).
fn disk_free_bytes(path: &Path) -> Option<u64> {
    let df = ["/bin/df", "/usr/bin/df"]
        .iter()
        .find(|c| Path::new(c).is_file())?;
    let out = std::process::Command::new(df)
        .arg("-Pk")
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let last = text.lines().last()?;
    let avail_kb: u64 = last.split_whitespace().nth(3)?.parse().ok()?;
    Some(avail_kb * 1024)
}

/// `ffprobe` one file → (duration_secs, vcodec, acodec). Any failure is
/// (0.0, "", "") — python's try/except pass.
async fn probe_media(ffprobe: &Path, src: &Path) -> (f64, String, String) {
    let ran = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        tokio::process::Command::new(ffprobe)
            .args([
                "-v",
                "quiet",
                "-show_entries",
                "format=duration:stream=codec_type,codec_name",
                "-of",
                "json",
            ])
            .arg(src)
            .output(),
    )
    .await;
    let Ok(Ok(out)) = ran else {
        return (0.0, String::new(), String::new());
    };
    let info: Value = serde_json::from_slice(&out.stdout).unwrap_or(json!({}));
    let dur = info["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse().ok())
        .unwrap_or(0.0);
    let mut vcodec = String::new();
    let mut acodec = String::new();
    for s in info["streams"]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or(&[])
    {
        let codec = s["codec_name"].as_str().unwrap_or("").to_string();
        match s["codec_type"].as_str() {
            Some("video") if vcodec.is_empty() => vcodec = codec,
            Some("audio") if acodec.is_empty() => acodec = codec,
            _ => {}
        }
    }
    (dur, vcodec, acodec)
}

// ---------------------------------------------------------------------------
// GET /api/file/prepare — background remux to a SEEKABLE on-disk MP4
// (py:68146-68186; job body py:64543-64607). iOS AVPlayer never starts on the
// live /transcode pipe (no Content-Length, no ranges); the prepared copy
// streams through /api/file/raw instead.
// ---------------------------------------------------------------------------

/// ~/.amux/media-cache, python's hardcoded location — env-overridable here
/// (config, not constant) and test-overridable for hermeticity.
fn media_cache_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(d) = tests::MEDIA_CACHE_OVERRIDE
        .lock()
        .expect("cache override")
        .clone()
    {
        return d;
    }
    if let Ok(v) = std::env::var("AMUX_MEDIA_CACHE_DIR") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".amux/media-cache")
}

/// Python's cache key, byte-identical: sha1("{path}|{mtime}|{size}")[:24]
/// (py:68158) — existing prepared copies must keep being found.
fn media_key(p: &Path, meta: &std::fs::Metadata) -> String {
    let mut h = sha1::Sha1::new();
    h.update(format!("{}|{}|{}", pystr(p), mtime_secs(meta), meta.len()).as_bytes());
    hex::encode(h.finalize())[..24].to_string()
}

/// A 'running' row whose heartbeat is older than this is an orphan (the
/// server restarted mid-job, or the job task died). ffmpeg's `-progress`
/// ticks land ~1/s while a job is alive, so 60s of silence discriminates
/// dead from slow.
const JOB_STALE_S: i64 = 60;

#[derive(Debug, Clone)]
struct JobRow {
    status: String,
    progress: f64,
    error: String,
    updated_at: i64,
}

/// The poll decision, PURE so the restart/orphan logic is testable without
/// ffmpeg. The claim-write re-applies the same predicate transactionally.
#[derive(Debug, PartialEq)]
enum PrepDecision {
    Ready,
    Progress(f64),
    /// Error is reported ONCE and the row cleared so the next poll retries
    /// (python pops the job dict entry the same way, py:68166).
    ErrorOnce(String),
    StartNew,
}

fn prep_decision(row: Option<&JobRow>, out_exists: bool, now: i64) -> PrepDecision {
    match row {
        Some(r) if r.status == "error" => PrepDecision::ErrorOnce(r.error.clone()),
        Some(r) if r.status == "done" => {
            if out_exists {
                PrepDecision::Ready
            } else {
                // Durable 'done' pointing at a pruned/lost file must not
                // answer ready forever — restart honestly.
                PrepDecision::StartNew
            }
        }
        Some(r) if r.status == "running" => {
            if now - r.updated_at > JOB_STALE_S {
                PrepDecision::StartNew // orphan: heartbeat ceased
            } else {
                PrepDecision::Progress((r.progress * 10.0).round() / 10.0)
            }
        }
        Some(_) => PrepDecision::StartNew, // unknown status: treat as orphan
        None => {
            if out_exists {
                PrepDecision::Ready
            } else {
                PrepDecision::StartNew
            }
        }
    }
}

fn read_job(state: &AppState, key: &str) -> Option<JobRow> {
    let conn = state.store.read().ok()?;
    conn.query_row(
        "SELECT status, progress, error, updated_at FROM _amux_media_jobs WHERE key = ?1",
        [key],
        |r| {
            Ok(JobRow {
                status: r.get(0)?,
                progress: r.get(1)?,
                error: r.get(2)?,
                updated_at: r.get(3)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

/// Job-table writes report `applied: false` on purpose: the table is POLLED
/// by /api/file/prepare, not event-synced, and a per-second progress tick
/// bumping the fleet-wide revision would wake every SSE client for the
/// duration of an encode.
async fn job_write(
    state: &AppState,
    f: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<()> + Send + 'static,
) {
    let res = state
        .store
        .write_async(move |conn| {
            f(conn)?;
            Ok(WriteOutcome {
                applied: false,
                events: vec![],
            })
        })
        .await;
    if let Err(e) = res {
        tracing::warn!("media job write failed: {e}");
    }
}

async fn prepare(State(state): State<AppState>, req: Request) -> Response {
    if req.method() != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    let p = match qpath(&qs) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    let meta = match std::fs::metadata(&p) {
        Ok(m) if m.is_file() => m,
        _ => return j(404, json!({"error": "file not found"})),
    };
    // prepare is a VIDEO remux-for-iOS path. Feeding it a non-video (xlsx, pdf,
    // zip, docx) sent it straight to ffmpeg, which failed with "Invalid data
    // found when processing input" — a parse error that reads like a corrupt
    // file rather than "this type can't be prepared" (amax-gtm, 2026-08-13).
    // Gate on real video extensions and answer honestly for everything else.
    // The WARN is the log signal (two-fixes rule): the next time prepare is
    // called on a type it can never handle, a log sweep / /api/logs sees it
    // instead of an opaque ffmpeg exit code.
    let ext = py_suffix(&p);
    if mime_of(VIDEO_MIMES, &ext).is_none() {
        tracing::warn!(
            "[media-prep] prepare called on non-video {} (ext '{}') — unsupported, not sent to ffmpeg",
            pystr(&p), ext
        );
        return j(
            200,
            json!({
                "ready": false,
                "reason": "unsupported type",
                "detail": format!(
                    "prepare only remuxes video; '{ext}' cannot be prepared. \
                     View it directly via /api/file/raw."
                ),
                "ext": ext,
            }),
        );
    }
    let Some(ffmpeg) = find_bin("ffmpeg") else {
        return j(500, json!({"error": "ffmpeg not installed"}));
    };
    let key = media_key(&p, &meta);
    let out = media_cache_dir().join(format!("{key}.mp4"));

    let now = chrono::Utc::now().timestamp();
    match prep_decision(read_job(&state, &key).as_ref(), out.exists(), now) {
        PrepDecision::Ready => j(200, json!({"ready": true, "cached_path": pystr(&out)})),
        PrepDecision::Progress(pr) => j(200, json!({"ready": false, "progress": pr})),
        PrepDecision::ErrorOnce(e) => {
            let k = key.clone();
            job_write(&state, move |conn| {
                conn.execute("DELETE FROM _amux_media_jobs WHERE key = ?1", [&k])?;
                Ok(())
            })
            .await;
            j(200, json!({"ready": false, "error": e}))
        }
        PrepDecision::StartNew => {
            // A remux lands at roughly input size — need that free, plus
            // slack (py:68177). Probe failure skips the check, like python's
            // try/except.
            let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
            if let Some(free) = disk_free_bytes(&home) {
                if free < meta.len() + meta.len() / 5 {
                    return j(
                        507,
                        json!({"error": "not enough free disk for prepared copy"}),
                    );
                }
            }
            // Claim atomically on the writer thread: the same staleness
            // predicate as prep_decision, re-checked transactionally so two
            // concurrent polls spawn one job (python's _media_prep_lock).
            let claimed = Arc::new(AtomicBool::new(false));
            // The claim's created_at is its generation: the job's progress,
            // done and error writes require it, so a job whose row a newer
            // claim took over (stale after JOB_STALE_S) cannot overwrite that
            // run (implicit state machines inventory 2026-10-31, tier 5).
            let generation = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
            let g2 = generation.clone();
            let (c2, k2) = (claimed.clone(), key.clone());
            let (src_s, out_s) = (pystr(&p), pystr(&out));
            state
                .store
                .write_async(move |conn| {
                    let existing: Option<(String, i64)> = conn
                        .query_row(
                            "SELECT status, updated_at FROM _amux_media_jobs WHERE key = ?1",
                            [&k2],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?;
                    let now = chrono::Utc::now().timestamp();
                    let take = match existing {
                        None => true,
                        Some((st, up)) => st != "running" || now - up > JOB_STALE_S,
                    };
                    if take {
                        conn.execute("DELETE FROM _amux_media_jobs WHERE key = ?1", [&k2])?;
                        conn.execute(
                            "INSERT INTO _amux_media_jobs \
                             (key, src_path, out_path, status, progress, error, created_at, updated_at) \
                             VALUES (?1, ?2, ?3, 'running', 0, '', ?4, ?4)",
                            rusqlite::params![k2, src_s, out_s, now],
                        )?;
                        c2.store(true, Ordering::SeqCst);
                        g2.store(now, Ordering::SeqCst);
                    }
                    Ok(WriteOutcome { applied: false, events: vec![] })
                })
                .await
                .ok();
            if !claimed.load(Ordering::SeqCst) {
                // Someone else claimed between our read and write.
                return j(200, json!({"ready": false, "progress": 0.0}));
            }
            tokio::spawn(run_prepare(state.clone(), ffmpeg, p, out, key, generation.load(Ordering::SeqCst)));
            j(
                200,
                json!({"ready": false, "progress": 0.0, "started": true}),
            )
        }
    }
}

/// The remux job (python `_media_prepare_job`, py:64543): stream-copy when
/// codecs are iOS-playable (HEVC needs the hvc1 tag or AVPlayer rejects it),
/// else transcode via the videotoolbox hardware encoder — python pins the
/// same macOS-specific encoder; parity kept deliberately.
async fn run_prepare(state: AppState, ffmpeg: PathBuf, src: PathBuf, out: PathBuf, key: String, generation: i64) {
    let src_name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Per-attempt tmp name (pid-tagged): an ffmpeg orphaned by a previous
    // server process may still be writing ITS tmp; unique names keep a
    // restarted job from colliding with it.
    let tmp = out.with_file_name(format!(
        "{}.{}.part.mp4",
        out.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id()
    ));
    match do_prepare(&state, &ffmpeg, &src, &out, &tmp, &key, generation).await {
        Ok(()) => {
            let sz = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            tracing::info!(
                "[media-prep] {src_name} → {} ready ({sz} bytes)",
                out.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
        }
        Err(e) => {
            let msg: String = e.chars().take(300).collect(); // python str(e)[:300]
            tracing::warn!("[media-prep] {src_name} FAILED: {msg}");
            let k = key.clone();
            job_write(&state, move |conn| {
                conn.execute(
                    "UPDATE _amux_media_jobs SET status='error', error=?2, updated_at=?3 \
                     WHERE key = ?1 AND created_at = ?4",
                    rusqlite::params![k, msg, chrono::Utc::now().timestamp(), generation],
                )?;
                Ok(())
            })
            .await;
            let _ = tokio::fs::remove_file(&tmp).await;
        }
    }
}

async fn do_prepare(
    state: &AppState,
    ffmpeg: &Path,
    src: &Path,
    out: &Path,
    tmp: &Path,
    key: &str,
    generation: i64,
) -> Result<(), String> {
    let cache = out.parent().ok_or("cache dir has no parent")?;
    std::fs::create_dir_all(cache).map_err(|e| e.to_string())?;
    prune_cache(cache);

    let (dur, vcodec, acodec) = match find_bin("ffprobe") {
        Some(fp) => probe_media(&fp, src).await,
        None => (0.0, String::new(), String::new()),
    };
    let vcopy = matches!(vcodec.as_str(), "h264" | "hevc");
    let acopy = matches!(acodec.as_str(), "aac" | "mp3");
    let mut cmd = tokio::process::Command::new(ffmpeg);
    cmd.arg("-y")
        .arg("-i")
        .arg(src)
        .args(["-map", "0:v:0", "-map", "0:a:0?"]);
    cmd.args(["-c:v", if vcopy { "copy" } else { "h264_videotoolbox" }]);
    if vcopy && vcodec == "hevc" {
        cmd.args(["-tag:v", "hvc1"]);
    }
    if !vcopy {
        cmd.args(["-b:v", "6000k"]);
    }
    cmd.args(["-c:a", if acopy { "copy" } else { "aac" }]);
    if !acopy {
        cmd.args(["-b:a", "192k", "-ac", "2"]);
    }
    cmd.args([
        "-movflags",
        "+faststart",
        "-f",
        "mp4",
        "-progress",
        "pipe:1",
        "-nostats",
        "-loglevel",
        "error",
    ])
    .arg(tmp);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    tracing::info!(
        "[media-prep] {}: v={vcodec}{} a={acodec}{}",
        src.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        if vcopy { "(copy)" } else { "→h264" },
        if acopy { "(copy)" } else { "→aac" },
    );
    let mut child = cmd.spawn().map_err(|e| format!("ffmpeg spawn: {e}"))?;
    if let Some(pid) = child.id() {
        let k = key.to_string();
        job_write(state, move |conn| {
            conn.execute(
                "UPDATE _amux_media_jobs SET pid=?2, updated_at=?3 WHERE key = ?1",
                rusqlite::params![k, pid as i64, chrono::Utc::now().timestamp()],
            )?;
            Ok(())
        })
        .await;
    }
    // Drain stderr concurrently so a chatty error can never fill the pipe
    // and wedge ffmpeg.
    let stderr = child.stderr.take();
    let err_task = tokio::spawn(async move {
        let mut buf = String::new();
        if let Some(mut e) = stderr {
            use tokio::io::AsyncReadExt;
            let _ = e.read_to_string(&mut buf).await;
        }
        buf
    });
    // Every `out_time_us=` tick is ALSO the heartbeat: progress may stay 0
    // when the probe found no duration, but updated_at must keep moving or
    // the poll declares this job an orphan.
    let stdout = child.stdout.take().ok_or("ffmpeg stdout not piped")?;
    let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(stdout));
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(us) = line.strip_prefix("out_time_us=") {
            let progress = match (us.parse::<f64>(), dur > 0.0) {
                // Caps at 99 — the faststart moov-relocation pass runs after.
                (Ok(us), true) => (us / 1e6 / dur * 100.0).min(99.0),
                _ => -1.0,
            };
            let k = key.to_string();
            job_write(state, move |conn| {
                if progress >= 0.0 {
                    conn.execute(
                        "UPDATE _amux_media_jobs SET progress=?2, updated_at=?3 WHERE key = ?1 AND created_at = ?4",
                        rusqlite::params![k, progress, chrono::Utc::now().timestamp(), generation],
                    )?;
                } else {
                    conn.execute(
                        "UPDATE _amux_media_jobs SET updated_at=?2 WHERE key = ?1 AND created_at = ?3",
                        rusqlite::params![k, chrono::Utc::now().timestamp(), generation],
                    )?;
                }
                Ok(())
            })
            .await;
        }
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    let stderr_text = err_task.await.unwrap_or_default();
    if !status.success() {
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into());
        let snippet: String = stderr_text.chars().take(300).collect();
        return Err(format!("ffmpeg exit {code}: {snippet}"));
    }
    tokio::fs::rename(tmp, out)
        .await
        .map_err(|e| e.to_string())?;
    let k = key.to_string();
    job_write(state, move |conn| {
        conn.execute(
            "UPDATE _amux_media_jobs SET status='done', progress=100, updated_at=?2 \
             WHERE key = ?1 AND created_at = ?3",
            rusqlite::params![k, chrono::Utc::now().timestamp(), generation],
        )?;
        Ok(())
    })
    .await;
    Ok(())
}

/// Prune prepared copies idle >30 days (atime, python parity) and abandoned
/// .part.mp4 tmp files older than a day (orphaned writers from dead server
/// processes — the durable-jobs analogue of python's tmp unlink).
fn prune_cache(cache: &Path) {
    let now = std::time::SystemTime::now();
    let Ok(rd) = std::fs::read_dir(cache) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(md) = e.metadata() else { continue };
        let idle = |t: std::io::Result<std::time::SystemTime>| {
            t.ok()
                .and_then(|t| now.duration_since(t).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0)
        };
        let stale = if name.ends_with(".part.mp4") {
            idle(md.modified()) > 86_400
        } else if name.ends_with(".mp4") {
            idle(md.accessed()) > 30 * 86_400
        } else {
            false
        };
        if stale {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

// ---------------------------------------------------------------------------
// GET /api/file/transcode — live remux MKV/AVI → fragmented MP4 over a
// chunked pipe (py:68188-68253). hyper chunk-encodes a streaming body with
// no content-length itself — python set Transfer-Encoding by hand.
// ---------------------------------------------------------------------------

async fn transcode(req: Request) -> Response {
    if req.method() != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(req.uri().query().unwrap_or(""));
    let p = match qpath(&qs) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    if !is_path_allowed(&p) {
        return j(403, json!({"error": "access denied"}));
    }
    if !std::fs::metadata(&p).map(|m| m.is_file()).unwrap_or(false) {
        return j(404, json!({"error": "file not found"}));
    }
    let Some(ffmpeg) = find_bin("ffmpeg") else {
        return j(500, json!({"error": "ffmpeg not installed"}));
    };
    // Probe codecs to decide remux (stream copy) vs full transcode.
    let (mut vcodec, mut acodec) = (String::from("unknown"), String::from("unknown"));
    if let Some(ffprobe) = find_bin("ffprobe") {
        for (sel, slot) in [("v:0", &mut vcodec), ("a:0", &mut acodec)] {
            let ran = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                tokio::process::Command::new(&ffprobe)
                    .args([
                        "-v",
                        "quiet",
                        "-select_streams",
                        sel,
                        "-show_entries",
                        "stream=codec_name",
                        "-of",
                        "csv=p=0",
                    ])
                    .arg(&p)
                    .output(),
            )
            .await;
            if let Ok(Ok(out)) = ran {
                let first = String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                if !first.is_empty() {
                    *slot = first;
                }
            }
        }
    }
    let copy_safe = matches!(vcodec.as_str(), "h264" | "hevc" | "mpeg4");
    let audio_copy_safe = matches!(acodec.as_str(), "aac" | "mp3" | "ac3" | "eac3");
    let mut cmd = tokio::process::Command::new(&ffmpeg);
    cmd.arg("-i").arg(&p).args(["-f", "mp4"]);
    cmd.args(["-c:v", if copy_safe { "copy" } else { "libx264" }]);
    cmd.args(["-c:a", if audio_copy_safe { "copy" } else { "aac" }]);
    cmd.args(["-movflags", "frag_keyframe+empty_moov+default_base_moof"]);
    if !copy_safe {
        cmd.args(["-preset", "fast", "-crf", "23"]);
    }
    cmd.args(["-loglevel", "error", "-y", "pipe:1"]);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // A client abort (seek away, close tab) must kill the encoder, not
        // leave it writing into a dead pipe.
        .kill_on_drop(true);
    tracing::info!(
        "[transcode] {}: vcodec={vcodec} acodec={acodec} → {}",
        p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        if copy_safe { "remux" } else { "transcode" }
    );
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return j(500, json!({"error": e.to_string()})),
    };
    let Some(stdout) = child.stdout.take() else {
        return j(500, json!({"error": "ffmpeg stdout not piped"}));
    };
    let stderr = child.stderr.take();
    // Stream stdout in 64KB chunks; on EOF reap the child and surface a
    // nonzero exit in the log (the bytes are already gone — python printed
    // the same post-hoc).
    let stream = futures::stream::unfold(
        (child, stdout, stderr),
        |(mut child, mut so, stderr)| async move {
            use tokio::io::AsyncReadExt;
            let mut buf = vec![0u8; 65536];
            match so.read(&mut buf).await {
                Ok(0) | Err(_) => {
                    let status = child.wait().await.ok();
                    if !status.map(|s| s.success()).unwrap_or(true) {
                        let mut err = String::new();
                        if let Some(mut e) = stderr {
                            let _ = e.read_to_string(&mut err).await;
                        }
                        let snippet: String = err.chars().take(500).collect();
                        tracing::warn!("[transcode] ffmpeg failed: {snippet}");
                    }
                    None
                }
                Ok(n) => {
                    buf.truncate(n);
                    Some((
                        Ok::<_, std::io::Error>(Bytes::from(buf)),
                        (child, so, stderr),
                    ))
                }
            }
        },
    );
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "video/mp4")
        .header("cache-control", "no-store")
        .body(Body::from_stream(stream))
        .expect("transcode response")
}

// ---------------------------------------------------------------------------
// GET /api/library — flat metadata index of an ebook folder (py:67940-67954,
// engine py:507-663). Calibre metadata.db preferred, .opf sidecar scan as
// fallback. Mounted at the TOP level (mod.rs), like python.
// ---------------------------------------------------------------------------

const LIB_EBOOK_EXTS: &[&str] = &[
    ".epub", ".mobi", ".azw", ".azw3", ".azw4", ".kfx", ".fb2", ".cbz", ".cbr", ".pdf", ".djvu",
];

fn lib_fmt_rank(fmt: &str) -> i64 {
    match fmt.to_lowercase().as_str() {
        "epub" => 0,
        "azw3" => 1,
        "mobi" => 2,
        "fb2" => 3,
        "cbz" => 4,
        "pdf" => 5,
        "azw" => 6,
        "djvu" => 9,
        _ => 8,
    }
}

pub async fn library(method: Method, RawQuery(q): RawQuery) -> Response {
    if method != Method::GET {
        return not_found().await;
    }
    let qs = parse_qs(q.as_deref().unwrap_or(""));
    let dpath = qs_get(&qs, "path").unwrap_or("");
    if dpath.is_empty() {
        return j(400, json!({"error": "missing path"}));
    }
    let d = expanduser(dpath);
    if !d.is_absolute() {
        return j(400, json!({"error": "absolute path required"}));
    }
    if !is_path_allowed(&d) {
        return j(403, json!({"error": "access denied"}));
    }
    if !d.is_dir() {
        return j(404, json!({"error": "not a directory"}));
    }
    match lib_index(&d) {
        Ok(v) => j(200, v),
        Err(e) => j(500, json!({"error": e})),
    }
}

fn lib_index(root: &Path) -> Result<Value, String> {
    let db = root.join("metadata.db");
    let (books, source) = if db.exists() {
        (
            lib_calibre(&db, root).map_err(|e| e.to_string())?,
            "calibre",
        )
    } else {
        (lib_opf_scan(root, 5000), "opf")
    };
    let facets = lib_facets(&books);
    Ok(json!({
        "is_library": !books.is_empty(), "source": source, "count": books.len(),
        "books": books, "facets": facets,
    }))
}

fn lib_calibre(db_path: &Path, root: &Path) -> rusqlite::Result<Vec<Value>> {
    // Read-only + immutable, exactly python's URI open — a live Calibre app
    // holding the DB must never see our reads as contention.
    let con = rusqlite::Connection::open_with_flags(
        format!("file:{}?mode=ro&immutable=1", db_path.display()),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )?;

    struct B {
        id: i64,
        title: String,
        authors: Vec<String>,
        tags: Vec<String>,
        series: Option<String>,
        series_index: Option<f64>,
        formats: Vec<(String, String, i64)>, // fmt, path, size
        cover: Option<String>,
        pubdate: String,
        rating: Value,
        rel_path: String,
        has_cover: bool,
    }
    let mut order: Vec<i64> = Vec::new();
    let mut books: std::collections::HashMap<i64, B> = Default::default();
    {
        let mut stmt = con.prepare(
            "SELECT id,title,author_sort,path,has_cover,pubdate,series_index,timestamp \
             FROM books ORDER BY timestamp DESC LIMIT ?1",
        )?;
        let mut rows = stmt.query([5000i64])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let title: Option<String> = r.get(1)?;
            let pubdate: Option<String> = r.get(5).unwrap_or(None);
            order.push(id);
            books.insert(
                id,
                B {
                    id,
                    title: match title {
                        Some(t) if !t.is_empty() => t,
                        _ => "Untitled".into(),
                    },
                    authors: vec![],
                    tags: vec![],
                    series: None,
                    series_index: r.get(6).unwrap_or(None),
                    formats: vec![],
                    cover: None,
                    pubdate: pubdate.unwrap_or_default().chars().take(10).collect(),
                    rating: json!(0),
                    rel_path: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    has_cover: r.get::<_, Option<i64>>(4).unwrap_or(None).unwrap_or(0) != 0,
                },
            );
        }
    }
    // One explicit loop per link table (the boxed-closure helper this
    // replaced tripped clippy::type_complexity for zero abstraction gain).
    macro_rules! link {
        ($sql:expr, |$b:ident, $r:ident| $body:block) => {{
            let mut stmt = con.prepare($sql)?;
            let mut rows = stmt.query([])?;
            while let Some($r) = rows.next()? {
                let book: i64 = $r.get(0)?;
                if let Some($b) = books.get_mut(&book) $body
            }
        }};
    }
    link!(
        "SELECT bal.book, a.name FROM books_authors_link bal \
         JOIN authors a ON a.id=bal.author ORDER BY bal.id",
        |b, r| {
            b.authors.push(r.get(1)?);
        }
    );
    link!(
        "SELECT btl.book, t.name FROM books_tags_link btl \
         JOIN tags t ON t.id=btl.tag ORDER BY t.name",
        |b, r| {
            b.tags.push(r.get(1)?);
        }
    );
    link!(
        "SELECT bsl.book, s.name FROM books_series_link bsl \
         JOIN series s ON s.id=bsl.series",
        |b, r| {
            b.series = Some(r.get(1)?);
        }
    );
    link!(
        "SELECT brl.book, rt.rating FROM books_ratings_link brl \
         JOIN ratings rt ON rt.id=brl.rating",
        |b, r| {
            let raw: Option<f64> = r.get(1)?;
            b.rating = json!((raw.unwrap_or(0.0) / 2.0 * 10.0).round() / 10.0);
        }
    );
    {
        let mut stmt = con.prepare("SELECT book, format, name, uncompressed_size FROM data")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let book: i64 = r.get(0)?;
            let Some(b) = books.get_mut(&book) else {
                continue;
            };
            let fmt: String = r.get::<_, Option<String>>(1)?.unwrap_or_default();
            let name: String = r.get::<_, Option<String>>(2)?.unwrap_or_default();
            let size: i64 = r.get::<_, Option<i64>>(3)?.unwrap_or(0);
            let fp = root
                .join(&b.rel_path)
                .join(format!("{name}.{}", fmt.to_lowercase()));
            b.formats.push((fmt.to_uppercase(), pystr(&fp), size));
        }
    }

    let mut out: Vec<Value> = Vec::new();
    for id in order {
        let Some(mut b) = books.remove(&id) else {
            continue;
        };
        b.formats.retain(|(_, path, _)| Path::new(path).exists());
        if b.formats.is_empty() {
            continue;
        }
        if b.has_cover {
            let cov = root.join(&b.rel_path).join("cover.jpg");
            if cov.exists() {
                b.cover = Some(pystr(&cov));
            }
        }
        b.formats.sort_by_key(|(fmt, _, _)| lib_fmt_rank(fmt));
        if b.authors.is_empty() {
            b.authors.push("Unknown".into());
        }
        out.push(json!({
            "id": b.id, "title": b.title, "authors": b.authors, "tags": b.tags,
            "series": b.series, "series_index": b.series_index,
            "formats": b.formats.iter().map(|(fmt, path, size)| json!({
                "fmt": fmt, "path": path, "size": size,
            })).collect::<Vec<_>>(),
            "cover": b.cover, "pubdate": b.pubdate, "rating": b.rating,
        }));
    }
    out.sort_by_key(|b| b["title"].as_str().unwrap_or("").to_lowercase());
    Ok(out)
}

#[derive(Default)]
struct OpfMeta {
    title: Option<String>,
    authors: Vec<String>,
    tags: Vec<String>,
    series: Option<String>,
}

fn xml_unescape(s: &str) -> String {
    // The entities OPF metadata realistically carries. Python used a real
    // XML parser; this regex-grade fallback scan trades exotic-entity
    // fidelity for zero new dependencies, on a path that is already a
    // heuristic (calibre's metadata.db is the primary source).
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
}

/// Python `_lib_parse_opf` (py:576): first title, all creators/subjects,
/// calibre:series meta. Parse failure = empty meta, never an error.
fn parse_opf(opf: &Path) -> OpfMeta {
    let Ok(raw) = std::fs::read(opf) else {
        return OpfMeta::default();
    };
    let text = String::from_utf8_lossy(&raw);
    static ELEM: std::sync::OnceLock<[regex::Regex; 4]> = std::sync::OnceLock::new();
    let [title_re, creator_re, subject_re, meta_re] = ELEM.get_or_init(|| {
        let e = |tag: &str| {
            regex::Regex::new(&format!(
                r"(?is)<(?:[A-Za-z0-9_.-]+:)?{tag}\b[^>]*>([^<]*)</(?:[A-Za-z0-9_.-]+:)?{tag}>"
            ))
            .expect("opf regex")
        };
        [
            e("title"),
            e("creator"),
            e("subject"),
            regex::Regex::new(r"(?is)<(?:[A-Za-z0-9_.-]+:)?meta\b[^>]*>").expect("opf meta regex"),
        ]
    });
    let attr = |tag: &str, name: &str| -> Option<String> {
        let re = regex::Regex::new(&format!(r#"(?i)\b{name}\s*=\s*"([^"]*)""#)).ok()?;
        re.captures(tag).map(|c| xml_unescape(&c[1]))
    };
    let mut meta = OpfMeta {
        title: title_re
            .captures(&text)
            .map(|c| xml_unescape(c[1].trim()))
            .filter(|t| !t.is_empty()),
        authors: creator_re
            .captures_iter(&text)
            .map(|c| xml_unescape(c[1].trim()))
            .filter(|a| !a.is_empty())
            .collect(),
        tags: subject_re
            .captures_iter(&text)
            .map(|c| xml_unescape(c[1].trim()))
            .filter(|t| !t.is_empty())
            .collect(),
        series: None,
    };
    for m in meta_re.find_iter(&text) {
        let tag = m.as_str();
        if attr(tag, "name").as_deref() == Some("calibre:series") {
            meta.series = attr(tag, "content");
        }
    }
    meta
}

/// Python `_lib_opf_scan` (py:589): walk, skip dot-dirs (2000/dir cap),
/// group ebook files by stem, title/author from metadata.opf or filename
/// heuristics.
fn lib_opf_scan(root: &Path, limit: usize) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut count: usize = 0;
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    static TITLE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static AUTHOR_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let title_re =
        TITLE_RE.get_or_init(|| regex::Regex::new(r"\s*-\s*[^-]+$").expect("title regex"));
    let author_re =
        AUTHOR_RE.get_or_init(|| regex::Regex::new(r"-\s*([^-]+)$").expect("author regex"));
    while let Some(dir) = stack.pop() {
        if count >= limit {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = Vec::new();
        let mut ebooks: Vec<String> = Vec::new();
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                if !name.starts_with('.') {
                    subdirs.push(e.path());
                }
            } else if LIB_EBOOK_EXTS.contains(&py_suffix(Path::new(&name)).as_str()) {
                ebooks.push(name);
            }
        }
        subdirs.truncate(2000);
        for s in subdirs.into_iter().rev() {
            stack.push(s);
        }
        if ebooks.is_empty() {
            continue;
        }
        let opf = dir.join("metadata.opf");
        let meta = if opf.exists() {
            parse_opf(&opf)
        } else {
            OpfMeta::default()
        };
        let cover = ["cover.jpg", "cover.jpeg", "cover.png"]
            .iter()
            .map(|c| dir.join(c))
            .find(|c| c.exists())
            .map(|c| pystr(&c));
        // Group by stem: "Title - Author.epub" + "Title - Author.mobi" is
        // one book with two formats.
        let mut groups: Vec<(String, Vec<(String, String)>)> = Vec::new();
        for f in ebooks {
            let fp = Path::new(&f);
            let base = fp
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let ext = py_suffix(fp).trim_start_matches('.').to_string();
            match groups.iter_mut().find(|(b, _)| *b == base) {
                Some((_, v)) => v.push((ext, f)),
                None => groups.push((base, vec![(ext, f)])),
            }
        }
        for (base, fmts) in groups {
            let title = meta
                .title
                .clone()
                .or_else(|| {
                    let t = title_re.replace(&base, "").trim().to_string();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t)
                    }
                })
                .unwrap_or_else(|| base.clone());
            let authors = if !meta.authors.is_empty() {
                meta.authors.clone()
            } else if let Some(c) = author_re.captures(&base) {
                vec![c[1].trim().to_string()]
            } else {
                vec!["Unknown".into()]
            };
            let mut formats: Vec<(String, String, i64)> = fmts
                .into_iter()
                .map(|(ext, fname)| {
                    let fp = dir.join(&fname);
                    let size = std::fs::metadata(&fp).map(|m| m.len() as i64).unwrap_or(0);
                    (ext.to_uppercase(), pystr(&fp), size)
                })
                .collect();
            formats.sort_by_key(|(fmt, _, _)| lib_fmt_rank(fmt));
            out.push(json!({
                "id": count, "title": title, "authors": authors,
                "tags": meta.tags, "series": meta.series, "series_index": Value::Null,
                "formats": formats.iter().map(|(fmt, path, size)| json!({
                    "fmt": fmt, "path": path, "size": size,
                })).collect::<Vec<_>>(),
                "cover": cover, "pubdate": "", "rating": 0,
            }));
            count += 1;
            if count >= limit {
                break;
            }
        }
    }
    out.sort_by_key(|b| b["title"].as_str().unwrap_or("").to_lowercase());
    out
}

/// Python `_lib_facets` (py:634): count authors/formats/tags/series, top-N
/// by (-count, name.lower()).
fn lib_facets(books: &[Value]) -> Value {
    let mut authors: std::collections::HashMap<String, i64> = Default::default();
    let mut formats: std::collections::HashMap<String, i64> = Default::default();
    let mut tags: std::collections::HashMap<String, i64> = Default::default();
    let mut series: std::collections::HashMap<String, i64> = Default::default();
    for b in books {
        for a in b["authors"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
            if let Some(a) = a.as_str() {
                *authors.entry(a.to_string()).or_insert(0) += 1;
            }
        }
        let mut seen: std::collections::HashSet<String> = Default::default();
        for f in b["formats"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
            if let Some(fmt) = f["fmt"].as_str() {
                if seen.insert(fmt.to_string()) {
                    *formats.entry(fmt.to_string()).or_insert(0) += 1;
                }
            }
        }
        for t in b["tags"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
            if let Some(t) = t.as_str() {
                *tags.entry(t.to_string()).or_insert(0) += 1;
            }
        }
        if let Some(s) = b["series"].as_str() {
            *series.entry(s.to_string()).or_insert(0) += 1;
        }
    }
    let top = |d: &std::collections::HashMap<String, i64>, n: usize| -> Vec<Value> {
        let mut kv: Vec<(&String, &i64)> = d.iter().collect();
        kv.sort_by_key(|e| (std::cmp::Reverse(e.1), e.0.to_lowercase()));
        kv.into_iter()
            .take(n)
            .map(|(k, v)| json!({"name": k, "count": v}))
            .collect()
    };
    json!({
        "authors": top(&authors, 60), "formats": top(&formats, 12),
        "tags": top(&tags, 60), "series": top(&series, 60),
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn raw_path_round_trips_paths_through_the_query() {
        use super::{pct_decode_path, pct_encode_query};
        for p in ["/home/amux/lakeshore/index.html", "/a b/c+d%/\u{e9}.html", "/x/?#&=.html"] {
            let enc = pct_encode_query(p);
            let qs = crate::api::fs::parse_qs(&format!("path={enc}"));
            assert_eq!(qs.first().map(|(_, v)| v.as_str()), Some(p), "{enc}");
        }
        assert_eq!(pct_decode_path("a%20b+c%2Fd"), "a b+c/d");
    }

    #[tokio::test]
    async fn file_stream_can_be_polled_after_eof_by_compression() {
        use futures::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("evidence.txt");
        std::fs::write(&path, b"complete evidence").unwrap();
        let mut body = super::stream_file(path, 0, 17).into_data_stream();
        let mut bytes = Vec::new();
        while let Some(frame) = body.next().await {
            bytes.extend_from_slice(&frame.unwrap());
        }
        assert_eq!(bytes, b"complete evidence");
        assert!(
            body.next().await.is_none(),
            "compression must be able to poll after EOF"
        );
    }

    use super::*;
    use axum::http::Request as HttpRequest;
    use std::sync::Mutex;
    use tower::ServiceExt;

    /// Test override for the media-cache dir (the py_proxy PY_BASE_OVERRIDE
    /// pattern: process env is not hermetic across parallel tests).
    pub(crate) static MEDIA_CACHE_OVERRIDE: Mutex<Option<PathBuf>> = Mutex::new(None);
    /// Serializes the tests that set it.
    static CACHE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn state() -> AppState {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::db::Store::open(&dir.path().join("t.db")).unwrap());
        crate::test_tempdirs::keep(dir);
        AppState {
            store,
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    pub(super) fn app_for_env() -> axum::Router {
        app()
    }

    fn app() -> axum::Router {
        Router::new()
            .nest("/api/file", routes())
            .route("/api/library", any(library))
            .with_state(state())
    }

    async fn send(
        app: &axum::Router,
        req: HttpRequest<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, headers, body)
    }

    async fn get(app: &axum::Router, path: &str) -> (StatusCode, Value) {
        let (status, _, body) = send(
            app,
            HttpRequest::builder()
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    fn enc(s: &str) -> String {
        s.bytes().map(|b| format!("%{b:02X}")).collect()
    }

    fn ffmpeg_available() -> bool {
        find_bin("ffmpeg").is_some()
    }

    /// Generate a tiny media fixture with lavfi (never user files). Returns
    /// None when ffmpeg is absent — callers SKIP LOUDLY, because a silently
    /// green ffmpeg test on a box without ffmpeg is theatre.
    fn gen_fixture(dir: &Path, name: &str, container_args: &[&str]) -> Option<PathBuf> {
        let ffmpeg = find_bin("ffmpeg")?;
        let out = dir.join(name);
        let ok = std::process::Command::new(ffmpeg)
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=0.5:size=64x64:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=0.5",
                "-shortest",
            ])
            .args(container_args)
            .arg(&out)
            .output()
            .ok()?
            .status
            .success();
        ok.then_some(out)
    }

    // -- range/streaming semantics (the pinned 206 contract) ---------------

    /// A regenerated HTML page reopened in the file viewer showed its first
    /// version for over an hour (owner, 2026-12-01). The viewer frames
    /// `/api/file/raw-path/<file>`, a URL that stays the same while the file
    /// changes, and it was sent `max-age=3600, immutable`, so the browser
    /// never asked again. Pinned on the route the viewer frames: a cache must
    /// revalidate, an unchanged file answers 304, and a changed file answers
    /// its new bytes to a client still holding the old ETag.
    #[tokio::test]
    async fn raw_path_html_is_revalidated_so_an_edit_shows_on_reopen() {
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("index.html");
        std::fs::write(&p, "<p>Members only</p>").unwrap();
        let uri = format!("/api/file/raw-path{}", p.to_str().unwrap());
        let get = |inm: Option<String>| {
            let mut b = HttpRequest::builder().uri(&uri);
            if let Some(t) = inm {
                b = b.header("if-none-match", t);
            }
            b.body(Body::empty()).unwrap()
        };

        let (status, h, body) = send(&app, get(None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"<p>Members only</p>");
        let cc = h["cache-control"].to_str().unwrap();
        assert!(cc.contains("no-cache"), "a path-keyed file must be revalidated before reuse: {cc}");
        assert!(!cc.contains("immutable"), "a file at a path changes; `immutable` skips revalidation: {cc}");
        let first = h["etag"].to_str().unwrap().to_string();

        // Unchanged: the revalidation is cheap.
        let (status, _, body) = send(&app, get(Some(first.clone()))).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());

        // Rewritten on disk (same length, so only the content hash tells).
        std::fs::write(&p, "<p>Everyone ok!</p>").unwrap();
        let (status, h, body) = send(&app, get(Some(first.clone()))).await;
        assert_eq!(status, StatusCode::OK, "a client holding the old version must get the new one");
        assert_eq!(body, b"<p>Everyone ok!</p>");
        assert_ne!(h["etag"].to_str().unwrap(), first);
    }

    #[tokio::test]
    async fn raw_range_206_headers_are_exact() {
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("clip.mp4");
        let payload: Vec<u8> = (0u8..=99).collect();
        std::fs::write(&p, &payload).unwrap();
        let etag = super::current_etag(&p).unwrap();
        let uri = format!("/api/file/raw?path={}", enc(p.to_str().unwrap()));

        // Bounded range.
        let (status, h, body) = send(
            &app,
            HttpRequest::builder()
                .uri(&uri)
                .header("range", "bytes=10-19")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(h["content-range"], "bytes 10-19/100");
        assert_eq!(h["content-length"], "10");
        assert_eq!(h["accept-ranges"], "bytes");
        assert_eq!(h["content-type"], "video/mp4");
        // Inline media carries NO Content-Disposition (its presence wedges
        // Chrome-over-CDP into a download; amux-gtm 2026-08-13).
        assert!(h.get("content-disposition").is_none());
        assert_eq!(h["etag"], etag.as_str());
        assert_eq!(h["cache-control"], "private, no-cache");
        assert_eq!(body, payload[10..20].to_vec());

        // Open-ended range (what scrubbing players send).
        let (status, h, body) = send(
            &app,
            HttpRequest::builder()
                .uri(&uri)
                .header("range", "bytes=90-")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(h["content-range"], "bytes 90-99/100");
        assert_eq!(h["content-length"], "10");
        assert_eq!(body, payload[90..].to_vec());

        // End past EOF clamps.
        let (status, h, _) = send(
            &app,
            HttpRequest::builder()
                .uri(&uri)
                .header("range", "bytes=0-100000")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(h["content-range"], "bytes 0-99/100");
        assert_eq!(h["content-length"], "100");

        // No Range: plain 200, still range-advertising + cacheable.
        let (status, h, body) = send(
            &app,
            HttpRequest::builder()
                .uri(&uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h["content-length"], "100");
        assert_eq!(h["accept-ranges"], "bytes");
        assert_eq!(h["etag"], etag.as_str());
        assert_eq!(body, payload);

        // If-None-Match short-circuits to 304.
        let (status, _, body) = send(
            &app,
            HttpRequest::builder()
                .uri(&uri)
                .header("if-none-match", &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());

        // Non-media extension: attachment disposition, octet-stream.
        let t = dir.path().join("notes.bin");
        std::fs::write(&t, b"x").unwrap();
        let (_, h, _) = send(
            &app,
            HttpRequest::builder()
                .uri(format!("/api/file/raw?path={}", enc(t.to_str().unwrap())))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(h["content-type"], "application/octet-stream");
        assert_eq!(
            h["content-disposition"],
            "attachment; filename=\"notes.bin\""
        );

        // Renderable types serve with a real content-type AND inline disposition
        // so a browser navigation renders instead of downloading (amax-gtm bug 3).
        let html = dir.path().join("report.html");
        std::fs::write(&html, b"<h1>hi</h1>").unwrap();
        let (_, h, _) = send(
            &app,
            HttpRequest::builder()
                .uri(format!(
                    "/api/file/raw?path={}",
                    enc(html.to_str().unwrap())
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(h["content-type"], "text/html; charset=utf-8");
        // No Content-Disposition at all for an inline render — its mere presence
        // (even `inline`) wedges Chrome-over-CDP into a download (amux-gtm).
        assert!(
            h.get("content-disposition").is_none(),
            "renderable types must not carry a Content-Disposition: {:?}",
            h.get("content-disposition")
        );

        // ?download=1 forces attachment even for a renderable type.
        let (_, h, _) = send(
            &app,
            HttpRequest::builder()
                .uri(format!(
                    "/api/file/raw?path={}&download=1",
                    enc(html.to_str().unwrap())
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(h["content-type"], "text/html; charset=utf-8");
        assert_eq!(
            h["content-disposition"],
            "attachment; filename=\"report.html\""
        );
    }

    /// A fragmented MP4 gets `hls_url`; its playlist's init map and every
    /// segment byte range, fetched back through /raw with the playlist's own
    /// URIs, tile the file exactly. A classic MP4 gets no `hls_url` and the
    /// playlist route answers a measured 422 naming why.
    #[tokio::test]
    async fn fragmented_mp4_gets_a_byte_range_hls_playlist_over_raw() {
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("talk one.m4a");
        let bytes = crate::api::media_hls::tests::synth(8, 4, true);
        std::fs::write(&p, &bytes).unwrap();
        let (status, v) = get(&app, &format!("/api/file?path={}", enc(p.to_str().unwrap()))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["is_audio"], true);
        assert_eq!(v["stream"]["fragmented"], true);
        let hls_url = v["hls_url"].as_str().expect("hls_url").to_string();
        assert!(v["raw_url"].as_str().unwrap().starts_with("/api/file/raw?path="));

        let (status, h, body) = send(
            &app,
            HttpRequest::builder()
                .uri(format!("{hls_url}&_token=tok%2Babc"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h["content-type"], "application/vnd.apple.mpegurl");
        assert_eq!(h["x-amux-hls-fragments"], "8");
        let m = String::from_utf8(body).unwrap();
        assert!(m.trim_end().ends_with("#EXT-X-ENDLIST"), "{m}");
        // Pull (uri, len, off) for the map and every segment.
        let mut ranges: Vec<(String, u64, u64)> = Vec::new();
        let map_re = regex::Regex::new(r#"#EXT-X-MAP:URI="([^"]+)",BYTERANGE="(\d+)@(\d+)""#).unwrap();
        let c = map_re.captures(&m).expect("map line");
        ranges.push((c[1].to_string(), c[2].parse().unwrap(), c[3].parse().unwrap()));
        let lines: Vec<&str> = m.lines().collect();
        for (i, l) in lines.iter().enumerate() {
            if let Some(br) = l.strip_prefix("#EXT-X-BYTERANGE:") {
                let (len, off) = br.split_once('@').unwrap();
                ranges.push((lines[i + 1].to_string(), len.parse().unwrap(), off.parse().unwrap()));
            }
        }
        assert!(ranges.len() >= 3, "{m}");
        let mut rebuilt = Vec::new();
        for (uri, len, off) in &ranges {
            // The native player cannot add headers, so the token rides along.
            assert!(uri.starts_with("raw?path=") && uri.ends_with("&_token=tok%2Babc"), "{uri}");
            let (status, _, chunk) = send(
                &app,
                HttpRequest::builder()
                    .uri(format!("/api/file/{uri}"))
                    .header("range", format!("bytes={}-{}", off, off + len - 1))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::PARTIAL_CONTENT);
            assert_eq!(chunk.len() as u64, *len);
            rebuilt.extend(chunk);
        }
        assert_eq!(rebuilt, bytes, "map + segments must tile the file");

        // Classic MP4: no hls_url, and /hls says why with a measured verdict.
        let q = dir.path().join("classic.mp4");
        std::fs::write(&q, crate::api::media_hls::tests::synth(0, 0, false)).unwrap();
        let (_, v) = get(&app, &format!("/api/file?path={}", enc(q.to_str().unwrap()))).await;
        assert!(v.get("hls_url").is_none());
        assert_eq!(v["stream"]["hls_checked"], true);
        assert_eq!(v["stream"]["fragmented"], false);
        let (status, v) = get(&app, &format!("/api/file/hls?path={}", enc(q.to_str().unwrap()))).await;
        assert_eq!(status.as_u16(), 422);
        assert_eq!(v["measured"], true);
        assert!(v["error"].as_str().unwrap().contains("not a fragmented MP4"), "{v}");
        // A non-MP4 audio type is not probed at all, and says so.
        let w = dir.path().join("a.mp3");
        std::fs::write(&w, b"ID3 not really").unwrap();
        let (_, v) = get(&app, &format!("/api/file?path={}", enc(w.to_str().unwrap()))).await;
        assert_eq!(v["stream"]["hls_checked"], false);
        assert!(v.get("hls_url").is_none());
    }

    /// AMUX-6437: a file the server user cannot read is refused with 403,
    /// not reported as a 500 server fault.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_file_is_403_not_500() {
        use std::os::unix::fs::PermissionsExt;
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("locked.txt");
        std::fs::write(&p, "secret").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&p).is_ok() {
            // Running as root: the OS grants the read, so there is no refusal to observe.
            return;
        }
        let (status, v) = get(&app, &format!("/api/file?path={}", enc(p.to_str().unwrap()))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
        assert!(v["error"].as_str().unwrap_or("").contains("Permission denied"), "{v}");
        let (status, _) = get(&app, &format!("/api/file/raw?path={}", enc(p.to_str().unwrap()))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "/raw too");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[tokio::test]
    async fn raw_guards_and_errors() {
        let app = app();
        let (status, v) = get(&app, "/api/file/raw?path=").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "missing path");
        let (status, v) = get(&app, "/api/file/raw?path=rel.txt").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "relative path without cwd");
        let (status, v) = get(&app, &format!("/api/file/raw?path={}", enc("/~none/x"))).await;
        // nonexistent but allowed → 404
        assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
        let home = std::env::var("HOME").unwrap();
        let (status, v) = get(
            &app,
            &format!("/api/file/raw?path={}", enc(&format!("{home}/.ssh/id_rsa"))),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(v["error"], "access denied");
        // wrong method → python's generic 404
        let (status, _, body) = send(
            &app,
            HttpRequest::builder()
                .method("POST")
                .uri("/api/file/raw?path=/tmp/x")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], "not found");
    }

    // -- viewer payloads ----------------------------------------------------

    #[test]
    fn a_file_drafted_in_a_scratchpad_is_found_by_its_printed_relative_path() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = Path::new("/Users/x/Dev/mixpeek");
        let pad = tmp.path().join("-Users-x-Dev-mixpeek/sess-1/scratchpad/ideas/research/ideas");
        std::fs::create_dir_all(&pad).unwrap();
        std::fs::write(pad.join("doc.md"), "x").unwrap();
        let yes = |_: &Path| true;
        let hit = find_in_scratchpads(tmp.path(), cwd, "research/ideas/doc.md", &yes);
        assert_eq!(hit, Some(pad.join("doc.md")), "found two folders below the scratchpad root");
        assert_eq!(find_in_scratchpads(tmp.path(), cwd, "research/ideas/other.md", &yes), None);
        assert_eq!(find_in_scratchpads(tmp.path(), Path::new("/Users/x/Dev/amux"), "research/ideas/doc.md", &yes), None,
            "another project's scratchpads are not searched");
        assert_eq!(find_in_scratchpads(tmp.path(), cwd, "../../etc/passwd", &yes), None);
    }

    #[tokio::test]
    async fn a_large_pdf_streams_and_an_audiobook_plays() {
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        // 12 MB, sparse: over the 10 MB inline cap without writing 12 MB.
        let big = dir.path().join("Inference Engineering.pdf");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(12_000_000).unwrap();
        let (status, v) = get(&app, &format!("/api/file?path={}", enc(big.to_str().unwrap()))).await;
        assert_eq!(status, StatusCode::OK, "a large PDF is shown, not refused: {v}");
        assert_eq!(v["is_pdf"], true);
        assert!(v.get("data_url").is_none(), "a large PDF is not inlined");
        assert!(v["raw_url"].as_str().unwrap().starts_with("/api/file/raw?path="), "{v}");

        let small = dir.path().join("s.pdf");
        std::fs::write(&small, b"%PDF-1.4 tiny").unwrap();
        let (_, v) = get(&app, &format!("/api/file?path={}", enc(small.to_str().unwrap()))).await;
        assert!(v["data_url"].as_str().unwrap().starts_with("data:application/pdf;base64,"), "small PDFs still inline");

        let book = dir.path().join("Inference_Engineering.m4b");
        std::fs::write(&book, b"....ftypM4B ").unwrap();
        let (_, v) = get(&app, &format!("/api/file?path={}", enc(book.to_str().unwrap()))).await;
        assert_eq!(v["is_audio"], true, "an audiobook plays in the audio player: {v}");
        assert_eq!(v["mime"], "audio/mp4");
    }

    #[tokio::test]
    async fn viewer_text_markdown_csv_binary_image() {
        let app = app();
        let dir = tempfile::tempdir().unwrap();

        let md = dir.path().join("doc.md");
        std::fs::write(&md, "# hi\n").unwrap();
        let (status, v) = get(
            &app,
            &format!("/api/file?path={}", enc(md.to_str().unwrap())),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["content"], "# hi\n");
        assert_eq!(v["is_markdown"], true);
        assert_eq!(v["is_csv"], false);
        assert_eq!(v["is_html"], false);
        assert_eq!(v["path"], md.to_str().unwrap());

        // A note past the old 200,000-character limit comes back whole.
        let note = dir.path().join("note.md");
        std::fs::write(&note, "b".repeat(410_000)).unwrap();
        let (_, v) = get(&app, &format!("/api/file?path={}", enc(note.to_str().unwrap()))).await;
        assert_eq!(v["content"].as_str().unwrap().chars().count(), 410_000);
        assert_eq!(v["truncated"], json!(false));

        // Past the 5MB limit: cut, with the marker and the original length.
        let big = dir.path().join("big.txt");
        std::fs::write(&big, "a".repeat(TEXT_VIEW_LIMIT + 1)).unwrap();
        let (_, v) = get(
            &app,
            &format!("/api/file?path={}", enc(big.to_str().unwrap())),
        )
        .await;
        let content = v["content"].as_str().unwrap();
        assert!(content.ends_with("\n\n... (truncated at 5MB)"));
        assert_eq!(
            content.chars().count(),
            TEXT_VIEW_LIMIT + "\n\n... (truncated at 5MB)".chars().count()
        );
        assert_eq!(v["truncated"], json!(true));
        assert_eq!(v["total_chars"], json!(TEXT_VIEW_LIMIT + 1));

        // CSV keeps 5MB and flags is_csv.
        let csv = dir.path().join("t.csv");
        std::fs::write(&csv, "a,b\n1,2\n").unwrap();
        let (_, v) = get(
            &app,
            &format!("/api/file?path={}", enc(csv.to_str().unwrap())),
        )
        .await;
        assert_eq!(v["is_csv"], true);

        // NUL byte → binary card.
        let bin = dir.path().join("blob.dat");
        std::fs::write(&bin, b"abc\x00def").unwrap();
        let (_, v) = get(
            &app,
            &format!("/api/file?path={}", enc(bin.to_str().unwrap())),
        )
        .await;
        assert_eq!(v["is_binary"], true);
        assert_eq!(v["size"], 7);
        assert_eq!(v["ext"], ".dat");

        // Small image inlines as a data_url.
        let img = dir.path().join("i.png");
        std::fs::write(&img, b"\x89PNG-not-really").unwrap();
        let (_, v) = get(
            &app,
            &format!("/api/file?path={}", enc(img.to_str().unwrap())),
        )
        .await;
        assert_eq!(v["is_image"], true);
        assert_eq!(v["mime"], "image/png");
        assert!(v["data_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
        assert!(v.get("raw_url").is_none());

        // Large image streams: raw_url, no data_url (AMUX-2344).
        let big_img = dir.path().join("photo.jpg");
        let f = std::fs::File::create(&big_img).unwrap();
        f.set_len(2_000_001).unwrap();
        drop(f);
        let (_, v) = get(
            &app,
            &format!("/api/file?path={}", enc(big_img.to_str().unwrap())),
        )
        .await;
        assert_eq!(v["is_image"], true);
        assert!(v.get("data_url").is_none());
        assert_eq!(
            v["raw_url"],
            format!("/api/file/raw?path={}", py_quote(big_img.to_str().unwrap()))
        );

        // Video card carries srt + sidecar profile/task.
        let vid = dir.path().join("run.mp4");
        std::fs::write(&vid, b"not-actually-mp4").unwrap();
        std::fs::write(
            dir.path().join("run.srt"),
            "1\n00:00:01,000 --> 00:00:02,000\nhi\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("run.json"),
            r#"{"profile":"default","task":"demo"}"#,
        )
        .unwrap();
        let (_, v) = get(
            &app,
            &format!("/api/file?path={}", enc(vid.to_str().unwrap())),
        )
        .await;
        assert_eq!(v["is_video"], true);
        assert_eq!(v["mime"], "video/mp4");
        assert_eq!(v["srt"], dir.path().join("run.srt").to_str().unwrap());
        assert_eq!(v["profile"], "default");
        assert_eq!(v["task"], "demo");

        // Directory → 404 file not found (python p.is_file()).
        let (status, v) = get(
            &app,
            &format!("/api/file?path={}", enc(dir.path().to_str().unwrap())),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
        assert_eq!(v["error"], "file not found");
    }

    /// AMUX-4682, reproducing the owner's screenshots exactly: a worker's terminal
    /// prints a WEB-ROOT-relative asset reference with a leading slash
    /// (Next.js/most static-site frameworks: `/templates/foo.png` in source
    /// means `public/templates/foo.png` on disk). The naive `path=/x&cwd=Y`
    /// join reads the leading slash as filesystem-absolute and never finds
    /// it; the fallback must.
    #[tokio::test]
    async fn a_web_root_relative_terminal_reference_is_found_under_cwds_public_dir() {
        let app = app();
        let cwd = tempfile::tempdir().unwrap();
        let asset_dir = cwd.path().join("public/templates/ux-session-analysis");
        std::fs::create_dir_all(&asset_dir).unwrap();
        std::fs::write(asset_dir.join("session.webp"), b"webp-bytes-here").unwrap();

        let (status, v) = get(
            &app,
            &format!(
                "/api/file?path={}&cwd={}",
                enc("/templates/ux-session-analysis/session.webp"),
                enc(cwd.path().to_str().unwrap())
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["path"], asset_dir.join("session.webp").to_str().unwrap());

        // CONTROL: a leading-slash path that genuinely does not exist
        // anywhere (not literally, not under cwd) must still 404 honestly —
        // the fallback finds real files, it does not manufacture success.
        let (status, v) = get(
            &app,
            &format!(
                "/api/file?path={}&cwd={}",
                enc("/templates/nothing-here/missing.webp"),
                enc(cwd.path().to_str().unwrap())
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
        assert_eq!(v["error"], "file not found");
    }

    #[tokio::test]
    async fn viewer_ebooks_honest_501_and_download_card() {
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        // Renderable EPUB under cap: python renders; this origin says 501
        // naming the missing capability — never a fake success.
        let epub = dir.path().join("book.epub");
        std::fs::write(&epub, b"PK-zip-ish").unwrap();
        let (status, v) = get(
            &app,
            &format!("/api/file?path={}", enc(epub.to_str().unwrap())),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{v}");
        assert!(v["error"].as_str().unwrap().contains("no rust port"), "{v}");
        assert_eq!(v["is_ebook"], true);
        assert_eq!(v["ebook_kind"], "epub");
        // Proprietary format: the download card python also serves.
        let azw3 = dir.path().join("book.azw3");
        std::fs::write(&azw3, b"BOOKMOBI").unwrap();
        let (status, v) = get(
            &app,
            &format!("/api/file?path={}", enc(azw3.to_str().unwrap())),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["is_binary"], true);
        assert_eq!(v["is_ebook"], true);
        assert_eq!(v["ebook_kind"], "azw3");
        assert_eq!(v["ext"], ".azw3");
    }

    // -- PUT /api/file ------------------------------------------------------

    /// The spreadsheet viewer's save: bytes for .xlsx only, refused when the
    /// file changed on disk since it was opened, never half-written.
    #[tokio::test]
    async fn create_only_never_replaces_an_existing_file() {
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("2026-10-16-214521.md");
        let put = |body: Value| {
            HttpRequest::builder().method("PUT").uri("/api/file")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string())).unwrap()
        };
        let (status, _, _) = send(&app, put(json!({"path": target.to_str().unwrap(), "content": "first note", "create_only": true}))).await;
        assert_eq!(status, StatusCode::OK, "a new path is created");
        let (status, _, body) = send(&app, put(json!({"path": target.to_str().unwrap(), "content": "second note", "create_only": true}))).await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        assert_eq!(v["code"], "file_exists");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "first note", "the first note is kept");
        // A normal save of an opened file still overwrites, as before.
        let (status, _, _) = send(&app, put(json!({"path": target.to_str().unwrap(), "content": "edited"}))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "edited");
    }

    #[tokio::test]
    async fn put_file_writes_xlsx_bytes_and_refuses_a_stale_save() {
        use base64::Engine as _;
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("book.xlsx");
        std::fs::write(&target, b"PK-original").unwrap();
        let put = |body: Value| {
            HttpRequest::builder().method("PUT").uri("/api/file")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string())).unwrap()
        };
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let opened = super::current_etag(&target).unwrap();

        // A peer rewrites the file after the viewer opened it.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(&target, b"PK-written-by-a-worker").unwrap();
        let (status, _, body) = send(&app, put(json!({"path": target.to_str().unwrap(),
            "content_base64": b64(b"PK-from-viewer"), "expected_etag": opened}))).await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        assert_eq!(v["code"], "file_changed");
        assert_eq!(std::fs::read(&target).unwrap(), b"PK-written-by-a-worker", "the newer version is kept");

        // Saving against the CURRENT etag writes the exact bytes.
        let current = v["current_etag"].as_str().unwrap().to_string();
        let (status, _, body) = send(&app, put(json!({"path": target.to_str().unwrap(),
            "content_base64": b64(b"PK-from-viewer"), "expected_etag": current}))).await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(std::fs::read(&target).unwrap(), b"PK-from-viewer");
        assert_eq!(v["etag"].as_str().unwrap(), super::current_etag(&target).unwrap());
        assert!(std::fs::read_dir(dir.path()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains("amux-save")),
            "no temp file is left behind");

        // Binary content is refused for any other type, even a writable one.
        let (status, _, body) = send(&app, put(json!({"path": dir.path().join("x.md").to_str().unwrap(),
            "content_base64": b64(b"hi")}))).await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    }

    /// A file's creator is the first worker amux saw write it; a file nobody
    /// was seen writing answers null, measured.
    #[tokio::test]
    async fn creator_is_the_first_worker_that_wrote_the_file() {
        let st = state();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plan.md");
        std::fs::write(&file, "x").unwrap();
        let other = dir.path().join("plan.md.bak");
        std::fs::write(&other, "x").unwrap();
        let f = file.to_str().unwrap().to_string();
        let o = other.to_str().unwrap().to_string();
        st.store.write(move |c| {
            for (w, tool, path) in [("someone-else", "Write", o.as_str()), ("maker", "Write", f.as_str()), ("editor", "Edit", f.as_str())] {
                c.execute("INSERT INTO _amux_tool_events (worker_id, tool, detail, created_at) VALUES (?1, ?2, ?3, '2026-11-29T00:00:00Z')",
                    rusqlite::params![w, tool, json!({"input": path, "ok": true}).to_string()])?;
            }
            Ok(WriteOutcome { applied: true, events: vec![] })
        }).unwrap();
        let app = Router::new().nest("/api/file", routes()).with_state(st);
        let get = |p: &str| HttpRequest::builder().uri(format!("/api/file/creator?path={}", pct_encode_query(p))).body(Body::empty()).unwrap();
        let (status, _, body) = send(&app, get(file.to_str().unwrap())).await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["worker"], json!("maker"), "the first writer, not a later editor or a longer path: {v}");
        assert_eq!(v["source"], json!("tool_events"));
        let lone = dir.path().join("nobody.md");
        std::fs::write(&lone, "x").unwrap();
        let (_, _, body) = send(&app, get(lone.to_str().unwrap())).await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["worker"], Value::Null, "{v}");
        assert_eq!(v["measured"], json!(true), "nobody known is a measured answer: {v}");
    }

    #[tokio::test]
    async fn put_file_writes_texts_and_refuses_vectors() {
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("new/notes.md");
        let (status, _, body) = send(
            &app,
            HttpRequest::builder()
                .method("PUT")
                .uri("/api/file")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"path": target.to_str().unwrap(), "content": "hello"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["ok"], true);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello");

        // A .mdai computed-node file is writable via the normal save path
        // (AMUX-3256), so the MDAI UI does not need the upload bridge.
        let mdai = dir.path().join("graph/node.mdai");
        let (status, _, body) = send(
            &app,
            HttpRequest::builder().method("PUT").uri("/api/file")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"path": mdai.to_str().unwrap(), "content": "---\nsources: []\n---\nbody"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, StatusCode::OK, "mdai must be writable: {v}");
        assert_eq!(
            std::fs::read_to_string(&mdai).unwrap(),
            "---\nsources: []\n---\nbody"
        );

        // The Draw tab autosaves drawings and its library through this route.
        for name in ["d/arch.excalidraw", "d/library.excalidrawlib"] {
            let p = dir.path().join(name);
            let (status, _, body) = send(
                &app,
                HttpRequest::builder().method("PUT").uri("/api/file")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"path": p.to_str().unwrap(), "content": "{\"type\":\"excalidraw\"}"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await;
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(status, StatusCode::OK, "{name} must be writable: {v}");
            assert_eq!(std::fs::read_to_string(&p).unwrap(), "{\"type\":\"excalidraw\"}");
        }

        // Unlisted extension → 400 with python's message.
        let exe = dir.path().join("x.exe");
        let (status, _, body) = send(
            &app,
            HttpRequest::builder()
                .method("PUT")
                .uri("/api/file")
                .body(Body::from(
                    json!({"path": exe.to_str().unwrap(), "content": ""}).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], "file type not writable: .exe");

        // Every other text file saves: HTML, and a type no list ever named.
        for name in ["page.html", "App.vue", "notes.rst"] {
            let p = dir.path().join(name);
            let (status, _, body) = send(
                &app,
                HttpRequest::builder().method("PUT").uri("/api/file")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"path": p.to_str().unwrap(), "content": "<b>hi</b>\n"}).to_string()))
                    .unwrap(),
            )
            .await;
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(status, StatusCode::OK, "{name} must be writable: {v}");
            assert_eq!(std::fs::read_to_string(&p).unwrap(), "<b>hi</b>\n");
        }
        // A binary file under an extension no list names is still not overwritten as text.
        let blob = dir.path().join("model.weights");
        std::fs::write(&blob, [0u8, 159, 146, 150, 0, 1]).unwrap();
        let (status, _, body) = send(
            &app,
            HttpRequest::builder().method("PUT").uri("/api/file")
                .header("content-type", "application/json")
                .body(Body::from(json!({"path": blob.to_str().unwrap(), "content": "x"}).to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{}", String::from_utf8_lossy(&body));
        assert_eq!(std::fs::read(&blob).unwrap(), vec![0u8, 159, 146, 150, 0, 1], "the binary file is untouched");

        // Extensionless code-execution vector → 403 refused.
        let ak = dir.path().join("authorized_keys");
        let (status, _, body) = send(
            &app,
            HttpRequest::builder()
                .method("PUT")
                .uri("/api/file")
                .body(Body::from(
                    json!({"path": ak.to_str().unwrap(), "content": "ssh-ed25519 X"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], "refused: writing this file could execute code");
        assert!(!ak.exists());
    }

    // -- vtt ----------------------------------------------------------------

    #[tokio::test]
    async fn vtt_converts_srt_timestamps() {
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        let srt = dir.path().join("s.srt");
        std::fs::write(&srt, "1\n00:00:01,500 --> 00:00:03,250\nhello\n").unwrap();
        let (status, h, body) = send(
            &app,
            HttpRequest::builder()
                .uri(format!("/api/file/vtt?path={}", enc(srt.to_str().unwrap())))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h["content-type"], "text/vtt; charset=utf-8");
        assert_eq!(h["cache-control"], "no-store");
        let text = String::from_utf8(body).unwrap();
        assert!(text.starts_with("WEBVTT\n\n"));
        assert!(text.contains("00:00:01.500 --> 00:00:03.250"));
    }

    // -- prepare: durable job model ------------------------------------------

    #[test]
    fn prep_decision_covers_restart_orphans() {
        let now = 1_000_000i64;
        let row = |status: &str, progress: f64, error: &str, updated_at: i64| JobRow {
            status: status.into(),
            progress,
            error: error.into(),
            updated_at,
        };
        // no row: cache hit vs fresh start
        assert_eq!(prep_decision(None, true, now), PrepDecision::Ready);
        assert_eq!(prep_decision(None, false, now), PrepDecision::StartNew);
        // live running row reports (rounded) progress
        assert_eq!(
            prep_decision(Some(&row("running", 42.34, "", now - 5)), false, now),
            PrepDecision::Progress(42.3)
        );
        // running + stale heartbeat = the restart orphan: MUST restart, not
        // report a progress number nobody is advancing.
        assert_eq!(
            prep_decision(
                Some(&row("running", 42.3, "", now - JOB_STALE_S - 1)),
                false,
                now
            ),
            PrepDecision::StartNew
        );
        // error reports once (caller clears the row for retry)
        assert_eq!(
            prep_decision(
                Some(&row("error", 0.0, "ffmpeg exit 1: boom", now)),
                false,
                now
            ),
            PrepDecision::ErrorOnce("ffmpeg exit 1: boom".into())
        );
        // done + file present = ready; done + file GONE (pruned) restarts
        // instead of pointing at nothing forever.
        assert_eq!(
            prep_decision(Some(&row("done", 100.0, "", now)), true, now),
            PrepDecision::Ready
        );
        assert_eq!(
            prep_decision(Some(&row("done", 100.0, "", now)), false, now),
            PrepDecision::StartNew
        );
    }

    #[test]
    fn media_key_matches_python_derivation() {
        // Oracle RUN against real python (2026-08-09, not transcribed from
        // memory — the first draft of this constant was a from-memory guess
        // and failed against a correct implementation):
        //   $ python3 -c "import hashlib; print(hashlib.sha1(
        //         '/tmp/x.mkv|1700000000|12345'.encode()).hexdigest()[:24])"
        //   6eebad2c7ceb4210eec8f307
        let mut h = sha1::Sha1::new();
        h.update(b"/tmp/x.mkv|1700000000|12345");
        let key = &hex::encode(h.finalize())[..24];
        assert_eq!(key, "6eebad2c7ceb4210eec8f307");
    }

    #[tokio::test]
    async fn prepare_runs_a_durable_job_end_to_end() {
        if !ffmpeg_available() {
            eprintln!("SKIP prepare_runs_a_durable_job_end_to_end: ffmpeg not found");
            return;
        }
        let _guard = CACHE_LOCK.lock().await;
        let cache = tempfile::tempdir().unwrap();
        *MEDIA_CACHE_OVERRIDE.lock().unwrap() = Some(cache.path().to_path_buf());

        let st = state();
        let app = Router::new()
            .nest("/api/file", routes())
            .with_state(st.clone());
        let dir = tempfile::tempdir().unwrap();
        // Tiny lavfi-generated MKV — never a user file.
        let Some(src) = gen_fixture(dir.path(), "clip.mkv", &["-c:v", "libx264", "-c:a", "aac"])
        else {
            eprintln!("SKIP: fixture generation failed");
            *MEDIA_CACHE_OVERRIDE.lock().unwrap() = None;
            return;
        };
        let uri = format!("/api/file/prepare?path={}", enc(src.to_str().unwrap()));
        let (status, v) = get(&app, &uri).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["ready"], false, "{v}");
        assert_eq!(v["started"], true, "{v}");

        // The job row is DURABLE: visible in the shared DB, not process RAM.
        let meta = std::fs::metadata(&src).unwrap();
        let key = media_key(&src, &meta);
        let row_status: String = st
            .store
            .read()
            .unwrap()
            .query_row(
                "SELECT status FROM _amux_media_jobs WHERE key=?1",
                [&key],
                |r| r.get(0),
            )
            .expect("durable job row exists");
        assert!(
            row_status == "running" || row_status == "done",
            "{row_status}"
        );

        // Poll to completion.
        let mut ready = false;
        for _ in 0..120 {
            let (_, v) = get(&app, &uri).await;
            if v["ready"] == true {
                ready = true;
                let cached = v["cached_path"].as_str().unwrap();
                assert!(cached.ends_with(&format!("{key}.mp4")), "{cached}");
                assert!(Path::new(cached).exists());
                break;
            }
            assert!(v.get("error").is_none(), "job failed: {v}");
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        assert!(ready, "prepare never became ready");
        // Second call: instant cache hit.
        let (_, v) = get(&app, &uri).await;
        assert_eq!(v["ready"], true);
        *MEDIA_CACHE_OVERRIDE.lock().unwrap() = None;
    }

    #[tokio::test]
    async fn prepare_missing_ffmpeg_shape_and_guards() {
        let app = app();
        // guards identical to raw's
        let (status, v) = get(&app, "/api/file/prepare?path=").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"], "missing path");
        let (status, _) = get(
            &app,
            &format!("/api/file/prepare?path={}", enc("/nope/x.mkv")),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn prepare_non_video_is_honest_not_an_ffmpeg_error() {
        // A non-video (xlsx/pdf/zip/docx) must NOT be sent to ffmpeg — it used
        // to fail with "Invalid data found when processing input", which reads
        // like a corrupt file (amax-gtm bug 3). The gate returns before find_bin,
        // so this passes with or without ffmpeg on the box.
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        for name in ["deliverable.xlsx", "report.pdf", "bundle.zip", "doc.docx"] {
            let f = dir.path().join(name);
            std::fs::write(&f, b"PK\x03\x04 not really media").unwrap();
            let (status, v) = get(
                &app,
                &format!("/api/file/prepare?path={}", enc(f.to_str().unwrap())),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{name}: {v}");
            assert_eq!(v["ready"], false, "{name}: {v}");
            assert_eq!(v["reason"], "unsupported type", "{name}: {v}");
            assert!(
                v.get("error").is_none(),
                "{name} must not surface an ffmpeg error: {v}"
            );
        }
    }

    // -- transcode -----------------------------------------------------------

    #[tokio::test]
    async fn transcode_streams_fragmented_mp4() {
        if !ffmpeg_available() {
            eprintln!("SKIP transcode_streams_fragmented_mp4: ffmpeg not found");
            return;
        }
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        let Some(src) = gen_fixture(dir.path(), "clip.mkv", &["-c:v", "libx264", "-c:a", "aac"])
        else {
            eprintln!("SKIP: fixture generation failed");
            return;
        };
        let (status, h, body) = send(
            &app,
            HttpRequest::builder()
                .uri(format!(
                    "/api/file/transcode?path={}",
                    enc(src.to_str().unwrap())
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h["content-type"], "video/mp4");
        assert_eq!(h["cache-control"], "no-store");
        assert!(
            h.get("content-length").is_none(),
            "live pipe must not claim a length"
        );
        // Fragmented MP4 starts with an ftyp box.
        assert!(body.len() > 8, "got {} bytes", body.len());
        assert_eq!(&body[4..8], b"ftyp");
    }

    // -- library -------------------------------------------------------------

    #[tokio::test]
    async fn library_opf_scan_groups_formats_and_facets() {
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        let bookdir = dir.path().join("Author/Title");
        std::fs::create_dir_all(&bookdir).unwrap();
        std::fs::write(bookdir.join("Dune - Frank Herbert.epub"), b"e").unwrap();
        std::fs::write(bookdir.join("Dune - Frank Herbert.mobi"), b"mm").unwrap();
        std::fs::write(bookdir.join("cover.jpg"), b"jpg").unwrap();
        std::fs::write(
            bookdir.join("metadata.opf"),
            r#"<?xml version="1.0"?><package xmlns:dc="http://purl.org/dc/elements/1.1/">
               <metadata><dc:title>Dune</dc:title><dc:creator>Frank Herbert</dc:creator>
               <dc:subject>scifi</dc:subject>
               <meta name="calibre:series" content="Dune Chronicles"/></metadata></package>"#,
        )
        .unwrap();
        let (status, v) = get(
            &app,
            &format!("/api/library?path={}", enc(dir.path().to_str().unwrap())),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["is_library"], true);
        assert_eq!(v["source"], "opf");
        assert_eq!(v["count"], 1);
        let b = &v["books"][0];
        assert_eq!(b["title"], "Dune");
        assert_eq!(b["authors"], json!(["Frank Herbert"]));
        assert_eq!(b["tags"], json!(["scifi"]));
        assert_eq!(b["series"], "Dune Chronicles");
        // EPUB ranks before MOBI.
        assert_eq!(b["formats"][0]["fmt"], "EPUB");
        assert_eq!(b["formats"][1]["fmt"], "MOBI");
        assert_eq!(b["formats"][1]["size"], 2);
        assert!(b["cover"].as_str().unwrap().ends_with("cover.jpg"));
        assert_eq!(
            v["facets"]["authors"][0],
            json!({"name": "Frank Herbert", "count": 1})
        );
        assert_eq!(v["facets"]["formats"].as_array().unwrap().len(), 2);

        // Filename heuristics without an opf.
        let plain = dir.path().join("loose");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("Neuromancer - William Gibson.epub"), b"x").unwrap();
        let (_, v) = get(
            &app,
            &format!("/api/library?path={}", enc(plain.to_str().unwrap())),
        )
        .await;
        let b = &v["books"][0];
        assert_eq!(b["title"], "Neuromancer");
        assert_eq!(b["authors"], json!(["William Gibson"]));

        // Empty dir: honest not-a-library.
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let (status, v) = get(
            &app,
            &format!("/api/library?path={}", enc(empty.to_str().unwrap())),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["is_library"], false);
        assert_eq!(v["count"], 0);

        // Missing dir → 404 python shape.
        let (status, v) = get(&app, &format!("/api/library?path={}", enc("/nope/lib"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(v["error"], "not a directory");
    }

    #[tokio::test]
    async fn library_calibre_db_is_read_and_filtered_to_existing_files() {
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Minimal calibre schema subset the query reads.
        let con = rusqlite::Connection::open(root.join("metadata.db")).unwrap();
        con.execute_batch(
            "CREATE TABLE books(id INTEGER PRIMARY KEY, title TEXT, author_sort TEXT, path TEXT,
                 has_cover BOOL, pubdate TEXT, series_index REAL, timestamp TEXT);
             CREATE TABLE authors(id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_authors_link(id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
             CREATE TABLE tags(id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_tags_link(id INTEGER PRIMARY KEY, book INTEGER, tag INTEGER);
             CREATE TABLE series(id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_series_link(id INTEGER PRIMARY KEY, book INTEGER, series INTEGER);
             CREATE TABLE ratings(id INTEGER PRIMARY KEY, rating INTEGER);
             CREATE TABLE books_ratings_link(id INTEGER PRIMARY KEY, book INTEGER, rating INTEGER);
             CREATE TABLE data(id INTEGER PRIMARY KEY, book INTEGER, format TEXT, name TEXT,
                 uncompressed_size INTEGER);
             INSERT INTO books VALUES
                 (1,'Dune','Herbert','Herbert/Dune (1)',1,'1965-08-01T00:00:00+00:00',1.0,'2024-01-01'),
                 (2,'Ghost','Nobody','Nobody/Ghost (2)',0,NULL,NULL,'2024-01-02');
             INSERT INTO authors VALUES (1,'Frank Herbert');
             INSERT INTO books_authors_link VALUES (1,1,1);
             INSERT INTO tags VALUES (1,'scifi');
             INSERT INTO books_tags_link VALUES (1,1,1);
             INSERT INTO series VALUES (1,'Dune Chronicles');
             INSERT INTO books_series_link VALUES (1,1,1);
             INSERT INTO ratings VALUES (1,9);
             INSERT INTO books_ratings_link VALUES (1,1,1);
             INSERT INTO data VALUES (1,1,'EPUB','Dune - Frank Herbert',12345),
                                     (2,2,'EPUB','Ghost',1);",
        )
        .unwrap();
        drop(con);
        // Only book 1's file exists on disk; book 2 must be filtered out.
        let bdir = root.join("Herbert/Dune (1)");
        std::fs::create_dir_all(&bdir).unwrap();
        std::fs::write(bdir.join("Dune - Frank Herbert.epub"), b"e").unwrap();
        std::fs::write(bdir.join("cover.jpg"), b"jpg").unwrap();

        let (status, v) = get(
            &app,
            &format!("/api/library?path={}", enc(root.to_str().unwrap())),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["source"], "calibre");
        assert_eq!(
            v["count"], 1,
            "book with no on-disk file must be dropped: {v}"
        );
        let b = &v["books"][0];
        assert_eq!(b["id"], 1);
        assert_eq!(b["title"], "Dune");
        assert_eq!(b["authors"], json!(["Frank Herbert"]));
        assert_eq!(b["series"], "Dune Chronicles");
        assert_eq!(b["series_index"], 1.0);
        assert_eq!(b["rating"], 4.5);
        assert_eq!(b["pubdate"], "1965-08-01");
        assert_eq!(b["formats"][0]["fmt"], "EPUB");
        assert_eq!(b["formats"][0]["size"], 12345);
        assert!(b["cover"].as_str().unwrap().ends_with("cover.jpg"));
    }

    // -- misc contract -------------------------------------------------------

    #[tokio::test]
    async fn unknown_file_subpaths_are_python_404s() {
        let app = app();
        let (status, v) = get(&app, "/api/file/bogus").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(v["error"], "not found");
    }

    #[test]
    fn py_quote_matches_urllib_default_safe() {
        // urllib.parse.quote("/a b/ü.png") == '/a%20b/%C3%BC.png'
        assert_eq!(py_quote("/a b/ü.png"), "/a%20b/%C3%BC.png");
        assert_eq!(py_quote("/plain/path.mp4"), "/plain/path.mp4");
    }

    /// The route end to end: `?check=1` counts, a file is refused with JSON,
    /// and the streamed body is a zip that opens and holds the folder.
    #[tokio::test]
    async fn zip_route_streams_a_folder_that_unzips() {
        let app = app();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("my proj");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), "alpha").unwrap();
        std::fs::write(root.join("sub/b.txt"), "beta").unwrap();
        let q = enc(root.to_str().unwrap());

        let (status, v) = get(&app, &format!("/api/file/zip?path={q}&check=1")).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!((v["files"].as_u64(), v["dirs"].as_u64(), v["bytes"].as_u64()), (Some(2), Some(1), Some(9)));
        assert_eq!(v["name"], "my proj.zip");

        let (status, v) = get(&app, &format!("/api/file/zip?path={}", enc(root.join("a.txt").to_str().unwrap()))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        let (status, _) = get(&app, &format!("/api/file/zip?path={q}%2Fnope")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, h, body) = send(
            &app,
            HttpRequest::builder().uri(format!("/api/file/zip?path={q}")).body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h["content-type"], "application/zip");
        assert!(h["content-disposition"].to_str().unwrap().starts_with("attachment; filename=\"my proj.zip\""));
        let mut ar = zip::ZipArchive::new(std::io::Cursor::new(body)).unwrap();
        let mut s = String::new();
        std::io::Read::read_to_string(&mut ar.by_name("my proj/sub/b.txt").unwrap(), &mut s).unwrap();
        assert_eq!(s, "beta");
        assert!(ar.by_name("my proj/a.txt").is_ok());
    }
}
