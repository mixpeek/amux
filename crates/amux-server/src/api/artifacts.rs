//! `GET /api/artifacts` and `GET /api/sessions/{name}/artifacts`: the
//! documents workers made (a PDF, a deck, an HTML page, a one-pager), for the
//! Artifacts tabs. Doron, 2026-11-28: "Across my workers I create documents
//! ... I can't find them in the file browser; it's too complex."
//!
//! An artifact is a file with an artifact extension (`artifact_kind`). Two
//! sources, merged by path:
//!
//! - `written`: the worker's own Edit/Write calls, from the files-written
//!   index (worker_files.rs). Exact, but it misses what a script rendered.
//! - `folder`: a bounded walk of the worker's folder for artifact files
//!   modified in the last `days` (default 90). This is how a PDF a Bash script
//!   rendered shows up. A folder-found file belongs to the worker whose folder
//!   is the deepest one holding it (`owners`), so a worker at `/home/amux`
//!   does not claim `/home/amux/customers/x/...` when worker x lives there.
//!
//! The list of every worker's adds what was made in Craft: files in each app's
//! folder, and the records of the built-in apps (artifact_address.rs).
//!
//! Scanning everybody's folders takes far longer than a page may wait, so the
//! list of every worker's is kept (`Kept`) and answered at once, and a full scan
//! runs behind it, one at a time. `refreshing` in the reply says one is running.
//!
//! The walk is bounded by depth, an entry cap and a time budget; a walk cut
//! short says so (`complete: false`, `incomplete_because`) rather than
//! returning a short list as if it were the whole one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Path as AxPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::AppState;

/// Directories a folder walk never enters (plus any name starting with `.`).
const SKIP_DIRS: &[&str] = &[
    "node_modules", "target", "venv", "__pycache__", "dist-ssr", "site-packages",
];
const MAX_DEPTH: usize = 6;
/// Directory entries one request may look at, across every folder it walks.
const ENTRY_CAP: usize = 200_000;
/// How long each part of a scan may take.
#[derive(Clone, Copy)]
struct Limits {
    /// Indexing transcripts, shared by every worker asked for.
    written: Duration,
    folder: Duration,
    craft: Duration,
}
/// While somebody waits for it.
const WAITED_FOR: Limits = Limits { written: Duration::from_secs(4), folder: Duration::from_secs(3), craft: Duration::from_secs(2) };
/// Behind a list already on screen.
const BEHIND: Limits = Limits { written: Duration::from_secs(60), folder: Duration::from_secs(120), craft: Duration::from_secs(30) };
const MAX_ROWS: usize = 2000;
const DEFAULT_DAYS: u64 = 90;

/// The kind of artifact a path is; `None` is not one. The table is artifact.js's.
pub(crate) use super::artifact_address::listed_kind as artifact_kind;

fn skip_dir(name: &str) -> bool {
    name.starts_with('.') || SKIP_DIRS.contains(&name)
}

/// The workers whose folder is the deepest one containing `file`. Several
/// workers can share that folder; all of them are returned.
pub(crate) fn owners<'a>(file: &Path, folders: &'a [(String, PathBuf)]) -> Vec<&'a str> {
    let depth = folders
        .iter()
        .filter(|(_, d)| file.starts_with(d))
        .map(|(_, d)| d.components().count())
        .max();
    let Some(depth) = depth else { return Vec::new() };
    folders
        .iter()
        .filter(|(_, d)| file.starts_with(d) && d.components().count() == depth)
        .map(|(w, _)| w.as_str())
        .collect()
}

/// What one request may still spend on folder walks.
pub(crate) struct Budget {
    deadline: Instant,
    entries_left: usize,
    pub why: Option<&'static str>,
}

