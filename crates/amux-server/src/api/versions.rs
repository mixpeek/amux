//! Universal versioning, phase 1: every write the server makes to a file keeps
//! the content it replaced (docs/design/universal-versioning.md).
//!
//! Before this, a save from the file viewer overwrote the file, `/api/fs/delete`
//! unlinked it and an upload with `overwrite=1` replaced it, with no copy kept
//! anywhere amux could give back. Restic runs once a day, so an edit made and
//! overwritten within a day was gone.
//!
//! Storage:
//! - `<home>/objects/<aa>/<sha256>.gz`: immutable blobs, content-addressed, so
//!   identical bytes across files, workers and time are stored once.
//! - `<home>/objects/versions.db`: one row per version of an asset. Kept beside
//!   the blobs (and out of the 20+ GB amux.db and its contended writer thread)
//!   so the index and the content it points at are backed up and pruned together.
//!
//! An asset is named by a key: `file:/abs/path` here. Later phases add row
//! assets (`task:ID`, `crm:PPL-n`) to the same table and API.
//!
//! Every version records who wrote it (`actor`), how (`source`) and when. The
//! content that was on disk before amux first saw a file is recorded as
//! `source = pre_image`, `actor = unattributed`: amux does not know who wrote
//! it, and says so.
//!
//! Never stored as content (hash and size only, `stored = 0`, `reason` says
//! why): anything under `<home>/vault`, credential files (`*.env`, `*.pem`,
//! `*.key`, `auth-token`, `credentials*`), and files over
//! `AMUX_VERSIONS_MAX_BYTES` (default 100 MB).

use super::fs::{expanduser, is_dangerous_write, is_path_allowed, j, parse_body, parse_qs, pystr};
use super::AppState;
use axum::extract::Request;
use axum::http::{HeaderMap, Method};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Content larger than this is recorded by hash and size only.
const DEFAULT_MAX_BYTES: u64 = 100 * 1024 * 1024;
/// A folder delete keeps at most this many files' content; the rest are
/// counted in the reply so a partial capture is never silent.
const DIR_DELETE_FILE_CAP: usize = 5_000;

#[cfg(test)]
thread_local! {
    static TEST_ROOT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Point this thread's version store at `dir` (tests only). Without it a test
/// would write into the real `~/.amux/objects`.
#[cfg(test)]
pub(crate) fn set_test_root(dir: &Path) {
    TEST_ROOT.with(|r| *r.borrow_mut() = Some(dir.to_path_buf()));
}

// The write boundary between a blob and its row, for the SIGKILL test.
#[cfg(test)]
thread_local! {
    static AFTER_BLOB: std::cell::Cell<Option<fn()>> = const { std::cell::Cell::new(None) };
}

fn root() -> PathBuf {
    #[cfg(test)]
    {
        if let Some(p) = TEST_ROOT.with(|r| r.borrow().clone()) {
            return p;
        }
        return std::env::temp_dir().join(format!("amux-versions-test-{}", std::process::id()));
    }
    #[allow(unreachable_code)]
    crate::config::amux_home().join("objects")
}

#[cfg(test)]
thread_local! {
    static TEST_CAP: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with the size cap set to `cap` on this thread (tests only; the env
/// var is process-global and tests run in parallel).
#[cfg(test)]
fn with_cap<T>(cap: u64, f: impl FnOnce() -> T) -> T {
    TEST_CAP.with(|c| c.set(Some(cap)));
    let out = f();
    TEST_CAP.with(|c| c.set(None));
    out
}

fn max_bytes() -> u64 {
    #[cfg(test)]
    if let Some(c) = TEST_CAP.with(|c| c.get()) {
        return c;
    }
    std::env::var("AMUX_VERSIONS_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_MAX_BYTES)
}

const BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Switch to WAL, waiting for other openers. SQLite does not call the busy
/// handler for this lock upgrade, so several first openers of a new store got
/// "database is locked" at once whatever `busy_timeout` says.
fn use_wal(c: &Connection, wait: std::time::Duration) -> rusqlite::Result<()> {
    let start = std::time::Instant::now();
    loop {
        let Err(e) = c.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(())) else {
            return Ok(());
        };
        let busy = e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy);
        if !busy || start.elapsed() >= wait {
            tracing::warn!(target: "amux::versions", error = %e, busy, waited_ms = start.elapsed().as_millis() as u64,
                verdict = "version_store_wal_failed", measured = true, n_considered = 1,
                "the version store could not be opened; what this caller was keeping is lost");
            return Err(e);
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn open() -> rusqlite::Result<Connection> {
    let dir = root();
    let _ = std::fs::create_dir_all(&dir);
    let c = Connection::open(dir.join("versions.db"))?;
    c.busy_timeout(BUSY_WAIT)?;
    use_wal(&c, BUSY_WAIT)?;
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS versions (
             id        INTEGER PRIMARY KEY,
             asset     TEXT NOT NULL,
             seq       INTEGER NOT NULL,
             sha256    TEXT,
             size      INTEGER NOT NULL DEFAULT 0,
             stored    INTEGER NOT NULL DEFAULT 0,
             deleted   INTEGER NOT NULL DEFAULT 0,
             actor     TEXT NOT NULL,
             source    TEXT NOT NULL,
             reason    TEXT NOT NULL DEFAULT '',
             parent_id INTEGER,
             at        REAL NOT NULL,
             pinned    INTEGER NOT NULL DEFAULT 0,
             label     TEXT NOT NULL DEFAULT '',
             UNIQUE(asset, seq)
         );
         CREATE INDEX IF NOT EXISTS versions_sha ON versions(sha256);",
    )?;
    // A pinned version may carry a name ("sent to the client"). Added after
    // the table shipped, so an older store gains the column here.
    let has_label: bool = c
        .prepare("SELECT 1 FROM pragma_table_info('versions') WHERE name='label'")?
        .exists([])?;
    if !has_label {
        // Two openers may both see the column missing; the loser's
        // "duplicate column" is the column existing, which is the goal.
        if let Err(e) = c.execute_batch("ALTER TABLE versions ADD COLUMN label TEXT NOT NULL DEFAULT ''") {
            if !e.to_string().contains("duplicate column") {
                return Err(e);
            }
        }
    }
    Ok(c)
}

/// A file's asset key, from its resolved path: `/var/x` and `/private/var/x`
/// (one file on macOS) must name one history, and a delete resolves the path
/// before it removes it.
pub(crate) fn file_asset(p: &Path) -> String {
    format!("file:{}", pystr(&super::fs::resolve_nonstrict(p)))
}

/// Who is writing: the same resolution the board uses (policy, member,
/// worker header). A dashboard request without any of those is the owner's
/// browser or an unattributed client; it is named `dashboard`.
pub(crate) fn actor(headers: &HeaderMap) -> String {
    super::org::policy_actor(headers)
        .or_else(|| super::org::local_member_actor(headers))
        .map(str::to_string)
        .or_else(|| Some(super::groups::hdr_worker(headers)))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "dashboard".to_string())
}

/// The file of what the store never keeps, compiled in here and written beside
/// the status hook by `native_status::ensure_observer`, so both read one list.
pub(crate) const NEVER_STORE_TOML: &str =
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/hooks/version-never-store.toml"));
pub(crate) const NEVER_STORE_FILE: &str = "version-never-store.toml";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NeverStore {
    home_dirs: Vec<String>,
    names: Vec<String>,
    suffixes: Vec<String>,
    prefixes: Vec<String>,
    skip_dirs: Vec<String>,
}

fn never_store() -> &'static NeverStore {
    static R: std::sync::OnceLock<NeverStore> = std::sync::OnceLock::new();
    R.get_or_init(|| toml::from_str(NEVER_STORE_TOML).expect("version-never-store.toml is compiled in and tested"))
}

/// Whether the path is inside build output, a cache or another repo's internals.
fn in_skip_dir(p: &str) -> bool {
    never_store().skip_dirs.iter().any(|d| p.contains(d.as_str()))
}

/// Why this path's content must not be copied into the store, if it must not.
fn never_store_reason(p: &Path) -> Option<&'static str> {
    if p.starts_with(root()) {
        return Some("the version store itself");
    }
    never_store_reason_in(&crate::config::amux_home(), p)
}

fn never_store_reason_in(home: &Path, p: &Path) -> Option<&'static str> {
    let rules = never_store();
    if rules.home_dirs.iter().any(|d| p.starts_with(home.join(d))) {
        return Some("amux's vault or version store: content never kept");
    }
    let name = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let sensitive = rules.names.contains(&name)
        || rules.suffixes.iter().any(|x| name.ends_with(x.as_str()))
        || rules.prefixes.iter().any(|x| name.starts_with(x.as_str()));
    sensitive.then_some("credential file: hash only")
}

fn blob_path(sha: &str) -> PathBuf {
    root().join(&sha[..2]).join(format!("{sha}.gz"))
}