impl Budget {
    pub(crate) fn new(time: Duration, entries: usize) -> Self {
        Budget { deadline: Instant::now() + time, entries_left: entries, why: None }
    }
    fn spend(&mut self) -> bool {
        if self.why.is_some() {
            return false;
        }
        if self.entries_left == 0 {
            self.why = Some("entry_cap");
            return false;
        }
        if Instant::now() > self.deadline {
            self.why = Some("time_budget");
            return false;
        }
        self.entries_left -= 1;
        true
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Found {
    pub path: PathBuf,
    pub size: u64,
    pub modified: u64,
}

#[derive(Default)]
pub(crate) struct WalkStats {
    pub entries: usize,
    pub depth_cut: usize,
    pub nested_repos: usize,
}

/// Walk `root` for artifact files modified at or after `since`. Never follows
/// a symlink, never enters a skipped directory, a directory in `skip` (another
/// worker's deeper folder, walked on its own) or a nested git repository (a
/// separate checkout is code, not this worker's documents). Stops when the
/// budget runs out; `budget.why` then says which bound cut it.
pub(crate) fn walk(root: &Path, skip: &BTreeSet<PathBuf>, since: u64, budget: &mut Budget, out: &mut Vec<Found>) -> WalkStats {
    let mut stats = WalkStats::default();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            if !budget.spend() {
                return stats;
            }
            stats.entries += 1;
            let Ok(ft) = entry.file_type() else { continue };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let path = entry.path();
            if ft.is_dir() {
                if skip_dir(&name) || skip.contains(&path) {
                    continue;
                }
                if depth + 1 >= MAX_DEPTH {
                    stats.depth_cut += 1;
                    continue;
                }
                if path.join(".git").exists() {
                    stats.nested_repos += 1;
                    continue;
                }
                stack.push((path, depth + 1));
            } else if ft.is_file() && artifact_kind(&name).is_some() {
                let Ok(md) = entry.metadata() else { continue };
                let modified = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
                if modified >= since {
                    out.push(Found { path, size: md.len(), modified });
                }
            }
        }
    }
    stats
}

/// Every worker's folder, canonical. A worker with no folder, or `/`, has none.
fn worker_folders() -> Vec<(String, PathBuf)> {
    super::session_verbs::all_session_workdirs()
        .into_iter()
        .filter_map(|(w, d)| {
            let p = PathBuf::from(d.trim());
            let p = std::fs::canonicalize(&p).unwrap_or(p);
            (p.is_absolute() && p != Path::new("/")).then_some((w, p))
        })
        .collect()
}

#[derive(Default)]
struct Row {
    workers: BTreeSet<String>,
    written: bool,
    folder: bool,
}

#[derive(Debug, Deserialize, Default)]
pub struct ArtifactsQuery {
    days: Option<u64>,
}

struct Collected {
    rows: BTreeMap<String, Row>,
    folder_entries: usize,
    folder_complete: bool,
    folder_why: Option<&'static str>,
    depth_cut: usize,
    nested_repos: usize,
    roots: usize,
    written_complete: bool,
    written_unmeasured: Vec<String>,
}

/// Walk `roots` (deepest first, so a worker's own folder is not starved by a
/// broad parent) and attribute what they hold. Pure over the filesystem it is
/// given, so the bounds and the attribution are testable.
fn collect_folders(folders: &[(String, PathBuf)], roots: &[PathBuf], since: u64, budget: &mut Budget, rows: &mut BTreeMap<String, Row>) -> (usize, usize, usize) {
    let all: BTreeSet<PathBuf> = folders.iter().map(|(_, d)| d.clone()).collect();
    let mut roots = roots.to_vec();
    roots.sort_by_key(|r| std::cmp::Reverse(r.components().count()));
    roots.dedup();
    let (mut entries, mut depth_cut, mut nested) = (0, 0, 0);
    for root in &roots {
        let skip: BTreeSet<PathBuf> = all.iter().filter(|d| *d != root && d.starts_with(root)).cloned().collect();
        let mut found = Vec::new();
        let st = walk(root, &skip, since, budget, &mut found);
        entries += st.entries;
        depth_cut += st.depth_cut;
        nested += st.nested_repos;
        for f in found {
            let ws = owners(&f.path, folders);
            let row = rows.entry(f.path.to_string_lossy().into_owned()).or_default();
            row.folder = true;
            row.workers.extend(ws.into_iter().map(str::to_string));
        }
        if budget.why.is_some() {
            break;
        }
    }
    (entries, depth_cut, nested)
}