fn write_blob(sha: &str, bytes: &[u8]) -> std::io::Result<()> {
    let dest = blob_path(sha);
    if dest.exists() {
        // Reusing bytes already on disk: refresh the blob's mtime, so the orphan
        // sweep's grace period covers the row this writer is about to add.
        if let Ok(f) = std::fs::File::options().append(true).open(&dest) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension(format!("tmp-{}-{}", std::process::id(), rand_suffix()));
    {
        let f = std::fs::File::create(&tmp)?;
        let mut gz = flate2::write::GzEncoder::new(f, flate2::Compression::default());
        gz.write_all(bytes)?;
        gz.finish()?.sync_all()?;
    }
    std::fs::rename(&tmp, &dest).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn rand_suffix() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

fn read_blob(sha: &str) -> std::io::Result<Vec<u8>> {
    let f = std::fs::File::open(blob_path(sha))?;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(f).read_to_end(&mut out)?;
    Ok(out)
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug, Clone)]
pub(crate) struct Recorded {
    pub id: i64,
    pub seq: i64,
    /// False when the newest version already had these bytes (nothing new).
    pub new: bool,
}

struct Latest {
    id: i64,
    seq: i64,
    sha: Option<String>,
    deleted: bool,
}

fn latest(c: &Connection, asset: &str) -> rusqlite::Result<Option<Latest>> {
    c.query_row(
        "SELECT id, seq, sha256, deleted FROM versions WHERE asset=?1 ORDER BY seq DESC LIMIT 1",
        params![asset],
        |r| Ok(Latest { id: r.get(0)?, seq: r.get(1)?, sha: r.get(2)?, deleted: r.get::<_, i64>(3)? != 0 }),
    )
    .optional()
}

#[allow(clippy::too_many_arguments)]
fn insert(
    c: &Connection,
    asset: &str,
    sha: Option<&str>,
    size: u64,
    stored: bool,
    deleted: bool,
    actor: &str,
    source: &str,
    reason: &str,
    parent: Option<i64>,
) -> rusqlite::Result<Recorded> {
    // seq is computed inside the INSERT, so two writers recording the same
    // asset at once cannot both take the same number (one statement is atomic
    // in SQLite; a SELECT then INSERT is not).
    let (id, seq): (i64, i64) = c.query_row(
        "INSERT INTO versions(asset, seq, sha256, size, stored, deleted, actor, source, reason, parent_id, at)
         SELECT ?1, COALESCE(MAX(seq), 0) + 1, ?2,?3,?4,?5,?6,?7,?8,?9,?10 FROM versions WHERE asset=?1
         RETURNING id, seq",
        params![asset, sha, size as i64, stored as i64, deleted as i64, actor, source, reason, parent, now()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(Recorded { id, seq, new: true })
}

/// Record the file's current bytes as a version of it. Skips (returns
/// `new = false`) when the newest version already holds the same bytes.
/// A missing or non-regular file records nothing.
pub(crate) fn record_file(p: &Path, actor: &str, source: &str, parent: Option<i64>) -> Option<Recorded> {
    match record_file_inner(p, actor, source, parent) {
        Ok(r) => {
            // A new version is an event (file.version.recorded); a pre-image is
            // amux's own safety copy and a coalesced editor save is the same
            // version rewritten, so neither fires one.
            if let Some(rec) = r.as_ref().filter(|rec| rec.new && source != "pre_image") {
                crate::api::amux_events::emit("file.version.recorded", actor, serde_json::json!({
                    "path": pystr(p), "actor": actor, "source": source, "seq": rec.seq,
                    "size": std::fs::metadata(p).map(|m| m.len()).ok(),
                }));
            }
            r
        }
        Err(e) => {
            tracing::warn!(target: "amux::versions", path = %pystr(p), source, error = %e,
                verdict = "version_capture_failed", measured = true, n_considered = 1,
                "a version of this file could not be recorded");
            None
        }
    }
}

fn record_file_inner(p: &Path, actor: &str, source: &str, parent: Option<i64>) -> anyhow::Result<Option<Recorded>> {
    let meta = match std::fs::metadata(p) {
        Ok(m) if m.is_file() => m,
        _ => return Ok(None),
    };
    let asset = file_asset(p);
    let size = meta.len();
    let too_big = size > max_bytes();
    let skip_reason = never_store_reason(p)
        .map(str::to_string)
        .or_else(|| too_big.then(|| format!("over {} bytes: hash only", max_bytes())));
    // The bytes are read ONCE: the hash names exactly the bytes stored under
    // it, even if the file changes while this runs. A file over the cap is
    // hashed by streaming and never held in memory.
    let (sha, bytes) = if too_big {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        std::io::copy(&mut std::fs::File::open(p)?, &mut h)?;
        (hex::encode(h.finalize()), None)
    } else {
        let b = std::fs::read(p)?;
        (hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&b)), Some(b))
    };
    let size = bytes.as_ref().map(|b| b.len() as u64).unwrap_or(size);
    let c = open()?;
    if let Some(l) = latest(&c, &asset)? {
        if !l.deleted && l.sha.as_deref() == Some(sha.as_str()) {
            heal_blob(&c, &sha, bytes.as_deref());
            return Ok(Some(Recorded { id: l.id, seq: l.seq, new: false }));
        }
    }
    let stored = skip_reason.is_none() && bytes.is_some();
    if let (true, Some(b)) = (stored, bytes.as_deref()) {
        write_blob(&sha, b)?;
    }
    #[cfg(test)]
    AFTER_BLOB.with(|h| if let Some(f) = h.get() { f() });
    let r = insert(&c, &asset, Some(&sha), size, stored, false, actor, source,
        skip_reason.as_deref().unwrap_or(""), parent)?;
    tracing::info!(target: "amux::versions", asset = %asset, seq = r.seq, source, actor,
        stored, verdict = "version_recorded", measured = true, n_considered = 1, "file version recorded");
    Ok(Some(r))
}

/// Like [`record_file`], for a writer that saves every few seconds (the
/// collaborative editor). Saves by the same actor and source within `window_s`
/// of the newest version update that version instead of adding one, so a
/// typing session is one version. The bytes from before the session are kept
/// separately by [`record_pre_image`].
/// The actor of each non-pre-image version of `p`, oldest first.
#[cfg(test)]
pub(crate) fn actors_of(p: &Path) -> Vec<String> {
    let c = open().unwrap();
    let mut q = c.prepare("SELECT actor FROM versions WHERE asset=?1 AND source != 'pre_image' ORDER BY seq").unwrap();
    q.query_map([file_asset(p)], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

pub(crate) fn record_file_coalesced(p: &Path, actor: &str, source: &str, window_s: f64) -> Option<Recorded> {
    let asset = file_asset(p);
    let recent: Option<i64> = open()
        .and_then(|c| {
            c.query_row(
                "SELECT id FROM versions WHERE asset=?1 AND seq=(SELECT MAX(seq) FROM versions WHERE asset=?1)
                 AND actor=?2 AND source=?3 AND pinned=0 AND deleted=0 AND at >= ?4",
                params![asset, actor, source, now() - window_s],
                |r| r.get(0),
            )
            .optional()
        })
        .ok()
        .flatten();
    let Some(id) = recent else {
        return record_file(p, actor, source, None);
    };
    let r = (|| -> anyhow::Result<Recorded> {
        let bytes = std::fs::read(p)?;
        let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes));
        let stored = never_store_reason(p).is_none() && (bytes.len() as u64) <= max_bytes();
        if stored {
            write_blob(&sha, &bytes)?;
        }
        let c = open()?;
        let seq: i64 = c.query_row(
            "UPDATE versions SET sha256=?2, size=?3, stored=?4, at=?5 WHERE id=?1 RETURNING seq",
            params![id, sha, bytes.len() as i64, stored as i64, now()],
            |r| r.get(0),
        )?;
        Ok(Recorded { id, seq, new: false })
    })();
    match r {
        Ok(r) => Some(r),
        Err(e) => {
            tracing::warn!(target: "amux::versions", path = %pystr(p), source, error = %e,
                verdict = "version_capture_failed", measured = true, n_considered = 1,
                "an editor save could not be recorded");
            None
        }
    }
}

/// Before amux overwrites or deletes a file, keep what is there now. The
/// bytes amux has never seen are attributed to nobody.
pub(crate) fn record_pre_image(p: &Path) -> Option<Recorded> {
    record_file(p, "unattributed", "pre_image", None)
}

/// Keep a file's last content, then mark it deleted.
pub(crate) fn record_delete(p: &Path, actor: &str) -> bool {
    let kept = record_pre_image(p);
    let r = (|| -> anyhow::Result<()> {
        let c = open()?;
        insert(&c, &file_asset(p), None, 0, false, true, actor, "delete", "", kept.map(|k| k.id))?;
        Ok(())
    })();
    if let Err(e) = &r {
        tracing::warn!(target: "amux::versions", path = %pystr(p), error = %e,
            verdict = "version_capture_failed", measured = true, n_considered = 1,
            "a delete could not be recorded");
    }
    r.is_ok()
}

/// Record every file below `dir` before the folder is removed. Returns
/// (files recorded, files not recorded because the cap was reached).
pub(crate) fn record_dir_delete(dir: &Path, actor: &str) -> (usize, usize) {
    let mut kept = 0usize;
    let mut skipped = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let path = e.path();
            if ft.is_dir() {
                let name = e.file_name().to_string_lossy().to_string();
                if !matches!(name.as_str(), ".git" | "node_modules" | "target" | ".venv" | "venv" | "__pycache__") {
                    stack.push(path);
                }
            } else if ft.is_file() {
                if kept >= DIR_DELETE_FILE_CAP {
                    skipped += 1;
                } else if record_delete(&path, actor) {
                    kept += 1;
                }
            }
        }
    }
    if skipped > 0 {
        tracing::warn!(target: "amux::versions", dir = %pystr(dir), kept, skipped,
            verdict = "version_dir_capture_capped", measured = true, n_considered = kept + skipped,
            "folder delete: some files were removed without a kept version");
    }
    (kept, skipped)
}

/// The newest version already holds these bytes, but a stored row's blob is
/// missing (a crash, a sweep racing a reuse, a lost disk sector): put the
/// blob back from the bytes in hand. Logged so a sweep can count it.
fn heal_blob(c: &Connection, sha: &str, bytes: Option<&[u8]>) {
    let Some(b) = bytes else { return };
    if blob_path(sha).exists() {
        return;
    }
    let stored: bool = c
        .query_row("SELECT 1 FROM versions WHERE sha256=?1 AND stored=1 LIMIT 1", params![sha], |_| Ok(()))
        .optional()
        .ok()
        .flatten()
        .is_some();
    if stored && write_blob(sha, b).is_ok() {
        tracing::warn!(target: "amux::versions", sha, verdict = "version_blob_healed", measured = true,
            n_considered = 1, "a version's missing blob was rewritten from the same bytes");
    }
}

/// Blobs and temp files younger than this are never swept: a writer stores
/// the blob first and its row a moment later (`record_file_inner`).
pub(crate) const ORPHAN_GRACE_S: u64 = 3600;

pub(crate) fn orphan_grace_s() -> u64 {
    crate::environment::process("AMUX_VERSIONS_ORPHAN_GRACE_S")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(ORPHAN_GRACE_S)
}

/// What one orphan sweep found and did.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub(crate) struct OrphanSweep {
    pub blobs: usize,
    pub referenced: usize,
    pub young: usize,
    pub removed: usize,
    pub bytes_freed: u64,
    pub temps_removed: usize,
    pub errors: usize,
}

/// Delete blobs no version row names, and temp files a killed writer left.
/// A crash between the blob write and the row insert leaves exactly such a
/// blob; so does a coalesced editor save that replaced its version's bytes.
/// Each candidate is re-checked against the index just before removal.
pub(crate) fn sweep_orphans(grace_s: u64) -> anyhow::Result<OrphanSweep> {
    use std::collections::HashSet;
    let c = open()?;
    let referenced: HashSet<String> = {
        let mut q = c.prepare("SELECT DISTINCT sha256 FROM versions WHERE sha256 IS NOT NULL")?;
        let rows = q.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(grace_s);
    let mut out = OrphanSweep::default();
    for shard in std::fs::read_dir(root())?.flatten() {
        let name = shard.file_name().to_string_lossy().to_string();
        if name.len() != 2 || !shard.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        for f in std::fs::read_dir(shard.path())?.flatten() {
            let fname = f.file_name().to_string_lossy().to_string();
            let Ok(meta) = f.metadata() else { continue };
            let old = meta.modified().map(|m| m <= cutoff).unwrap_or(false);
            if fname.contains(".tmp-") {
                if old {
                    match std::fs::remove_file(f.path()) {
                        Ok(()) => out.temps_removed += 1,
                        Err(_) => out.errors += 1,
                    }
                }
                continue;
            }
            let Some(sha) = fname.strip_suffix(".gz") else { continue };
            out.blobs += 1;
            if referenced.contains(sha) {
                out.referenced += 1;
                continue;
            }
            if !old {
                out.young += 1;
                continue;
            }
            let now_named = c
                .query_row("SELECT 1 FROM versions WHERE sha256=?1 LIMIT 1", params![sha], |_| Ok(()))
                .optional()?
                .is_some();
            if now_named {
                out.referenced += 1;
                continue;
            }
            match std::fs::remove_file(f.path()) {
                Ok(()) => {
                    out.removed += 1;
                    out.bytes_freed += meta.len();
                }
                Err(_) => out.errors += 1,
            }
        }
    }
    tracing::info!(target: "amux::versions", blobs = out.blobs, referenced = out.referenced, young = out.young,
        removed = out.removed, bytes_freed = out.bytes_freed, temps_removed = out.temps_removed,
        errors = out.errors, grace_s, verdict = "version_orphans_swept", measured = true,
        n_considered = out.blobs, "orphan blob sweep");
    Ok(out)
}

/// At most this many distinct stored blobs are stat'ed per check, newest first.
pub(crate) const MISSING_BLOB_CHECK_CAP: usize = 20_000;

/// Version rows that say their content is stored whose blob file is gone.
/// Returns (distinct blobs checked, total distinct stored blobs, missing
/// `(id, asset, sha)` with the newest row naming each missing blob).
pub(crate) type MissingBlobs = (usize, usize, Vec<(i64, String, String)>);

pub(crate) fn missing_blobs() -> anyhow::Result<MissingBlobs> {
    let c = open()?;
    let total: i64 = c.query_row(
        "SELECT COUNT(DISTINCT sha256) FROM versions WHERE stored=1 AND sha256 IS NOT NULL", [], |r| r.get(0))?;
    let mut q = c.prepare(
        "SELECT MAX(id), asset, sha256 FROM versions WHERE stored=1 AND sha256 IS NOT NULL
         GROUP BY sha256 ORDER BY MAX(id) DESC LIMIT ?1",
    )?;
    let rows = q
        .query_map(params![MISSING_BLOB_CHECK_CAP as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<(i64, String, String)>>>()?;
    let checked = rows.len();
    let missing = rows.into_iter().filter(|(_, _, sha)| !blob_path(sha).exists()).collect();
    Ok((checked, total as usize, missing))
}

/// How long each tier of an asset's history keeps every version, by days.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Retention {
    /// Every version younger than this is kept.
    pub keep_all_days: f64,
    /// Then one version per day until this age; one per month after it.
    pub keep_daily_days: f64,
}

impl Default for Retention {
    fn default() -> Self {
        Retention { keep_all_days: 30.0, keep_daily_days: 182.0 }
    }
}

impl Retention {
    /// The scoped settings for `actor` (a worker name resolves worker > group
    /// > global; anyone else reads the global value), defaults otherwise.
    pub(crate) fn for_actor(actor: &str) -> Self {
        let scope = if actor.is_empty() || actor.contains(['/', ' ']) {
            crate::environment::Scope::Global
        } else {
            crate::environment::Scope::Lane(actor)
        };
        let read = |key: &str, default: f64| {
            crate::environment::resolve(scope, key)
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(default)
        };
        let d = Self::default();
        let keep_all_days = read("AMUX_VERSIONS_KEEP_ALL_DAYS", d.keep_all_days);
        let keep_daily_days = read("AMUX_VERSIONS_KEEP_DAILY_DAYS", d.keep_daily_days).max(keep_all_days);
        Retention { keep_all_days, keep_daily_days }
    }

    /// The longer of two policies, so a worker or group that keeps more wins.
    fn widest(self, o: Self) -> Self {
        Retention {
            keep_all_days: self.keep_all_days.max(o.keep_all_days),
            keep_daily_days: self.keep_daily_days.max(o.keep_daily_days),
        }
    }
}

/// One version, as the thinning sees it.
#[derive(Debug, Clone)]
pub(crate) struct Thin {
    pub id: i64,
    pub seq: i64,
    pub at: f64,
    pub pinned: bool,
}

/// Which versions of one asset to delete under `policy` at `now`. Kept:
/// the newest version, every pinned one, every version younger than
/// `keep_all_days`, then the newest version of each UTC day until
/// `keep_daily_days`, then the newest of each UTC month.
pub(crate) fn thin(rows: &[Thin], policy: Retention, now: f64) -> Vec<i64> {
    use chrono::{Datelike, TimeZone};
    let newest = rows.iter().map(|r| r.seq).max();
    let mut by_bucket: std::collections::HashMap<(u8, i64), &Thin> = std::collections::HashMap::new();
    let mut candidates = Vec::new();
    for r in rows {
        let age_days = (now - r.at) / 86_400.0;
        if age_days < policy.keep_all_days {
            continue;
        }
        let bucket = if age_days < policy.keep_daily_days {
            (0u8, (r.at / 86_400.0).floor() as i64)
        } else {
            let t = chrono::Utc.timestamp_opt(r.at as i64, 0).single().unwrap_or_default();
            (1u8, i64::from(t.year()) * 12 + i64::from(t.month0()))
        };
        // The newest and pinned versions still claim their bucket, so an older
        // save the same day goes; they are just never candidates themselves.
        if Some(r.seq) != newest && !r.pinned {
            candidates.push((bucket, r));
        }
        let keep = by_bucket.entry(bucket).or_insert(r);
        if r.seq > keep.seq {
            *keep = r;
        }
    }
    candidates
        .into_iter()
        .filter(|(b, r)| by_bucket.get(b).map(|k| k.id != r.id).unwrap_or(false))
        .map(|(_, r)| r.id)
        .collect()
}

/// What one retention pass did.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub(crate) struct Pruned {
    pub assets: usize,
    pub versions: usize,
    pub pruned: usize,
    pub pinned_kept: usize,
}

/// Thin every asset's history (see [`thin`]). Rows go; the blobs they freed
/// are deleted by the orphan sweep that runs after this. `policy_for` names
/// the policy of one actor; an asset takes the widest among its writers.
pub(crate) fn prune(now: f64, policy_for: impl Fn(&str) -> Retention) -> anyhow::Result<Pruned> {
    let c = open()?;
    let mut rows: std::collections::BTreeMap<String, Vec<(Thin, String)>> = std::collections::BTreeMap::new();
    {
        let mut q = c.prepare("SELECT asset, id, seq, at, pinned, actor FROM versions")?;
        let it = q.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, Thin { id: r.get(1)?, seq: r.get(2)?, at: r.get(3)?, pinned: r.get::<_, i64>(4)? != 0 }, r.get::<_, String>(5)?))
        })?;
        for row in it {
            let (asset, t, actor) = row?;
            rows.entry(asset).or_default().push((t, actor));
        }
    }
    let mut cache: std::collections::HashMap<String, Retention> = std::collections::HashMap::new();
    let mut out = Pruned { assets: rows.len(), ..Default::default() };
    let mut doomed = Vec::new();
    for versions in rows.values() {
        out.versions += versions.len();
        out.pinned_kept += versions.iter().filter(|(t, _)| t.pinned).count();
        let mut policy: Option<Retention> = None;
        for (_, actor) in versions {
            let p = *cache.entry(actor.clone()).or_insert_with(|| policy_for(actor));
            policy = Some(policy.map_or(p, |q| q.widest(p)));
        }
        let thins: Vec<Thin> = versions.iter().map(|(t, _)| t.clone()).collect();
        doomed.extend(thin(&thins, policy.unwrap_or_default(), now));
    }
    for chunk in doomed.chunks(500) {
        let ids = chunk.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        // `pinned = 0` again here: a pin made while this pass ran still holds.
        out.pruned += c.execute(&format!("DELETE FROM versions WHERE pinned = 0 AND id IN ({ids})"), [])?;
    }
    tracing::info!(target: "amux::versions", assets = out.assets, versions = out.versions, pruned = out.pruned,
        pinned_kept = out.pinned_kept, verdict = "version_retention_pruned", measured = true,
        n_considered = out.versions, "version retention pass");
    Ok(out)
}