/// What was made in the Craft apps' folders, and what cut the walk short. The
/// clock starts here: until 2026-12-26 it started before the workers' folders
/// were walked, had run out by Craft's turn, and the list never showed one.
fn collect_craft(dirs: Vec<PathBuf>, taken: &BTreeSet<PathBuf>, since: u64, limit: Duration) -> (Vec<Found>, Option<&'static str>) {
    let mut budget = Budget::new(limit, ENTRY_CAP);
    let mut found = Vec::new();
    for dir in dirs {
        walk(&dir.canonicalize().unwrap_or(dir), taken, since, &mut budget, &mut found);
    }
    (found, budget.why)
}

fn collect(
    home: &Path,
    targets: &[String],
    convs: &BTreeMap<String, BTreeSet<String>>,
    days: u64,
    limits: Limits,
    craft: bool,
) -> Collected {
    let folders = worker_folders();
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
        .saturating_sub(days.saturating_mul(86_400));
    let mut rows: BTreeMap<String, Row> = BTreeMap::new();

    // a. what each worker wrote with its own Edit/Write calls.
    let started = Instant::now();
    let mut written_complete = true;
    for w in targets {
        let left = limits.written.saturating_sub(started.elapsed());
        let res = super::worker_files::scan_within(home, w, convs.get(w).cloned().unwrap_or_default(), left);
        written_complete &= res.complete;
        for path in res.files.keys() {
            if artifact_kind(path).is_some() {
                let row = rows.entry(path.clone()).or_default();
                row.written = true;
                row.workers.insert(w.clone());
            }
        }
    }

    // b. what sits in the target workers' folders.
    let roots: Vec<PathBuf> = folders.iter().filter(|(w, _)| targets.contains(w)).map(|(_, d)| d.clone()).collect();
    let mut budget = Budget::new(limits.folder, ENTRY_CAP);
    let mut folder_rows = BTreeMap::new();
    let (entries, depth_cut, nested) = collect_folders(&folders, &roots, since, &mut budget, &mut folder_rows);
    for (path, fr) in folder_rows {
        // One worker's view keeps only what belongs to it by the deepest-folder rule.
        let ws: BTreeSet<String> = fr.workers.into_iter().filter(|w| targets.contains(w)).collect();
        if ws.is_empty() {
            continue;
        }
        let row = rows.entry(path).or_default();
        row.folder = true;
        row.workers.extend(ws);
    }
    // c. what people and workers made in the Craft apps, whose folders are nobody's
    // workdir. Only for every worker's list: a file there names no worker.
    let mut craft_why = None;
    if craft {
        let taken: BTreeSet<PathBuf> = folders.iter().map(|(_, d)| d.clone()).collect();
        let dirs = super::tools::shipped_ids().iter().map(|id| super::tools::craft_dir(id)).collect();
        let (found, why) = collect_craft(dirs, &taken, since, limits.craft);
        craft_why = why;
        for f in found {
            rows.entry(f.path.to_string_lossy().into_owned()).or_default().folder = true;
        }
    }
    let unmeasured = targets.iter().filter(|w| !folders.iter().any(|(f, _)| f == *w)).cloned().collect();
    Collected {
        rows,
        folder_entries: entries,
        folder_complete: budget.why.is_none() && craft_why.is_none(),
        folder_why: budget.why.or(craft_why),
        depth_cut,
        nested_repos: nested,
        roots: roots.len(),
        written_complete,
        written_unmeasured: unmeasured,
    }
}

/// How many of each group's rows to keep when all of them do not fit: a group
/// smaller than an even share keeps everything, and the rest split what it left.
fn fair_shares(sizes: &[usize], room: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by_key(|&i| sizes[i]);
    let (mut left, mut out) = (room, vec![0; sizes.len()]);
    for (n, &i) in order.iter().enumerate() {
        out[i] = sizes[i].min(left / (order.len() - n));
        left -= out[i];
    }
    out
}