/// Pin (keep forever, optionally named) or unpin one version of a file.
pub(crate) fn set_pin(p: &Path, id: i64, pinned: bool, label: &str) -> anyhow::Result<bool> {
    let c = open()?;
    let n = c.execute(
        "UPDATE versions SET pinned=?3, label=?4 WHERE id=?1 AND asset=?2",
        params![id, file_asset(p), pinned as i64, if pinned { label } else { "" }],
    )?;
    Ok(n == 1)
}

/// Add the version row for a pre-image the status hook kept before a file
/// tool ran (`native-status.py` `keep_pre_image`: it wrote the blob, this
/// names it). `event_ts` is when the tool was about to run. Nothing is added
/// when the bytes are already the newest version, when the path is one whose
/// content is never kept (the blob is removed), when the blob is missing, or
/// when a version newer than the edge already exists: the post-edit capture
/// came first and a pre-image on top would read as the current content.
pub(crate) fn adopt_pre_image(p: &Path, sha: &str, size: u64, worker: &str, event_ts: f64) -> anyhow::Result<&'static str> {
    if !worker_capture_on() {
        return Ok("capture_off");
    }
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) || !p.is_absolute() {
        return Ok("malformed");
    }
    let c = open()?;
    let named = |c: &Connection| -> rusqlite::Result<bool> {
        Ok(c.query_row("SELECT 1 FROM versions WHERE sha256=?1 LIMIT 1", params![sha], |_| Ok(()))
            .optional()?
            .is_some())
    };
    let s = pystr(p);
    if never_store_reason(p).is_some() || in_skip_dir(&s) {
        if !named(&c)? {
            let _ = std::fs::remove_file(blob_path(sha));
        }
        return Ok("never_stored");
    }
    if !blob_path(sha).exists() {
        return Ok("blob_missing");
    }
    let asset = file_asset(p);
    let newest: Option<(Option<String>, bool, f64)> = c
        .query_row(
            "SELECT sha256, deleted, at FROM versions WHERE asset=?1 ORDER BY seq DESC LIMIT 1",
            params![asset],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?)),
        )
        .optional()?;
    if let Some((nsha, deleted, at)) = newest {
        if !deleted && nsha.as_deref() == Some(sha) {
            return Ok("already_newest");
        }
        if at >= event_ts {
            // The edit's own version was recorded first. When every version is
            // younger than this edge, its bytes are the oldest known: they go
            // below them all. Between two versions the order is not known.
            let (oldest_sha, oldest_at): (Option<String>, f64) = c.query_row(
                "SELECT sha256, at FROM versions WHERE asset=?1 ORDER BY seq LIMIT 1", params![asset],
                |r| Ok((r.get(0)?, r.get(1)?)))?;
            if oldest_sha.as_deref() == Some(sha) {
                return Ok("already_kept");
            }
            if oldest_at < event_ts {
                return Ok("late");
            }
            c.execute(
                "INSERT INTO versions(asset, seq, sha256, size, stored, deleted, actor, source, reason, parent_id, at)
                 SELECT ?1, MIN(MIN(seq), 1) - 1, ?2, ?3, 1, 0, 'unattributed', 'pre_image', ?4, NULL, ?5 FROM versions WHERE asset=?1",
                params![asset, sha, size as i64, format!("before an edit by {worker}"), event_ts],
            )?;
            tracing::info!(target: "amux::versions", asset = %asset, source = "pre_image", worker,
                verdict = "version_recorded", late = true, measured = true, n_considered = 1,
                "pre-image recorded below the edit that arrived before it");
            return Ok("recorded");
        }
    }
    let r = insert(&c, &asset, Some(sha), size, true, false, "unattributed", "pre_image",
        &format!("before an edit by {worker}"), None)?;
    tracing::info!(target: "amux::versions", asset = %asset, seq = r.seq, source = "pre_image", worker,
        verdict = "version_recorded", measured = true, n_considered = 1, "pre-image of a worker edit recorded");
    Ok("recorded")
}

/// One version from an older history store (universal versioning, item 7).
/// It goes below every version the asset already has (a lower `seq`), so the
/// newest version stays the newest and editor-session folding is untouched.
/// Idempotent: the same bytes at the same time from the same source are kept
/// once. Returns whether a row was added.
pub(crate) fn import_version(c: &Connection, p: &Path, bytes: &[u8], at: f64, source: &str, reason: &str) -> anyhow::Result<bool> {
    if never_store_reason(p).is_some() {
        return Ok(false);
    }
    let asset = file_asset(p);
    let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes));
    let seen: i64 = c.query_row(
        "SELECT COUNT(*) FROM versions WHERE asset=?1 AND sha256=?2 AND source=?3 AND at=?4",
        params![asset, sha, source, at],
        |r| r.get(0),
    )?;
    if seen > 0 {
        return Ok(false);
    }
    write_blob(&sha, bytes)?;
    c.execute(
        "INSERT INTO versions(asset, seq, sha256, size, stored, deleted, actor, source, reason, parent_id, at)
         SELECT ?1, MIN(COALESCE(MIN(seq), 1), 1) - 1, ?2, ?3, 1, 0, 'unattributed', ?4, ?5, NULL, ?6 FROM versions WHERE asset=?1",
        params![asset, sha, bytes.len() as i64, source, reason, at],
    )?;
    Ok(true)
}

/// What one import pass found and added, per older store.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Imported {
    pub considered: usize,
    pub added: usize,
    pub failed: usize,
}

/// `20261114T173850` or `20261021T210857669Z` (UTC) as epoch seconds.
fn legacy_stamp(s: &str) -> Option<f64> {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 14 {
        return None;
    }
    let base = chrono::NaiveDateTime::parse_from_str(&digits[..14], "%Y%m%d%H%M%S").ok()?.and_utc().timestamp() as f64;
    let ms = digits.get(14..17).and_then(|m| m.parse::<f64>().ok()).unwrap_or(0.0) / 1000.0;
    Some(base + ms)
}

/// Copy the older history stores into this one, reading them only: worker
/// memory's `.history/<worker>-<time>.md` (each the memory before a curate)
/// and each HTML app's `.snapshots/<time>-<reason>/` (index.html and
/// page.db). The old stores are never changed or deleted. Email drafts keep
/// their earlier words inside the approval (`edits[]`); those are listed by
/// the outbound record, not imported as files.
pub(crate) fn import_legacy(memory_dir: &Path, pages_root: &Path) -> anyhow::Result<(Imported, Imported)> {
    if !worker_capture_on() {
        return Ok((Imported::default(), Imported::default()));
    }
    let c = open()?;
    let mut mem = Imported::default();
    // Newest first, so each older one lands below the one after it.
    let mut kept: Vec<(f64, PathBuf, PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(memory_dir.join(".history")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some(stem) = name.strip_suffix(".md") else { continue };
            let Some((worker, stamp)) = stem.rsplit_once('-') else { continue };
            let Some(at) = legacy_stamp(stamp) else { continue };
            kept.push((at, e.path(), memory_dir.join(format!("{worker}.md"))));
        }
    }
    kept.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (at, from, target) in kept {
        mem.considered += 1;
        match std::fs::read(&from).map_err(anyhow::Error::from).and_then(|b| import_version(&c, &target, &b, at, "import_memory_history", "kept before a curate")) {
            Ok(true) => mem.added += 1,
            Ok(false) => {}
            Err(e) => {
                mem.failed += 1;
                tracing::warn!(target: "amux::versions", from = %from.display(), error = %e, verdict = "version_import_failed", "an older memory version could not be imported");
            }
        }
    }
    let mut pages = Imported::default();
    let mut snaps: Vec<(f64, PathBuf, PathBuf, String)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(pages_root) {
        for page in rd.flatten() {
            let Ok(sd) = std::fs::read_dir(page.path().join(".snapshots")) else { continue };
            for snap in sd.flatten() {
                let id = snap.file_name().to_string_lossy().to_string();
                let Some(at) = legacy_stamp(id.split('-').next().unwrap_or("")) else { continue };
                let reason = id.split_once('-').map(|x| x.1.to_string()).unwrap_or_default();
                for f in ["index.html", "page.db"] {
                    if snap.path().join(f).is_file() {
                        snaps.push((at, snap.path().join(f), page.path().join(f), reason.clone()));
                    }
                }
            }
        }
    }
    snaps.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (at, from, target, reason) in snaps {
        pages.considered += 1;
        match std::fs::read(&from).map_err(anyhow::Error::from).and_then(|b| import_version(&c, &target, &b, at, "import_page_snapshot", &reason)) {
            Ok(true) => pages.added += 1,
            Ok(false) => {}
            Err(e) => {
                pages.failed += 1;
                tracing::warn!(target: "amux::versions", from = %from.display(), error = %e, verdict = "version_import_failed", "an older app snapshot could not be imported");
            }
        }
    }
    tracing::info!(target: "amux::versions", measured = true,
        memory_considered = mem.considered, memory_added = mem.added, memory_failed = mem.failed,
        pages_considered = pages.considered, pages_added = pages.added, pages_failed = pages.failed,
        verdict = "version_legacy_imported", "older history stores copied into the version store");
    Ok((mem, pages))
}

/// At most this many paths are captured from one report.
const REPORT_CAP: usize = 200;

/// Whether capture of worker writes is on (`AMUX_VERSIONS_WORKER_WRITES=0` turns it off).
fn worker_capture_on() -> bool {
    !matches!(std::env::var("AMUX_VERSIONS_WORKER_WRITES").as_deref(), Ok("0") | Ok("false") | Ok("off"))
}

/// The path a Claude Code file tool wrote, from the hook's input summary
/// (`hook-report.sh` sends `file_path` / `notebook_path` alone for these tools).
pub(crate) fn edited_path(tool: &str, input: &str) -> Option<PathBuf> {
    if !matches!(tool, "Write" | "Edit" | "MultiEdit" | "NotebookEdit") {
        return None;
    }
    let p = PathBuf::from(input.trim());
    p.is_absolute().then_some(p)
}

/// Record a version of every path a worker wrote, off the request thread.
/// `source` is `edit_tool` (a file tool's PostToolUse) or `bash_observed`
/// (a file whose mtime moved during a Bash command). Build output and caches
/// are skipped; a report over the cap is logged with how many were left out.
pub(crate) fn record_worker_writes(paths: Vec<PathBuf>, worker: String, source: &'static str) {
    if !worker_capture_on() || paths.is_empty() || worker.is_empty() {
        return;
    }
    // Fire and forget: the hook request must not wait on hashing and gzip.
    drop(tokio::task::spawn_blocking(move || {
        let n = paths.len();
        let mut kept = 0usize;
        let mut skipped = 0usize;
        for p in paths.into_iter().take(REPORT_CAP) {
            let s = pystr(&p);
            if in_skip_dir(&s) {
                skipped += 1;
                continue;
            }
            if let Some(r) = record_file(&p, &worker, source, None) {
                if r.new {
                    kept += 1;
                }
            }
        }
        if n > REPORT_CAP {
            tracing::warn!(target: "amux::versions", worker = %worker, source, reported = n, cap = REPORT_CAP,
                verdict = "version_report_capped", measured = true, n_considered = n,
                "a worker write report was over the cap; the rest were not versioned");
        }
        tracing::debug!(target: "amux::versions", worker = %worker, source, kept, skipped,
            measured = true, n_considered = n, "worker writes versioned");
    }));
}

fn row_json(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, i64>(0)?,
        "seq": r.get::<_, i64>(1)?,
        "sha256": r.get::<_, Option<String>>(2)?,
        "size": r.get::<_, i64>(3)?,
        "stored": r.get::<_, i64>(4)? != 0,
        "deleted": r.get::<_, i64>(5)? != 0,
        "actor": r.get::<_, String>(6)?,
        "source": r.get::<_, String>(7)?,
        "reason": r.get::<_, String>(8)?,
        "parent_id": r.get::<_, Option<i64>>(9)?,
        "at": r.get::<_, f64>(10)?,
        "pinned": r.get::<_, i64>(11)? != 0,
        "label": r.get::<_, String>(12)?,
    }))
}

const COLS: &str = "id, seq, sha256, size, stored, deleted, actor, source, reason, parent_id, at, pinned, label";

fn qpath(query: &str) -> Result<PathBuf, Box<Response>> {
    let qs = parse_qs(query);
    let raw = qs.iter().find(|(k, _)| k == "path").map(|(_, v)| v.as_str()).unwrap_or("");
    check_path(raw)
}

fn check_path(raw: &str) -> Result<PathBuf, Box<Response>> {
    if raw.is_empty() {
        return Err(Box::new(j(400, json!({"error": "missing path"}))));
    }
    let p = expanduser(raw);
    if !p.is_absolute() {
        return Err(Box::new(j(400, json!({"error": "absolute path required"}))));
    }
    if !is_path_allowed(&p) {
        return Err(Box::new(j(403, json!({"error": "access denied"}))));
    }
    Ok(p)
}

/// GET /api/versions?path=… — every version of a file, newest first.
async fn list(req: Request) -> Response {
    if req.method() != Method::GET {
        return j(405, json!({"error": "GET only"}));
    }
    let p = match qpath(req.uri().query().unwrap_or("")) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let asset = file_asset(&p);
    let out = (|| -> rusqlite::Result<Vec<Value>> {
        let c = open()?;
        let mut st = c.prepare(&format!("SELECT {COLS} FROM versions WHERE asset=?1 ORDER BY seq DESC LIMIT 500"))?;
        let rows = st.query_map(params![asset], row_json)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })();
    match out {
        Ok(rows) => {
            let mut sources: Vec<String> = rows.iter().filter_map(|r| r["source"].as_str().map(str::to_string)).collect();
            sources.sort();
            sources.dedup();
            let since = rows.last().and_then(|r| r["at"].as_f64());
            j(200, json!({
                "asset": asset,
                "path": pystr(&p),
                "versions": rows,
                "measured": true,
                "n_considered": rows.len(),
                "captured_by": sources,
                "coverage_since": since,
                "note": "amux keeps versions of saves, uploads, deletes and restores made through amux. Edits made outside amux appear only once amux next writes the file.",
            }))
        }
        Err(e) => j(500, json!({"error": e.to_string(), "measured": false, "why_unmeasured": "version index unreadable"})),
    }
}

fn qid(query: &str) -> Option<i64> {
    parse_qs(query).into_iter().find(|(k, _)| k == "id").and_then(|(_, v)| v.parse().ok())
}

/// The version `id` of the file at `p`, refused when it belongs to another
/// asset (a caller allowed to read `p` must not read some other file's
/// content by guessing ids).
fn version_of(p: &Path, id: i64) -> Result<Value, Box<Response>> {
    let found = open().and_then(|c| {
        c.query_row(
            &format!("SELECT {COLS} FROM versions WHERE id=?1 AND asset=?2"),
            params![id, file_asset(p)],
            row_json,
        )
        .optional()
    });
    match found {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Err(Box::new(j(404, json!({"error": "no such version of this file"})))),
        Err(e) => Err(Box::new(j(500, json!({"error": e.to_string()})))),
    }
}

/// GET /api/versions/content?path=…&id=… — the bytes of one version.
async fn content(req: Request) -> Response {
    if req.method() != Method::GET {
        return j(405, json!({"error": "GET only"}));
    }
    let q = req.uri().query().unwrap_or("").to_string();
    let p = match qpath(&q) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let Some(id) = qid(&q) else {
        return j(400, json!({"error": "missing id"}));
    };
    let v = match version_of(&p, id) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if !v["stored"].as_bool().unwrap_or(false) {
        return j(410, json!({"error": "this version's content was not kept", "reason": v["reason"], "deleted": v["deleted"]}));
    }
    match read_blob(v["sha256"].as_str().unwrap_or_default()) {
        Ok(bytes) => {
            let ct = if std::str::from_utf8(&bytes).is_ok() { "text/plain; charset=utf-8" } else { "application/octet-stream" };
            ([(axum::http::header::CONTENT_TYPE, ct)], bytes).into_response()
        }
        Err(e) => {
            tracing::warn!(target: "amux::versions", id, error = %e, verdict = "version_blob_missing",
                measured = true, n_considered = 1, "a version row points at a blob that cannot be read");
            j(500, json!({"error": format!("stored content unreadable: {e}")}))
        }
    }
}

/// POST /api/versions/restore {path, id} — write version `id` back to `path`.
/// The current content is kept first, and the restore is itself a new version
/// (history is never rewritten).
async fn restore(req: Request) -> Response {
    if req.method() != Method::POST {
        return j(405, json!({"error": "POST only"}));
    }
    let who = actor(req.headers());
    let bytes = match axum::body::to_bytes(req.into_body(), 8 << 20).await {
        Ok(b) => b,
        Err(e) => return j(400, json!({"error": e.to_string()})),
    };
    let body = match parse_body(&bytes) {
        Ok(v) => v,
        Err(e) => return j(400, json!({"error": e})),
    };
    let p = match check_path(body.get("path").and_then(Value::as_str).unwrap_or("")) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    if is_dangerous_write(&p) {
        return j(403, json!({"error": "refused: writing this file could execute code"}));
    }
    let Some(id) = body.get("id").and_then(Value::as_i64) else {
        return j(400, json!({"error": "missing id"}));
    };
    let v = match version_of(&p, id) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if !v["stored"].as_bool().unwrap_or(false) {
        return j(409, json!({"error": "this version's content was not kept, so it cannot be restored", "reason": v["reason"]}));
    }
    if let Some(want) = body.get("expected_etag").and_then(Value::as_str) {
        if let Some(have) = super::file_viewer::current_etag(&p) {
            if have != want {
                return j(409, json!({"error": "file changed on disk since it was opened; reload first", "code": "file_changed", "current_etag": have}));
            }
        }
    }
    let data = match read_blob(v["sha256"].as_str().unwrap_or_default()) {
        Ok(d) => d,
        Err(e) => return j(500, json!({"error": format!("stored content unreadable: {e}")})),
    };
    record_pre_image(&p);
    if let Some(parent) = p.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return j(500, json!({"error": e.to_string()}));
        }
    }
    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let tmp = p.with_file_name(format!(".{name}.amux-restore-{}", std::process::id()));
    let written = std::fs::write(&tmp, &data).and_then(|_| std::fs::rename(&tmp, &p));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return j(500, json!({"error": e.to_string()}));
    }
    // Restoring the bytes the newest version already holds still says so.
    let rec = match open().and_then(|c| {
        insert(&c, &file_asset(&p), v["sha256"].as_str(), data.len() as u64, true, false, &who, "restore",
            &format!("restored version {}", v["seq"]), Some(id))
    }) {
        Ok(r) => r,
        Err(e) => return j(500, json!({"error": format!("restored, but the restore was not recorded: {e}")})),
    };
    tracing::info!(target: "amux::versions", path = %pystr(&p), from_id = id, actor = %who,
        verdict = "version_restored", measured = true, n_considered = 1, "file restored from a kept version");
    j(200, json!({
        "ok": true, "path": pystr(&p), "restored_id": id, "version_id": rec.id, "seq": rec.seq,
        "etag": super::file_viewer::current_etag(&p).unwrap_or_default(),
    }))
}