/// The newest rows of each worker, of Craft and of the built-in apps, at most
/// `room` in all, keeping their order. On 2026-12-26 one worker's 2,000 rendered
/// frames were the newest files on the Mac and nobody else had a row.
fn keep_fairly(rows: &mut Vec<Value>, room: usize) {
    let whose = |r: &Value| format!("{} {}", r["source"] == "app", r["workers"]);
    let mut groups: BTreeMap<String, usize> = BTreeMap::new();
    for r in rows.iter() {
        *groups.entry(whose(r)).or_default() += 1;
    }
    let shares = fair_shares(&groups.values().copied().collect::<Vec<_>>(), room);
    for (n, share) in groups.values_mut().zip(shares) {
        *n = share;
    }
    rows.retain(|r| groups.get_mut(&whose(r)).is_some_and(|n| if *n > 0 { *n -= 1; true } else { false }));
}

fn reply(scope: &str, days: u64, c: Collected, records: Vec<Value>, unread: Vec<&'static str>) -> Value {
    let mut out: Vec<Value> = Vec::new();
    for (path, row) in &c.rows {
        let Some(kind) = artifact_kind(path) else { continue };
        let Ok(md) = std::fs::metadata(path) else { continue };
        if !md.is_file() {
            continue;
        }
        let modified = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        let name = path.rsplit('/').next().unwrap_or(path);
        let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
        let sources: Vec<&str> = [row.written.then_some("written"), row.folder.then_some("folder")].into_iter().flatten().collect();
        out.push(json!({
            "address": super::artifact_address::file_address(path), "path": path, "name": name, "ext": ext, "kind": kind, "size": md.len(), "modified": modified,
            "workers": row.workers, "source": if row.written { "written" } else { "folder" }, "sources": sources,
            "exists": true,
        }));
    }
    out.extend(records.into_iter().map(|mut r| {
        for (k, v) in [("path", json!("")), ("ext", json!("")), ("workers", json!([])), ("source", json!("app"))] {
            r[k] = v;
        }
        r
    }));
    out.sort_by_key(|r| std::cmp::Reverse(r["modified"].as_u64().unwrap_or(0)));
    let total = out.len();
    let truncated = total > MAX_ROWS;
    if truncated {
        keep_fairly(&mut out, MAX_ROWS);
    }
    let mut why: Vec<String> = Vec::new();
    if let Some(w) = c.folder_why {
        why.push(format!("folder walk stopped at its {}", w.replace('_', " ")));
    }
    if !c.written_complete {
        why.push("some transcripts are still being indexed".into());
    }
    let complete = why.is_empty();
    if !complete {
        tracing::info!(scope, entries = c.folder_entries, measured = true, n_considered = total,
            why = ?why, verdict = "artifacts_scan_partial",
            "the artifacts reply was cut short by its budget; the next request continues");
    }
    json!({
        "scope": scope,
        "measured": true,
        "n_considered": total,
        "apps_unread": unread,
        "complete": complete,
        "incomplete_because": why,
        "truncated": truncated,
        "days": days,
        "folder_scan": {"roots": c.roots, "entries": c.folder_entries, "complete": c.folder_complete,
            "depth_cut": c.depth_cut, "nested_repos_skipped": c.nested_repos, "max_depth": MAX_DEPTH,
            "workers_without_folder": c.written_unmeasured},
        "written_scan": {"complete": c.written_complete},
        "source": "files a worker wrote with Edit/Write (written), and artifact files modified in the worker's folder within `days` (folder)",
        "artifacts": out,
    })
}