/// GET /api/versions/stats — size of the store, so growth is visible.
async fn stats(_req: Request) -> Response {
    let out = (|| -> rusqlite::Result<(i64, i64, i64, i64)> {
        let c = open()?;
        c.query_row(
            "SELECT COUNT(*), COUNT(DISTINCT asset), COUNT(DISTINCT CASE WHEN stored=1 THEN sha256 END),
                    COALESCE(SUM(CASE WHEN stored=1 THEN size END),0) FROM versions",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
    })();
    let mut blob_bytes: u64 = 0;
    let mut blob_files: u64 = 0;
    if let Ok(rd) = std::fs::read_dir(root()) {
        for d in rd.flatten().filter(|d| d.file_type().map(|t| t.is_dir()).unwrap_or(false)) {
            for f in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
                if let Ok(m) = f.metadata() {
                    blob_bytes += m.len();
                    blob_files += 1;
                }
            }
        }
    }
    match out {
        Ok((rows, assets, blobs, logical)) => j(200, json!({
            "measured": true, "n_considered": rows, "versions": rows, "assets": assets,
            "distinct_blobs": blobs, "logical_bytes": logical,
            "blob_files": blob_files, "blob_bytes_on_disk": blob_bytes,
            "root": pystr(&root()),
        })),
        Err(e) => j(500, json!({"measured": false, "why_unmeasured": e.to_string()})),
    }
}