/// Each wanted worker's conversations. The ledger has millions of rows, and a DISTINCT over it
/// read every one of them on each request (over 30 s cold on this Mac, 2026-12-26). One worker
/// is an index lookup. For everyone, this steps from one conversation to the next in the
/// message index, so a conversation two worker names shared counts for one of them.
fn conversations(c: &rusqlite::Connection, wanted: &[String], everyone: bool) -> rusqlite::Result<BTreeMap<String, BTreeSet<String>>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if !everyone {
        let mut st = c.prepare("SELECT DISTINCT conversation FROM token_ledger WHERE session = ?1")?;
        for w in wanted {
            let found = st.query_map([w], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            out.insert(w.clone(), found);
        }
        return Ok(out);
    }
    let mut next = c.prepare(
        "SELECT session, conversation FROM token_ledger WHERE message_id IS NOT NULL AND conversation > ?1 ORDER BY conversation LIMIT 1",
    )?;
    let mut at = String::new();
    while let Some((s, conv)) = next.query_row([&at], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional()? {
        at.clone_from(&conv);
        if wanted.contains(&s) {
            out.entry(s).or_default().insert(conv);
        }
    }
    Ok(out)
}

async fn scan(state: &AppState, targets: Vec<String>, scope: &str, days: u64, limits: Limits, everyone: bool) -> Result<Value, String> {
    let wanted = targets.clone();
    let convs = state.store.read_async(move |c| Ok(conversations(c, &wanted, everyone)?)).await.map_err(|e| e.to_string())?;
    let home = super::settings::amux_home();
    let (records, unread) = if everyone { super::artifact_address::records(state).await } else { Default::default() };
    let scope = scope.to_string();
    tokio::task::spawn_blocking(move || reply(&scope, days, collect(&home, &targets, &convs, days, limits, everyone), records, unread)).await
        .map_err(|e| format!("the scan did not finish: {e}"))
}

fn unmeasured(scope: &str, why: String) -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"scope": scope, "measured": false, "n_considered": 0, "why_unmeasured": why}))).into_response()
}

/// The last list of every worker's, and what it was made from.
#[derive(Serialize, Deserialize)]
struct Kept {
    /// Epoch ms when it was finished, and how long the scan took.
    at_ms: u64,
    took_ms: u64,
    days: u64,
    workers: Vec<String>,
    body: Value,
}

impl Kept {
    /// Due for another scan. A slow scan rests five times as long as it took, so an
    /// open tab costs a busy machine at most a sixth of one thread.
    fn due(&self, now_ms: u64, workers: &[String]) -> bool {
        self.workers != workers || now_ms.saturating_sub(self.at_ms) > (self.took_ms * 5).max(2_000)
    }
}

static KEPT: Mutex<Option<Arc<Kept>>> = Mutex::new(None);
static SCANNING: AtomicBool = AtomicBool::new(false);

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| u64::try_from(d.as_millis()).ok()).unwrap_or(0)
}

fn kept_path() -> PathBuf {
    super::settings::amux_home().join("artifacts-list.json")
}

/// The kept list, from disk after a restart: the server restarts on every deploy.
fn kept() -> Option<Arc<Kept>> {
    let mut k = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if k.is_none() {
        *k = std::fs::read(kept_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).map(Arc::new);
    }
    k.clone()
}

/// Scan and keep the list. The error is why it could not be read.
async fn scan_all(state: &AppState, workers: Vec<String>, days: u64, limits: Limits) -> Result<Arc<Kept>, String> {
    let started = Instant::now();
    let body = scan(state, workers.clone(), "all", days, limits, true).await?;
    let took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let k = Arc::new(Kept { at_ms: now_ms(), took_ms, days, workers, body });
    *KEPT.lock().unwrap_or_else(PoisonError::into_inner) = Some(k.clone());
    Ok(k)
}

/// One full scan behind whoever asked. Does nothing while another runs.
fn scan_behind(state: AppState, workers: Vec<String>, days: u64) {
    /// Cleared however the scan ends, so a panic cannot stop every later one.
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            SCANNING.store(false, Ordering::Release);
        }
    }
    if SCANNING.swap(true, Ordering::AcqRel) {
        return;
    }
    tokio::spawn(async move {
        let _done = Done;
        match scan_all(&state, workers, days, BEHIND).await {
            Ok(k) => {
                tracing::info!(took_ms = k.took_ms, complete = k.body["complete"].as_bool(), measured = true, n_considered = k.body["n_considered"].as_u64(),
                    verdict = "artifacts_scanned", "every worker's artifacts were scanned");
                let saved = tokio::task::spawn_blocking(move || super::recording_live::write_atomic(&kept_path(), &serde_json::to_vec(&*k)?)).await;
                if !matches!(saved, Ok(Ok(()))) {
                    tracing::warn!(?saved, measured = true, n_considered = 1, verdict = "artifacts_list_not_saved", "the first Artifacts list after a restart will be slow");
                }
            }
            Err(why) => tracing::warn!(why, measured = false, n_considered = 0, verdict = "artifacts_scan_failed", "the Artifacts list was not refreshed"),
        }
    });
}