/// POST /api/versions/pin {path, id, pinned?, label?}: keep this version
/// forever (retention never prunes a pinned one) and optionally name it.
/// `pinned: false` releases it to the normal thinning.
async fn pin(req: Request) -> Response {
    if req.method() != Method::POST {
        return j(405, json!({"error": "POST only"}));
    }
    let who = actor(req.headers());
    let bytes = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => b,
        Err(e) => return j(400, json!({"error": e.to_string()})),
    };
    let body = match parse_body(&bytes) {
        Ok(v) => v,
        Err(e) => return j(400, json!({"error": e})),
    };
    let p = match check_path(body.get("path").and_then(Value::as_str).unwrap_or("")) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let Some(id) = body.get("id").and_then(Value::as_i64) else {
        return j(400, json!({"error": "id required"}));
    };
    let pinned = body.get("pinned").and_then(Value::as_bool).unwrap_or(true);
    let label: String = body.get("label").and_then(Value::as_str).unwrap_or("").trim().chars().take(120).collect();
    let p2 = p.clone();
    let lbl = label.clone();
    match tokio::task::spawn_blocking(move || set_pin(&p2, id, pinned, &lbl)).await {
        Ok(Ok(true)) => {
            tracing::info!(target: "amux::versions", path = %pystr(&p), id, pinned, actor = %who,
                verdict = "version_pinned", measured = true, n_considered = 1, "version pin changed");
            j(200, json!({"ok": true, "id": id, "pinned": pinned, "label": if pinned { label } else { String::new() }}))
        }
        Ok(Ok(false)) => j(404, json!({"error": "no such version of this file"})),
        Ok(Err(e)) => j(500, json!({"error": e.to_string()})),
        Err(e) => j(500, json!({"error": e.to_string()})),
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", any(list))
        .route("/pin", any(pin))
        .route("/content", any(content))
        .route("/restore", any(restore))
        .route("/stats", any(stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() -> tempfile::TempDir {
        let store = tempfile::tempdir().unwrap();
        set_test_root(store.path());
        store
    }

    const DAY: f64 = 86_400.0;

    fn t(id: i64, days_ago: f64, now: f64) -> Thin {
        Thin { id, seq: id, at: now - days_ago * DAY, pinned: false }
    }

    #[test]
    fn thinning_keeps_recent_then_daily_then_monthly_and_never_pinned_or_newest() {
        let now = 1_800_000_000.0;
        let p = Retention::default();
        let mut rows = vec![
            // 40 days ago, three saves the same day: one survives (the newest).
            t(1, 40.2, now), t(2, 40.1, now), t(3, 40.0, now),
            // 300 and 301 days ago, in one month or two: the newest of each month survives.
            t(4, 301.0, now), t(5, 300.0, now),
            // inside 30 days: every version survives.
            t(6, 3.0, now), t(7, 2.0, now), t(8, 0.1, now),
        ];
        rows[0].pinned = true;
        let doomed = thin(&rows, p, now);
        assert!(!doomed.contains(&1), "a pinned version is never pruned");
        assert!(doomed.contains(&2), "an older save of the same day goes");
        assert!(!doomed.contains(&3), "the newest save of a day stays");
        assert!(!doomed.iter().any(|id| [6, 7, 8].contains(id)), "every version inside 30 days stays");
        // Old saves: the newest of each month stays.
        let same_month = chrono::DateTime::from_timestamp((now - 301.0 * DAY) as i64, 0).unwrap().format("%Y-%m").to_string()
            == chrono::DateTime::from_timestamp((now - 300.0 * DAY) as i64, 0).unwrap().format("%Y-%m").to_string();
        assert_eq!(doomed.contains(&4), same_month);
        assert!(!doomed.contains(&5));
        // The newest version survives however old it is.
        let lone = vec![t(9, 900.0, now), t(10, 899.5, now)];
        assert_eq!(thin(&lone, p, now), vec![9], "the older of one day goes, the newest stays");
        assert!(thin(&[t(11, 5000.0, now)], p, now).is_empty());
        // A wider policy keeps more.
        let wide = Retention { keep_all_days: 365.0, keep_daily_days: 365.0 };
        assert!(thin(&rows, wide, now).is_empty(), "inside a year-long keep-all window nothing goes");
    }

    #[test]
    fn prune_deletes_thinned_rows_and_the_sweep_frees_their_blobs_but_pins_hold() {
        let _store = fresh();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("plan.md");
        for (i, body) in ["a", "b", "c"].iter().enumerate() {
            std::fs::write(&f, body).unwrap();
            record_file(&f, "w", "viewer", None).unwrap();
            let _ = i;
        }
        let c = open().unwrap();
        // All three saves 60 days ago on one day: two would be thinned.
        let old = now() - 60.0 * DAY;
        c.execute("UPDATE versions SET at = ?1 + seq", params![old]).unwrap();
        let ids: Vec<i64> = c.prepare("SELECT id FROM versions ORDER BY seq").unwrap()
            .query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert!(set_pin(&f, ids[0], true, "first draft").unwrap());
        assert!(!set_pin(&dir.path().join("other.md"), ids[0], true, "").unwrap(), "an id is pinned only through its own path");
        let out = prune(now(), |_| Retention::default()).unwrap();
        assert_eq!((out.versions, out.pruned, out.pinned_kept), (3, 1, 1));
        let left: Vec<(i64, i64, String)> = c.prepare("SELECT seq, pinned, label FROM versions ORDER BY seq").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(left, vec![(1, 1, "first draft".into()), (3, 0, String::new())]);
        let sha_b = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"b"));
        age(&blob_path(&sha_b), 99_999);
        assert_eq!(sweep_orphans(3600).unwrap().removed, 1, "the pruned version's blob is freed");
        assert!(!blob_path(&sha_b).exists());
        // Unpin releases it to the thinning.
        assert!(set_pin(&f, ids[0], false, "ignored").unwrap());
        assert_eq!(prune(now(), |_| Retention::default()).unwrap().pruned, 1);
    }

    #[test]
    fn a_wider_scoped_policy_for_any_writer_keeps_more() {
        let _store = fresh();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x.md");
        for (who, body) in [("keeper", "1"), ("other", "2"), ("other", "3")] {
            std::fs::write(&f, body).unwrap();
            record_file(&f, who, "viewer", None).unwrap();
        }
        let c = open().unwrap();
        c.execute("UPDATE versions SET at = ?1 + seq", params![now() - 60.0 * DAY]).unwrap();
        let out = prune(now(), |actor| if actor == "keeper" { Retention { keep_all_days: 90.0, keep_daily_days: 365.0 } } else { Retention::default() }).unwrap();
        assert_eq!(out.pruned, 0, "the asset takes its widest writer's policy");
    }

    #[test]
    fn a_hook_kept_pre_image_becomes_a_version_before_the_edit_and_only_once() {
        let _store = fresh();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("plan.md");
        std::fs::write(&f, "as found").unwrap();
        let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"as found"));
        // The hook wrote the blob; the edge names it.
        write_blob(&sha, b"as found").unwrap();
        let t0 = now();
        assert_eq!(adopt_pre_image(&f, &sha, 8, "codex-w", t0).unwrap(), "recorded");
        assert_eq!(adopt_pre_image(&f, &sha, 8, "codex-w", t0).unwrap(), "already_newest");
        std::fs::write(&f, "edited").unwrap();
        record_file(&f, "codex-w", "edit_tool", None).unwrap();
        let c = open().unwrap();
        let rows: Vec<(i64, String, String, String)> = c.prepare("SELECT seq, source, actor, reason FROM versions ORDER BY seq").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(rows[0], (1, "pre_image".into(), "unattributed".into(), "before an edit by codex-w".into()));
        assert_eq!((rows[1].0, rows[1].1.as_str()), (2, "edit_tool"));
        // An edge older than the newest version arrived late: it is not put on top.
        std::fs::write(&f, "edited again").unwrap();
        let sha2 = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"before"));
        write_blob(&sha2, b"before").unwrap();
        // Older than every version, its bytes are the oldest known and go first;
        // between two versions its place is unknown.
        assert_eq!(adopt_pre_image(&f, &sha2, 6, "codex-w", t0 - 10.0).unwrap(), "recorded");
        assert_eq!(adopt_pre_image(&f, &sha2, 6, "codex-w", t0 - 10.0).unwrap(), "already_kept");
        let first: (i64, String) = c.query_row("SELECT seq, sha256 FROM versions ORDER BY seq LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(first, (0, sha2.clone()));
        assert_eq!(c.query_row("SELECT source FROM versions ORDER BY seq DESC LIMIT 1", [], |r| r.get::<_, String>(0)).unwrap(), "edit_tool", "the newest version stays the newest");
        assert_eq!(adopt_pre_image(&f, &sha, 8, "codex-w", t0 - 5.0).unwrap(), "late");
        // A missing blob or a malformed sha records nothing.
        assert_eq!(adopt_pre_image(&f, &"0".repeat(64), 1, "w", now()).unwrap(), "blob_missing");
        assert_eq!(adopt_pre_image(&f, "nothex", 1, "w", now()).unwrap(), "malformed");
    }

    #[test]
    fn a_pre_image_of_a_credential_file_is_dropped_with_its_blob() {
        let _store = fresh();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("prod.env");
        let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"TOKEN=1"));
        write_blob(&sha, b"TOKEN=1").unwrap();
        assert_eq!(adopt_pre_image(&f, &sha, 7, "w", now()).unwrap(), "never_stored");
        assert!(!blob_path(&sha).exists(), "credential bytes the hook kept are removed");
    }

    #[test]
    fn older_histories_import_below_the_newest_once_and_are_left_in_place() {
        let _store = fresh();
        let home = tempfile::tempdir().unwrap();
        let mem = home.path().join("memory");
        std::fs::create_dir_all(mem.join(".history")).unwrap();
        std::fs::write(mem.join("w-1.md"), "now").unwrap();
        record_file(&mem.join("w-1.md"), "w-1", "memory", None).unwrap();
        std::fs::write(mem.join(".history/w-1-20261114T173850.md"), "older").unwrap();
        std::fs::write(mem.join(".history/w-1-20261115T084419.md"), "old").unwrap();
        let pages = home.path().join("pages");
        let snap = pages.join("app/.snapshots/20261021T210857669Z-before-asks");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::write(pages.join("app/index.html"), "<p>now</p>").unwrap();
        std::fs::write(snap.join("index.html"), "<p>then</p>").unwrap();
        let (m, p) = import_legacy(&mem, &pages).unwrap();
        assert_eq!((m.considered, m.added, p.added), (2, 2, 1));
        let c = open().unwrap();
        let rows: Vec<(i64, String, f64)> = c.prepare("SELECT seq, source, at FROM versions WHERE asset=?1 ORDER BY seq").unwrap()
            .query_map([file_asset(&mem.join("w-1.md"))], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
            .collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(rows.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), ["import_memory_history", "import_memory_history", "memory"]);
        assert!(rows[0].2 < rows[1].2, "the older import sorts below the newer");
        assert_eq!(latest(&c, &file_asset(&mem.join("w-1.md"))).unwrap().unwrap().seq, rows[2].0, "the newest version stays the newest");
        let again = import_legacy(&mem, &pages).unwrap();
        assert_eq!((again.0.added, again.1.added), (0, 0), "a second pass adds nothing");
        assert!(mem.join(".history/w-1-20261114T173850.md").exists() && snap.join("index.html").exists(), "the old stores are left alone");
        assert!((legacy_stamp("20261021T210857669Z").unwrap() - 1792616937.669).abs() < 1e-6);
    }

    /// The hook captures and the server records from one list. Run the real
    /// hook code over a table of paths and compare it with this module, then
    /// take the list away: the hook must refuse everything.
    #[test]
    fn the_hook_and_the_server_refuse_the_same_paths() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path().to_string_lossy().to_string();
        let refused = [
            "/w/.env", "/w/prod.env", "/w/PROD.ENV", "/w/tls.pem", "/w/id.key", "/w/auth-token", "/w/AUTH_TOKEN",
            "/w/credentials", "/w/Credentials.json", "/w/.git/config", "/w/node_modules/a/i.js", "/w/target/debug/x",
            "/w/.venv/x", "/w/venv/x", "/w/__pycache__/x", "/w/dist/x", "/w/build/x", "/w/.next/x", "/w/.cache/x",
            "/w/site-packages/x", "/w/.worktrees/a/x",
        ];
        let kept = [
            "/w/plan.md", "/w/env.md", "/w/.env.example", "/w/my-credentials.md", "/w/auth-token.md", "/w/key",
            "/w/target", "/w/builds/x", "/w/Target/x", "/w/vault/note.md",
        ];
        let mut table: Vec<(String, bool)> = refused.iter().map(|p| (p.to_string(), true)).collect();
        table.extend(kept.iter().map(|p| (p.to_string(), false)));
        table.push((format!("{h}/vault/cards.json"), true));
        table.push((format!("{h}/objects/ab/x.gz"), true));
        table.push((format!("{h}/vaulted/x.md"), false));
        for (p, want) in &table {
            let got = never_store_reason_in(home.path(), Path::new(p)).is_some() || in_skip_dir(p);
            assert_eq!(got, *want, "server: {p}");
        }
        let hook = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/hooks/native-status.py");
        let ask = || -> Vec<bool> {
            let code = "import importlib.util as u,json,sys\ns=u.spec_from_file_location('h',sys.argv[1]);m=u.module_from_spec(s);s.loader.exec_module(m)\nr=m.never_store_rules(sys.argv[2])\nprint(json.dumps([m.never_store(sys.argv[2],p,r) for p in json.loads(sys.argv[3])]))";
            let paths = serde_json::to_string(&table.iter().map(|t| &t.0).collect::<Vec<_>>()).unwrap();
            let out = std::process::Command::new("python3").args(["-B", "-c", code, hook, &h, &paths]).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            serde_json::from_slice(&out.stdout).unwrap()
        };
        assert!(ask().iter().all(|r| *r), "with no list the hook refuses every path");
        crate::api::native_status::ensure_observer(home.path()).unwrap();
        for ((p, want), got) in table.iter().zip(ask()) {
            assert_eq!(got, *want, "hook: {p}");
        }
        std::fs::write(home.path().join(NEVER_STORE_FILE), "names = [\".env\"]\n").unwrap();
        assert!(ask().iter().all(|r| *r), "a partial list refuses every path");
    }

    fn age(p: &Path, secs: u64) {
        let f = std::fs::File::options().append(true).open(p).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs)).unwrap();
    }

    /// Child half of the SIGKILL test: record a file, and at the boundary
    /// between its blob and its row, say so and hang until killed.
    #[test]
    fn crash_child_between_blob_and_row() {
        let Ok(dir) = std::env::var("AMUX_VERSIONS_CRASH_FIXTURE") else {
            return;
        };
        let dir = PathBuf::from(dir);
        set_test_root(&dir.join("objects"));
        AFTER_BLOB.with(|h| h.set(Some(|| {
            let dir = PathBuf::from(std::env::var("AMUX_VERSIONS_CRASH_FIXTURE").unwrap());
            std::fs::write(dir.join("staged"), b"blob written").unwrap();
            loop {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        })));
        record_file(&dir.join("doc.md"), "w", "viewer", None);
    }

    #[cfg(unix)]
    #[test]
    fn sigkill_between_blob_and_row_leaves_an_orphan_the_sweep_removes() {
        let dir = tempfile::tempdir().unwrap();
        let objects = dir.path().join("objects");
        set_test_root(&objects);
        let f = dir.path().join("doc.md");
        std::fs::write(&f, "first draft").unwrap();
        let before = record_file(&f, "w", "viewer", None).unwrap();
        std::fs::write(&f, "second draft, killed mid-record").unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "api::versions::tests::crash_child_between_blob_and_row", "--nocapture"])
            .env("AMUX_VERSIONS_CRASH_FIXTURE", dir.path())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !dir.path().join("staged").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let staged = dir.path().join("staged").exists();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(staged, "the child must reach the blob/row boundary");

        // The kill left a blob with no row: History is unchanged and complete.
        let c = open().unwrap();
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM versions", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1, "no row for the killed write");
        assert_eq!(missing_blobs().unwrap().2.len(), 0, "every row still has its blob");
        let blobs = || std::fs::read_dir(&objects).unwrap().flatten()
            .filter(|d| d.file_type().unwrap().is_dir())
            .flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten())
            .count();
        assert_eq!(blobs(), 2, "the killed write's blob is on disk");

        // Inside the grace period nothing is touched; past it the orphan goes.
        let young = sweep_orphans(3600).unwrap();
        assert_eq!((young.removed, young.young, young.referenced), (0, 1, 1));
        let swept = sweep_orphans(0).unwrap();
        assert_eq!((swept.removed, swept.referenced), (1, 1));
        assert_eq!(blobs(), 1);
        let sha: String = c.query_row("SELECT sha256 FROM versions WHERE id=?1", params![before.id], |r| r.get(0)).unwrap();
        assert_eq!(read_blob(&sha).unwrap(), b"first draft", "the kept version survives the sweep");

        // The interrupted write is simply recorded on the next capture.
        let again = record_file(&f, "w", "viewer", None).unwrap();
        assert!(again.new);
        assert_eq!(again.seq, 2);
    }

    #[test]
    fn the_sweep_removes_stale_temps_and_spares_named_and_young_blobs() {
        let store = fresh();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.md");
        std::fs::write(&f, "kept").unwrap();
        let r = record_file(&f, "w", "viewer", None).unwrap();
        let c = open().unwrap();
        let sha: String = c.query_row("SELECT sha256 FROM versions WHERE id=?1", params![r.id], |r| r.get(0)).unwrap();
        age(&blob_path(&sha), 99_999);
        let shard = store.path().join("ab");
        std::fs::create_dir_all(&shard).unwrap();
        let stale_tmp = shard.join(format!("{}.tmp-1-1", "ab".repeat(32)));
        std::fs::write(&stale_tmp, b"half").unwrap();
        age(&stale_tmp, 99_999);
        let fresh_tmp = shard.join(format!("{}.tmp-1-2", "ab".repeat(32)));
        std::fs::write(&fresh_tmp, b"writing").unwrap();
        let out = sweep_orphans(3600).unwrap();
        assert_eq!((out.referenced, out.removed, out.temps_removed), (1, 0, 1));
        assert!(blob_path(&sha).exists(), "a named blob is never swept, however old");
        assert!(!stale_tmp.exists());
        assert!(fresh_tmp.exists(), "a writer's temp inside the grace is left alone");
    }

    #[test]
    fn a_row_whose_blob_is_gone_is_reported_and_the_same_bytes_heal_it() {
        let _store = fresh();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("b.md");
        std::fs::write(&f, "precious").unwrap();
        let r = record_file(&f, "w", "viewer", None).unwrap();
        let c = open().unwrap();
        let sha: String = c.query_row("SELECT sha256 FROM versions WHERE id=?1", params![r.id], |r| r.get(0)).unwrap();
        std::fs::remove_file(blob_path(&sha)).unwrap();
        let (checked, total, missing) = missing_blobs().unwrap();
        assert_eq!((checked, total), (1, 1));
        assert_eq!(missing, vec![(r.id, file_asset(&f), sha.clone())]);
        let again = record_file(&f, "w", "viewer", None).unwrap();
        assert!(!again.new, "the same bytes add no version");
        assert!(blob_path(&sha).exists(), "but they put the missing blob back");
        assert!(missing_blobs().unwrap().2.is_empty());
    }

    #[test]
    fn reusing_an_old_blob_refreshes_it_against_the_sweep() {
        let _store = fresh();
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.md"), dir.path().join("b.md"));
        std::fs::write(&a, "same").unwrap();
        std::fs::write(&b, "same").unwrap();
        let r = record_file(&a, "w", "viewer", None).unwrap();
        let c = open().unwrap();
        let sha: String = c.query_row("SELECT sha256 FROM versions WHERE id=?1", params![r.id], |r| r.get(0)).unwrap();
        age(&blob_path(&sha), 99_999);
        record_file(&b, "w", "viewer", None).unwrap();
        let mtime = std::fs::metadata(blob_path(&sha)).unwrap().modified().unwrap();
        assert!(mtime.elapsed().unwrap().as_secs() < 60, "a reused blob is inside the grace again");
    }

    #[test]
    fn records_dedups_and_keeps_pre_image_and_delete() {
        let _store = fresh();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("note.md");
        std::fs::write(&f, "one").unwrap();

        let a = record_pre_image(&f).unwrap();
        assert!(a.new);
        let again = record_file(&f, "w1", "viewer", None).unwrap();
        assert!(!again.new, "same bytes add no version");

        std::fs::write(&f, "two").unwrap();
        let b = record_file(&f, "w1", "viewer", None).unwrap();
        assert!(b.new);
        assert_eq!(b.seq, 2);

        assert!(record_delete(&f, "owner"));
        let c = open().unwrap();
        let rows: Vec<(i64, String, i64, String)> = c
            .prepare("SELECT seq, source, deleted, actor FROM versions WHERE asset=?1 ORDER BY seq").unwrap()
            .query_map(params![file_asset(&f)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap()
            .collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(rows, vec![
            (1, "pre_image".into(), 0, "unattributed".into()),
            (2, "viewer".into(), 0, "w1".into()),
            (3, "delete".into(), 1, "owner".into()),
        ]);
        let sha: String = c.query_row("SELECT sha256 FROM versions WHERE seq=1 AND asset=?1", params![file_asset(&f)], |r| r.get(0)).unwrap();
        assert_eq!(read_blob(&sha).unwrap(), b"one");
    }

    #[test]
    fn credential_files_keep_hash_only() {
        let _store = fresh();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("server.env");
        std::fs::write(&f, "SECRET=1").unwrap();
        record_file(&f, "w", "viewer", None).unwrap();
        let c = open().unwrap();
        let (stored, sha, reason): (i64, String, String) = c
            .query_row("SELECT stored, sha256, reason FROM versions", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(stored, 0);
        assert!(!blob_path(&sha).exists(), "no content written for a credential file");
        assert!(reason.contains("credential"));
    }

    #[test]
    fn a_file_over_the_cap_keeps_its_hash_and_dedups() {
        let _store = fresh();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("big.bin");
        std::fs::write(&f, vec![7u8; 64]).unwrap();
        // Exercise the streaming path through a tiny cap set on this thread only.
        let r = with_cap(16, || record_file(&f, "w", "viewer", None)).unwrap();
        assert!(r.new);
        let again = with_cap(16, || record_file(&f, "w", "viewer", None)).unwrap();
        assert!(!again.new, "an unchanged large file adds no version");
        let c = open().unwrap();
        let (sha, stored): (Option<String>, i64) = c.query_row("SELECT sha256, stored FROM versions", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(sha.as_deref(), Some(hex::encode(<sha2::Sha256 as sha2::Digest>::digest(vec![7u8; 64])).as_str()));
        assert_eq!(stored, 0);
    }

    #[test]
    fn concurrent_records_of_one_asset_take_distinct_seqs() {
        let store = fresh();
        let dir = tempfile::tempdir().unwrap();
        let root = store.path().to_path_buf();
        let handles: Vec<_> = (0..8).map(|i| {
            let f = dir.path().join("same.md");
            let root = root.clone();
            std::thread::spawn(move || {
                set_test_root(&root);
                let c = open().unwrap();
                insert(&c, &file_asset(&f), Some(&format!("{i:064}")), 1, false, false, "w", "viewer", "", None).unwrap().seq
            })
        }).collect();
        let mut seqs: Vec<i64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        seqs.sort();
        assert_eq!(seqs, (1..=8).collect::<Vec<_>>());
    }

    /// Many first openers of a brand-new store: the switch to WAL is the one
    /// step SQLite refuses at once instead of waiting for.
    #[test]
    fn first_openers_of_a_new_store_all_get_in() {
        for round in 0..40 {
            let store = tempfile::tempdir().unwrap();
            let gate = std::sync::Arc::new(std::sync::Barrier::new(8));
            let handles: Vec<_> = (0..8).map(|_| {
                let (root, gate) = (store.path().to_path_buf(), gate.clone());
                std::thread::spawn(move || {
                    set_test_root(&root);
                    gate.wait();
                    open().map(|_| ()).map_err(|e| e.to_string())
                })
            }).collect();
            for h in handles {
                assert_eq!(h.join().unwrap(), Ok(()), "round {round}");
            }
        }
    }

    #[test]
    fn the_wal_switch_gives_up_after_its_wait() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("held.db");
        let holder = Connection::open(&p).unwrap();
        holder.execute_batch("CREATE TABLE t(x); BEGIN EXCLUSIVE").unwrap();
        let c = Connection::open(&p).unwrap();
        c.busy_timeout(std::time::Duration::ZERO).unwrap();
        let wait = std::time::Duration::from_millis(60);
        let start = std::time::Instant::now();
        assert!(use_wal(&c, wait).is_err());
        assert!(start.elapsed() >= wait, "it waited before giving up");
        holder.execute_batch("COMMIT").unwrap();
        use_wal(&c, wait).unwrap();
    }

    #[test]
    fn editor_saves_coalesce_into_one_version() {
        let _store = fresh();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("doc.md");
        std::fs::write(&f, "before").unwrap();
        record_pre_image(&f);
        for t in ["a", "ab", "abc"] {
            std::fs::write(&f, t).unwrap();
            record_file_coalesced(&f, "editor", "editor", 300.0).unwrap();
        }
        let c = open().unwrap();
        let rows: Vec<(i64, String)> = c.prepare("SELECT seq, source FROM versions ORDER BY seq").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(rows, vec![(1, "pre_image".into()), (2, "editor".into())]);
        let sha: String = c.query_row("SELECT sha256 FROM versions WHERE seq=2", [], |r| r.get(0)).unwrap();
        assert_eq!(read_blob(&sha).unwrap(), b"abc", "the coalesced version holds the newest text");
    }

    #[test]
    fn edited_path_reads_only_file_tools() {
        assert_eq!(edited_path("Edit", " /tmp/a.md "), Some(PathBuf::from("/tmp/a.md")));
        assert_eq!(edited_path("Write", "/x/y.pdf"), Some(PathBuf::from("/x/y.pdf")));
        assert_eq!(edited_path("Bash", "/tmp/a.md"), None);
        assert_eq!(edited_path("Edit", "relative.md"), None);
    }

    #[test]
    fn folder_delete_records_each_file() {
        let _store = fresh();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules")).unwrap();
        std::fs::write(dir.path().join("a/x.txt"), "x").unwrap();
        std::fs::write(dir.path().join("a/b/y.txt"), "y").unwrap();
        std::fs::write(dir.path().join("node_modules/z.js"), "z").unwrap();
        assert_eq!(record_dir_delete(dir.path(), "owner"), (2, 0));
    }
}