pub async fn all_artifacts(State(state): State<AppState>, Query(q): Query<ArtifactsQuery>) -> Response {
    let workers: Vec<String> = super::session_verbs::all_session_workdirs().into_keys().collect();
    let days = q.days.unwrap_or(DEFAULT_DAYS).clamp(1, 3650);
    let (k, first) = match kept().filter(|k| k.days == days) {
        Some(k) => (k, false),
        None => match scan_all(&state, workers.clone(), days, WAITED_FOR).await {
            Ok(k) => (k, true),
            Err(why) => return unmeasured("all", why),
        },
    };
    // A first list was made in a hurry, unless it had time to finish.
    if (first && k.body["complete"] != true) || k.due(now_ms(), &workers) {
        scan_behind(state, workers, days);
    }
    let mut body = k.body.clone();
    body["refreshing"] = json!(SCANNING.load(Ordering::Acquire));
    body["scanned_at"] = json!(k.at_ms / 1000);
    Json(body).into_response()
}

pub async fn worker_artifacts(State(state): State<AppState>, AxPath(name): AxPath<String>, Query(q): Query<ArtifactsQuery>) -> Response {
    if name.is_empty() || name.contains('/') || name.contains("..") {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "bad worker name"}))).into_response();
    }
    let days = q.days.unwrap_or(DEFAULT_DAYS).clamp(1, 3650);
    match scan(&state, vec![name.clone()], &name, days, WAITED_FOR, false).await {
        Ok(body) => Json(body).into_response(),
        Err(why) => unmeasured(&name, why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Craft's clock ran while the workers' folders were walked, so its files were never looked for.
    #[test]
    fn craft_files_are_looked_for_however_long_the_folders_took() {
        let t = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(t.path()).unwrap();
        touch(&root.join("deckcraft/story.pptx"));
        touch(&root.join("filmcraft/cuts/launch.filmcraft"));
        let dirs = || vec![root.join("deckcraft"), root.join("filmcraft"), root.join("nothing-here")];
        let (found, why) = collect_craft(dirs(), &BTreeSet::new(), 0, Duration::from_secs(10));
        assert_eq!((found.len(), why), (2, None));
        let (found, why) = collect_craft(dirs(), &BTreeSet::new(), 0, Duration::ZERO);
        assert_eq!((found.len(), why), (0, Some("time_budget")), "and a walk cut short says so");
    }

    #[test]
    fn a_kept_list_is_scanned_again_when_old_for_its_cost_or_when_the_workers_change() {
        let w = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let k = |took_ms| Kept { at_ms: 100_000, took_ms, days: 90, workers: w(&["a", "b"]), body: json!({}) };
        assert!(!k(10).due(101_000, &w(&["a", "b"])));
        assert!(k(10).due(103_000, &w(&["a", "b"])));
        assert!(!k(60_000).due(300_000, &w(&["a", "b"])), "a minute's scan rests five");
        assert!(k(60_000).due(401_000, &w(&["a", "b"])));
        assert!(k(60_000).due(100_001, &w(&["a", "b", "new"])), "a new worker's files are looked for now");
    }

    #[test]
    fn one_workers_newest_files_do_not_push_out_everybody_elses() {
        assert_eq!(fair_shares(&[5000, 3, 900, 0], 1000), [499, 3, 498, 0]);
        assert_eq!(fair_shares(&[2, 1], 10), [2, 1]);
        assert_eq!(fair_shares(&[], 10), Vec::<usize>::new());
        let row = |who: &[&str], source: &str, n: usize| json!({"workers": who, "source": source, "modified": n});
        let mut rows: Vec<Value> = (0..50).map(|n| row(&["videos"], "folder", 1000 - n)).collect();
        rows.extend((0..5).map(|n| row(&[], "folder", 500 - n)));
        rows.push(row(&[], "app", 100));
        keep_fairly(&mut rows, 12);
        let of = |who: Value, source: &str| rows.iter().filter(|r| r["workers"] == who && r["source"] == source).map(|r| r["modified"].as_u64().unwrap()).collect::<Vec<_>>();
        assert_eq!(of(json!(["videos"]), "folder"), [1000, 999, 998, 997, 996, 995], "its newest");
        assert_eq!(of(json!([]), "folder").len(), 5, "every Craft file");
        assert_eq!(of(json!([]), "app"), [100]);
        assert!(rows.windows(2).all(|w| w[0]["modified"].as_u64() >= w[1]["modified"].as_u64()), "still newest first");
    }

    #[test]
    fn a_workers_conversations_are_found_without_reading_every_turn() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE token_ledger (id INTEGER PRIMARY KEY, ts INTEGER, session TEXT NOT NULL, conversation TEXT NOT NULL, message_id TEXT);
             CREATE INDEX s ON token_ledger(session, ts DESC);
             CREATE UNIQUE INDEX idx_token_ledger_message ON token_ledger(conversation, message_id) WHERE message_id IS NOT NULL;
             INSERT INTO token_ledger (ts, session, conversation, message_id) VALUES
               (1,'a','c1','m1'), (2,'a','c1','m2'), (3,'b','c2','m1'), (4,'a','c3','m1'), (5,'gone','c4','m1');",
        )
        .unwrap();
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
        let all = conversations(&c, &["a".into(), "b".into()], true).unwrap();
        assert_eq!(all, [("a".to_string(), set(&["c1", "c3"])), ("b".to_string(), set(&["c2"]))].into_iter().collect());
        assert_eq!(conversations(&c, &["a".into()], false).unwrap()["a"], set(&["c1", "c3"]));
        let plan: String = c
            .query_row("EXPLAIN QUERY PLAN SELECT session, conversation FROM token_ledger WHERE message_id IS NOT NULL AND conversation > 'c1' ORDER BY conversation LIMIT 1", [], |r| r.get(3))
            .unwrap();
        assert!(plan.starts_with("SEARCH") && plan.contains("idx_token_ledger_message"), "{plan}");
    }

    #[test]
    fn only_artifact_extensions_are_artifacts() {
        for (p, k) in [("/w/deck.PPTX", "deck"), ("/w/a.key", "deck"), ("/w/one-pager.pdf", "pdf"), ("/w/deck/index.html", "page"),
            ("/w/x.htm", "page"), ("/w/brief.docx", "doc"), ("/w/model.xlsx", "sheet"), ("/w/shot.jpeg", "image"),
            ("/w/logo.svg", "image"), ("/w/demo.mov", "video"), ("/w/demo.webm", "video"),
            ("/w/voice.wav", "audio"), ("/w/cut.filmcraft", "project"), ("/w/logo.psd", "project")] {
            assert_eq!(artifact_kind(p), Some(k), "{p}");
        }
        for p in ["/w/notes.md", "/w/data.csv", "/w/main.rs", "/w/Makefile", "/w/.pdf", "/w/archive.pdf.gz", "/w/x.json"] {
            assert_eq!(artifact_kind(p), None, "{p}");
        }
    }

    #[test]
    fn a_file_belongs_to_the_worker_whose_folder_is_deepest() {
        let folders = vec![
            ("home".to_string(), PathBuf::from("/home/amux")),
            ("helper".to_string(), PathBuf::from("/home/amux")),
            ("x".to_string(), PathBuf::from("/home/amux/customers/x")),
            ("xy".to_string(), PathBuf::from("/home/amux/customers/xy")),
        ];
        assert_eq!(owners(Path::new("/home/amux/customers/x/demo/a.pdf"), &folders), vec!["x"]);
        // A sibling whose name starts the same is not inside it.
        assert_eq!(owners(Path::new("/home/amux/customers/xy/a.pdf"), &folders), vec!["xy"]);
        // Two workers sharing the deepest folder both own it.
        assert_eq!(owners(Path::new("/home/amux/gtm/deck.pptx"), &folders), vec!["home", "helper"]);
        assert!(owners(Path::new("/srv/a.pdf"), &folders).is_empty());
    }

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"x").unwrap();
    }

    #[test]
    fn the_folder_walk_skips_noise_and_attributes_by_deepest_folder() {
        let t = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(t.path()).unwrap();
        let x = root.join("customers/x");
        for f in ["one-pager.pdf", "notes.md", "builds/deck.pptx", "node_modules/pkg/logo.png", ".cache/a.pdf",
            "target/debug/r.html", "venv/lib/x.png", "repo/.git/HEAD", "repo/assets/icon.png",
            "a/b/c/d/e/deep.pdf", "a/b/c/d/e/f/too-deep.pdf", "customers/x/demo.pdf"] {
            touch(&root.join(f));
        }
        let folders = vec![("top".to_string(), root.clone()), ("x".to_string(), x.clone())];
        let mut rows = BTreeMap::new();
        let mut budget = Budget::new(Duration::from_secs(10), 10_000);
        let (_, depth_cut, nested) = collect_folders(&folders, &[root.clone(), x.clone()], 0, &mut budget, &mut rows);
        let got: BTreeMap<String, Vec<String>> = rows.iter()
            .map(|(p, r)| (p.strip_prefix(&*root.to_string_lossy()).unwrap().to_string(), r.workers.iter().cloned().collect()))
            .collect();
        let want: BTreeMap<String, Vec<String>> = [
            ("/one-pager.pdf", "top"), ("/builds/deck.pptx", "top"), ("/a/b/c/d/e/deep.pdf", "top"), ("/customers/x/demo.pdf", "x"),
        ].into_iter().map(|(p, w)| (p.to_string(), vec![w.to_string()])).collect();
        assert_eq!(got, want);
        assert!(budget.why.is_none());
        assert_eq!(nested, 1, "the nested repo is skipped and counted");
        assert!(depth_cut >= 1, "the too-deep folder is counted as cut");
        // The broad folder's own walk leaves the child worker's folder to that worker's walk.
        let mut out = Vec::new();
        walk(&root, &[x.clone()].into_iter().collect(), 0, &mut Budget::new(Duration::from_secs(10), 10_000), &mut out);
        assert!(out.iter().all(|f| !f.path.starts_with(&x)), "{out:?}");
        assert!(out.iter().any(|f| f.path.ends_with("one-pager.pdf")));
    }

    #[test]
    fn a_walk_out_of_budget_says_so_and_old_files_are_left_out() {
        let t = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(t.path()).unwrap();
        for i in 0..50 {
            touch(&root.join(format!("f{i}.pdf")));
        }
        let mut out = Vec::new();
        let mut budget = Budget::new(Duration::from_secs(10), 10);
        let st = walk(&root, &BTreeSet::new(), 0, &mut budget, &mut out);
        assert_eq!(budget.why, Some("entry_cap"));
        assert_eq!(st.entries, 10);
        assert_eq!(out.len(), 10);

        let mut budget = Budget::new(Duration::ZERO, 10_000);
        std::thread::sleep(Duration::from_millis(2));
        let mut out = Vec::new();
        walk(&root, &BTreeSet::new(), 0, &mut budget, &mut out);
        assert_eq!(budget.why, Some("time_budget"));
        assert!(out.is_empty());

        // Everything here was modified just now; a `since` in the future excludes it all.
        let mut budget = Budget::new(Duration::from_secs(10), 10_000);
        let mut out = Vec::new();
        let future = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 3600;
        walk(&root, &BTreeSet::new(), future, &mut budget, &mut out);
        assert!(budget.why.is_none());
        assert!(out.is_empty());
    }
}
