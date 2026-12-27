//! Storage tiers: watched folders move between this Mac's internal disk and a
//! chosen cold drive by how recently they were used.
//!
//! The owner, 2026-10-29: "folders that we watch and migrate them to and from our
//! selected hdd to local mac drive based on access patterns using whatever is
//! the native approach for doing so and its configurable in the disk amux tab".
//!
//! # What "used" means
//! macOS has no tiering of its own for arbitrary folders (Fusion Drive cannot
//! take a secondary disk on the Apple Silicon boot container). The native
//! signals are file times: APFS bumps a file's atime on read, at most once a day
//! per file, and its mtime on every write. Measured on this Mac 2026-10-29 on
//! both the internal SSD and the USB mirror. So a folder was used when any file
//! under it was written, or read more than about a day after its last atime
//! bump. Directory atimes are ignored, because listing a folder (including our
//! own measuring walk) updates them.
//!
//! # The policy, and where each rule comes from
//! Tiering systems (hierarchical storage managers, and caches such as ARC and
//! 2Q) converge on the same few rules, and this follows them:
//! - **Recency to demote.** A folder idle for its `idle_days` moves out.
//! - **Frequency to recall, and scan resistance.** One read does not recall a
//!   folder: reads must land on `recall_read_days` separate days within a week.
//!   A pass that touches at least 90% of a folder's files at once is a scan
//!   (the nightly restic backup reads all of `/Volumes/Bulk/archive`; so do
//!   indexers and `grep -r`) and does not count at all.
//! - **Writes recall at once.** A write means active work, and a spinning disk
//!   is slow for it.
//! - **A recall never fills the Mac.** Below `pressure_free_pct` free, a folder
//!   over a twentieth of the free space stays on the drive unless a person asks
//!   for it back; its path works there. One model downloaded into an 80 GB cache
//!   recalled all of it and took the disk from 189 GB to 102 GB (2026-12-23).
//! - **Hysteresis.** A folder that just came back stays at least
//!   `residency_hours` before it may move out again, so nothing ping-pongs.
//! - **Capacity watermarks.** Below `pressure_free_pct` free on the Mac, the
//!   idle limit drops to a quarter (at least a day), coldest folders first,
//!   until `target_free_pct` is free again.
//! - **A critical level.** Below `critical_free_pct` the limit is
//!   `CRITICAL_IDLE_S`, the largest folders go first and the next pass is a
//!   minute away. Azure File Sync does the same ("low disk space mode" checks
//!   every minute, not every hour). In the week to 2026-12-26 this Mac fell to
//!   17-32 GB free on four days while the policy still waited for a full idle day.
//!
//! # Coverage: places, not a list someone keeps
//! On 2026-12-26 the engine worked and the Mac still filled up, because it
//! watched 235 GB of the 1.7 TB in use: outside worker scratch, only folders
//! somebody had added by hand. A `Place` is a pattern (`~/Dev/*/.worktrees`)
//! expanded on every tick into roots whose subfolders age one by one, so a new
//! repo or worktree is covered the day it appears. The status reports how much
//! of the used space is watched, so the next gap is a number on the page.
//! A place marked `files` ages each file instead of each folder; see
//! `tiering_files.rs`, which does this for conversation transcripts.
//!
//! The point of all of it is that a person or an agent never notices: paths
//! keep working through the link, nothing moves while it is open, and moves are
//! rare enough to be predictable.
//!
//! # Folders that keep growing
//! A folder that gains new runs every day never goes idle as a whole, so a
//! watched folder can be marked `each_subfolder`: it becomes a root that never
//! moves itself, and every immediate subfolder is aged and moved on its own,
//! discovered on every tick as it appears. Old runs go to the cold drive while
//! the newest stay on the Mac, which is how tiering systems age append-only
//! data: per item, not per container.
//!
//! # A move is a journal, not a task
//! The builder re-execs this binary on most commits to main, often several
//! times an hour, so a copy of a million files cannot live in one in-memory
//! task. Each folder's `Op { kind, phase }` is saved before every step, every
//! step is idempotent, and `run_op` resumes whatever phase it finds: on every
//! tick and right after startup. The copy is rsync, so a resumed copy sends only
//! what is missing.
//!
//! ```text
//! to HDD:  Copy  rsync src -> dest until a dry run shows no difference
//!          Swap  src -> src.amux-tier-old, symlink src -> dest,
//!                then merge old into dest without deleting or overwriting newer
//!          Cleanup  remove src.amux-tier-old
//! to Mac:  Copy  rsync dest -> src.amux-tier-new until it verifies
//!          Swap  final sync, link -> src.amux-tier-link, new -> src
//!          Cleanup  merge anything written to dest mid-swap, remove link and dest
//! ```
//!
//! Nothing on the source side changes until the copy verifies, and a source is
//! removed only after the swapped path resolves to the copy.
//!
//! # Who decides what may move
//! The same rules as Disk Cleanup: `reclaim::guard_path` (system trees, home
//! itself and its top-level folders, amux's own state) and
//! `reclaim_owner::refusal` (a running worker's scratch, git-tracked files, a
//! worktree with unpushed work). Two more apply because a moved folder leaves a
//! symlink behind: inside a repo the folder itself must be git-ignored, or the
//! link would appear in every lane's `git status`; and nothing may be open in
//! it. Every refusal is recorded on the folder with its class and logged with
//! `verdict = "tier_refused"`.

#[path = "tiering_files.rs"]
mod files;

use super::reclaim::{df_bytes, guard_path, home_dir, now_secs};
use super::reclaim_owner;
use super::AppState;
use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const JOB: &str = "tiering";
const TICK_SECS: u64 = 300;
/// A folder is re-measured at most this often unless a move or a click asks.
const STATS_TTL_S: i64 = 6 * 3600;
const MEASURE_BUDGET: Duration = Duration::from_secs(180);
/// Walking time one interval or startup tick spends re-measuring stale folders.
/// Hog RCA 20261030-044026: the watched folders hold 14.3M files (323
/// subfolders of one lane's scratch root among them), all measured within
/// minutes of each other, so all of them went stale together and each tick
/// walked every one back to back: 9.7M files between 09:00 and 09:20Z, and
/// measure_since was 46% of the server's CPU in a 30 s sample. A stale folder
/// past this budget waits for the next tick, which spreads a wave over ticks.
const MEASURE_TICK_BUDGET: Duration = Duration::from_secs(45);
/// Pause between passes while a measuring backlog drains: three times the
/// walk the last pass did, so draining walks at most a quarter of the time,
/// never under BACKLOG_DELAY_MIN or over BACKLOG_DELAY_MAX. Hog RCA
/// 20261030-154014: with a fixed 30 s pause each 45-59 s pass (one ran 224 s,
/// a single folder may walk MEASURE_BUDGET) followed the last, and tiering was
/// 70% of the server's busy samples at steady state.
const BACKLOG_DELAY_MIN: Duration = Duration::from_secs(120);
const BACKLOG_DELAY_MAX: Duration = Duration::from_secs(1800);

fn backlog_delay(measured_ms: u64) -> Duration {
    Duration::from_millis(measured_ms.saturating_mul(3)).clamp(BACKLOG_DELAY_MIN, BACKLOG_DELAY_MAX)
}

/// Walking a tick may spend on stale folders. No tick walks in the first
/// BOOT_QUIET after the server starts: it boots on every deploy (up to five
/// an hour) and its first minute is already the busiest; the paced backlog
/// passes measure what it leaves. Judged by uptime, not the trigger name: the
/// periodic job's first `interval` pass runs at boot and holds TICKING, so the
/// `startup` pass 30 s later found it busy and never ran (c84c8aacb keyed on
/// "startup" and the 22:22Z boot still walked 64.5 s).
const BOOT_QUIET: Duration = Duration::from_secs(120);
static STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn tick_walk_budget(since_start: Duration) -> Duration {
    if since_start < BOOT_QUIET { Duration::ZERO } else { MEASURE_TICK_BUDGET }
}

/// A pass a person started (a place saved, or a click that arrived during a
/// pass) walks its normal budget in the boot window too: with none, a place
/// added right after a deploy found its folders and measured nothing.
fn pass_walk_budget(trigger: &str, since_start: Duration) -> Duration {
    if matches!(trigger, "places" | "rerun") { MEASURE_TICK_BUDGET } else { tick_walk_budget(since_start) }
}
/// A use must land this long after the move finished to count. Every write the
/// move itself makes happens before that moment, so this only absorbs
/// timestamp rounding (one second on APFS).
const USE_GRACE_S: i64 = 10;
/// A pass touching at least this share of a folder's files is a scan.
const SCAN_SHARE: f64 = 0.9;
/// Reads are counted over this many days.
const READ_WINDOW_DAYS: i64 = 7;
/// How long a cold copy outlives the deletion of its link on the Mac before it
/// is removed. Workers delete scratch by deleting its path, which on a moved
/// folder removes only the link: 107 copies sat on Bulk with nothing pointing
/// at them on 2026-11-02. Two weeks leaves time to notice a mistake, and the
/// nightly backup keeps monthly snapshots for six months after that.
const ORPHAN_GRACE_S: i64 = 14 * 86_400;
/// How long a leftover rsync gets to exit after each signal.
const COLD_READ_LIMIT: Duration = Duration::from_secs(10);
const ORPHAN_TERM_WAIT: Duration = Duration::from_secs(10);
const ORPHAN_KILL_WAIT: Duration = Duration::from_secs(5);
/// A copy that keeps failing is abandoned after this many ticks.
const MAX_COPY_ATTEMPTS: u32 = 5;
/// Idle limit while the Mac is under `critical_free_pct`. Reads show in a file's
/// atime at most once a day, so this mostly means "nothing written for 6 hours";
/// a folder that is only read keeps working from the drive, slower, and one with
/// a file open is refused by the gate.
const CRITICAL_IDLE_S: i64 = 6 * 3600;
/// Next pass after one that moved something at the critical level.
const CRITICAL_DELAY: Duration = Duration::from_secs(60);
/// The policy moves a folder out only on a measurement newer than this. Stats
/// live for STATS_TTL_S (6 h), which is as long as the critical idle limit: a
/// folder written an hour ago would still read as idle.
const MOVE_STATS_TTL_S: i64 = 900;
/// A place with more subfolders than this is not expanded. Every entry is
/// tracked and measured on its own, and `~/.claude/projects` holds 17,025.
const MAX_SUBFOLDERS: usize = 2000;
const OLD: &str = ".amux-tier-old";
const NEW: &str = ".amux-tier-new";
const LINK: &str = ".amux-tier-link";

static FILE_LOCK: Mutex<()> = Mutex::new(());
static TICKING: AtomicBool = AtomicBool::new(false);
/// Whole-file writes of tiering.json, and their bytes, since the server started.
static STATE_WRITES: AtomicU64 = AtomicU64::new(0);
static STATE_BYTES: AtomicU64 = AtomicU64::new(0);
/// A tick holds folder results in memory this long before saving them. The file
/// is one JSON document, so a save costs its whole size whatever changed.
///
/// Resource pass 2026-12-22: with 4,902 watched folders the file was 4.5 MB, and
/// each refusal saved it. About 10,000 refusals an hour wrote roughly 50 GB an
/// hour, close to everything the server process wrote (1,533 GB in 33 h).
const SAVE_EVERY: Duration = Duration::from_secs(15);
/// More saves than this in one tick is that bug again.
const SAVES_PER_TICK_WARN: u64 = 200;
/// Set when a click arrives while a tick runs, so its request is served as soon
/// as that tick ends instead of at the next interval.
static RERUN: AtomicBool = AtomicBool::new(false);

fn yes() -> bool {
    true
}
fn default_days() -> u32 {
    14
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Config {
    /// Folder on the cold drive that receives moved folders, e.g.
    /// `/Volumes/Bulk/amux-tier`. Each folder keeps its absolute path below it.
    #[serde(default)]
    pub cold_root: String,
    /// Apply the policy on the periodic tick. Manual moves work either way.
    #[serde(default = "yes")]
    pub auto: bool,
    #[serde(default)]
    pub folders: Vec<Folder>,
    #[serde(default)]
    pub last_tick: Option<TickReport>,
    /// Recall a folder from the cold drive after reads on this many separate
    /// days within a week.
    #[serde(default = "default_recall")]
    pub recall_read_days: u32,
    /// Below this share of free space on the Mac, cold folders move out sooner.
    #[serde(default = "default_pressure")]
    pub pressure_free_pct: u32,
    /// ...until this share is free again.
    #[serde(default = "default_target")]
    pub target_free_pct: u32,
    /// A folder that came back stays at least this long before moving out again.
    #[serde(default = "default_residency")]
    pub residency_hours: u32,
    /// Watch every worker's scratch, `~/.amux/tmp/<worker>`, without anyone
    /// adding it. See `discover_scratch`.
    #[serde(default = "yes")]
    pub watch_scratch: bool,
    /// Below this share of free space on the Mac, see `CRITICAL_IDLE_S`.
    #[serde(default = "default_critical")]
    pub critical_free_pct: u32,
    /// Patterns expanded into watched roots on every tick. See `Place`.
    #[serde(default = "default_places")]
    pub places: Vec<Place>,
    /// The last pass over each place marked `files`, by pattern.
    #[serde(default)]
    pub files: std::collections::BTreeMap<String, files::FilesReport>,
    /// Which built-in places this file was offered (`offer_new_places`).
    #[serde(default)]
    pub places_rev: u32,
    /// When a tick first found the cold drive not connected; None while it is.
    #[serde(default)]
    pub offline_since: Option<i64>,
}

fn default_recall() -> u32 {
    3
}
fn default_pressure() -> u32 {
    15
}
fn default_target() -> u32 {
    25
}
fn default_residency() -> u32 {
    24
}
fn default_critical() -> u32 {
    5
}

/// Somewhere folders pile up. `pattern` is a path in which a whole component may
/// be `*`; each folder it matches becomes a root (`each_subfolder`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Place {
    pub pattern: String,
    #[serde(default = "default_days")]
    pub idle_days: u32,
    #[serde(default = "yes")]
    pub on: bool,
    /// Age each transcript in it, not each folder. Set when the place is made.
    #[serde(default)]
    pub files: bool,
}

/// What amux itself piles up, for an install at the default home only. An e2e
/// server or a worker's test copy has its own AMUX_HOME and the REAL $HOME, so
/// with these on it would move this Mac's worktrees to its throwaway drive.
fn default_places() -> Vec<Place> {
    if crate::config::amux_home_is_default() { known_places() } else { Vec::new() }
}

fn known_places() -> Vec<Place> {
    [("~/Dev/*/.worktrees", 3), ("~/Dev/*/.claude/worktrees", 3), ("~/.amux/restore", 7), ("~/.amux/evidence", 14)]
        .into_iter()
        .map(|(p, d)| Place { pattern: p.into(), idle_days: d, on: true, files: false })
        .chain([Place { pattern: "~/.claude/projects".into(), idle_days: 14, on: true, files: true }])
        .collect()
}

const PLACES_REV: u32 = 1;

/// Add the built-in places newer than this file, once: the list is saved, so a
/// default alone reaches only a new install, and one a person removed stays gone.
fn offer_new_places(c: &mut Config, known: Vec<Place>) {
    if c.places_rev >= PLACES_REV {
        return;
    }
    c.places_rev = PLACES_REV;
    for p in known.into_iter().filter(|p| p.files) {
        if !c.places.iter().any(|x| x.pattern == p.pattern) {
            c.places.push(p);
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            cold_root: String::new(),
            auto: true,
            folders: Vec::new(),
            last_tick: None,
            recall_read_days: default_recall(),
            pressure_free_pct: default_pressure(),
            target_free_pct: default_target(),
            residency_hours: default_residency(),
            watch_scratch: true,
            critical_free_pct: default_critical(),
            places: default_places(),
            files: Default::default(),
            places_rev: PLACES_REV,
            offline_since: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Folder {
    pub path: String,
    /// Move to the cold drive after this many days without a use.
    #[serde(default = "default_days")]
    pub idle_days: u32,
    /// Bring it back to the Mac when it is used while on the cold drive.
    #[serde(default = "yes")]
    pub promote_on_use: bool,
    #[serde(default)]
    pub added_at: i64,
    /// Where the folder lives on the cold drive, while it is there.
    #[serde(default)]
    pub dest: Option<String>,
    #[serde(default)]
    pub demoted_at: Option<i64>,
    /// When the move to the cold drive finished. Anything under the folder newer
    /// than this (plus `USE_GRACE_S`) is a use made while it lived there.
    #[serde(default)]
    pub baseline_used: Option<i64>,
    #[serde(default)]
    pub op: Option<Op>,
    #[serde(default)]
    pub stats: Option<Stats>,
    #[serde(default)]
    pub last_refusal: Option<Note>,
    #[serde(default)]
    pub last_move: Option<Note>,
    #[serde(default)]
    pub last_error: Option<Note>,
    /// Days (unix day numbers) on which reads, not scans, were seen while the
    /// folder was on the cold drive.
    #[serde(default)]
    pub read_days: Vec<i64>,
    /// When it last came back to the Mac.
    #[serde(default)]
    pub promoted_at: Option<i64>,
    /// A root: never moves itself; each immediate subfolder is its own entry.
    #[serde(default)]
    pub each_subfolder: bool,
    /// For a subfolder found under a root, that root's path.
    #[serde(default)]
    pub parent: Option<String>,
    /// When the folder's path on the Mac was first seen gone while its copy
    /// stayed on the cold drive: a person or worker deleted the link.
    #[serde(default)]
    pub orphaned_at: Option<i64>,
    /// A subfolder given an idle limit of its own, which an edit of its root
    /// leaves alone. False means it follows the root, whatever the numbers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_idle_days: bool,
    /// The pattern of the `Place` that found this root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    ToHdd,
    ToMac,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Queued,
    Copy,
    Swap,
    Cleanup,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Op {
    pub kind: Kind,
    pub phase: Phase,
    pub dest: String,
    pub manual: bool,
    #[serde(default)]
    pub requested_by: String,
    pub started_at: i64,
    #[serde(default)]
    pub attempts: u32,
    /// The rsync running for this op, while one is. A re-exec keeps this
    /// process's children, so a resume must stop it before copying again.
    #[serde(default)]
    pub rsync_pid: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Stats {
    pub bytes: u64,
    pub files: u64,
    /// Newest file mtime/atime or directory mtime found, unix seconds.
    pub last_used: i64,
    pub measured_at: i64,
    /// False when the walk ran out of its time budget; the numbers are then
    /// lower bounds and the policy will not move the folder on them.
    pub complete: bool,
    /// Newest mtime of any file or directory: the last write.
    #[serde(default)]
    pub newest_write: i64,
    /// Files whose atime moved past the previous measurement: reads since then.
    #[serde(default)]
    pub touched: u64,
    /// The part of `bytes` in files hard-linked elsewhere (`git clone` of a
    /// local path links its objects). Moving this folder frees none of it
    /// until every other link is gone too.
    #[serde(default)]
    pub shared_bytes: u64,
    /// A relative link that leads out of the folder. It resolves from where the
    /// folder really is, so on the drive it would point at nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escapes: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Note {
    pub at: i64,
    pub class: String,
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct TickReport {
    pub at: i64,
    pub trigger: String,
    pub considered: u32,
    pub moved: u32,
    pub refused: u32,
    pub resumed: u32,
    pub notes: Vec<String>,
    /// The Mac was under the low-space watermark when the tick began.
    #[serde(default)]
    pub pressure: bool,
    /// ...and under the critical one.
    #[serde(default)]
    pub critical: bool,
    /// Time this tick spent walking folders to measure them.
    #[serde(default)]
    pub measured_ms: u64,
    /// Stale folders left for the next tick because the walking budget ran out.
    #[serde(default)]
    pub deferred: u32,
    /// Folders not checked again because their last refusal still holds.
    #[serde(default)]
    pub held: u32,
    /// Times this tick saved the state file.
    #[serde(default)]
    pub saves: u64,
}

/// How long an automatic refusal is trusted before the folder is checked again.
/// A check starts git and lsof, and 838 refused folders were each checked every
/// tick to move one (2026-12-22). What a folder IS changes rarely; whether it is
/// busy changes within the hour; anything else (a full drive, a probe that did
/// not answer) is asked again next tick, because it can clear at any moment.
fn refusal_hold_s(class: &str) -> i64 {
    match class {
        reclaim_owner::CLASS_GIT_TRACKED | "git_visible" | "protected" | "inside_cold_root" | "link_leads_out" => 6 * 3600,
        reclaim_owner::CLASS_WT_LIVE | reclaim_owner::CLASS_LIVE_SCRATCH | reclaim_owner::CLASS_TMP_ROOT | "live_scratch_recent" | "worker_home" | "in_use" => 1800,
        _ => 0,
    }
}

/// Whether this tick can leave `f` alone. Never for a person asking (`forced`, a
/// queued click), nor for a folder on the cold drive, whose reads are counted.
/// A clock that went backwards holds nothing.
fn refusal_holds(f: &Folder, forced: bool, now: i64) -> bool {
    !forced
        && f.op.is_none()
        && f.dest.is_none()
        && f.last_refusal.as_ref().is_some_and(|n| (0..refusal_hold_s(&n.class)).contains(&(now - n.at)))
}

/// Folder results a tick has not saved yet.
#[derive(Default)]
struct Pending {
    folders: std::collections::HashMap<String, PendingFolder>,
    since: Option<Instant>,
}

#[derive(Default)]
struct PendingFolder {
    stats: Option<(Stats, Vec<i64>)>,
    refusal: Option<Note>,
}

impl Pending {
    fn entry(&mut self, path: &str) -> &mut PendingFolder {
        self.since.get_or_insert_with(Instant::now);
        self.folders.entry(path.to_string()).or_default()
    }
    fn due(&self) -> bool {
        self.since.is_some_and(|t| t.elapsed() >= SAVE_EVERY)
    }
    /// Save everything held in one write. `op` is never touched, so a click made
    /// while results were held survives. A failed save is logged and dropped:
    /// the next tick measures and checks those folders again.
    fn flush(&mut self, file: &Path) {
        let folders = std::mem::take(&mut self.folders);
        self.since = None;
        if folders.is_empty() {
            return;
        }
        let n = folders.len();
        let mut folders = folders;
        let r = update_at(file, |c| {
            for x in c.folders.iter_mut() {
                let Some(p) = folders.remove(&x.path) else { continue };
                if let Some((stats, read_days)) = p.stats {
                    x.stats = Some(stats);
                    x.read_days = read_days;
                }
                if p.refusal.is_some() {
                    x.last_refusal = p.refusal;
                }
            }
        });
        if let Err(e) = r {
            tracing::warn!(folders = n, error = %e, verdict = "tier_state_write_failed", "tiering: could not save folder state");
        }
    }
}

/// Whether a stale folder is re-measured in this tick. A person asking (a click,
/// a folder just added) and a folder with a move under way always are; the
/// interval and startup ticks stop once they have walked MEASURE_TICK_BUDGET.
fn measure_this_tick(forced: bool, has_op: bool, walked: Duration, budget: Duration) -> bool {
    forced || has_op || walked < budget
}

/// Whether a refusal is worth a WARN: a person asked, or the reason changed.
fn refusal_is_new(prev: Option<&Note>, class: &str, manual: bool) -> bool {
    manual || prev.map(|n| n.class != class).unwrap_or(true)
}

fn note(class: &str, text: impl Into<String>) -> Note {
    Note { at: now_secs(), class: class.into(), text: text.into() }
}

// ── persistence ─────────────────────────────────────────────────────────────

fn config_path() -> PathBuf {
    crate::config::amux_home().join("tiering.json")
}

/// A missing file is a fresh config. An unreadable one is an error, so a save
/// never clobbers a config somebody can still repair.
pub(crate) fn load() -> Result<Config, String> {
    load_at(&config_path()).map(|(c, _)| c)
}

/// The config and the exact text it was read from (`None`: no file yet).
fn load_at(p: &Path) -> Result<(Config, Option<String>), String> {
    match std::fs::read_to_string(p) {
        Ok(s) => match serde_json::from_str(&s) {
            Ok(c) => Ok((c, Some(s))),
            Err(e) => Err(format!("tiering.json is not valid: {e}")),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Config::default(), None)),
        Err(e) => Err(format!("cannot read tiering.json: {e}")),
    }
}

fn update<R>(f: impl FnOnce(&mut Config) -> R) -> Result<R, String> {
    update_at(&config_path(), f)
}

/// Read, change, save. A change that leaves the text as it was writes nothing.
fn update_at<R>(p: &Path, f: impl FnOnce(&mut Config) -> R) -> Result<R, String> {
    let _g = FILE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let (mut c, was) = load_at(p)?;
    let r = f(&mut c);
    let body = serde_json::to_string_pretty(&c).map_err(|e| e.to_string())?;
    if was.as_deref() == Some(body.as_str()) {
        return Ok(r);
    }
    let tmp = p.with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::write(&tmp, &body).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, p).map_err(|e| format!("rename {}: {e}", p.display()))?;
    STATE_WRITES.fetch_add(1, Ordering::Relaxed);
    STATE_BYTES.fetch_add(body.len() as u64, Ordering::Relaxed);
    Ok(r)
}

fn update_folder(path: &str, f: impl FnOnce(&mut Folder)) {
    let r = update(|c| {
        if let Some(x) = c.folders.iter_mut().find(|x| x.path == path) {
            f(x);
        }
    });
    if let Err(e) = r {
        tracing::warn!(path, error = %e, verdict = "tier_state_write_failed", "tiering: could not save folder state");
    }
}

// ── filesystem facts ────────────────────────────────────────────────────────

fn sibling(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

pub(crate) fn dest_for(cold_root: &Path, src: &Path) -> PathBuf {
    cold_root.join(src.strip_prefix("/").unwrap_or(src))
}

/// Where the folder is right now, read from the filesystem.
pub(crate) fn location(f: &Folder) -> &'static str {
    let p = Path::new(&f.path);
    match std::fs::symlink_metadata(p) {
        Err(_) => "missing",
        Ok(m) if m.file_type().is_symlink() => {
            let ours = match (std::fs::read_link(p), &f.dest) {
                (Ok(t), Some(d)) => t == Path::new(d),
                _ => false,
            };
            if !ours {
                "foreign_link"
            } else if p.is_dir() {
                "hdd"
            } else {
                "hdd_unavailable"
            }
        }
        Ok(m) if m.is_dir() => "mac",
        Ok(_) => "not_a_folder",
    }
}

/// Size and newest use under `root`. Follows `root` itself when it is a link,
/// never a link below it. File atime and mtime count; directory atime does not.
pub(crate) fn measure(root: &Path, budget: Duration) -> Stats {
    measure_since(root, budget, i64::MAX)
}

/// `measure`, also counting files read (atime) after `since`.
pub(crate) fn measure_since(root: &Path, budget: Duration, since: i64) -> Stats {
    let start = Instant::now();
    let mut st = Stats { bytes: 0, files: 0, last_used: 0, measured_at: now_secs(), complete: true, newest_write: 0, touched: 0, shared_bytes: 0, escapes: None };
    // Each entry carries whether it is inside a `.git` directory.
    let mut stack = vec![(root.to_path_buf(), false)];
    while let Some((dir, in_git)) = stack.pop() {
        if start.elapsed() > budget {
            st.complete = false;
            break;
        }
        if !in_git {
            if let Ok(m) = std::fs::metadata(&dir) {
                st.last_used = st.last_used.max(m.mtime());
                st.newest_write = st.newest_write.max(m.mtime());
            }
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            // DirEntry::metadata does not follow symlinks on unix.
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                stack.push((e.path(), in_git || e.file_name() == ".git"));
                continue;
            }
            st.files += 1;
            st.bytes += m.blocks() * 512;
            if st.escapes.is_none() && leads_out(root, &dir, &e, &m) {
                st.escapes = Some(e.path().to_string_lossy().to_string());
            }
            if m.nlink() > 1 {
                st.shared_bytes += m.blocks() * 512;
            }
            if in_git && (m.nlink() > 1 || !git_write_is_use(&e.file_name())) {
                continue;
            }
            st.last_used = st.last_used.max(m.mtime());
            st.newest_write = st.newest_write.max(m.mtime());
            if in_git {
                continue;
            }
            st.last_used = st.last_used.max(m.atime());
            if m.atime() > since {
                st.touched += 1;
            }
        }
    }
    st
}

/// Whether `target`, read from a link `depth` folders below the root, climbs
/// above the root on its way.
fn climbs_out(depth: usize, target: &Path) -> bool {
    use std::path::Component;
    let mut d = depth as i64;
    for c in target.components() {
        match c {
            Component::RootDir => return false,
            Component::ParentDir => d -= 1,
            Component::Normal(_) => d += 1,
            _ => {}
        }
        if d < 0 {
            return true;
        }
    }
    false
}

/// A relative symlink out of `root`, or a worktree's `.git` file with a relative
/// `gitdir:` (git's `worktree.useRelativePaths`).
fn leads_out(root: &Path, dir: &Path, e: &std::fs::DirEntry, m: &std::fs::Metadata) -> bool {
    let target = if m.file_type().is_symlink() {
        std::fs::read_link(e.path()).ok()
    } else if m.is_file() && m.len() < 4096 && e.file_name() == ".git" {
        std::fs::read_to_string(e.path()).ok().and_then(|t| t.trim().strip_prefix("gitdir:").map(|g| PathBuf::from(g.trim())))
    } else {
        None
    };
    target.is_some_and(|t| climbs_out(dir.strip_prefix(root).map(|r| r.components().count()).unwrap_or(0), &t))
}

fn escape_refusal(st: Option<&Stats>) -> Option<(String, String)> {
    let l = st?.escapes.as_ref()?;
    Some(("link_leads_out".into(), format!("{l} is a relative link out of the folder, and it would stop working on the cold drive")))
}

/// Inside `.git`, reads are never use: `git status` (which this module's own
/// gate runs on every check) reads the index, and on 2026-10-30 that made 85
/// idle checkouts read as used within hours, every pass, so none could ever
/// move. Writes count, a commit or fetch is real work, except the index and
/// its lock, which `git status` refreshes on its own. A hard-linked file in
/// `.git` is shared with sibling clones and one inode has one mtime: on
/// 2026-11-01 a single clone's commit made 45 gs12 clones (360 GB) read as
/// written at the same second, so its timestamps say nothing about this one.
fn git_write_is_use(name: &std::ffi::OsStr) -> bool {
    !matches!(name.to_str(), Some("index" | "index.lock" | "FETCH_HEAD"))
}

/// Is any file under `p` open, or any process working inside it?
fn open_under(p: &Path) -> Result<bool, String> {
    let exact = p.to_string_lossy().to_string();
    let prefix = format!("{exact}/");
    let hit = |s: &str| s == exact || s.starts_with(&prefix);
    #[cfg(target_os = "linux")]
    {
        let rd = std::fs::read_dir("/proc").map_err(|e| format!("/proc: {e}"))?;
        for pid in rd.flatten() {
            let base = pid.path();
            if let Ok(cwd) = std::fs::read_link(base.join("cwd")) {
                if hit(&cwd.to_string_lossy()) {
                    return Ok(true);
                }
            }
            if let Ok(fds) = std::fs::read_dir(base.join("fd")) {
                for fd in fds.flatten() {
                    if let Ok(t) = std::fs::read_link(fd.path()) {
                        if hit(&t.to_string_lossy()) {
                            return Ok(true);
                        }
                    }
                }
            }
        }
        Ok(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // lsof lives in /usr/sbin on macOS, which a launchd-started server's
        // PATH does not include (found by e2e: "lsof: No such file or
        // directory"). Resolve it ourselves rather than trust the environment.
        let lsof = ["/usr/sbin/lsof", "/usr/bin/lsof"].into_iter().find(|p| Path::new(p).exists()).unwrap_or("lsof");
        // lsof exits 1 when it could not stat some file; the listing is still good.
        let out = Command::new(lsof)
            .args(["-n", "-P", "-Fn"])
            .output()
            .map_err(|e| format!("lsof: {e}"))?;
        let s = String::from_utf8_lossy(&out.stdout);
        if s.trim().is_empty() {
            return Err("lsof printed nothing".into());
        }
        Ok(s.lines().filter_map(|l| l.strip_prefix('n')).any(hit))
    }
}

fn slash(p: &Path) -> String {
    format!("{}/", p.display())
}

/// rsync by absolute path, then on PATH, or None. Checked before a move is
/// queued: CI's e2e container had no rsync, every copy failed and the folder
/// sat in "moving" through five retries (fixed in CI by 50d4a37f8; this makes
/// the server say so at once instead).
pub(crate) fn rsync_bin() -> Option<PathBuf> {
    ["/usr/bin/rsync", "/opt/homebrew/bin/rsync", "/usr/local/bin/rsync"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .or_else(|| std::env::var_os("PATH").and_then(|v| std::env::split_paths(&v).map(|d| d.join("rsync")).find(|p| p.exists())))
}

type RsyncWatch = Box<dyn Fn(Option<u32>)>;

thread_local! {
    /// Told each rsync's pid as it starts and None as it ends, so the running
    /// op can record it. Set for the length of one op on its blocking thread.
    static RSYNC_WATCH: std::cell::RefCell<Option<RsyncWatch>> = const { std::cell::RefCell::new(None) };
}

fn rsync_watch(pid: Option<u32>) {
    RSYNC_WATCH.with(|w| {
        if let Some(f) = w.borrow().as_ref() {
            f(pid);
        }
    });
}

fn rsync(args: &[&str]) -> Result<String, String> {
    let bin = rsync_bin().ok_or_else(|| "rsync is not installed".to_string())?;
    let child = Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("rsync: {e}"))?;
    rsync_watch(Some(child.id()));
    let waited = child.wait_with_output();
    rsync_watch(None);
    let out = waited.map_err(|e| format!("rsync: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "rsync {} exited {}: {}",
            args.join(" "),
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// A file with at least this much of its length unallocated is copied with its
/// holes. Below it, rsync filling them in costs less than a second copy step.
const SPARSE_MIN_HOLE: u64 = 64 << 20;
/// A file this long is copied by `cp` even with no holes. macOS's rsync maps
/// the whole source file, so its resident size is the bytes sent so far.
const CP_MIN_LEN: u64 = 1 << 30;
/// In the name of the file `cp` writes, before it is renamed into place.
const SPARSE_TMP: &str = ".amux-sparse-";

fn cp_wanted(len: u64, on_disk: u64) -> bool {
    len >= CP_MIN_LEN || len.saturating_sub(on_disk) >= SPARSE_MIN_HOLE
}

/// (length, bytes on disk) of a regular file `cp` should copy, not rsync.
/// A hard-linked file is left to rsync, whose -H keeps the links together.
fn cp_file(md: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let on_disk = md.blocks().saturating_mul(512);
    (md.is_file() && md.nlink() == 1 && cp_wanted(md.len(), on_disk)).then_some((md.len(), on_disk))
}

/// Copy the sparse and the very large files under `from` with `cp`, which keeps
/// holes and holds 4 MB, before rsync runs. macOS's rsync has no sparse mode: a VM disk of 6.8G on disk and
/// 60G long was copied as 60G (2026-12-21), so a move freeing 59G wrote 150G,
/// and moving one back would have cost the Mac its full length. That rsync also
/// held one resident byte for each byte sent (8,641 MB at 8,631 MB), which read
/// as a 23.8G process family. rsync then sees
/// the same size and time and sends nothing, so its check still decides whether
/// the copy is right. A file `cp` cannot copy is left to rsync.
fn copy_large_files(from: &Path, to: &Path, only_newer: bool) -> usize {
    let mut copied = 0;
    let mut dirs = vec![PathBuf::new()];
    while let Some(rel) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(from.join(&rel)) else { continue };
        for e in entries.flatten() {
            let (Ok(md), rel) = (e.metadata(), rel.join(e.file_name())) else { continue };
            if md.is_dir() {
                dirs.push(rel);
                continue;
            }
            let Some((len, on_disk)) = cp_file(&md) else { continue };
            let dest = to.join(&rel);
            if let (Ok(d), Ok(src_t)) = (std::fs::symlink_metadata(&dest), md.modified()) {
                let secs = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                let dest_t = d.modified().map(secs).unwrap_or(0);
                if (d.len() == len && dest_t == secs(src_t)) || (only_newer && dest_t >= secs(src_t)) || !d.is_file() {
                    continue;
                }
            }
            match copy_with_holes(&e.path(), &dest) {
                Ok(()) => {
                    copied += 1;
                    tracing::info!(path = %e.path().display(), len, on_disk, measured = true, n_considered = 1,
                        verdict = "tier_cp_copied", "tiering: copied a sparse or large file with cp");
                }
                Err(error) => tracing::warn!(path = %e.path().display(), len, on_disk, %error, measured = true, n_considered = 1,
                    verdict = "tier_cp_failed", "tiering: cp could not copy a sparse or large file; rsync copies it at full length"),
            }
        }
    }
    copied
}

/// `cp` to a name of its own beside `dest`, then rename. A restart leaves `cp`
/// running: its pid is recorded like rsync's, so the resumed op stops it, and
/// the partial file has a name nothing else uses until `--delete` removes it.
fn copy_with_holes(src: &Path, dest: &Path) -> Result<(), String> {
    let (Some(parent), Some(name)) = (dest.parent(), dest.file_name()) else { return Err("no parent folder".into()) };
    std::fs::create_dir_all(parent).map_err(|e| io("create", parent, e))?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = parent.join(format!(".{}{SPARSE_TMP}{nanos}", name.to_string_lossy()));
    let mut cmd = Command::new("cp");
    cmd.arg("-p");
    if cfg!(target_os = "linux") {
        cmd.arg("--sparse=always");
    }
    cmd.arg(src).arg(&tmp).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
    let out = cmd.spawn().and_then(|child| {
        rsync_watch(Some(child.id()));
        let waited = child.wait_with_output();
        rsync_watch(None);
        waited
    });
    let done = out.map_err(|e| format!("cp: {e}")).and_then(|o| {
        if !o.status.success() {
            return Err(format!("cp exited {}: {}", o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stderr).trim()));
        }
        std::fs::rename(&tmp, dest).map_err(|e| io("rename to", dest, e))
    });
    if done.is_err() {
        match std::fs::remove_file(&tmp) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => tracing::warn!(target: "amux::tiering", measured = true,
                n_considered = 1, path = %tmp.display(), error = %e, verdict = "tier_cp_tmp_left",
                "a failed copy's partial file could not be removed; the next pass replaces it"),
            _ => {}
        }
    }
    done
}

/// SOCKETS AND PIPES STAY BEHIND. They hold no data, and a folder moves only
/// when nothing is open in it, so their programs are gone. Copying one fails
/// once the destination path is long ("mkstempsock: Invalid argument"): eleven
/// tmux sockets left by a test run kept 26 GB, 63 days old, on a Mac disk under
/// its floor, given up on after five tries (2026-12-23).
const NO_SOCKETS: &str = "--no-specials";
/// What rsync prints for each one it leaves; not a difference.
const SKIPPED: &str = "skipping non-regular file";

/// Make `to` an exact copy of `from`, its sockets and pipes aside.
fn mirror(from: &Path, to: &Path) -> Result<(), String> {
    copy_large_files(from, to, false);
    let out = rsync(&["-aH", NO_SOCKETS, "--delete", &slash(from), &slash(to)])?;
    let left = out.lines().filter(|l| l.starts_with(SKIPPED)).count();
    if left > 0 {
        tracing::info!(path = %from.display(), left, measured = true, n_considered = left, verdict = "tier_sockets_left",
            "tiering: sockets or pipes with no program behind them were not copied");
    }
    Ok(())
}

/// Copy what `to` lacks, never deleting and never replacing a newer file.
fn merge_newer(from: &Path, to: &Path) -> Result<(), String> {
    copy_large_files(from, to, true);
    rsync(&["-aH", NO_SOCKETS, "--update", &slash(from), &slash(to)]).map(|_| ())
}

fn differs(from: &Path, to: &Path) -> Result<bool, String> {
    let o = rsync(&["-aHn", NO_SOCKETS, "--delete", "--itemize-changes", &slash(from), &slash(to)])?;
    Ok(o.lines().any(|l| !l.trim().is_empty() && !l.starts_with(SKIPPED)))
}

fn copy_verified(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("create {}: {e}", to.display()))?;
    for _ in 0..3 {
        mirror(from, to)?;
        if !differs(from, to)? {
            return Ok(());
        }
    }
    Err(format!("{} kept changing while it was copied", from.display()))
}

/// A destination we are about to delete must be a real folder well below `/`.
fn safe_to_remove(p: &Path) -> bool {
    p.is_absolute()
        && p.components().count() >= 4
        && !p.components().any(|c| c.as_os_str() == "..")
        && std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

fn io(what: &str, p: &Path, e: std::io::Error) -> String {
    format!("{what} {}: {e}", p.display())
}

// ── a copy left behind by a re-exec ─────────────────────────────────────────

/// Is `pid` an rsync working on `dest`, or our `cp` writing under it? Reads the command line, so a pid reused
/// by anything else, or a sibling folder whose name starts the same, is a no.
/// A dead child still unreaped has lost its arguments and reads as a no too.
fn is_rsync_for(pid: u32, dest: &str) -> Result<bool, String> {
    let out = Command::new("ps").args(["-ww", "-o", "args=", "-p", &pid.to_string()]).output().map_err(|e| format!("ps: {e}"))?;
    let line = String::from_utf8_lossy(&out.stdout);
    let is = |name: &str| line.split_whitespace().next().is_some_and(|c| Path::new(c).file_name().is_some_and(|n| n == name));
    if is("cp") {
        return Ok(line.contains(&format!(" {}/", dest.trim_end_matches('/'))) && line.contains(SPARSE_TMP));
    }
    Ok(is("rsync") && line.split_whitespace().any(|a| a.trim_end_matches('/') == dest.trim_end_matches('/')))
}

/// Stop that exact pid if it is still an rsync on `dest`: SIGTERM, then SIGKILL.
/// Ok(true) when one was stopped. Err when it would not die, so the caller does
/// not start a second copy beside it.
fn stop_orphan_rsync(pid: u32, dest: &str) -> Result<bool, String> {
    if !is_rsync_for(pid, dest)? {
        return Ok(false);
    }
    for (signal, wait) in [(libc::SIGTERM, ORPHAN_TERM_WAIT), (libc::SIGKILL, ORPHAN_KILL_WAIT)] {
        // SAFETY: kill and waitpid take plain integers. WNOHANG never blocks,
        // and reaps the rsync when it is a child of this re-exec'd process.
        unsafe { libc::kill(pid as libc::pid_t, signal) };
        let start = Instant::now();
        while start.elapsed() < wait {
            unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) };
            if !is_rsync_for(pid, dest)? {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Err(format!("rsync {pid} on {dest} is still running after SIGKILL"))
}

/// Before resuming an op, stop the rsync its previous run left going.
fn stop_op_orphan(path: &str, op: &Op) -> Result<(), String> {
    let Some(pid) = op.rsync_pid else { return Ok(()) };
    if stop_orphan_rsync(pid, &op.dest)? {
        tracing::warn!(path, pid, dest = %op.dest, verdict = "tier_copy_orphan_killed", "tiering: stopped an rsync a restart left running, before copying again");
    }
    Ok(())
}

// ── the move itself ─────────────────────────────────────────────────────────

/// Advance `op` on `path` to completion, saving each phase through `set_phase`
/// before doing it. Safe to call again from any phase it was interrupted in.
pub(crate) fn run_op(path: &str, op: &Op, set_phase: &dyn Fn(Phase)) -> Result<(), String> {
    let src = Path::new(path);
    let dest = PathBuf::from(&op.dest);
    let mut phase = op.phase;
    match op.kind {
        Kind::ToHdd => {
            let old = sibling(src, OLD);
            if matches!(phase, Phase::Queued | Phase::Copy) {
                set_phase(Phase::Copy);
                let real = std::fs::symlink_metadata(src).map(|m| m.is_dir()).unwrap_or(false);
                if real {
                    copy_verified(src, &dest)?;
                } else if !old.is_dir() {
                    return Err(format!("{} is not a folder on this Mac", src.display()));
                }
                phase = Phase::Swap;
                set_phase(phase);
            }
            if phase == Phase::Swap {
                match std::fs::symlink_metadata(src) {
                    Ok(m) if m.is_dir() => {
                        std::fs::rename(src, &old).map_err(|e| io("rename", src, e))?;
                        if let Err(e) = symlink(&dest, src) {
                            let _ = std::fs::rename(&old, src);
                            return Err(io("symlink", src, e));
                        }
                    }
                    Ok(m) if m.file_type().is_symlink() => {
                        if std::fs::read_link(src).ok().as_deref() != Some(dest.as_path()) {
                            return Err(format!("{} is a symlink to somewhere else", src.display()));
                        }
                    }
                    Err(_) if old.is_dir() => symlink(&dest, src).map_err(|e| io("symlink", src, e))?,
                    _ => return Err(format!("{} vanished mid-move and no copy was kept", src.display())),
                }
                if old.is_dir() {
                    merge_newer(&old, &dest)?;
                }
                if !src.is_dir() {
                    return Err(format!("{} does not resolve; the Mac copy is kept at {}", src.display(), old.display()));
                }
                phase = Phase::Cleanup;
                set_phase(phase);
            }
            if old.exists() {
                std::fs::remove_dir_all(&old).map_err(|e| io("remove", &old, e))?;
            }
        }
        Kind::ToMac => {
            let new = sibling(src, NEW);
            let link = sibling(src, LINK);
            let is_link = || std::fs::symlink_metadata(src).map(|m| m.file_type().is_symlink()).unwrap_or(false);
            if matches!(phase, Phase::Queued | Phase::Copy) {
                set_phase(Phase::Copy);
                if is_link() {
                    if !dest.is_dir() {
                        return Err(format!("{} is not reachable; is the drive connected?", dest.display()));
                    }
                    copy_verified(&dest, &new)?;
                }
                phase = Phase::Swap;
                set_phase(phase);
            }
            if phase == Phase::Swap {
                if is_link() {
                    mirror(&dest, &new)?;
                    std::fs::rename(src, &link).map_err(|e| io("rename", src, e))?;
                    if let Err(e) = std::fs::rename(&new, src) {
                        let _ = std::fs::rename(&link, src);
                        return Err(io("rename", &new, e));
                    }
                } else if std::fs::symlink_metadata(src).is_err() && new.is_dir() {
                    std::fs::rename(&new, src).map_err(|e| io("rename", &new, e))?;
                }
                if !std::fs::symlink_metadata(src).map(|m| m.is_dir()).unwrap_or(false) {
                    return Err(format!("{} is not a real folder after the swap", src.display()));
                }
                phase = Phase::Cleanup;
                set_phase(phase);
            }
            if dest.is_dir() {
                merge_newer(&dest, src)?;
                if safe_to_remove(&dest) {
                    std::fs::remove_dir_all(&dest).map_err(|e| io("remove", &dest, e))?;
                }
            }
            if std::fs::symlink_metadata(&link).is_ok() {
                std::fs::remove_file(&link).map_err(|e| io("remove", &link, e))?;
            }
        }
    }
    Ok(())
}

// ── gates ───────────────────────────────────────────────────────────────────

/// Folder -> the enabled schedule that names it or something inside it.
pub(crate) type ScheduleUse = std::collections::HashMap<PathBuf, String>;

static STATE: std::sync::OnceLock<AppState> = std::sync::OnceLock::new();

/// Every folder the enabled schedules' commands and `when` checks point into.
///
/// Idle time cannot see these: a daily script, or a check that exits before it
/// reads anything, looks unused, and its folder went to the cold drive. When
/// that drive was unplugged the schedules broke with it, and a `when` check
/// that is missing just skips its schedule (mixpeek-finances, 2026-12-17: an
/// alarm was off that way). A path with a space in it is read up to the space.
pub(crate) fn schedule_use<'a>(schedules: impl IntoIterator<Item = (&'a str, &'a str)>, home: &Path) -> ScheduleUse {
    let home_s = home.to_string_lossy();
    let mut out = ScheduleUse::new();
    for (id, text) in schedules {
        let text = text.replace("${HOME}/", &format!("{home_s}/")).replace("$HOME/", &format!("{home_s}/")).replace("~/", &format!("{home_s}/"));
        for token in text.split(|c: char| c.is_whitespace() || "\"'`;|&<>(),=:".contains(c)) {
            let path = Path::new(token.trim_end_matches('.'));
            if !path.starts_with(home) {
                continue;
            }
            for dir in path.ancestors().take_while(|d| *d != home) {
                out.entry(dir.to_path_buf()).or_insert_with(|| id.to_string());
            }
        }
    }
    out
}

async fn read_schedule_use() -> Result<ScheduleUse, String> {
    let state = STATE.get().cloned().ok_or("the schedule list is not available yet")?;
    tokio::task::spawn_blocking(move || {
        let conn = state.store.read().map_err(|e| e.to_string())?;
        let mut q = conn
            .prepare("SELECT id, command || char(10) || COALESCE(when_check,'') FROM schedules WHERE deleted IS NULL AND enabled=1")
            .map_err(|e| e.to_string())?;
        let rows = q
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
            .map_err(|e| e.to_string())?;
        Ok(schedule_use(rows.iter().map(|(i, t)| (i.as_str(), t.as_str())), &home_dir()))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Why a folder a schedule uses stays on the Mac. An unread schedule list
/// refuses too: the folder might be one of them.
pub(crate) fn schedule_refusal(path: &str, used: &Result<ScheduleUse, String>) -> Option<(String, String)> {
    match used {
        Ok(used) => used.get(Path::new(path)).map(|id| ("scheduled".into(), format!("{id} runs from it or reads it, so it stays on this Mac"))),
        Err(e) => Some(("unmeasured".into(), format!("could not read which folders the schedules use: {e}"))),
    }
}

/// `None` when the folder may move to the cold drive; otherwise (class, why).
/// Whether the workers can read `dir`, asked where they run: a job of the
/// fleet's tmux server. macOS gives a removable drive to an app, and tmux has
/// that access through whatever started it, while this server has its own. On
/// 2026-12-23 every worker was refused the drive for at least an hour (cause not
/// known), and this server, which still could read it, went on moving their
/// folders there. None when the
/// question could not be asked: no tmux server means no worker to cut off.
pub(crate) fn workers_can_read(tmux: &[&str], dir: &Path) -> Option<bool> {
    let answer = tempfile::Builder::new().prefix("amux-tier-probe").tempdir().ok()?;
    let file = answer.path().join("rc");
    let q = |p: &Path| super::session_verbs::sh_quote(&p.to_string_lossy());
    // Nothing on stdout: tmux would show it over the pane somebody is reading.
    let job = format!("ls {} >/dev/null 2>&1; echo $? > {}", q(dir), q(&file));
    let mut child = Command::new("tmux").args(tmux).args(["run-shell", &job])
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
        .spawn().ok()?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) {
        if child.try_wait().ok()?.is_some() {
            return std::fs::read_to_string(&file).ok()?.trim().parse::<i32>().ok().map(|rc| rc == 0);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// Why nothing goes to the drive while the workers are refused it, a move a
/// person asks for included.
fn cut_off_refusal(readable: Option<bool>) -> Option<(String, String)> {
    (readable == Some(false)).then(|| ("workers_cannot_read".into(),
        "macOS refuses the workers this drive, so a folder moved there is lost to them; give tmux Full Disk Access in \
         System Settings, Privacy & Security".into()))
}

/// The folders unarchived workers start in. A moved one still opens through its
/// link, but a CLI keys its conversations by the real path, so the worker's next
/// start would not find the one it left.
fn worker_homes() -> Vec<(PathBuf, String)> {
    use super::session_verbs::{all_session_workdirs, env_flag_on, load_meta, parse_env};
    let mut out = Vec::new();
    for (name, wd) in all_session_workdirs() {
        if env_flag_on(Some(parse_env(&name).get_or("CC_ARCHIVED", ""))) {
            continue;
        }
        if let Some(wt) = load_meta(&name).get("worktree_path").and_then(|v| v.as_str()).filter(|w| !w.is_empty()) {
            out.push((PathBuf::from(wt), name.clone()));
        }
        out.push((PathBuf::from(wd), name));
    }
    out
}

fn worker_home_refusal(p: &Path, homes: &[(PathBuf, String)]) -> Option<(String, String)> {
    let (_, name) = homes.iter().find(|(h, _)| h.starts_with(p))?;
    Some(("worker_home".into(), format!("worker {name} starts in it, and its conversation is found by this path")))
}

async fn gate_to_hdd(f: &Folder, cold_root: &Path, owners: &reclaim_owner::Owners, homes: &[(PathBuf, String)], limit_s: i64) -> Option<(String, String)> {
    let src = PathBuf::from(&f.path);
    if rsync_bin().is_none() {
        return Some(("no_rsync".into(), "rsync is not installed on this machine, so nothing can be copied".into()));
    }
    if cold_root.as_os_str().is_empty() {
        return Some(("no_drive".into(), "no cold drive is selected".into()));
    }
    if let Err(e) = ensure_cold_root(cold_root) {
        return Some(("drive_unavailable".into(), e));
    }
    if src.starts_with(cold_root) {
        return Some(("inside_cold_root".into(), "the folder is already on the cold drive".into()));
    }
    if let Err(why) = guard_path(&src) {
        return Some(("protected".into(), why));
    }
    if let Some(r) = worker_home_refusal(&src, homes).or_else(|| escape_refusal(f.stats.as_ref())) {
        return Some(r);
    }
    let (owned, live_sub) = reclaim_owner::refusal_for_tiering(&src, owners).await;
    if let Some(r) = owned {
        return Some((r.class.to_string(), r.reason));
    }
    if live_sub {
        // A running worker's scratch: only an idle subfolder, whoever asks
        // (owner, 2026-10-29: "Yes, idle subfolders"). The limit is the policy's
        // own: held to the full one here, 178 folders (27 GB) the policy wanted
        // out of a Mac short of space were refused on every tick (2026-12-26).
        let idle_ok = f.stats.as_ref().is_some_and(|s| s.complete && now_secs() - s.last_used >= limit_s);
        if !idle_ok {
            return Some((
                "live_scratch_recent".into(),
                format!("it is inside a running worker's scratch and was used within the last {} hours", limit_s / 3600),
            ));
        }
    }
    let probe = src.clone();
    let blocking = tokio::task::spawn_blocking(move || -> Option<(String, String)> {
        if let Some(why) = link_would_show_in_git(&probe) {
            return Some(("git_visible".into(), why));
        }
        match open_under(&probe) {
            Ok(true) => return Some(("in_use".into(), "a process has files open inside it".into())),
            Ok(false) => {}
            Err(e) => return Some(("unmeasured".into(), format!("could not check open files: {e}"))),
        }
        None
    })
    .await;
    match blocking {
        Ok(Some(r)) => return Some(r),
        Ok(None) => {}
        Err(e) => return Some(("unmeasured".into(), e.to_string())),
    }
    let need = f.stats.as_ref().map(|s| s.bytes).unwrap_or(0);
    match df_bytes(cold_root) {
        Some((free, _)) if free > need + need / 20 + (1 << 30) => None,
        Some((free, _)) => Some(("no_space".into(), format!("the cold drive has {} free, the folder needs {}", gb(free), gb(need)))),
        None => Some(("unmeasured".into(), "could not read the cold drive's free space".into())),
    }
}

async fn gate_to_mac(f: &Folder) -> Option<(String, String)> {
    if rsync_bin().is_none() {
        return Some(("no_rsync".into(), "rsync is not installed on this machine, so nothing can be copied".into()));
    }
    let Some(dest) = f.dest.clone().map(PathBuf::from) else {
        return Some(("not_on_hdd".into(), "the folder is not on the cold drive".into()));
    };
    if !dest.is_dir() {
        return Some(("drive_unavailable".into(), format!("{} is not reachable; is the drive connected?", dest.display())));
    }
    let probe = dest.clone();
    match tokio::task::spawn_blocking(move || open_under(&probe)).await {
        Ok(Ok(true)) => return Some(("in_use".into(), "a process has files open inside it".into())),
        Ok(Ok(false)) => {}
        Ok(Err(e)) => return Some(("unmeasured".into(), format!("could not check open files: {e}"))),
        Err(e) => return Some(("unmeasured".into(), e.to_string())),
    }
    let need = f.stats.as_ref().map(|s| s.bytes).unwrap_or(0);
    let parent = Path::new(&f.path).parent().unwrap_or(Path::new("/")).to_path_buf();
    match df_bytes(&parent) {
        Some((free, total)) => {
            // Keep 5% of the Mac's disk free, between 1 GB and 50 GB.
            let reserve = (total / 20).clamp(1 << 30, 50 << 30);
            if free > need + reserve {
                None
            } else {
                Some(("no_space".into(), format!("the Mac has {} free; bringing back {} would leave less than {}", gb(free), gb(need), gb(reserve))))
            }
        }
        None => Some(("unmeasured".into(), "could not read the Mac disk's free space".into())),
    }
}

/// Inside a repo, a symlink left where an un-ignored folder was would show up
/// as a new untracked file in every lane's `git status`.
fn link_would_show_in_git(p: &Path) -> Option<String> {
    let parent = p.parent()?;
    let top = Command::new("git").arg("-C").arg(parent).args(["rev-parse", "--show-toplevel"]).output().ok()?;
    if !top.status.success() {
        return None;
    }
    let root = String::from_utf8_lossy(&top.stdout).trim().to_string();
    let ignored = Command::new("git").arg("-C").arg(&root).args(["check-ignore", "-q"]).arg(p).status().ok()?;
    if ignored.success() {
        None
    } else {
        Some(format!("it is inside the git repo {root} and is not git-ignored, so the link left behind would show up in git status"))
    }
}

/// Is `p` a mount point: a different device from its parent. A plain folder
/// named `/Volumes/Bulk` can sit on the boot disk while the drive is unplugged
/// (macOS leaves stale mount folders), and `is_dir()` alone would take it for
/// the drive: the status read "available" with the Mac's own free space, and a
/// move would have filled the Mac under the drive's name (land review F1).
pub(crate) fn is_mount(p: &Path) -> bool {
    let Some(parent) = p.parent() else { return true };
    match (std::fs::metadata(p), std::fs::metadata(parent)) {
        (Ok(a), Ok(b)) => a.is_dir() && a.dev() != b.dev(),
        _ => false,
    }
}

/// For a path under `/Volumes/<name>/...`, that volume; otherwise None.
fn volume_of(p: &Path) -> Option<PathBuf> {
    let mut comps = p.components();
    match (comps.next(), comps.next(), comps.next()) {
        (Some(_), Some(v), Some(name)) if v.as_os_str() == "Volumes" => Some(Path::new("/Volumes").join(name.as_os_str())),
        _ => None,
    }
}

/// A read that never returns, as when macOS holds it for a privacy permission,
/// would otherwise stop every later tick with no word of why. Only one read waits
/// at a time, so a permission that stays unanswered costs one thread.
fn cold_read_blocked(limit: Duration, pending: &'static AtomicBool, read: impl FnOnce() -> std::io::Result<()> + Send + 'static) -> Option<String> {
    if pending.swap(true, Ordering::SeqCst) {
        return Some("an earlier read has not returned".into());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let res = read();
        pending.store(false, Ordering::SeqCst);
        if tx.send(res).is_err() {
            tracing::debug!(verdict = "tier_cold_read_late", "tiering: a cold drive read returned after its limit");
        }
    });
    match rx.recv_timeout(limit) {
        Ok(Ok(())) => None,
        // A folder that is not there is the mount check's to report. Any other error is a drive
        // that cannot be read: an interrupted open passed for a healthy one on 2026-12-26.
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(_) => Some(format!("a read did not return within {}s", limit.as_secs())),
    }
}

/// The last tick's answer from `cold_root_blocked`, for the status read: a drive
/// that is mounted and reports free space can still hang every listing
/// (2026-12-25, after a restart: the status read "available" for hours while
/// every reader of a tiered folder hung).
static COLD_BLOCKED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Open one file at or under `root`. Listing is not enough: after the restart of
/// 2026-12-26 every folder on the drive listed and every open() in it blocked, and each
/// tick took the drive for healthy. Opened and never read, because a read is what
/// brings a folder back. One file nobody may read is passed over; five are not.
fn open_one_file(root: &Path, open: &dyn Fn(&Path) -> std::io::Result<()>) -> std::io::Result<()> {
    let (mut dirs, mut seen, mut refused) = (std::collections::VecDeque::from([root.to_path_buf()]), 0, 0);
    while let Some(dir) = dirs.pop_front() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if dir == root => return Err(e),
            Err(_) => continue,
        };
        for entry in entries.flatten().take(200) {
            seen += 1;
            if seen > 2000 {
                return Ok(());
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() => dirs.push_back(entry.path()),
                Ok(t) if t.is_file() => match open(&entry.path()) {
                    Ok(()) => return Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        refused += 1;
                        if refused >= 5 || e.kind() != std::io::ErrorKind::PermissionDenied {
                            return Err(e);
                        }
                    }
                },
                _ => {}
            }
        }
    }
    Ok(())
}

async fn cold_root_blocked(cold_root: &Path) -> Option<String> {
    static PENDING: AtomicBool = AtomicBool::new(false);
    if cold_root.as_os_str().is_empty() {
        return None;
    }
    let root = cold_root.to_path_buf();
    let why = tokio::task::spawn_blocking(move || cold_read_blocked(COLD_READ_LIMIT, &PENDING, move || open_one_file(&root, &|p| std::fs::File::open(p).map(drop))))
        .await
        .unwrap_or(None);
    let before = COLD_BLOCKED.lock().ok().and_then(|mut last| std::mem::replace(&mut *last, why.clone()));
    // Once when it stops and once when it is back; the Disk page shows it in between.
    match (&before, &why) {
        (None, Some(w)) => tracing::warn!(cold_root = %cold_root.display(), why = %w, measured = true, n_considered = 1, verdict = "tier_cold_root_blocked",
            "tiering: the cold drive is mounted and its files cannot be opened, so nothing moves until they can"),
        (Some(_), None) => tracing::info!(cold_root = %cold_root.display(), measured = true, n_considered = 1, verdict = "tier_cold_root_readable",
            "tiering: files on the cold drive can be opened again"),
        _ => {}
    }
    why
}

/// What to tell the owner about a blocked read. A refused read is a macOS
/// permission; a read that never returns is the drive itself.
fn cold_read_hung(why: &str) -> bool {
    !(why.contains("not permitted") || why.contains("ermission denied"))
}
fn cold_blocked_note(cold_root: &Path, why: &str) -> String {
    if cold_read_hung(why) {
        format!("cannot read {}: {why}. The drive is not answering: every folder on it hangs whoever reads it. If macOS is asking a permission question on this Mac's screen, answer it. Otherwise unplug it and plug it back in, or restart it", cold_root.display())
    } else {
        format!("cannot read {}: {why}. In System Settings, Privacy & Security, give amux-server-rs Full Disk Access", cold_root.display())
    }
}

/// The cold drive's volume when it is not connected; None when it is, or when
/// the cold folder is not under /Volumes.
fn offline_volume(cold_root: &Path) -> Option<PathBuf> {
    volume_of(cold_root).filter(|v| !is_mount(v))
}

/// The drive is not connected: remember since when, and answer a queued click
/// as `gate_to_hdd` would. Every other entry keeps its size, its link and its
/// place in the grace period. True the first time.
pub(crate) fn pause_offline(c: &mut Config, why: &str, now: i64) -> bool {
    for f in &mut c.folders {
        if f.op.as_ref().is_some_and(|o| o.phase == Phase::Queued) {
            f.op = None;
            f.last_refusal = Some(note("drive_unavailable", why));
        }
    }
    let first = c.offline_since.is_none();
    c.offline_since.get_or_insert(now);
    first
}

/// The drive is back: an orphan's grace period did not run while nobody could
/// restore its copy. Returns (seconds away, orphans given them back).
pub(crate) fn resume_online(c: &mut Config, now: i64) -> Option<(i64, usize)> {
    let away = (now - c.offline_since.take()?).max(0);
    let mut n = 0;
    for t in c.folders.iter_mut().filter_map(|f| f.orphaned_at.as_mut()) {
        *t = (*t + away).min(now);
        n += 1;
    }
    Some((away, n))
}

/// What the owner is told, once, when the cold drive disappears. Pure.
pub(crate) fn drive_offline_text(vol: &Path, on_drive: usize) -> (String, String) {
    let name = vol.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| vol.display().to_string());
    let subject = format!("amux: {name} disconnected");
    let body = format!(
        "{} is not connected, so the {on_drive} folder(s) amux moved there cannot be opened and nothing more can move off the Mac's disk. \
         The Mac's free space now only falls.\n\n\
         To bring it back: unplug the drive's USB cable, then its power, wait 30 seconds, plug the power back in, wait 20 seconds, then plug the USB back in.\n\n\
         Tiering resumes on its own once it mounts. You get this once per disconnect.",
        vol.display()
    );
    (subject, body)
}

/// Tell the owner the cold drive is gone. Before this, a disconnect was one
/// WARN line: on 2026-12-16 Bulk dropped at 20:13 and the owner heard about it
/// three days later, when the Mac's disk reached the wall.
async fn alert_drive_offline(vol: PathBuf, on_drive: usize) {
    use crate::api::alerts::AlertChannels;
    let Some(app) = STATE.get() else {
        tracing::warn!(verdict = "tier_drive_offline_untold", measured = false, n_considered = 0,
            "tiering: the cold drive is gone and the server state is not ready, so the owner was not told");
        return;
    };
    let home = crate::config::amux_home();
    let (subject, body) = drive_offline_text(&vol, on_drive);
    let results = crate::push::send_all(app, &subject, &body, "", "tier-drive-offline", "/").await;
    let push = crate::api::alerts::push_delivery_verdict(&results);
    let email = match crate::api::alerts::owner_email_destination(&home) {
        Some((to, _)) => crate::api::alerts::RealChannels.email(&to, &subject, &body).await,
        None => (false, "no AMUX_OWNER_EMAIL and no connected Gmail account".into()),
    };
    let delivered = push.is_ok() || email.0;
    tracing::warn!(volume = %vol.display(), on_drive, delivered, push = ?push, email = %email.1, measured = true, n_considered = 1,
        verdict = if delivered { "tier_drive_offline_told" } else { "tier_drive_offline_untold" },
        "tiering: {subject}");
}

fn ensure_cold_root(cold_root: &Path) -> Result<(), String> {
    // Under /Volumes, the volume itself must be MOUNTED, checked by device, not
    // just present: writing under an unplugged drive's leftover folder would
    // fill the Mac under the drive's name.
    if let Some(vol) = volume_of(cold_root) {
        if !is_mount(&vol) {
            return Err(format!("{} is not connected", vol.display()));
        }
    }
    if cold_root.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(cold_root).map_err(|e| format!("cannot create {}: {e}", cold_root.display()))
}

/// Human size for notes a person reads, in the same units the Disk tab shows
/// (its `_fmtBytes`, binary, plus decimal TB): a 272 KB folder once said
/// "0.0 GB", then "279 KB" beside a card reading "272.0 KB" (e2e, 2026-10-29).
/// The nearest existing folder at or above `p`. A cold folder that has not been
/// created yet has no free space of its own to read; its drive does. Reading the
/// missing path itself showed "0 B free of 0 B" on the live Disk tab.
pub(crate) fn nearest_existing(p: &Path) -> PathBuf {
    let mut cur = Some(p);
    while let Some(c) = cur {
        if c.exists() {
            return c.to_path_buf();
        }
        cur = c.parent();
    }
    PathBuf::from("/")
}

fn gb(b: u64) -> String {
    let f = b as f64;
    if b >= 1_000_000_000_000 {
        format!("{:.1} TB", f / 1e12)
    } else if b >= 1 << 30 {
        format!("{:.2} GB", f / (1u64 << 30) as f64)
    } else if b >= 1 << 20 {
        format!("{:.1} MB", f / (1u64 << 20) as f64)
    } else if b >= 1 << 10 {
        format!("{:.1} KB", f / 1024.0)
    } else {
        format!("{b} B")
    }
}

// ── roots ───────────────────────────────────────────────────────────────────

fn child(path: String, root: &Folder, adopted: Option<String>, now: i64) -> Folder {
    Folder {
        path,
        idle_days: root.idle_days,
        promote_on_use: root.promote_on_use,
        added_at: now,
        demoted_at: adopted.as_ref().map(|_| now),
        baseline_used: adopted.as_ref().map(|_| now),
        dest: adopted,
        op: None,
        stats: None,
        last_refusal: None,
        last_move: None,
        last_error: None,
        read_days: Vec::new(),
        promoted_at: None,
        each_subfolder: false,
        parent: Some(root.path.clone()),
        orphaned_at: None,
        own_idle_days: false,
        place: None,
    }
}

/// Bring each root's entries in line with what is on disk: a new subfolder is
/// added, one gone from disk (and not mid-move, and not on the cold drive) is
/// dropped. Hidden entries and our own `.amux-tier-*` staging names are skipped.
/// Returns (added, dropped).
pub(crate) fn discover(c: &mut Config) -> (usize, usize) {
    let now = now_secs();
    let roots: Vec<Folder> = c.folders.iter().filter(|f| f.each_subfolder).cloned().collect();
    let mut added = 0;
    let mut known: std::collections::HashSet<String> = c.folders.iter().map(|f| f.path.clone()).collect();
    for root in &roots {
        let Ok(rd) = std::fs::read_dir(&root.path) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || [OLD, NEW, LINK].iter().any(|s| name.ends_with(s)) {
                continue;
            }
            let p = e.path();
            let ps = p.to_string_lossy().to_string();
            if known.contains(&ps) {
                continue;
            }
            let Ok(m) = std::fs::symlink_metadata(&p) else { continue };
            let adopted = if m.file_type().is_symlink() {
                match std::fs::read_link(&p) {
                    Ok(t) if t.is_absolute() && t.starts_with("/Volumes") => Some(t.to_string_lossy().to_string()),
                    _ => continue,
                }
            } else if m.is_dir() {
                None
            } else {
                continue;
            };
            known.insert(ps.clone());
            c.folders.push(child(ps, root, adopted, now));
            added += 1;
        }
    }
    let root_paths: Vec<String> = roots.iter().map(|r| r.path.clone()).collect();
    let before = c.folders.len();
    c.folders.retain(|f| match &f.parent {
        None => true,
        Some(r) => root_paths.contains(r) && (f.op.is_some() || f.dest.is_some() || std::fs::symlink_metadata(&f.path).is_ok()),
    });
    (added, before - c.folders.len())
}

/// Idle limit for a worker's scratch root found by `discover_scratch`: the same
/// 3 days the scratch roots added by hand used.
const SCRATCH_IDLE_DAYS: u32 = 3;

/// Make every worker's scratch folder (`<scratch>/<worker>`) a root whose
/// subfolders age and move one by one, so a new worker's scratch is covered the
/// day it appears. On 2026-12-08 scratch held 297 GB across 60 workers with the
/// Mac at 6% free, and none of it could move: each root had to be added by
/// hand, and a new worker's never was. Nothing changes for what may move:
/// `gate_to_hdd` still keeps anything a running worker used within the limit.
/// A worker whose scratch is already watched, or holds or sits inside a
/// watched folder, keeps that setup. `watch_scratch: false` turns this off.
/// Returns how many roots were added.
pub(crate) fn discover_scratch(c: &mut Config, scratch: &Path) -> usize {
    if !c.watch_scratch || c.cold_root.is_empty() {
        return 0;
    }
    drop_dead_roots(c, |f| Path::new(&f.path).parent() == Some(scratch));
    let Ok(rd) = std::fs::read_dir(scratch) else { return 0 };
    let now = now_secs();
    let mut added = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || [OLD, NEW, LINK].iter().any(|s| name.ends_with(s)) {
            continue;
        }
        let p = e.path();
        if !std::fs::symlink_metadata(&p).map(|m| m.is_dir()).unwrap_or(false) {
            continue;
        }
        if c.folders.iter().any(|x| {
            let xp = Path::new(&x.path);
            xp.starts_with(&p) || p.starts_with(xp)
        }) {
            continue;
        }
        c.folders.push(Folder {
            path: p.to_string_lossy().to_string(),
            idle_days: SCRATCH_IDLE_DAYS,
            promote_on_use: true,
            added_at: now,
            dest: None,
            demoted_at: None,
            baseline_used: None,
            op: None,
            stats: None,
            last_refusal: None,
            last_move: None,
            last_error: None,
            read_days: Vec::new(),
            promoted_at: None,
            each_subfolder: true,
            parent: None,
            orphaned_at: None,
            own_idle_days: false,
            place: None,
        });
        added += 1;
    }
    added
}

/// Forget a root amux added itself once its folder is gone and nothing under it
/// is tracked: 130 of the 380 cards on the Disk tab were folders deleted long ago.
fn drop_dead_roots(c: &mut Config, ours: impl Fn(&Folder) -> bool) {
    let parents: std::collections::HashSet<String> = c.folders.iter().filter_map(|f| f.parent.clone()).collect();
    c.folders.retain(|f| {
        !(f.each_subfolder && ours(f) && !parents.contains(&f.path)
            && std::fs::symlink_metadata(&f.path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound))
    });
}

/// The real folders a place's pattern matches now. `*` skips hidden names.
fn expand_place(pattern: &str, home: &Path) -> Vec<PathBuf> {
    let full = pattern.strip_prefix("~/").map(|r| home.join(r)).unwrap_or_else(|| PathBuf::from(pattern));
    let mut at = vec![PathBuf::new()];
    for part in full.components() {
        if part.as_os_str() != "*" {
            at.iter_mut().for_each(|p| p.push(part));
            continue;
        }
        at = at
            .iter()
            .filter_map(|p| std::fs::read_dir(p).ok())
            .flat_map(|rd| rd.flatten())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && !e.file_name().to_string_lossy().starts_with('.'))
            .map(|e| e.path())
            .collect();
    }
    at.retain(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()));
    at.sort();
    at
}

/// Bring the roots in line with the places: a new match is watched, and the
/// roots of a place that was turned off or removed are let go, their files left
/// where they are (as "Stop watching" does). Returns how many roots were added
/// and a note for each match that could not be.
pub(crate) fn discover_places(c: &mut Config, home: &Path) -> (usize, Vec<String>) {
    let on: Vec<Place> = c.places.iter().filter(|p| p.on && !p.files).cloned().collect();
    let moving: std::collections::HashSet<String> = c.folders.iter().filter(|f| f.op.is_some()).filter_map(|f| f.parent.clone()).collect();
    let gone: std::collections::HashSet<String> = c
        .folders
        .iter()
        .filter(|f| f.place.as_ref().is_some_and(|p| !on.iter().any(|o| &o.pattern == p)) && !moving.contains(&f.path))
        .map(|f| f.path.clone())
        .collect();
    c.folders.retain(|f| !gone.contains(&f.path) && !f.parent.as_ref().is_some_and(|p| gone.contains(p)));
    drop_dead_roots(c, |f| f.place.is_some());
    let (mut added, mut notes) = (0, Vec::new());
    if c.cold_root.is_empty() {
        return (0, notes);
    }
    for place in &on {
        for p in expand_place(&place.pattern, home) {
            // Already watched, or inside something watched, or holding a watched
            // folder deeper down. One watched directly below keeps its own entry.
            let taken = c.folders.iter().any(|x| {
                let xp = Path::new(&x.path);
                p.starts_with(xp) || (xp.starts_with(&p) && (xp.parent() != Some(p.as_path()) || x.each_subfolder))
            });
            if taken || p.starts_with(&c.cold_root) {
                continue;
            }
            let n = std::fs::read_dir(&p).map(|rd| rd.flatten().count()).unwrap_or(0);
            if n > MAX_SUBFOLDERS {
                notes.push(format!("{}: not watched, it holds {n} entries and the limit is {MAX_SUBFOLDERS}", p.display()));
                continue;
            }
            c.folders.push(Folder {
                path: p.to_string_lossy().to_string(),
                idle_days: place.idle_days,
                promote_on_use: true,
                added_at: now_secs(),
                dest: None,
                demoted_at: None,
                baseline_used: None,
                op: None,
                stats: None,
                last_refusal: None,
                last_move: None,
                last_error: None,
                read_days: Vec::new(),
                promoted_at: None,
                each_subfolder: true,
                parent: None,
                orphaned_at: None,
                own_idle_days: false,
                place: Some(place.pattern.clone()),
            });
            added += 1;
        }
    }
    (added, notes)
}

/// Check a pattern a person typed. It may not reach across a whole home or disk:
/// every match becomes a folder whose contents move on their own.
fn check_place(raw: &str) -> Result<String, String> {
    let raw = raw.trim().trim_end_matches('/');
    let full = clean_path(raw)?;
    let home = home_dir();
    let parts: Vec<String> = full.strip_prefix(&home).unwrap_or(&full).components().map(|c| c.as_os_str().to_string_lossy().to_string()).filter(|c| c != "/").collect();
    if parts.iter().any(|c| c.contains('*') && c != "*") {
        return Err("* stands for one whole folder name, as in ~/Dev/*/.worktrees".into());
    }
    if parts.len() < 2 || parts[0] == "*" {
        return Err(format!("{raw} is too wide; name a folder at least two levels down, like ~/Dev/*/.worktrees"));
    }
    if full.starts_with("/Volumes") {
        return Err("that is on a drive already".into());
    }
    Ok(raw.to_string())
}

// ── orphaned cold copies ────────────────────────────────────────────────────

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Orphan {
    No,
    /// The link is gone, first seen now.
    Seen,
    /// The path is back (a person restored the link or the folder).
    Back,
    /// Gone for `ORPHAN_GRACE_S`: remove the cold copy.
    Due,
}

pub(crate) fn orphan_state(f: &Folder, now: i64) -> Orphan {
    if f.op.is_some() || f.dest.is_none() || f.each_subfolder {
        return if f.orphaned_at.is_some() { Orphan::Back } else { Orphan::No };
    }
    match (location(f) == "missing", f.orphaned_at) {
        (true, None) => Orphan::Seen,
        (true, Some(t)) if now - t >= ORPHAN_GRACE_S => Orphan::Due,
        (false, Some(_)) => Orphan::Back,
        _ => Orphan::No,
    }
}

/// Delete an orphaned cold copy, only strictly inside `cold_root`. Ok(false)
/// when it was already gone.
pub(crate) fn remove_orphan(cold_root: &Path, dest: &Path) -> Result<bool, String> {
    let inside = dest.is_absolute()
        && dest.starts_with(cold_root)
        && dest.components().count() > cold_root.components().count() + 1
        && !dest.components().any(|c| matches!(c, std::path::Component::ParentDir));
    if !inside {
        return Err(format!("{} is not inside the cold folder {}", dest.display(), cold_root.display()));
    }
    match std::fs::symlink_metadata(dest) {
        Err(_) => Ok(false),
        Ok(_) => std::fs::remove_dir_all(dest).map(|_| true).map_err(|e| format!("remove {}: {e}", dest.display())),
    }
}

async fn reap_orphans(cfg: &Config, cold_root: &Path, rep: &mut TickReport) {
    let now = now_secs();
    for f in &cfg.folders {
        let path = f.path.clone();
        match orphan_state(f, now) {
            Orphan::No => {}
            Orphan::Seen => {
                tracing::info!(path = %path, dest = ?f.dest, grace_days = ORPHAN_GRACE_S / 86_400, verdict = "tier_orphan_seen", "tiering: the link to a cold folder was deleted; its copy is removed after the grace period");
                update_folder(&path, |x| x.orphaned_at = Some(now));
            }
            Orphan::Back => {
                tracing::info!(path = %path, verdict = "tier_orphan_back", "tiering: an orphaned folder's path is back");
                update_folder(&path, |x| x.orphaned_at = None);
            }
            Orphan::Due => {
                let dest = PathBuf::from(f.dest.clone().unwrap_or_default());
                let bytes = f.stats.as_ref().map(|s| s.bytes).unwrap_or(0);
                let root = cold_root.to_path_buf();
                let d = dest.clone();
                let r = tokio::task::spawn_blocking(move || remove_orphan(&root, &d)).await.unwrap_or_else(|e| Err(e.to_string()));
                match r {
                    Ok(existed) => {
                        tracing::info!(path = %path, dest = %dest.display(), bytes, existed, verdict = "tier_orphan_removed", "tiering: removed a cold copy whose link was deleted");
                        rep.notes.push(format!("{path}: removed its cold copy {} ({}), link deleted over {} days ago", dest.display(), gb(bytes), ORPHAN_GRACE_S / 86_400));
                        if let Err(e) = update(|c| c.folders.retain(|x| x.path != path)) {
                            tracing::warn!(path = %path, error = %e, verdict = "tier_state_write_failed", "tiering: removed an orphan's copy but could not drop its entry");
                        }
                    }
                    Err(e) => {
                        tracing::warn!(path = %path, error = %e, verdict = "tier_orphan_remove_failed", "tiering: could not remove an orphaned cold copy");
                        let n = note("orphan_remove_failed", e);
                        update_folder(&path, |x| x.last_error = Some(n));
                    }
                }
            }
        }
    }
}

// ── the tick ────────────────────────────────────────────────────────────────

pub fn spawn(state: AppState) -> crate::runtime_jobs::PeriodicTask {
    STATE.get_or_init(|| state);
    STARTED.get_or_init(Instant::now);
    // First pass shortly after startup, so a move interrupted by the restart
    // resumes in minutes rather than at the first interval.
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(30)).await;
        tick("startup").await;
    });
    crate::runtime_jobs::spawn_periodic(JOB, TICK_SECS, || async {
        tick("interval").await;
    })
}

/// Queue a tick without waiting for it. Returns false if one is running.
fn kick(trigger: &'static str) -> bool {
    if TICKING.load(Ordering::SeqCst) {
        RERUN.store(true, Ordering::SeqCst);
        return false;
    }
    tokio::spawn(async move {
        tick(trigger).await;
    });
    true
}

pub(crate) async fn tick(trigger: &'static str) -> Option<TickReport> {
    if TICKING.swap(true, Ordering::SeqCst) {
        return None;
    }
    let mut rep = tick_inner(trigger).await;
    // Bounded: a click that lands during the rerun gets one more pass, not a loop.
    for _ in 0..3 {
        if !RERUN.swap(false, Ordering::SeqCst) {
            break;
        }
        rep = tick_inner("rerun").await;
    }
    // Before the tick reads as over, so a page following it sees no gap.
    files::start_if_due(matches!(trigger, "manual" | "places"), STARTED.get_or_init(Instant::now).elapsed());
    TICKING.store(false, Ordering::SeqCst);
    // A backlog drains on its own. Folders left unmeasured because the walking
    // budget ran out get the next pass shortly, not at the next interval: 323
    // new folders took a person clicking "Check now" every few minutes on
    // 2026-10-30. Each pass walks for its full budget, so the chain advances
    // and ends when nothing is deferred.
    if let Some(r) = rep.as_ref().filter(|r| r.deferred > 0 || (r.critical && r.moved > 0)) {
        let delay = if r.critical && r.moved > 0 { CRITICAL_DELAY } else { backlog_delay(r.measured_ms) };
        tracing::info!(deferred = r.deferred, measured_ms = r.measured_ms, delay_s = delay.as_secs(), verdict = "tier_backlog", "tiering: folders left to measure; next pass soon");
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            kick("backlog");
        });
    }
    rep
}

async fn tick_inner(trigger: &'static str) -> Option<TickReport> {
    let (saves_before, bytes_before) = (STATE_WRITES.load(Ordering::Relaxed), STATE_BYTES.load(Ordering::Relaxed));
    let scratch = crate::config::amux_home().join("tmp");
    match update(|c| discover_scratch(c, &scratch)) {
        Ok(n) if n > 0 => tracing::info!(added = n, scratch = %scratch.display(), verdict = "tier_scratch_watched", "tiering: watching new worker scratch"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, verdict = "tier_state_write_failed", "tiering: could not add worker scratch"),
    }
    let mut place_notes = Vec::new();
    match update(|c| {
        offer_new_places(c, default_places());
        discover_places(c, &home_dir())
    }) {
        Ok((n, notes)) => {
            if n > 0 {
                tracing::info!(added = n, verdict = "tier_place_watched", "tiering: watching new folders in the listed places");
            }
            place_notes = notes;
        }
        Err(e) => tracing::warn!(error = %e, verdict = "tier_state_write_failed", "tiering: could not refresh the listed places"),
    }
    match update(discover) {
        Ok((a, d)) if a + d > 0 => tracing::info!(added = a, dropped = d, verdict = "tier_discovered", "tiering: subfolders of watched roots changed"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, verdict = "tier_state_write_failed", "tiering: could not refresh watched roots"),
    }
    let mut cfg = match load() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, verdict = "tier_config_unreadable", "tiering: config unreadable; nothing moves until it is fixed");
            return None;
        }
    };
    if cfg.folders.is_empty() {
        return None;
    }
    let cold_root = PathBuf::from(&cfg.cold_root);
    let mut rep = TickReport { at: now_secs(), trigger: trigger.into(), notes: place_notes, ..Default::default() };
    // An unplugged drive pauses everything (mvs-infra, 2026-12-16: the drive went
    // away with 280 folders on it). An orphan past its grace read as "already
    // gone", so its entry was dropped and its copy left on the drive with nothing
    // tracking it; and measuring a dead link recorded the folder as 0 bytes.
    if let Some(vol) = offline_volume(&cold_root) {
        let why = format!("{} is not connected", vol.display());
        rep.notes.push(format!("{why}: nothing is moved, measured or removed until it is back"));
        let (saved, w) = (rep.clone(), why.clone());
        match update(move |c| {
            c.last_tick = Some(saved);
            pause_offline(c, &w, now_secs())
        }) {
            Ok(true) => {
                let on_drive = cfg.folders.iter().filter(|f| f.dest.is_some()).count();
                tracing::warn!(volume = %vol.display(), on_drive, measured = true, n_considered = cfg.folders.len(),
                    verdict = "tier_drive_offline", "tiering: the cold drive is not connected; paused until it is back");
                tokio::spawn(alert_drive_offline(vol.clone(), on_drive));
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, verdict = "tier_state_write_failed", "tiering: could not record that the drive is away"),
        }
        return Some(rep);
    }
    if cfg.offline_since.is_some() {
        match update(|c| (resume_online(c, now_secs()), c.clone())) {
            Ok((back, fresh)) => {
                if let Some((away_s, orphans)) = back {
                    tracing::info!(away_s, orphans, measured = true, n_considered = fresh.folders.len(), verdict = "tier_drive_back",
                        "tiering: the cold drive is back; grace periods resume where they stopped");
                }
                cfg = fresh;
            }
            Err(e) => {
                // Without it an orphan could be removed early, so nothing runs.
                tracing::warn!(error = %e, verdict = "tier_state_write_failed", "tiering: the drive is back but its state could not be saved; waiting for the next tick");
                return None;
            }
        }
    }
    let owners = reclaim_owner::Owners::probe().await;
    if let Some(why) = cold_root_blocked(&cold_root).await {
        rep.notes.push(cold_blocked_note(&cold_root, &why));
        let saved = rep.clone();
        if let Err(e) = update(|c| c.last_tick = Some(saved)) {
            tracing::warn!(error = %e, verdict = "tier_state_write_failed", "tiering: could not save tick report");
        }
        return Some(rep);
    }
    reap_orphans(&cfg, &cold_root, &mut rep).await;
    let scheduled = read_schedule_use().await;
    if let Err(e) = &scheduled {
        tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "tier_schedules_unread",
            "tiering: could not read the schedules, so nothing moves to the cold drive this tick");
    }
    // Capacity watermarks: low on space, move the coldest out sooner, until the
    // target is free again. `freed` is what this tick has moved off so far.
    let (mac_free, mac_total) = df_bytes(&home_dir()).unwrap_or((0, 0));
    let pct = |free: u64| free.saturating_mul(100).checked_div(mac_total).unwrap_or(100);
    let mut pressure = mac_total > 0 && pct(mac_free) < u64::from(cfg.pressure_free_pct);
    let mut freed: u64 = 0;
    let mut critical = pressure && pct(mac_free) < u64::from(cfg.critical_free_pct);
    rep.pressure = pressure;
    rep.critical = critical;
    let homes = tokio::task::spawn_blocking(worker_homes).await.unwrap_or_default();
    let mut folders = cfg.folders.clone();
    if critical {
        // Room now matters more than age: one 50 GB folder before a thousand small ones.
        folders.sort_by_key(|f| std::cmp::Reverse(f.stats.as_ref().map(|s| s.bytes.saturating_sub(s.shared_bytes)).unwrap_or(0)));
    } else {
        folders.sort_by_key(|f| f.stats.as_ref().map(|s| s.last_used).unwrap_or(0));
    }
    // Asked once, by the first folder that would move.
    let mut readable: Option<Option<bool>> = None;
    let mut walked = Duration::ZERO;
    let walk_budget = pass_walk_budget(trigger, STARTED.get_or_init(Instant::now).elapsed());
    // A person asking ("Check now", a folder just added) re-measures and
    // re-checks everything.
    let forced = matches!(trigger, "manual" | "added");
    let file = config_path();
    let mut held = Pending::default();
    for f in folders {
        if held.due() {
            held.flush(&file);
        }
        if f.each_subfolder {
            continue; // a root never moves; its subfolders are entries of their own
        }
        rep.considered += 1;
        let path = f.path.clone();

        // 1. Finish whatever was started. Gates already passed for it.
        if let Some(op) = f.op.clone().filter(|o| o.phase != Phase::Queued) {
            rep.resumed += 1;
            held.flush(&file);
            run_and_record(&path, op, &mut rep).await;
            continue;
        }

        // A folder refused a moment ago for a reason that lasts stays where it
        // is, so neither its size nor its gates are worth reading again yet.
        if refusal_holds(&f, forced, now_secs()) {
            rep.held += 1;
            continue;
        }

        // 2. Keep the measurement fresh enough to decide on. The interval
        // honours the TTL so it is not walking large folders on a spinning
        // disk every five minutes.
        let stale = forced || f.stats.as_ref().map(|s| now_secs() - s.measured_at > STATS_TTL_S).unwrap_or(true);
        if (stale || f.op.is_some()) && !measure_this_tick(forced, f.op.is_some(), walked, walk_budget) {
            // Left for the next tick, policy included: deciding on numbers
            // this old could move a folder that was used since.
            rep.deferred += 1;
            continue;
        }
        let mut f = f;
        if stale || f.op.is_some() {
            let root = PathBuf::from(&path);
            let started = Instant::now();
            let since = f.stats.as_ref().map(|s| s.measured_at).or(f.baseline_used).unwrap_or(i64::MAX);
            if let Ok(st) = tokio::task::spawn_blocking(move || measure_since(&root, MEASURE_BUDGET, since)).await {
                if location(&f) == "hdd" {
                    if let Some(kind) = observe_reads(&mut f, &st, now_secs()) {
                        tracing::info!(path = %path, touched = st.touched, files = st.files, verdict = if kind == "scan" { "tier_scan_ignored" } else { "tier_read_seen" }, "tiering: reads on a cold folder");
                        if kind == "scan" {
                            rep.notes.push(format!("{path}: ignored a scan that read {} of {} files", st.touched, st.files));
                        }
                    }
                }
                held.entry(&path).stats = Some((st.clone(), f.read_days.clone()));
                f.stats = Some(st);
            }
            walked += started.elapsed();
        }

        // 3. A queued click, or the policy.
        let ctx = PolicyCtx { now: now_secs(), pressure, critical, recall_read_days: cfg.recall_read_days, residency_s: i64::from(cfg.residency_hours) * 3600,
            scheduled: scheduled.as_ref().is_ok_and(|u| u.contains_key(Path::new(&path))) };
        let want = match &f.op {
            Some(op) => Some((op.kind, true, op.requested_by.clone())),
            None if cfg.auto => policy(&f, &ctx).map(|k| (k, false, if critical { "policy (critical disk)" } else if pressure { "policy (low disk)" } else { "policy" }.to_string())),
            None => None,
        };
        let Some((kind, manual, by)) = want else { continue };
        let mut refusal = match kind {
            Kind::ToHdd => match schedule_refusal(&path, &scheduled) {
                Some(r) => Some(r),
                None => match gate_to_hdd(&f, &cold_root, &owners, &homes, idle_limit_s(f.idle_days, pressure, critical)).await {
                    Some(r) => Some(r),
                    None => {
                        if readable.is_none() {
                            let dir = cold_root.clone();
                            let r = tokio::task::spawn_blocking(move || workers_can_read(&[], &dir)).await.ok().flatten();
                            if r == Some(false) {
                                tracing::warn!(dir = %cold_root.display(), measured = true, n_considered = 1, verdict = "tier_workers_cut_off",
                                    "tiering: the workers cannot read the cold drive; nothing moves there");
                            }
                            readable = Some(r);
                        }
                        cut_off_refusal(readable.flatten())
                    }
                },
            },
            Kind::ToMac => match (pressure && !manual).then(|| recall_refusal(&f, mac_free)).flatten() {
                Some(r) => Some(r),
                None => gate_to_mac(&f).await,
            },
        };
        // Every gate passed on a measurement that may be hours old. Look again
        // before moving, here rather than earlier so a folder that is refused on
        // every tick is not also walked on every tick.
        if refusal.is_none() && kind == Kind::ToHdd && !manual && f.stats.as_ref().is_some_and(|s| now_secs() - s.measured_at > MOVE_STATS_TTL_S) {
            let root = PathBuf::from(&path);
            let started = Instant::now();
            if let Ok(st) = tokio::task::spawn_blocking(move || measure(&root, MEASURE_BUDGET)).await {
                held.entry(&path).stats = Some((st.clone(), f.read_days.clone()));
                f.stats = Some(st);
            }
            walked += started.elapsed();
            if policy(&f, &PolicyCtx { now: now_secs(), ..ctx }) != Some(Kind::ToHdd) {
                continue; // used since it was last measured
            }
            refusal = escape_refusal(f.stats.as_ref());
        }
        if let Some((class, why)) = refusal {
            rep.refused += 1;
            rep.notes.push(format!("{path}: {why}"));
            // Once per change of reason: the same refusal every five minutes
            // buried the log in 297 identical WARNs on 2026-10-30.
            if refusal_is_new(f.last_refusal.as_ref(), &class, manual) {
                tracing::warn!(path = %path, class = %class, reason = %why, manual, verdict = "tier_refused", "tiering: move refused");
            } else {
                tracing::debug!(path = %path, class = %class, verdict = "tier_refused_again", "tiering: move still refused");
            }
            let n = note(&class, why);
            if manual {
                // The click is answered now, and its queued op cleared.
                held.flush(&file);
                update_folder(&path, |x| {
                    x.last_refusal = Some(n);
                    x.op = None;
                });
            } else {
                held.entry(&path).refusal = Some(n);
            }
            continue;
        }
        let dest = match kind {
            Kind::ToHdd => dest_for(&cold_root, Path::new(&path)).to_string_lossy().to_string(),
            Kind::ToMac => f.dest.clone().unwrap_or_default(),
        };
        let op = Op { kind, phase: Phase::Copy, dest, manual, requested_by: by, started_at: now_secs(), attempts: 0, rsync_pid: None };
        let saved = op.clone();
        held.flush(&file);
        update_folder(&path, |x| {
            x.op = Some(saved);
            x.last_refusal = None;
        });
        let moved_before = rep.moved;
        run_and_record(&path, op, &mut rep).await;
        if kind == Kind::ToHdd && rep.moved > moved_before {
            freed += f.stats.as_ref().map(|s| s.bytes.saturating_sub(s.shared_bytes)).unwrap_or(0);
            critical = critical && pct(mac_free + freed) < u64::from(cfg.critical_free_pct);
            if pressure && pct(mac_free + freed) >= u64::from(cfg.target_free_pct) {
                pressure = false;
            }
        }
    }
    held.flush(&file);
    rep.measured_ms = walked.as_millis() as u64;
    rep.saves = STATE_WRITES.load(Ordering::Relaxed) - saves_before;
    let saved_bytes = STATE_BYTES.load(Ordering::Relaxed) - bytes_before;
    if rep.saves > SAVES_PER_TICK_WARN {
        tracing::warn!(trigger, saves = rep.saves, saved_bytes, moved = rep.moved, measured = true, n_considered = rep.considered,
            verdict = "tier_state_write_storm", "tiering: one tick saved its whole state file far too often");
    }
    if critical && rep.moved == 0 {
        // Nothing left that may move and still short: the space is somewhere
        // tiering does not watch, or in use. Say how much each is.
        let c = coverage(&cfg.folders, mac_free, mac_total).with_files(&cfg);
        tracing::warn!(mac_free, watched_on_mac = c.on_mac, used = c.used, refused = rep.refused, measured = true, n_considered = rep.considered,
            verdict = "tier_critical_unrelieved", "tiering: the Mac is critically low and nothing watched could move");
    }
    if rep.deferred > 0 {
        tracing::info!(trigger, measured_ms = rep.measured_ms, deferred = rep.deferred, measured = true, n_considered = rep.considered,
            verdict = "tier_measure_deferred", "tiering: walking budget spent; stale folders wait for the next tick");
    }
    let out = rep.clone();
    if let Err(e) = update(|c| c.last_tick = Some(rep)) {
        tracing::warn!(error = %e, verdict = "tier_state_write_failed", "tiering: could not save tick report");
    }
    if out.moved + out.refused + out.resumed > 0 {
        tracing::info!(trigger, considered = out.considered, moved = out.moved, refused = out.refused, held = out.held, resumed = out.resumed, measured_ms = out.measured_ms, saves = out.saves, saved_bytes, verdict = "tier_tick", "tiering: tick");
    }
    Some(out)
}

/// How much of the Mac's used space tiering looks after.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Coverage {
    pub used: u64,
    pub on_mac: u64,
    pub on_drive: u64,
}

impl Coverage {
    fn with_files(mut self, c: &Config) -> Self {
        for r in c.places.iter().filter(|p| p.files && p.on).filter_map(|p| c.files.get(&p.pattern)) {
            self.on_mac += r.on_mac;
            self.on_drive += r.on_drive;
        }
        self
    }
}

fn coverage(folders: &[Folder], free: u64, total: u64) -> Coverage {
    let sum = |drive: bool| folders.iter().filter(|f| !f.each_subfolder && f.dest.is_some() == drive).filter_map(|f| f.stats.as_ref()).map(|s| s.bytes).sum();
    Coverage { used: total.saturating_sub(free), on_mac: sum(false), on_drive: sum(true) }
}

/// How long a folder must sit unused before it may move out. The policy and the
/// gate both ask here, so they cannot disagree.
pub(crate) fn idle_limit_s(idle_days: u32, pressure: bool, critical: bool) -> i64 {
    let full = i64::from(idle_days) * 86_400;
    if critical {
        full.min(CRITICAL_IDLE_S)
    } else if pressure {
        (full / 4).max(86_400)
    } else {
        full
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PolicyCtx {
    pub now: i64,
    pub pressure: bool,
    pub critical: bool,
    pub recall_read_days: u32,
    pub residency_s: i64,
    /// An enabled schedule names this folder or something inside it.
    pub scheduled: bool,
}

/// Record reads seen on a cold folder since its last measurement. Returns
/// "read" when a read day was recorded, "scan" when the pass touched so much of
/// the folder at once that it was a sweep, not a use, and None for no reads.
pub(crate) fn observe_reads(f: &mut Folder, st: &Stats, now: i64) -> Option<&'static str> {
    if st.touched == 0 {
        return None;
    }
    if st.files > 0 && st.touched as f64 / st.files as f64 >= SCAN_SHARE {
        return Some("scan");
    }
    let day = now.div_euclid(86_400);
    if !f.read_days.contains(&day) {
        f.read_days.push(day);
    }
    f.read_days.retain(|d| *d > day - 30);
    Some("read")
}

/// Why a folder is not brought back by itself while the Mac is short of space:
/// it would take more than a twentieth of what is free.
pub(crate) fn recall_refusal(f: &Folder, mac_free: u64) -> Option<(String, String)> {
    let bytes = f.stats.as_ref()?.bytes;
    (bytes > mac_free / 20).then(|| {
        let gb = |b: u64| b as f64 / 1e9;
        ("low_disk".into(), format!("it is {:.1} GB and this Mac has {:.0} GB free; it is used from the cold drive until there is room, or until you move it back", gb(bytes), gb(mac_free)))
    })
}

/// What the policy wants for a folder with no op, or nothing.
pub(crate) fn policy(f: &Folder, ctx: &PolicyCtx) -> Option<Kind> {
    let st = f.stats.as_ref()?;
    match location(f) {
        "mac" => {
            if !st.complete {
                return None;
            }
            if f.promoted_at.map(|t| ctx.now - t < ctx.residency_s).unwrap_or(false) {
                return None;
            }
            (ctx.now - st.last_used >= idle_limit_s(f.idle_days, ctx.pressure, ctx.critical)).then_some(Kind::ToHdd)
        }
        "hdd" if f.promote_on_use && ctx.scheduled => Some(Kind::ToMac),
        "hdd" if f.promote_on_use => {
            let base = f.baseline_used?;
            if st.newest_write > base + USE_GRACE_S {
                return Some(Kind::ToMac);
            }
            let today = ctx.now.div_euclid(86_400);
            let recent = f.read_days.iter().filter(|d| **d > today - READ_WINDOW_DAYS && **d * 86_400 + 86_399 > base).count();
            (recent as u32 >= ctx.recall_read_days.max(1)).then_some(Kind::ToMac)
        }
        _ => None,
    }
}

async fn run_and_record(path: &str, op: Op, rep: &mut TickReport) {
    let p = path.to_string();
    let job = op.clone();
    let res = tokio::task::spawn_blocking(move || {
        let save_phase = |ph: Phase| {
            update_folder(&p, |x| {
                if let Some(o) = x.op.as_mut() {
                    o.phase = ph;
                }
            })
        };
        stop_op_orphan(&p, &job)?;
        let watched = p.clone();
        RSYNC_WATCH.with(|w| {
            *w.borrow_mut() = Some(Box::new(move |pid| {
                update_folder(&watched, |x| {
                    if let Some(o) = x.op.as_mut() {
                        o.rsync_pid = pid;
                    }
                })
            }))
        });
        let ran = run_op(&p, &job, &save_phase);
        RSYNC_WATCH.with(|w| *w.borrow_mut() = None);
        ran.map(|_| {
            let st = measure(Path::new(&p), MEASURE_BUDGET);
            (st, job)
        })
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    // A move by policy is amux tidying up; only one a person asked for is theirs to follow.
    if let Some(state) = STATE.get().filter(|_| op.manual) {
        let again = res.as_ref().err().map(|e| format!("Will be tried again. {e}")).unwrap_or_default();
        let now = match &res {
            Ok(_) => super::ops::Now::Done(""),
            Err(e) if op.phase == Phase::Copy && op.attempts + 1 >= MAX_COPY_ATTEMPTS => super::ops::Now::Failed(e),
            Err(_) => super::ops::Now::Running { done: None, total: None, note: &again },
        };
        super::ops::report_soon(&state.store, "storage.move", path, &move_title(op.kind, path), "", now).await;
    }
    match res {
        Ok((st, job)) => {
            rep.moved += 1;
            let where_ = if job.kind == Kind::ToHdd { "the cold drive" } else { "this Mac" };
            let text = format!("moved to {where_} ({}{})", gb(st.bytes), if job.manual { ", on request" } else { ", by policy" });
            rep.notes.push(format!("{path}: {text}"));
            tracing::info!(path, kind = ?job.kind, bytes = st.bytes, manual = job.manual, by = %job.requested_by, verdict = if job.kind == Kind::ToHdd { "tier_demoted" } else { "tier_promoted" }, "tiering: moved");
            let n = note(if job.kind == Kind::ToHdd { "to_hdd" } else { "to_mac" }, text);
            update_folder(path, |x| {
                x.op = None;
                x.last_error = None;
                x.last_move = Some(n);
                x.read_days.clear();
                if job.kind == Kind::ToHdd {
                    x.dest = Some(job.dest.clone());
                    x.demoted_at = Some(now_secs());
                    x.baseline_used = Some(now_secs());
                } else {
                    x.dest = None;
                    x.demoted_at = None;
                    x.baseline_used = None;
                    x.promoted_at = Some(now_secs());
                }
                x.stats = Some(st);
            });
        }
        Err(e) => {
            rep.notes.push(format!("{path}: {e}"));
            tracing::warn!(path, kind = ?op.kind, error = %e, verdict = "tier_move_failed", "tiering: move step failed; it resumes next tick");
            let n = note("move_failed", e);
            update_folder(path, |x| {
                x.last_error = Some(n.clone());
                if let Some(o) = x.op.as_mut() {
                    o.attempts += 1;
                    // A copy that never succeeds is abandoned; nothing on the
                    // source side has changed in that phase. Swap and cleanup
                    // must converge, so they keep retrying.
                    if o.phase == Phase::Copy && o.attempts >= MAX_COPY_ATTEMPTS {
                        x.op = None;
                        x.last_refusal = Some(note("copy_abandoned", format!("gave up after {MAX_COPY_ATTEMPTS} attempts: {}", n.text)));
                    }
                }
            });
        }
    }
}

// ── HTTP ────────────────────────────────────────────────────────────────────

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(status))
        .route("/config", put(set_config))
        .route("/folders", post(add_folder).patch(edit_folder).delete(remove_folder))
        .route("/move", post(request_move))
        .route("/run", post(run_now))
}

fn err(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({"error": msg.into()}))).into_response()
}

fn who(h: &HeaderMap) -> String {
    h.get("X-Amux-Session").and_then(|v| v.to_str().ok()).unwrap_or("dashboard").to_string()
}

/// Normalise what a person typed: `~/x` expands, trailing slashes go, and the
/// result must be absolute with no `..`.
fn clean_path(raw: &str) -> Result<PathBuf, String> {
    let t = raw.trim();
    let s = if let Some(rest) = t.strip_prefix("~/") {
        home_dir().join(rest).to_string_lossy().to_string()
    } else {
        t.to_string()
    };
    let s = s.trim_end_matches('/');
    let p = PathBuf::from(if s.is_empty() { "/" } else { s });
    if !p.is_absolute() {
        return Err("give an absolute path, like ~/Dev/mixpeek/customers/wingtip".into());
    }
    if p.components().any(|c| c.as_os_str() == "..") {
        return Err("the path may not contain ..".into());
    }
    if p == Path::new("/") {
        return Err("not the whole disk".into());
    }
    Ok(p)
}

fn volumes() -> Vec<Value> {
    let data_dev = std::fs::metadata("/System/Volumes/Data").or_else(|_| std::fs::metadata("/")).map(|m| m.dev()).ok();
    let Ok(rd) = std::fs::read_dir("/Volumes") else { return Vec::new() };
    let mut out: Vec<Value> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let m = std::fs::metadata(&p).ok()?;
            if !m.is_dir() || Some(m.dev()) == data_dev || std::fs::metadata("/").map(|r| r.dev() == m.dev()).unwrap_or(false) {
                return None;
            }
            let (free, total) = df_bytes(&p)?;
            Some(json!({"path": p.to_string_lossy(), "free": free, "total": total}))
        })
        .collect();
    out.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    out
}

async fn status() -> Response {
    let cfg = match load() {
        Ok(c) => c,
        Err(e) => return Json(json!({"measured": false, "why_unmeasured": e, "n_considered": 0})).into_response(),
    };
    let cold = PathBuf::from(&cfg.cold_root);
    let home_dev = std::fs::metadata(home_dir()).map(|m| m.dev()).ok();
    let cold_status = if cfg.cold_root.is_empty() {
        json!(null)
    } else {
        // Available only when its own volume is mounted. Space is then read
        // from the nearest existing folder, which stays on that volume; an
        // unplugged drive reports nothing rather than the boot disk's numbers.
        let available = match volume_of(&cold) {
            Some(vol) => is_mount(&vol),
            None => cold.is_dir() || ensure_parent_mounted(&cold),
        };
        let probe = nearest_existing(&cold);
        let (free, total) = if available { df_bytes(&probe).unwrap_or((0, 0)) } else { (0, 0) };
        let dev = std::fs::metadata(&probe).ok().map(|m| m.dev());
        // One read of the last tick's answer, so the two fields below never come from different ticks.
        let cold_last = COLD_BLOCKED.lock().ok().and_then(|b| b.clone());
        json!({
            "path": cfg.cold_root,
            "available": available,
            // The last tick's read of the drive, split by cause so the remedy is the right one:
            // a hang needs a replug, a refusal needs Full Disk Access. Null when it read fine.
            "not_answering": cold_last.clone().filter(|w| cold_read_hung(w)),
            "read_refused": cold_last.clone().filter(|w| !cold_read_hung(w)),
            // The same answer in words, for the Disk page.
            "cannot_read": cold_last.map(|w| cold_blocked_note(&cold, &w)),
            "free": free, "total": total,
            "same_disk_as_mac": available && dev.is_some() && dev == home_dev,
        })
    };
    let folders: Vec<Value> = cfg
        .folders
        .iter()
        .map(|f| {
            let mut v = serde_json::to_value(f).unwrap_or(json!({}));
            v["location"] = json!(if f.op.is_some() { "moving" } else { location(f) });
            v["at_rest"] = json!(location(f));
            v
        })
        .collect();
    Json(json!({
        "measured": true,
        "n_considered": folders.len(),
        "cold_root": cold_status,
        "auto": cfg.auto,
        "watch_scratch": cfg.watch_scratch,
        "places": cfg.places.iter().map(|p| json!({
            "pattern": p.pattern, "idle_days": p.idle_days, "on": p.on, "files": p.files,
            "last_pass": cfg.files.get(&p.pattern).filter(|_| p.files),
            "roots": cfg.folders.iter().filter(|f| f.place.as_ref() == Some(&p.pattern)).count(),
        })).collect::<Vec<_>>(),
        "coverage": df_bytes(&home_dir()).map(|(free, total)| coverage(&cfg.folders, free, total).with_files(&cfg)),
        "files_running": files::running(),
        "interval_s": TICK_SECS,
        "ticking": TICKING.load(Ordering::SeqCst),
        "volumes": volumes(),
        "policy": {
            "recall_read_days": cfg.recall_read_days,
            "pressure_free_pct": cfg.pressure_free_pct,
            "target_free_pct": cfg.target_free_pct,
            "critical_free_pct": cfg.critical_free_pct,
            "critical_idle_hours": CRITICAL_IDLE_S / 3600,
            "residency_hours": cfg.residency_hours,
            "read_window_days": READ_WINDOW_DAYS,
        },
        "mac_disk": df_bytes(&home_dir()).map(|(free, total)| json!({"free": free, "total": total})),
        "folders": folders,
        "last_tick": cfg.last_tick,
    }))
    .into_response()
}

/// True when `p` sits under a mounted /Volumes/<name> even if `p` itself does
/// not exist yet, so a fresh choice of cold folder reads as available.
fn ensure_parent_mounted(p: &Path) -> bool {
    match volume_of(p) {
        Some(vol) => is_mount(&vol),
        None => p.parent().map(|x| x.is_dir()).unwrap_or(false),
    }
}

#[derive(Deserialize)]
struct ConfigReq {
    #[serde(default)]
    cold_root: Option<String>,
    #[serde(default)]
    auto: Option<bool>,
    #[serde(default)]
    recall_read_days: Option<u32>,
    #[serde(default)]
    pressure_free_pct: Option<u32>,
    #[serde(default)]
    target_free_pct: Option<u32>,
    #[serde(default)]
    residency_hours: Option<u32>,
    #[serde(default)]
    watch_scratch: Option<bool>,
    #[serde(default)]
    critical_free_pct: Option<u32>,
    /// The whole list; a place left out is no longer watched.
    #[serde(default)]
    places: Option<Vec<Place>>,
}

fn check_places(raw: Vec<Place>) -> Result<Vec<Place>, String> {
    let mut out: Vec<Place> = Vec::new();
    for p in raw {
        let pattern = check_place(&p.pattern)?;
        if !(1..=3650).contains(&p.idle_days) {
            return Err(format!("{pattern}: idle days must be between 1 and 3650"));
        }
        if out.iter().any(|x| x.pattern == pattern) {
            return Err(format!("{pattern} is listed twice"));
        }
        out.push(Place { pattern, ..p });
    }
    if out.len() > 50 {
        return Err("at most 50 places".into());
    }
    Ok(out)
}

async fn set_config(headers: HeaderMap, Json(body): Json<ConfigReq>) -> Response {
    let cold = match body.cold_root.as_deref() {
        Some(raw) => match clean_path(raw) {
            Ok(p) if !ensure_parent_mounted(&p) && !p.is_dir() => {
                return err(StatusCode::UNPROCESSABLE_ENTITY, format!("{} is not on a connected drive", p.display()))
            }
            Ok(p) => {
                // Create it now, so it exists before the first move needs it.
                if let Err(e) = ensure_cold_root(&p) {
                    return err(StatusCode::UNPROCESSABLE_ENTITY, e);
                }
                Some(p.to_string_lossy().to_string())
            }
            Err(e) => return err(StatusCode::UNPROCESSABLE_ENTITY, e),
        },
        None => None,
    };
    if let Some(n) = body.recall_read_days {
        if !(1..=7).contains(&n) {
            return err(StatusCode::UNPROCESSABLE_ENTITY, "reads must be seen on 1 to 7 days");
        }
    }
    let places = match body.places.map(check_places).transpose() {
        Ok(p) => p,
        Err(e) => return err(StatusCode::UNPROCESSABLE_ENTITY, e),
    };
    for (name, v) in [("low-space level", body.pressure_free_pct), ("target free space", body.target_free_pct), ("critical level", body.critical_free_pct)] {
        if let Some(n) = v {
            if !(1..=90).contains(&n) {
                return err(StatusCode::UNPROCESSABLE_ENTITY, format!("the {name} must be between 1 and 90 percent"));
            }
        }
    }
    if let Some(h) = body.residency_hours {
        if h > 24 * 90 {
            return err(StatusCode::UNPROCESSABLE_ENTITY, "the minimum stay must be at most 90 days");
        }
    }
    let by = who(&headers);
    let current = match load() {
        Ok(c) => c,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let low = body.pressure_free_pct.unwrap_or(current.pressure_free_pct);
    let target = body.target_free_pct.unwrap_or(current.target_free_pct);
    if target <= low {
        return err(StatusCode::UNPROCESSABLE_ENTITY, format!("the target free space ({target}%) must be above the low-space level ({low}%)"));
    }
    let crit = body.critical_free_pct.unwrap_or(current.critical_free_pct);
    if crit >= low {
        return err(StatusCode::UNPROCESSABLE_ENTITY, format!("the critical level ({crit}%) must be below the low-space level ({low}%)"));
    }
    let places_changed = places.is_some();
    match update(|c| {
        if let Some(new) = places.clone() {
            let changed: Vec<Place> = new.iter().filter(|p| c.places.iter().any(|o| o.pattern == p.pattern && o.idle_days != p.idle_days)).cloned().collect();
            for p in &changed {
                let roots: Vec<String> = c.folders.iter().filter(|f| f.place.as_ref() == Some(&p.pattern)).map(|f| f.path.clone()).collect();
                for r in roots {
                    if let Err((_, e)) = apply_edit(c, &r, Some(p.idle_days), None) {
                        tracing::warn!(path = %r, error = %e, verdict = "tier_place_edit_failed", "tiering: a place's idle days did not reach one of its folders");
                    }
                }
            }
            // Whether a place ages files or folders is fixed when it is made, so
            // a page opened before the field existed cannot turn it off.
            let was = std::mem::replace(&mut c.places, new);
            for p in c.places.iter_mut() {
                p.files = was.iter().find(|o| o.pattern == p.pattern).map_or(p.files, |o| o.files);
            }
        }
        c.critical_free_pct = crit;
        if let Some(p) = cold.clone() {
            c.cold_root = p;
        }
        if let Some(a) = body.auto {
            c.auto = a;
        }
        if let Some(n) = body.recall_read_days {
            c.recall_read_days = n;
        }
        c.pressure_free_pct = low;
        c.target_free_pct = target;
        if let Some(h) = body.residency_hours {
            c.residency_hours = h;
        }
        if let Some(w) = body.watch_scratch {
            c.watch_scratch = w;
        }
    }) {
        Ok(()) => {
            tracing::info!(by = %by, cold_root = ?cold, auto = ?body.auto, places = places_changed, verdict = "tier_config_set", "tiering: config changed");
            if places_changed {
                kick("places");
            }
            status().await
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct AddReq {
    path: String,
    #[serde(default)]
    idle_days: Option<u32>,
    #[serde(default)]
    promote_on_use: Option<bool>,
    #[serde(default)]
    each_subfolder: Option<bool>,
}

async fn add_folder(headers: HeaderMap, Json(body): Json<AddReq>) -> Response {
    let p = match clean_path(&body.path) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::UNPROCESSABLE_ENTITY, e),
    };
    let days = body.idle_days.unwrap_or_else(default_days);
    if !(1..=3650).contains(&days) {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "idle days must be between 1 and 3650");
    }
    let meta = match std::fs::symlink_metadata(&p) {
        Ok(m) => m,
        Err(_) => return err(StatusCode::UNPROCESSABLE_ENTITY, format!("{} does not exist", p.display())),
    };
    // Adopt a folder already moved by hand: a symlink to a folder on a drive.
    let adopted = if meta.file_type().is_symlink() {
        match std::fs::read_link(&p) {
            Ok(t) if t.is_absolute() && t.is_dir() && t.starts_with("/Volumes") => Some(t.to_string_lossy().to_string()),
            _ => return err(StatusCode::UNPROCESSABLE_ENTITY, format!("{} is a symlink amux did not create", p.display())),
        }
    } else if meta.is_dir() {
        None
    } else {
        return err(StatusCode::UNPROCESSABLE_ENTITY, format!("{} is a file; watch the folder that holds it", p.display()));
    };
    if adopted.is_none() {
        if let Err(why) = guard_path(&p) {
            return err(StatusCode::UNPROCESSABLE_ENTITY, format!("amux never moves this: {why}"));
        }
    }
    let ps = p.to_string_lossy().to_string();
    let by = who(&headers);
    let r = update(|c| {
        if !c.cold_root.is_empty() && p.starts_with(&c.cold_root) {
            return Err("that folder is on the cold drive itself".to_string());
        }
        for x in &c.folders {
            let xp = Path::new(&x.path);
            if xp == p {
                return Err("already watched".to_string());
            }
            if p.starts_with(xp) || xp.starts_with(&p) {
                return Err(format!("overlaps the watched folder {}", x.path));
            }
        }
        c.folders.push(Folder {
            path: ps.clone(),
            idle_days: days,
            promote_on_use: body.promote_on_use.unwrap_or(true),
            added_at: now_secs(),
            dest: adopted.clone(),
            demoted_at: adopted.as_ref().map(|_| now_secs()),
            baseline_used: adopted.as_ref().map(|_| now_secs()),
            op: None,
            stats: None,
            last_refusal: None,
            last_move: None,
            last_error: None,
            read_days: Vec::new(),
            promoted_at: None,
            each_subfolder: body.each_subfolder.unwrap_or(false) && adopted.is_none(),
            parent: None,
            orphaned_at: None,
            own_idle_days: false,
            place: None,
        });
        Ok(())
    });
    match r {
        Ok(Ok(())) => {
            tracing::info!(path = %ps, by = %by, idle_days = days, adopted = adopted.is_some(), verdict = "tier_folder_added", "tiering: folder watched");
            kick("added");
            status().await
        }
        Ok(Err(e)) => err(StatusCode::CONFLICT, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct EditReq {
    path: String,
    #[serde(default)]
    idle_days: Option<u32>,
    #[serde(default)]
    promote_on_use: Option<bool>,
}

/// Apply an edit to a folder and, for a root, every folder under it that has
/// no idle limit of its own (`own_idle_days`). A subfolder may take its own
/// idle limit, which a later edit of its root leaves alone: on 2026-12-08 a worker needed one
/// folder of its scratch kept on the Mac while the rest moved, and the only
/// edit allowed changed all of them. Returns how many entries changed.
fn apply_edit(c: &mut Config, path: &str, idle_days: Option<u32>, promote_on_use: Option<bool>) -> Result<usize, (StatusCode, String)> {
    let Some(i) = c.folders.iter().position(|x| x.path == path) else {
        return Err((StatusCode::NOT_FOUND, "not watched".to_string()));
    };
    if c.folders[i].parent.is_some() && promote_on_use.is_some() {
        return Err((StatusCode::CONFLICT, "a subfolder recalls as its root does; change the root instead".to_string()));
    }
    let is_sub = c.folders[i].parent.is_some();
    let mut n = 0;
    for x in c.folders.iter_mut().filter(|x| x.path == path || x.parent.as_deref() == Some(path)) {
        let mut changed = false;
        if let Some(d) = idle_days {
            if x.path == path || !x.own_idle_days {
                x.idle_days = d;
                x.own_idle_days = is_sub;
                changed = true;
            }
        }
        if let Some(p) = promote_on_use {
            x.promote_on_use = p;
            changed = true;
        }
        n += usize::from(changed);
    }
    Ok(n)
}

/// Change a watched folder's rules in place. Editing a root changes every
/// folder under it that has no limit of its own, so subfolders, their history and anything already on the
/// drive stay as they are. Before this existed the only way to change a limit
/// was to stop watching and add the folder again, which drops read history.
async fn edit_folder(headers: HeaderMap, Json(body): Json<EditReq>) -> Response {
    if let Some(d) = body.idle_days {
        if !(1..=3650).contains(&d) {
            return err(StatusCode::UNPROCESSABLE_ENTITY, "idle days must be between 1 and 3650");
        }
    }
    if body.idle_days.is_none() && body.promote_on_use.is_none() {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "nothing to change: send idle_days or promote_on_use");
    }
    let by = who(&headers);
    let r = update(|c| apply_edit(c, &body.path, body.idle_days, body.promote_on_use));
    match r {
        Ok(Ok(n)) => {
            tracing::info!(path = %body.path, by = %by, idle_days = ?body.idle_days, promote_on_use = ?body.promote_on_use, folders = n, verdict = "tier_folder_edited", "tiering: folder rules changed");
            kick("edited");
            status().await
        }
        Ok(Err((code, e))) => err(code, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct PathQuery {
    path: String,
}

async fn remove_folder(headers: HeaderMap, Query(q): Query<PathQuery>) -> Response {
    let by = who(&headers);
    let r = update(|c| {
        let Some(i) = c.folders.iter().position(|x| x.path == q.path) else {
            return Err((StatusCode::NOT_FOUND, "not watched".to_string()));
        };
        if let Some(root) = &c.folders[i].parent {
            return Err((StatusCode::CONFLICT, format!("it is watched as part of {root}; stop watching that folder instead")));
        }
        if let Some(p) = &c.folders[i].place {
            return Err((StatusCode::CONFLICT, format!("it is watched because of the place {p}; turn that off instead")));
        }
        let mine = |x: &Folder| x.path == q.path || x.parent.as_deref() == Some(q.path.as_str());
        if c.folders.iter().filter(|x| mine(x)).any(|x| x.op.as_ref().map(|o| o.phase != Phase::Queued).unwrap_or(false)) {
            return Err((StatusCode::CONFLICT, "it is being moved; wait for the move to finish".to_string()));
        }
        let f = c.folders.remove(i);
        c.folders.retain(|x| x.parent.as_deref() != Some(q.path.as_str()));
        Ok(f)
    });
    match r {
        Ok(Ok(f)) => {
            tracing::info!(path = %q.path, by = %by, location = location(&f), verdict = "tier_folder_removed", "tiering: folder no longer watched");
            status().await
        }
        Ok(Err((code, e))) => err(code, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct MoveReq {
    path: String,
    /// "hdd" or "mac".
    to: String,
}

fn move_title(kind: Kind, path: &str) -> String {
    let name = path.rsplit('/').find(|p| !p.is_empty()).unwrap_or(path);
    format!("Move {name} to {}", if kind == Kind::ToHdd { "the cold drive" } else { "this Mac" })
}

async fn request_move(axum::extract::State(app): axum::extract::State<AppState>, headers: HeaderMap, Json(body): Json<MoveReq>) -> Response {
    let kind = match body.to.as_str() {
        "hdd" => Kind::ToHdd,
        "mac" => Kind::ToMac,
        _ => return err(StatusCode::UNPROCESSABLE_ENTITY, "to must be \"hdd\" or \"mac\""),
    };
    let by = who(&headers);
    let r = update(|c| {
        let Some(f) = c.folders.iter_mut().find(|x| x.path == body.path) else {
            return Err((StatusCode::NOT_FOUND, "not watched".to_string()));
        };
        if f.each_subfolder {
            return Err((StatusCode::CONFLICT, "each subfolder of it moves on its own; move a subfolder instead".to_string()));
        }
        if f.op.is_some() {
            return Err((StatusCode::CONFLICT, "a move is already queued or running".to_string()));
        }
        let here = location(f);
        match (kind, here) {
            (Kind::ToHdd, "mac") | (Kind::ToMac, "hdd") => {}
            (Kind::ToHdd, "hdd") => return Err((StatusCode::CONFLICT, "already on the cold drive".to_string())),
            (Kind::ToMac, "mac") => return Err((StatusCode::CONFLICT, "already on this Mac".to_string())),
            (_, other) => return Err((StatusCode::CONFLICT, format!("cannot move it from where it is ({other})"))),
        }
        f.op = Some(Op { kind, phase: Phase::Queued, dest: String::new(), manual: true, requested_by: by.clone(), started_at: now_secs(), attempts: 0, rsync_pid: None });
        Ok(())
    });
    match r {
        Ok(Ok(())) => {
            tracing::info!(path = %body.path, to = %body.to, by = %by, verdict = "tier_move_requested", "tiering: move requested");
            super::ops::report_soon(&app.store, "storage.move", &body.path, &move_title(kind, &body.path), "",
                super::ops::Now::Running { done: None, total: None, note: "Queued" }).await;
            let started = kick("request");
            (StatusCode::ACCEPTED, Json(json!({"queued": true, "started": started}))).into_response()
        }
        Ok(Err((code, e))) => err(code, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn run_now() -> Response {
    let started = kick("manual");
    (StatusCode::ACCEPTED, Json(json!({"started": started, "already_running": !started}))).into_response()
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_interval_tick_stops_measuring_once_its_walking_budget_is_spent() {
        let under = super::MEASURE_TICK_BUDGET - Duration::from_millis(1);
        let spent = super::MEASURE_TICK_BUDGET;
        let b = super::tick_walk_budget(super::BOOT_QUIET);
        assert!(super::measure_this_tick(false, false, under, b));
        assert!(!super::measure_this_tick(false, false, spent, b), "an interval tick kept walking past its budget");
        // A person asking, or a move under way, is measured whatever was spent.
        assert!(super::measure_this_tick(true, false, spent, b));
        assert!(super::measure_this_tick(false, true, spent, b));
    }

    #[test]
    fn a_startup_tick_walks_nothing_and_a_backlog_drains_at_a_quarter_duty() {
        // Any pass in the boot window, whatever its trigger (the periodic job's
        // first pass is "interval" and runs at boot), walks nothing.
        let b = super::tick_walk_budget(Duration::from_secs(5));
        assert!(!super::measure_this_tick(false, false, Duration::ZERO, b), "a boot walked stale folders");
        assert_eq!(super::tick_walk_budget(super::BOOT_QUIET), super::MEASURE_TICK_BUDGET, "after the boot window a pass walks its budget");
        assert!(super::measure_this_tick(false, true, Duration::ZERO, b), "a move under way is still measured at boot");
        for t in ["places", "rerun"] {
            assert_eq!(super::pass_walk_budget(t, Duration::from_secs(5)), super::MEASURE_TICK_BUDGET, "{t}: a person is waiting for this pass");
        }
        assert_eq!(super::pass_walk_budget("interval", Duration::from_secs(5)), Duration::ZERO);
        // A full 45 s pass rests 135 s; a 224 s pass (one folder may walk 180 s) rests 672 s.
        assert_eq!(super::backlog_delay(45_000), Duration::from_secs(135));
        assert_eq!(super::backlog_delay(224_000), Duration::from_secs(672));
        assert_eq!(super::backlog_delay(0), super::BACKLOG_DELAY_MIN, "a pass that walked nothing still waits");
        assert_eq!(super::backlog_delay(u64::MAX), super::BACKLOG_DELAY_MAX);
    }

    use super::*;
    use std::fs;

    #[test]
    fn cp_takes_large_and_sparse_files_and_leaves_the_rest_to_rsync() {
        let (m, g) = (1u64 << 20, 1u64 << 30);
        assert!(cp_wanted(60 * g, 7 * g), "a VM disk with holes");
        assert!(cp_wanted(2 * g, 2 * g), "a large file with none");
        assert!(cp_wanted(200 * m, m), "a small file that is mostly holes");
        assert!(!cp_wanted(500 * m, 500 * m), "an ordinary file");
        assert!(!cp_wanted(100 * m, 60 * m), "holes too small to matter");
        assert!(!cp_wanted(4096, 8192), "more blocks than length");
    }

    /// A `cp` a restart left running is ours to stop; any other `cp` is not.
    #[test]
    fn a_leftover_sparse_copy_is_stopped_and_another_cp_is_not() {
        let t = tempfile::tempdir().unwrap();
        let dest = t.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        // `cp` from a fifo nobody writes to stays running.
        let fifo = t.path().join("fifo");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let start = |to: PathBuf| Command::new("cp").arg(&fifo).arg(to).spawn().unwrap();
        let (mut ours, mut other) = (start(dest.join(format!(".datadisk{SPARSE_TMP}1"))), start(t.path().join("elsewhere")));
        let d = dest.to_string_lossy().to_string();
        assert_eq!(stop_orphan_rsync(other.id(), &d), Ok(false));
        assert!(other.try_wait().unwrap().is_none(), "the other cp still runs");
        assert_eq!(stop_orphan_rsync(ours.id(), &d), Ok(true));
        let _ = other.kill();
        let _ = (other.wait(), ours.wait());
    }

    /// 6.8G of data in a 60G disk file was copied as 60G. Both directions keep
    /// the holes, and rsync's own check agrees the copy is exact.
    #[test]
    fn a_sparse_file_is_moved_with_its_holes_both_ways() {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::unix::fs::MetadataExt;
        let t = tempfile::tempdir().unwrap();
        let (src, dest, back) = (t.path().join("src"), t.path().join("dest"), t.path().join("back"));
        std::fs::create_dir_all(src.join("vm")).unwrap();
        let disk = src.join("vm/datadisk");
        let mut f = std::fs::File::create(&disk).unwrap();
        f.write_all(&[b'a'; 4096]).unwrap();
        f.seek(SeekFrom::Start(200 << 20)).unwrap();
        f.write_all(&[b'b'; 4096]).unwrap();
        drop(f);
        std::fs::write(src.join("plain"), "x").unwrap();
        let on_disk = |p: &Path| std::fs::metadata(p).unwrap().blocks() * 512;
        assert!(on_disk(&disk) < 8 << 20, "this filesystem keeps no holes, so the test proves nothing");

        copy_verified(&src, &dest).unwrap();
        copy_verified(&dest, &back).unwrap();
        for root in [&dest, &back] {
            let p = root.join("vm/datadisk");
            assert!(on_disk(&p) < 8 << 20, "{} takes {} bytes on disk", p.display(), on_disk(&p));
            assert_eq!(std::fs::read(&p).unwrap(), std::fs::read(&disk).unwrap());
            assert_eq!(std::fs::read_dir(root.join("vm")).unwrap().count(), 1, "no temporary copy is left");
            assert_eq!(std::fs::read_to_string(root.join("plain")).unwrap(), "x");
        }
        assert_eq!(copy_large_files(&src, &dest, false), 0, "a copy already there is not made again");

        // `only_newer` never replaces a file changed since on the other side.
        std::fs::write(dest.join("vm/datadisk"), "newer").unwrap();
        assert_eq!(copy_large_files(&src, &dest, true), 0);
        assert_eq!(std::fs::read_to_string(dest.join("vm/datadisk")).unwrap(), "newer");
    }

    /// The 2026-12-23 folder: old tmux sockets, and a destination path too long
    /// to make one at. Everything else must arrive and the check must agree.
    #[test]
    fn a_folder_with_dead_sockets_still_moves() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("s");
        std::fs::create_dir_all(src.join("tmux")).unwrap();
        drop(std::os::unix::net::UnixListener::bind(src.join("tmux/default")).unwrap());
        std::fs::write(src.join("tmux/kept"), "x").unwrap();
        let dest = t.path().join("d".repeat(120));
        copy_verified(&src, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("tmux/kept")).unwrap(), "x");
        assert!(!dest.join("tmux/default").exists(), "a socket is not data");
        std::fs::write(src.join("tmux/late"), "y").unwrap();
        assert!(differs(&src, &dest).unwrap(), "a file it lacks is still a difference");
    }

    fn tree(root: &Path) {
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/b/data.bin"), vec![7u8; 4096]).unwrap();
        fs::write(root.join("top.txt"), "hello").unwrap();
        fs::hard_link(root.join("top.txt"), root.join("a/hard.txt")).unwrap();
    }

    fn op(kind: Kind, phase: Phase, dest: &Path) -> Op {
        Op { kind, phase, dest: dest.to_string_lossy().to_string(), manual: true, requested_by: "test".into(), started_at: 0, attempts: 0, rsync_pid: None }
    }

    fn folder(src: &Path, dest: Option<&Path>) -> Folder {
        Folder {
            path: src.to_string_lossy().to_string(),
            idle_days: 14,
            promote_on_use: true,
            added_at: 0,
            dest: dest.map(|d| d.to_string_lossy().to_string()),
            demoted_at: None,
            baseline_used: None,
            op: None,
            stats: None,
            last_refusal: None,
            last_move: None,
            last_error: None,
            read_days: Vec::new(),
            promoted_at: None,
            each_subfolder: false,
            parent: None,
            orphaned_at: None,
            own_idle_days: false,
            place: None,
        }
    }

    fn ctx(now: i64) -> PolicyCtx {
        PolicyCtx { now, pressure: false, critical: false, recall_read_days: 3, residency_s: 24 * 3600, scheduled: false }
    }

    fn stats(now: i64, last_used: i64, newest_write: i64) -> Stats {
        Stats { bytes: 1, files: 10, last_used, measured_at: now, complete: true, newest_write, touched: 0, shared_bytes: 0, escapes: None }
    }

    #[test]
    fn a_drive_that_never_answers_is_not_called_a_permission() {
        let root = Path::new("/Volumes/Bulk/amux/tier");
        let hung = super::cold_blocked_note(root, "a read did not return within 10s");
        assert!(hung.contains("not answering") && !hung.contains("Full Disk Access"), "{hung}");
        assert!(super::cold_blocked_note(root, "an earlier read has not returned").contains("unplug"));
        assert!(super::cold_blocked_note(root, "Operation not permitted (os error 1)").contains("Full Disk Access"));
        // The status fields split the same way: a refusal is never reported as a drive that is not answering.
        assert!(super::cold_read_hung("a read did not return within 10s"));
        assert!(super::cold_read_hung("Interrupted system call (os error 4)"), "open() on that drive ends this way too");
        assert!(!super::cold_read_hung("Operation not permitted (os error 1)"));
    }

    #[test]
    fn to_hdd_then_back_round_trips_contents_and_hard_links() {
        let mac = tempfile::tempdir().unwrap();
        let cold = tempfile::tempdir().unwrap();
        let src = mac.path().join("proj/data");
        tree(&src);
        let dest = dest_for(cold.path(), &src);
        let phases = std::cell::RefCell::new(Vec::new());
        run_op(src.to_str().unwrap(), &op(Kind::ToHdd, Phase::Queued, &dest), &|p| phases.borrow_mut().push(p)).unwrap();
        assert_eq!(*phases.borrow(), vec![Phase::Copy, Phase::Swap, Phase::Cleanup]);
        assert!(fs::symlink_metadata(&src).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&src).unwrap(), dest);
        assert_eq!(fs::read_to_string(src.join("top.txt")).unwrap(), "hello");
        assert_eq!(fs::metadata(dest.join("a/hard.txt")).unwrap().nlink(), 2, "hard links survive the copy");
        assert!(!sibling(&src, OLD).exists());
        assert_eq!(location(&folder(&src, Some(&dest))), "hdd");

        run_op(src.to_str().unwrap(), &op(Kind::ToMac, Phase::Queued, &dest), &|_| {}).unwrap();
        let m = fs::symlink_metadata(&src).unwrap();
        assert!(m.is_dir() && !m.file_type().is_symlink());
        assert_eq!(fs::read(src.join("a/b/data.bin")).unwrap(), vec![7u8; 4096]);
        assert!(!dest.exists(), "the cold copy is removed after it comes back");
        assert!(!sibling(&src, LINK).exists() && !sibling(&src, NEW).exists());
        assert_eq!(location(&folder(&src, None)), "mac");
    }

    #[test]
    fn to_hdd_resumes_after_a_crash_between_rename_and_symlink() {
        let mac = tempfile::tempdir().unwrap();
        let cold = tempfile::tempdir().unwrap();
        let src = mac.path().join("d");
        tree(&src);
        let dest = dest_for(cold.path(), &src);
        copy_verified(&src, &dest).unwrap();
        // The crash: source renamed aside, no link yet, journal still says Swap.
        fs::rename(&src, sibling(&src, OLD)).unwrap();
        run_op(src.to_str().unwrap(), &op(Kind::ToHdd, Phase::Swap, &dest), &|_| {}).unwrap();
        assert_eq!(fs::read_link(&src).unwrap(), dest);
        assert!(!sibling(&src, OLD).exists());
        assert_eq!(fs::read_to_string(src.join("top.txt")).unwrap(), "hello");
    }

    #[test]
    fn to_hdd_final_merge_keeps_writes_made_through_the_link_mid_swap() {
        let mac = tempfile::tempdir().unwrap();
        let cold = tempfile::tempdir().unwrap();
        let src = mac.path().join("d");
        tree(&src);
        let dest = dest_for(cold.path(), &src);
        copy_verified(&src, &dest).unwrap();
        // The crash: renamed aside and linked, final merge not yet run. Meanwhile
        // a writer used the folder through the link: a new file, and a newer
        // version of an existing one.
        let old = sibling(&src, OLD);
        fs::rename(&src, &old).unwrap();
        symlink(&dest, &src).unwrap();
        fs::write(src.join("new.txt"), "written after the move").unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        fs::write(src.join("top.txt"), "edited after the move").unwrap();
        run_op(src.to_str().unwrap(), &op(Kind::ToHdd, Phase::Swap, &dest), &|_| {}).unwrap();
        assert_eq!(fs::read_to_string(dest.join("new.txt")).unwrap(), "written after the move");
        assert_eq!(fs::read_to_string(dest.join("top.txt")).unwrap(), "edited after the move");
        assert!(!old.exists());
        // And a replay after completion changes nothing.
        run_op(src.to_str().unwrap(), &op(Kind::ToHdd, Phase::Swap, &dest), &|_| {}).unwrap();
        assert_eq!(fs::read_to_string(dest.join("top.txt")).unwrap(), "edited after the move");
    }

    #[test]
    fn to_mac_resumes_after_a_crash_between_the_two_renames() {
        let mac = tempfile::tempdir().unwrap();
        let cold = tempfile::tempdir().unwrap();
        let src = mac.path().join("d");
        tree(&src);
        let dest = dest_for(cold.path(), &src);
        run_op(src.to_str().unwrap(), &op(Kind::ToHdd, Phase::Queued, &dest), &|_| {}).unwrap();
        let new = sibling(&src, NEW);
        copy_verified(&dest, &new).unwrap();
        // The crash: link renamed aside, new copy not yet in place.
        fs::rename(&src, sibling(&src, LINK)).unwrap();
        run_op(src.to_str().unwrap(), &op(Kind::ToMac, Phase::Swap, &dest), &|_| {}).unwrap();
        assert!(!fs::symlink_metadata(&src).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(src.join("top.txt")).unwrap(), "hello");
        assert!(!dest.exists() && !sibling(&src, LINK).exists());
    }

    #[test]
    fn a_missing_source_with_no_kept_copy_is_an_error_not_a_success() {
        let mac = tempfile::tempdir().unwrap();
        let cold = tempfile::tempdir().unwrap();
        let src = mac.path().join("never-existed");
        let dest = dest_for(cold.path(), &src);
        let e = run_op(src.to_str().unwrap(), &op(Kind::ToHdd, Phase::Queued, &dest), &|_| {}).unwrap_err();
        assert!(e.contains("not a folder"), "{e}");
    }

    #[test]
    fn recency_moves_an_idle_folder_out_and_a_partial_count_never_does() {
        let mac = tempfile::tempdir().unwrap();
        let src = mac.path().join("d");
        tree(&src);
        let now = now_secs();
        let mut f = folder(&src, None);
        f.stats = Some(stats(now, now - 20 * 86_400, now - 20 * 86_400));
        assert_eq!(policy(&f, &ctx(now)), Some(Kind::ToHdd));
        f.stats.as_mut().unwrap().complete = false;
        assert_eq!(policy(&f, &ctx(now)), None, "a partial walk never moves a folder");
        f.stats = Some(stats(now, now - 86_400, now - 86_400));
        assert_eq!(policy(&f, &ctx(now)), None, "used yesterday, idle limit 14 days");
    }

    #[test]
    fn a_folder_a_schedule_uses_is_found_and_stays() {
        let home = Path::new("/Users/x");
        let t = "/Users/x/.amux/tmp";
        let used = Ok(schedule_use(
            [
                ("S1", "PATH=/usr/bin:/bin REPO=/Users/x/Dev/m /bin/bash /Users/x/.amux/tmp/a/bin/tick.sh"),
                ("S2", "Run: python3 ~/.amux/tmp/b/emb/recheck.py 28. Then read $HOME/.amux/tmp/c/notes."),
                ("S3", "see `/Users/x/.amux/tmp/d/goals/ORDER-<lane>.md`, /Volumes/Bulk/z"),
            ],
            home,
        ));
        for (dir, id) in [("a/bin", "S1"), ("a", "S1"), ("b/emb", "S2"), ("c/notes", "S2"), ("d/goals", "S3")] {
            let (class, why) = schedule_refusal(&format!("{t}/{dir}"), &used).unwrap_or_else(|| panic!("{dir} must stay"));
            assert_eq!(class, "scheduled");
            assert!(why.contains(id), "{dir}: {why}");
        }
        for dir in ["a/bin2", "a/data", "b/em", "e"] {
            assert_eq!(schedule_refusal(&format!("{t}/{dir}"), &used), None, "{dir} is used by no schedule");
        }
        assert!(schedule_refusal("/Users/x/q", &Err("locked".into())).is_some(), "an unread list moves nothing out");
    }

    #[test]
    fn a_cold_folder_a_schedule_uses_comes_back() {
        let d = tempfile::tempdir().unwrap();
        let (src, dest) = (d.path().join("src"), d.path().join("cold"));
        tree(&dest);
        std::os::unix::fs::symlink(&dest, &src).unwrap();
        let now = now_secs();
        let mut f = folder(&src, Some(&dest));
        f.baseline_used = Some(now - 90 * 86_400);
        f.stats = Some(stats(now, now - 90 * 86_400, now - 90 * 86_400));
        let mut c = ctx(now);
        assert_eq!(policy(&f, &c), None, "unused and unscheduled: it stays cold");
        c.scheduled = true;
        assert_eq!(policy(&f, &c), Some(Kind::ToMac));
        f.promote_on_use = false;
        assert_eq!(policy(&f, &c), None, "the owner pinned it to the cold drive");
    }

    #[test]
    fn low_disk_moves_cold_folders_out_sooner_but_not_fresh_ones() {
        let mac = tempfile::tempdir().unwrap();
        let src = mac.path().join("d");
        tree(&src);
        let now = now_secs();
        let mut f = folder(&src, None);
        f.stats = Some(stats(now, now - 5 * 86_400, now - 5 * 86_400));
        let mut c = ctx(now);
        assert_eq!(policy(&f, &c), None, "5 idle days is under the 14-day limit");
        c.pressure = true;
        assert_eq!(policy(&f, &c), Some(Kind::ToHdd), "under pressure the limit is a quarter: 3.5 days");
        f.stats = Some(stats(now, now - 3600, now - 3600));
        assert_eq!(policy(&f, &c), None, "pressure never takes a folder used within a day");
    }

    #[test]
    fn at_the_critical_level_a_folder_idle_for_hours_moves_and_the_gate_agrees() {
        let mac = tempfile::tempdir().unwrap();
        let src = mac.path().join("d");
        tree(&src);
        let now = now_secs();
        let mut f = folder(&src, None);
        f.stats = Some(stats(now, now - 7 * 3600, now - 7 * 3600));
        let mut c = PolicyCtx { pressure: true, ..ctx(now) };
        assert_eq!(policy(&f, &c), None, "7 hours is not idle when space is merely low");
        c.critical = true;
        assert_eq!(policy(&f, &c), Some(Kind::ToHdd));
        f.stats = Some(stats(now, now - 3600, now - 3600));
        assert_eq!(policy(&f, &c), None, "in use within the hour stays, however full the disk");
        assert_eq!(idle_limit_s(3, false, false), 3 * 86_400);
        assert_eq!(idle_limit_s(3, true, false), 86_400);
        assert_eq!(idle_limit_s(3, true, true), CRITICAL_IDLE_S);
    }

    #[test]
    fn a_relative_link_out_of_the_folder_keeps_it_on_the_mac() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("wt");
        fs::create_dir_all(src.join("a/b")).unwrap();
        symlink("../../a/b", src.join("a/b/inside")).unwrap();
        symlink("/usr/bin/true", src.join("absolute")).unwrap();
        fs::write(src.join(".git"), "gitdir: /repo/.git/worktrees/wt\n").unwrap();
        assert_eq!(measure(&src, MEASURE_BUDGET).escapes, None);
        symlink("../../../node_modules", src.join("a/b/out")).unwrap();
        let st = measure(&src, MEASURE_BUDGET);
        assert!(st.escapes.as_deref().is_some_and(|l| l.ends_with("a/b/out")), "{:?}", st.escapes);
        assert_eq!(escape_refusal(Some(&st)).unwrap().0, "link_leads_out");
        fs::remove_file(src.join("a/b/out")).unwrap();
        fs::write(src.join(".git"), "gitdir: ../.git/worktrees/wt\n").unwrap();
        assert!(measure(&src, MEASURE_BUDGET).escapes.is_some(), "a relative gitdir breaks the checkout the same way");
    }

    #[test]
    fn a_folder_a_worker_starts_in_stays_where_its_conversation_is() {
        let homes = vec![(PathBuf::from("/r/.worktrees/lane/sub"), "lane".to_string())];
        assert_eq!(worker_home_refusal(Path::new("/r/.worktrees/lane"), &homes).unwrap().0, "worker_home");
        assert!(worker_home_refusal(Path::new("/r/.worktrees/lane2"), &homes).is_none());
    }

    #[test]
    fn a_place_watches_every_match_as_it_appears_and_lets_go_when_turned_off() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path();
        for p in ["Dev/a/.worktrees/one", "Dev/b/.worktrees/two", "Dev/.hidden/.worktrees/x", "Dev/plain"] {
            fs::create_dir_all(home.join(p)).unwrap();
        }
        let mut c = Config { cold_root: "/Volumes/Bulk/amux/tier".into(), folders: Vec::new(), ..Config::default() };
        c.places = vec![Place { pattern: "~/Dev/*/.worktrees".into(), idle_days: 3, on: true, files: false }];
        assert_eq!(discover_places(&mut c, home).0, 2);
        assert_eq!(discover(&mut c), (2, 0));
        assert_eq!(discover_places(&mut c, home).0, 0, "idempotent");
        fs::create_dir_all(home.join("Dev/new/.worktrees/w")).unwrap();
        assert_eq!(discover_places(&mut c, home).0, 1, "a new repo is covered without anyone adding it");
        discover(&mut c);
        assert!(c.folders.iter().filter(|f| f.parent.is_some()).all(|f| f.idle_days == 3));
        // Turned off while one is mid-move: that root waits, the rest go.
        let i = c.folders.iter().position(|f| f.path.ends_with("/one")).unwrap();
        c.folders[i].op = Some(op(Kind::ToHdd, Phase::Copy, Path::new("/x")));
        c.places[0].on = false;
        discover_places(&mut c, home);
        assert_eq!(c.folders.len(), 2, "{:?}", c.folders.iter().map(|f| &f.path).collect::<Vec<_>>());
        c.folders[1].op = None;
        discover_places(&mut c, home);
        assert!(c.folders.is_empty());
        assert!(home.join("Dev/a/.worktrees/one").is_dir(), "files stay where they are");
    }

    #[test]
    fn a_place_keeps_a_folder_already_watched_below_it_and_refuses_a_huge_one() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path();
        fs::create_dir_all(home.join(".amux/restore/by-hand")).unwrap();
        fs::create_dir_all(home.join(".amux/restore/new")).unwrap();
        let mut c = Config { cold_root: "/Volumes/Bulk/t".into(), folders: vec![folder(&home.join(".amux/restore/by-hand"), None)], ..Config::default() };
        c.places = vec![Place { pattern: "~/.amux/restore".into(), idle_days: 7, on: true, files: false }, Place { pattern: "~/.claude/projects".into(), idle_days: 7, on: true, files: false }];
        for i in 0..=MAX_SUBFOLDERS {
            fs::create_dir_all(home.join(format!(".claude/projects/{i}"))).unwrap();
        }
        let (n, notes) = discover_places(&mut c, home);
        assert_eq!(n, 1);
        assert!(notes.len() == 1 && notes[0].contains("not watched"), "{notes:?}");
        assert_eq!(discover(&mut c), (1, 0));
        assert_eq!(c.folders.iter().find(|f| f.path.ends_with("by-hand")).unwrap().idle_days, 14, "its own rule stands");
    }

    #[test]
    fn a_place_too_wide_or_malformed_is_refused() {
        for bad in ["~/*", "~/Dev", "~/*/x", "relative/x", "~/Dev/wt-*/x", "~/Dev/../x", "/Volumes/Bulk/x"] {
            assert!(check_place(bad).is_err(), "{bad}");
        }
        assert_eq!(check_place(" ~/Dev/*/.worktrees/ ").unwrap(), "~/Dev/*/.worktrees");
        for p in known_places() {
            assert_eq!(check_place(&p.pattern).as_ref(), Ok(&p.pattern));
        }
        let twice = vec![Place { pattern: "~/a/b".into(), idle_days: 1, on: true, files: false }; 2];
        assert!(check_places(twice).unwrap_err().contains("twice"));
    }

    #[test]
    fn a_built_in_place_added_later_is_offered_once_and_never_becomes_folder_roots() {
        let mut c: Config = serde_json::from_str(r#"{"places":[{"pattern":"~/Dev/*/.worktrees"}]}"#).unwrap();
        assert_eq!(c.places_rev, 0);
        offer_new_places(&mut c, known_places());
        assert_eq!(c.places.iter().map(|p| (p.pattern.as_str(), p.files)).collect::<Vec<_>>(), [("~/Dev/*/.worktrees", false), ("~/.claude/projects", true)],
            "only what is new, and a place a person removed earlier stays removed");
        c.places.pop();
        offer_new_places(&mut c, known_places());
        assert_eq!(c.places.len(), 1, "removed by a person: not offered again");
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join(".claude/projects/p")).unwrap();
        c.cold_root = "/Volumes/Bulk/t".into();
        c.places = known_places().into_iter().filter(|p| p.files).collect();
        assert_eq!(discover_places(&mut c, d.path()), (0, vec![]));
        c.files.insert("~/.claude/projects".into(), files::FilesReport { on_mac: 5, on_drive: 7, ..Default::default() });
        assert_eq!(coverage(&[], 100, 1000).with_files(&c), Coverage { used: 900, on_mac: 5, on_drive: 7 });
    }

    #[test]
    fn coverage_counts_each_folder_once_and_by_where_it_is() {
        let mut root = folder(Path::new("/r"), None);
        root.each_subfolder = true;
        root.stats = Some(stats(0, 0, 0));
        let (mut a, mut b) = (folder(Path::new("/r/a"), None), folder(Path::new("/r/b"), Some(Path::new("/Volumes/B/b"))));
        a.stats = Some(Stats { bytes: 30, ..stats(0, 0, 0) });
        b.stats = Some(Stats { bytes: 500, ..stats(0, 0, 0) });
        assert_eq!(coverage(&[root, a, b], 100, 1000), Coverage { used: 900, on_mac: 30, on_drive: 500 });
    }

    #[test]
    fn a_folder_that_just_came_back_stays_for_its_residency() {
        let mac = tempfile::tempdir().unwrap();
        let src = mac.path().join("d");
        tree(&src);
        let now = now_secs();
        let mut f = folder(&src, None);
        f.stats = Some(stats(now, now - 20 * 86_400, now - 20 * 86_400));
        f.promoted_at = Some(now - 3600);
        assert_eq!(policy(&f, &ctx(now)), None, "came back an hour ago");
        f.promoted_at = Some(now - 25 * 3600);
        assert_eq!(policy(&f, &ctx(now)), Some(Kind::ToHdd));
    }

    /// Asked through a real tmux server of the test's own.
    #[test]
    fn a_drive_the_workers_cannot_read_is_told_from_one_they_can() {
        let Ok(v) = Command::new("tmux").arg("-V").output() else {
            eprintln!("tmux is not installed; nothing was checked");
            return;
        };
        // A socket path has about 100 bytes.
        let t = tempfile::Builder::new().prefix("tp").tempdir_in("/tmp").unwrap();
        let sock = t.path().join("s").to_string_lossy().to_string();
        let at = ["-S", sock.as_str(), "-f", "/dev/null"];
        // rmux has no server to be missing: it asks in a terminal of its own.
        let unasked = if String::from_utf8_lossy(&v.stdout).contains("rmux") { Some(true) } else { None };
        assert_eq!(workers_can_read(&at, t.path()), unasked, "with no terminal open");
        assert!(Command::new("tmux").env_remove("TMUX").args(at).args(["new-session", "-d", "sleep 60"]).status().unwrap().success());
        let open = t.path().join("it's open");
        std::fs::create_dir(&open).unwrap();
        let (yes, no) = (workers_can_read(&at, &open), workers_can_read(&at, &t.path().join("refused")));
        let _ = Command::new("tmux").args(at).arg("kill-server").status();
        assert_eq!((yes, no), (Some(true), Some(false)));
        assert!(cut_off_refusal(no).is_some_and(|(c, _)| c == "workers_cannot_read"));
        assert!(cut_off_refusal(yes).is_none() && cut_off_refusal(None).is_none());
    }

    #[test]
    fn a_large_folder_is_not_recalled_onto_a_short_disk() {
        let mut f = folder(Path::new("/x"), None);
        f.stats = None;
        assert_eq!(recall_refusal(&f, 0), None, "an unmeasured folder is the gate's to judge");
        let mut st = stats(0, 0, 0);
        st.bytes = 84 << 30;
        f.stats = Some(st.clone());
        let (class, why) = recall_refusal(&f, 189 << 30).expect("84 GB onto 189 GB free");
        assert!(class == "low_disk" && why.contains("GB free"), "{why}");
        st.bytes = 2 << 30;
        f.stats = Some(st);
        assert_eq!(recall_refusal(&f, 189 << 30), None, "a small one still comes back");
    }

    #[test]
    fn a_write_on_the_cold_drive_recalls_at_once() {
        let mac = tempfile::tempdir().unwrap();
        let cold = tempfile::tempdir().unwrap();
        let src = mac.path().join("d");
        tree(&src);
        let dest = dest_for(cold.path(), &src);
        run_op(src.to_str().unwrap(), &op(Kind::ToHdd, Phase::Queued, &dest), &|_| {}).unwrap();
        let now = now_secs();
        let mut g = folder(&src, Some(&dest));
        g.baseline_used = Some(now - 100);
        g.stats = Some(stats(now, now - 100, now - 100));
        assert_eq!(policy(&g, &ctx(now)), None, "nothing since the move");
        g.stats.as_mut().unwrap().newest_write = now - 100 + USE_GRACE_S + 1;
        assert_eq!(policy(&g, &ctx(now)), Some(Kind::ToMac));
        g.promote_on_use = false;
        assert_eq!(policy(&g, &ctx(now)), None);
    }

    #[test]
    fn reads_recall_only_after_enough_separate_days_and_scans_never_count() {
        let mac = tempfile::tempdir().unwrap();
        let cold = tempfile::tempdir().unwrap();
        let src = mac.path().join("d");
        tree(&src);
        let dest = dest_for(cold.path(), &src);
        run_op(src.to_str().unwrap(), &op(Kind::ToHdd, Phase::Queued, &dest), &|_| {}).unwrap();
        let day = 86_400;
        let t0 = now_secs() - 10 * day;
        let mut g = folder(&src, Some(&dest));
        g.baseline_used = Some(t0);
        let mut st = stats(t0, t0, t0);
        // The nightly backup reads every file, three nights running: a scan each time.
        for n in 1..=3 {
            st.touched = 10;
            assert_eq!(observe_reads(&mut g, &st, t0 + n * day), Some("scan"));
        }
        assert!(g.read_days.is_empty(), "scans record no read days");
        // A person reads two files on one day: one read day, twice over.
        st.touched = 2;
        assert_eq!(observe_reads(&mut g, &st, t0 + 4 * day), Some("read"));
        assert_eq!(observe_reads(&mut g, &st, t0 + 4 * day + 60), Some("read"));
        g.stats = Some(st.clone());
        assert_eq!(policy(&g, &ctx(t0 + 4 * day)), None, "one day of reads is not a habit");
        observe_reads(&mut g, &st, t0 + 5 * day);
        assert_eq!(policy(&g, &ctx(t0 + 5 * day)), None, "two days, the threshold is three");
        observe_reads(&mut g, &st, t0 + 6 * day);
        assert_eq!(policy(&g, &ctx(t0 + 6 * day)), Some(Kind::ToMac), "reads on three days within a week");
        // Old read days age out of the window.
        assert_eq!(policy(&g, &ctx(t0 + 20 * day)), None, "those reads are two weeks old");
        st.touched = 0;
        assert_eq!(observe_reads(&mut g, &st, t0 + 21 * day), None);
    }

    #[test]
    fn editing_a_root_changes_every_subfolder_and_keeps_their_state() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("work");
        for n in ["a", "b"] {
            fs::create_dir_all(root.join(n)).unwrap();
        }
        let mut c = Config::default();
        let mut r = folder(&root, None);
        r.each_subfolder = true;
        c.folders.push(r);
        let other = d.path().join("other");
        c.folders.push(folder(&other, None));
        discover(&mut c);
        let a = root.join("a").to_string_lossy().to_string();
        let i = c.folders.iter().position(|f| f.path == a).unwrap();
        c.folders[i].read_days = vec![5, 6];
        let rp = root.to_string_lossy().to_string();
        assert_eq!(apply_edit(&mut c, &rp, Some(1), None), Ok(3), "the root and both subfolders");
        assert!(c.folders.iter().filter(|f| f.path.starts_with(&rp)).all(|f| f.idle_days == 1));
        assert_eq!(c.folders.iter().find(|f| f.path == a).unwrap().read_days, vec![5, 6], "history survives an edit");
        assert_eq!(c.folders.iter().find(|f| f.path == other.to_string_lossy()).unwrap().idle_days, 14, "another folder is untouched");
        assert_eq!(apply_edit(&mut c, &a, Some(3650), None), Ok(1), "a subfolder takes its own limit");
        assert_eq!(apply_edit(&mut c, &a, None, Some(false)).unwrap_err().0, StatusCode::CONFLICT, "recall follows the root");
        assert_eq!(apply_edit(&mut c, &rp, Some(2), None), Ok(2), "the count leaves out the subfolder it skipped");
        assert_eq!(c.folders.iter().find(|f| f.path == a).unwrap().idle_days, 3650, "a root edit keeps a subfolder's own limit");
        assert_eq!(c.folders.iter().find(|f| f.path.ends_with("/b")).unwrap().idle_days, 2, "and still reaches the rest");
        // A limit of its own that happens to equal the root's is still its own.
        assert_eq!(apply_edit(&mut c, &a, Some(2), None), Ok(1));
        apply_edit(&mut c, &rp, Some(9), None).unwrap();
        assert_eq!(c.folders.iter().find(|f| f.path == a).unwrap().idle_days, 2, "an own limit equal to the root's survives a root edit");
        assert_eq!(apply_edit(&mut c, "/nope", Some(3), None).unwrap_err().0, StatusCode::NOT_FOUND);
    }

    #[test]
    fn a_repeated_refusal_warns_once() {
        let prev = note("live_scratch_recent", "used recently");
        assert!(refusal_is_new(None, "live_scratch_recent", false), "first refusal warns");
        assert!(!refusal_is_new(Some(&prev), "live_scratch_recent", false), "same reason again is quiet");
        assert!(refusal_is_new(Some(&prev), "in_use", false), "a new reason warns");
        assert!(refusal_is_new(Some(&prev), "live_scratch_recent", true), "a person asking always hears why");
    }

    #[test]
    fn a_lasting_refusal_is_not_checked_again_until_its_hold_ends() {
        let now = 1_000_000;
        let refused = |class: &str, ago: i64| {
            let mut f = folder(Path::new("/w/a"), None);
            f.last_refusal = Some(Note { at: now - ago, class: class.into(), text: String::new() });
            f
        };
        let mut f = refused("git_tracked", 3600);
        assert!(refusal_holds(&f, false, now), "tracked files an hour ago are tracked files now");
        assert!(!refusal_holds(&f, true, now), "a person asking always gets a real check");
        f.op = Some(op(Kind::ToHdd, Phase::Queued, Path::new("/c/a")));
        assert!(!refusal_holds(&f, false, now), "so does a queued click");
        f.op = None;
        f.dest = Some("/c/a".into());
        assert!(!refusal_holds(&f, false, now), "a cold folder's reads are still counted");
        assert!(!refusal_holds(&refused("git_tracked", 6 * 3600), false, now), "the hold ends");
        assert!(refusal_holds(&refused("in_use", 1799), false, now));
        assert!(!refusal_holds(&refused("in_use", 1800), false, now), "busy is asked again within the hour");
        for class in ["no_space", "unmeasured", "drive_unavailable", "copy_abandoned", "scheduled", "never_heard_of"] {
            assert!(!refusal_holds(&refused(class, 1), false, now), "{class} can clear at any moment");
        }
        assert!(!refusal_holds(&refused("git_tracked", -60), false, now), "a clock that went back holds nothing");
        assert!(!refusal_holds(&folder(Path::new("/w/a"), None), false, now), "never refused");
    }

    #[test]
    fn a_ticks_results_are_saved_in_one_write_and_an_unchanged_state_in_none() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("tiering.json");
        update_at(&file, |c| {
            for i in 0..300 {
                c.folders.push(folder(Path::new(&format!("/w/{i}")), None));
            }
        })
        .unwrap();
        // Every save renames a new file into place, so the inode counts them
        // for THIS file; the process-wide counter is shared with other tests.
        let inode = || fs::metadata(&file).unwrap().ino();
        let first = inode();
        update_at(&file, |_| ()).unwrap();
        assert_eq!(inode(), first, "no change, no write");

        let mut held = Pending::default();
        for i in 0..300 {
            held.entry(&format!("/w/{i}")).refusal = Some(note("git_tracked", "tracked"));
        }
        held.entry("/w/7").stats = Some((stats(9, 5, 5), vec![3]));
        held.entry("/w/deleted-meanwhile").refusal = Some(note("in_use", "gone"));
        assert_eq!(inode(), first, "nothing is written while results are held");
        // A click that lands while they are held.
        update_at(&file, |c| c.folders[7].op = Some(op(Kind::ToHdd, Phase::Queued, Path::new("/c/7")))).unwrap();
        let clicked = inode();
        held.flush(&file);
        assert_ne!(inode(), clicked);
        let (c, _) = load_at(&file).unwrap();
        assert_eq!(c.folders.len(), 300);
        assert!(c.folders.iter().all(|f| f.last_refusal.as_ref().is_some_and(|n| n.class == "git_tracked")), "every result was saved");
        assert_eq!(c.folders[7].stats.as_ref().unwrap().last_used, 5);
        assert_eq!(c.folders[7].read_days, vec![3]);
        assert!(c.folders[7].op.is_some(), "the click survived the save");
        let done = inode();
        held.flush(&file);
        assert_eq!(inode(), done, "a second flush has nothing to write");
    }

    #[test]
    fn a_root_discovers_new_subfolders_and_drops_deleted_ones() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("runs");
        for n in ["r1", "r2", ".hidden", "r3.amux-tier-new"] {
            fs::create_dir_all(root.join(n)).unwrap();
        }
        fs::write(root.join("notes.txt"), "a file, not a unit").unwrap();
        let mut c = Config::default();
        let mut r = folder(&root, None);
        r.each_subfolder = true;
        r.idle_days = 30;
        c.folders.push(r);
        assert_eq!(discover(&mut c), (2, 0));
        let kids: Vec<_> = c.folders.iter().filter(|f| f.parent.is_some()).map(|f| f.path.clone()).collect();
        assert_eq!(kids.len(), 2, "{kids:?}");
        assert!(c.folders.iter().filter(|f| f.parent.is_some()).all(|f| f.idle_days == 30), "children inherit the root's limit");
        assert_eq!(discover(&mut c), (0, 0), "idempotent");
        fs::create_dir(root.join("r4")).unwrap();
        fs::remove_dir(root.join("r1")).unwrap();
        assert_eq!(discover(&mut c), (1, 1));
        assert!(c.folders.iter().any(|f| f.path.ends_with("/r4")));
        assert!(!c.folders.iter().any(|f| f.path.ends_with("/r1")));
    }

    #[test]
    fn every_workers_scratch_becomes_a_root_unless_already_covered() {
        let d = tempfile::tempdir().unwrap();
        let scratch = d.path().join("tmp");
        for n in ["new-worker", "hand-added", "has-watched-child/work", ".hidden", "w.amux-tier-new"] {
            fs::create_dir_all(scratch.join(n)).unwrap();
        }
        fs::write(scratch.join("stray.log"), "a file").unwrap();
        let mut c = Config { cold_root: "/Volumes/Bulk/amux/tier".into(), ..Config::default() };
        c.folders.push(folder(&scratch.join("hand-added"), None));
        c.folders.push(folder(&scratch.join("has-watched-child/work"), None));
        assert_eq!(discover_scratch(&mut c, &scratch), 1);
        let added = c.folders.last().unwrap();
        assert!(added.path.ends_with("/new-worker"), "{}", added.path);
        assert!(added.each_subfolder && added.parent.is_none() && added.idle_days == SCRATCH_IDLE_DAYS);
        assert_eq!(discover_scratch(&mut c, &scratch), 0, "idempotent");
        fs::create_dir(scratch.join("later")).unwrap();
        c.watch_scratch = false;
        assert_eq!(discover_scratch(&mut c, &scratch), 0, "switched off");
        c.watch_scratch = true;
        c.cold_root.clear();
        assert_eq!(discover_scratch(&mut c, &scratch), 0, "no cold drive chosen");
    }

    #[test]
    fn a_child_on_the_cold_drive_is_kept_even_when_its_link_is_unreachable() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("runs");
        fs::create_dir_all(root.join("r1")).unwrap();
        let mut c = Config::default();
        let mut r = folder(&root, None);
        r.each_subfolder = true;
        c.folders.push(r);
        discover(&mut c);
        // r1 moved to a drive that is now unplugged: no folder on disk, dest set.
        let k = c.folders.iter_mut().find(|f| f.path.ends_with("/r1")).unwrap();
        k.dest = Some("/Volumes/gone/r1".into());
        fs::remove_dir(root.join("r1")).unwrap();
        assert_eq!(discover(&mut c), (0, 0), "its data lives on the drive; dropping it would orphan it");
    }

    #[test]
    fn measure_counts_a_write_and_ignores_directory_listing() {
        let d = tempfile::tempdir().unwrap();
        tree(d.path());
        let before = measure(d.path(), Duration::from_secs(10));
        assert!(before.complete && before.files == 3);
        let _ = fs::read_dir(d.path().join("a")).unwrap().count();
        let again = measure(d.path(), Duration::from_secs(10));
        assert_eq!(before.last_used, again.last_used, "listing a folder is not a use");
    }

    #[test]
    fn git_reading_its_own_index_is_not_a_use_but_a_commit_is() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("repo");
        for p in [".git/objects/ab", "src"] {
            fs::create_dir_all(r.join(p)).unwrap();
        }
        for p in [".git/index", ".git/HEAD", "src/a.rs"] {
            fs::write(r.join(p), "x").unwrap();
        }
        let old = std::time::SystemTime::now() - Duration::from_secs(10 * 86_400);
        let set = |p: &Path, t: std::time::SystemTime| {
            fs::File::open(p).unwrap().set_times(fs::FileTimes::new().set_accessed(t).set_modified(t)).unwrap();
        };
        let age_all = || {
            for p in [".git/index", ".git/HEAD", "src/a.rs", ".git/objects/ab", ".git/objects", ".git", "src", ""] {
                set(&r.join(p), old);
            }
        };
        age_all();
        let base = measure(&r, Duration::from_secs(10));
        assert!(now_secs() - base.last_used > 9 * 86_400, "everything is ten days old");
        // What `git status` does: read the index and refresh it.
        set(&r.join(".git/index"), std::time::SystemTime::now());
        assert_eq!(measure(&r, Duration::from_secs(10)).last_used, base.last_used, "an index refresh is not a use");
        // A commit writes an object: that is work.
        age_all();
        fs::write(r.join(".git/objects/ab/cdef"), "obj").unwrap();
        assert!(now_secs() - measure(&r, Duration::from_secs(10)).last_used < 60, "a commit is a use");
        // A sibling clone's commit freshens an object hard-linked into this
        // clone: the shared inode moves, and this checkout was not used.
        fs::remove_file(r.join(".git/objects/ab/cdef")).unwrap();
        fs::write(r.join(".git/objects/ab/linked"), "obj").unwrap();
        fs::hard_link(r.join(".git/objects/ab/linked"), d.path().join("sibling-object")).unwrap();
        age_all();
        set(&d.path().join("sibling-object"), std::time::SystemTime::now());
        let shared = measure(&r, Duration::from_secs(10));
        assert_eq!(shared.last_used, base.last_used, "a sibling's write to a shared object is not a use");
        assert!(shared.shared_bytes > 0 && shared.shared_bytes < shared.bytes, "shared bytes are counted apart");
        fs::remove_file(d.path().join("sibling-object")).unwrap();
        set(&r.join(".git/objects/ab/linked"), std::time::SystemTime::now());
        assert!(now_secs() - measure(&r, Duration::from_secs(10)).last_used < 60, "an unlinked object is this clone's own");
        // Reading a real file still counts.
        fs::remove_file(r.join(".git/objects/ab/linked")).unwrap();
        age_all();
        let t = std::time::SystemTime::now();
        fs::File::open(r.join("src/a.rs")).unwrap().set_times(fs::FileTimes::new().set_accessed(t)).unwrap();
        let st = measure_since(&r, Duration::from_secs(10), base.measured_at - 1);
        assert!(now_secs() - st.last_used < 60, "reading a source file is a use");
        assert_eq!(st.touched, 1, "and only that file was touched");
    }

    /// A real rsync that stays running: its remote shell just sleeps.
    fn hung_rsync(d: &Path, dest: &Path) -> std::process::Child {
        let sh = d.join("slow-shell");
        fs::write(&sh, "#!/bin/sh\nexec sleep 20\n").unwrap();
        fs::set_permissions(&sh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let child = Command::new(rsync_bin().unwrap())
            .args(["-a", "-e", sh.to_str().unwrap(), "h:/from/", &format!("{}/", dest.display())])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while !is_rsync_for(child.id(), dest.to_str().unwrap()).unwrap() {
            assert!(start.elapsed() < Duration::from_secs(5), "the rsync never showed up");
            std::thread::sleep(Duration::from_millis(20));
        }
        child
    }

    #[test]
    fn a_resumed_copy_stops_the_rsync_a_restart_left_running() {
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("run1");
        let mut held = hung_rsync(d.path(), &dest);
        let pid = held.id();
        let ds = dest.to_str().unwrap();
        // Not this op's copy: left alone.
        let sibling = format!("{ds}b");
        assert_eq!(stop_orphan_rsync(pid, &sibling), Ok(false), "a folder whose name starts the same");
        assert_eq!(stop_orphan_rsync(pid, "/somewhere/else"), Ok(false), "another destination");
        assert!(is_rsync_for(pid, ds).unwrap(), "so it is still running");
        let mut sleeper = Command::new("/bin/sh").args(["-c", "exec sleep 20", ds]).spawn().unwrap();
        assert_eq!(stop_orphan_rsync(sleeper.id(), ds), Ok(false), "a reused pid that is not rsync, even naming the path");
        assert!(sleeper.try_wait().unwrap().is_none(), "and that process lives");
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        // This op's copy: stopped, and only then does the resume go on.
        let mut o = op(Kind::ToHdd, Phase::Copy, &dest);
        assert_eq!(stop_op_orphan("/x", &o), Ok(()), "no recorded pid, nothing to do");
        assert!(is_rsync_for(pid, ds).unwrap());
        o.rsync_pid = Some(pid);
        assert_eq!(stop_op_orphan("/x", &o), Ok(()));
        assert!(!is_rsync_for(pid, ds).unwrap(), "the leftover rsync is gone");
        assert_eq!(stop_op_orphan("/x", &o), Ok(()), "a pid already gone is fine");
        drop(held.try_wait());
    }

    #[test]
    fn a_drive_that_lists_but_cannot_open_a_file_is_not_healthy() {
        use std::io::{Error, ErrorKind};
        let d = tempfile::tempdir().unwrap();
        let ok = |_: &Path| Ok(());
        assert!(open_one_file(d.path(), &|_| panic!("nothing to open")).is_ok(), "an empty drive reads fine");
        assert!(open_one_file(&d.path().join("gone"), &ok).is_err_and(|e| e.kind() == ErrorKind::NotFound));
        std::fs::create_dir_all(d.path().join("a/b")).unwrap();
        for i in 0..6 {
            std::fs::write(d.path().join(format!("a/b/f{i}")), "x").unwrap();
        }
        assert!(open_one_file(d.path(), &ok).is_ok());
        assert!(open_one_file(d.path(), &|_| Err(Error::from_raw_os_error(libc::EINTR))).is_err());
        // One file nobody may read says nothing about the drive; five in a row do.
        for (upto, fine) in [(1, true), (5, false)] {
            let n = std::cell::Cell::new(0);
            let res = open_one_file(d.path(), &|_| {
                n.set(n.get() + 1);
                if n.get() <= upto { Err(ErrorKind::PermissionDenied.into()) } else { Ok(()) }
            });
            assert_eq!(res.is_ok(), fine, "{upto} refused");
        }
        // And an open that blocks is named, as the whole check runs it.
        static PENDING: AtomicBool = AtomicBool::new(false);
        let (root, (release, held)) = (d.path().to_path_buf(), std::sync::mpsc::channel::<()>());
        let why = cold_read_blocked(Duration::from_millis(100), &PENDING, move || open_one_file(&root, &|_| { held.recv().ok(); Ok(()) }));
        assert!(why.is_some_and(|w| w.contains("did not return")));
        drop(release);
        static OTHER: AtomicBool = AtomicBool::new(false);
        assert!(cold_read_blocked(Duration::from_secs(5), &OTHER, || Err(Error::from_raw_os_error(libc::EINTR))).is_some(), "an interrupted open is not a healthy drive");
    }

    #[test]
    fn a_cold_read_that_never_returns_is_named_and_does_not_pile_up() {
        static PENDING: AtomicBool = AtomicBool::new(false);
        let limit = Duration::from_millis(50);
        assert_eq!(cold_read_blocked(limit, &PENDING, || Ok(())), None);
        assert_eq!(cold_read_blocked(limit, &PENDING, || Err(std::io::ErrorKind::NotFound.into())), None, "a missing folder is the mount check's to report");
        assert!(cold_read_blocked(limit, &PENDING, || Err(std::io::ErrorKind::PermissionDenied.into())).is_some());
        std::thread::sleep(limit);

        let (release, held) = std::sync::mpsc::channel::<()>();
        let why = cold_read_blocked(limit, &PENDING, move || {
            held.recv().ok();
            Ok(())
        });
        assert!(why.is_some_and(|w| w.contains("did not return")));
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let r2 = ran.clone();
        let why = cold_read_blocked(limit, &PENDING, move || {
            r2.store(true, Ordering::SeqCst);
            Ok(())
        });
        assert!(why.is_some_and(|w| w.contains("earlier read")));
        assert!(!ran.load(Ordering::SeqCst), "no second thread while one waits");

        drop(release);
        let deadline = Instant::now() + Duration::from_secs(5);
        while PENDING.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(cold_read_blocked(limit, &PENDING, || Ok(())), None, "a granted permission recovers with no restart");
    }

    #[test]
    fn each_rsync_reports_its_pid_while_it_runs() {
        let d = tempfile::tempdir().unwrap();
        let (src, dest) = (d.path().join("src"), d.path().join("dest"));
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("f"), "x").unwrap();
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let s2 = seen.clone();
        RSYNC_WATCH.with(|w| *w.borrow_mut() = Some(Box::new(move |p| s2.borrow_mut().push(p))));
        mirror(&src, &dest).unwrap();
        RSYNC_WATCH.with(|w| *w.borrow_mut() = None);
        let seen = seen.borrow();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].is_some(), "the pid at the start");
        assert_eq!(seen[1], None, "cleared at the end, so a stale pid is not left in the op");
        assert!(dest.join("f").exists());
    }

    #[test]
    fn a_cold_copy_whose_link_was_deleted_is_removed_after_the_grace_period() {
        let d = tempfile::tempdir().unwrap();
        let cold = d.path().join("cold");
        let src = d.path().join("mac/run1");
        let dest = dest_for(&cold, &src);
        fs::create_dir_all(dest.join("sub")).unwrap();
        fs::write(dest.join("sub/f"), "x").unwrap();
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&dest, &src).unwrap();
        let mut f = folder(&src, Some(&dest));
        let now = now_secs();
        assert_eq!(orphan_state(&f, now), Orphan::No, "a live link is not an orphan");
        fs::remove_file(&src).unwrap();
        assert_eq!(orphan_state(&f, now), Orphan::Seen, "a deleted link starts the clock");
        f.orphaned_at = Some(now);
        assert_eq!(orphan_state(&f, now + ORPHAN_GRACE_S - 1), Orphan::No, "inside the grace period nothing is removed");
        assert_eq!(orphan_state(&f, now + ORPHAN_GRACE_S), Orphan::Due);
        f.op = Some(Op { kind: Kind::ToMac, phase: Phase::Copy, dest: String::new(), manual: true, requested_by: String::new(), started_at: now, attempts: 0, rsync_pid: None });
        assert_eq!(orphan_state(&f, now + ORPHAN_GRACE_S), Orphan::Back, "a folder mid-move is never an orphan");
        f.op = None;
        std::os::unix::fs::symlink(&dest, &src).unwrap();
        assert_eq!(orphan_state(&f, now + ORPHAN_GRACE_S), Orphan::Back, "a restored link clears it");
        // Removal stays strictly inside the cold folder.
        assert!(remove_orphan(&cold, &cold).is_err(), "never the cold folder itself");
        fs::create_dir_all(cold.join("Users")).unwrap();
        assert!(remove_orphan(&cold, &cold.join("Users")).is_err(), "nor a top folder that holds every user's copies");
        assert!(remove_orphan(&cold, &d.path().join("mac")).is_err(), "never outside it");
        assert!(remove_orphan(&cold, &cold.join("x/../..")).is_err(), "no climbing out");
        assert_eq!(remove_orphan(&cold, &dest), Ok(true));
        assert!(!dest.exists() && cold.exists());
        assert_eq!(remove_orphan(&cold, &dest), Ok(false), "already gone is fine");
    }

    #[test]
    fn the_owner_is_told_which_drive_went_and_how_many_folders_it_held() {
        let (subject, body) = drive_offline_text(Path::new("/Volumes/Bulk"), 2339);
        assert_eq!(subject, "amux: Bulk disconnected");
        assert!(body.contains("/Volumes/Bulk is not connected") && body.contains("2339 folder(s)"), "{body}");
        assert!(body.contains("unplug") && body.contains("once per disconnect"), "{body}");
        assert!(!body.contains('\u{2014}'), "no em dash in owner-facing text");
    }

    #[test]
    fn an_unplugged_drive_pauses_the_grace_period_and_forgets_nothing() {
        assert_eq!(offline_volume(Path::new("/Volumes/amux-test-no-such-drive/tier")), Some(PathBuf::from("/Volumes/amux-test-no-such-drive")));
        assert_eq!(offline_volume(Path::new("/Users/e/cold")), None, "a cold folder on the Mac is never offline");
        let gone = Path::new("/amux-test-gone/run1");
        let now = now_secs();
        let mut f = folder(gone, Some(Path::new("/Volumes/amux-test-no-such-drive/tier/run1")));
        // One hour of grace left when the drive goes away for 20 days.
        f.orphaned_at = Some(now - ORPHAN_GRACE_S + 3600);
        let mut clicked = folder(Path::new("/amux-test-gone/run2"), None);
        clicked.op = Some(Op { kind: Kind::ToHdd, phase: Phase::Queued, dest: String::new(), manual: true, requested_by: String::new(), started_at: now, attempts: 0, rsync_pid: None });
        let mut c = Config { folders: vec![f, clicked], ..Default::default() };
        assert!(pause_offline(&mut c, "not connected", now), "the first tick says so");
        assert!(!pause_offline(&mut c, "not connected", now + 300), "later ones do not");
        assert_eq!(c.offline_since, Some(now), "measured from the first");
        assert!(c.folders[1].op.is_none() && c.folders[1].last_refusal.as_ref().is_some_and(|n| n.class == "drive_unavailable"), "a click is answered");
        let back = now + 20 * 86_400;
        assert_eq!(orphan_state(&c.folders[0], back), Orphan::Due, "premise: without the pause it would go at once");
        assert_eq!(resume_online(&mut c, back), Some((20 * 86_400, 1)));
        assert_eq!(orphan_state(&c.folders[0], back), Orphan::No, "it has the hour it had");
        assert_eq!(orphan_state(&c.folders[0], back + 3600), Orphan::Due);
        assert_eq!(resume_online(&mut c, back), None, "once");
    }

    #[test]
    fn free_space_of_a_cold_folder_not_yet_created_is_read_from_its_drive() {
        let d = tempfile::tempdir().unwrap();
        let missing = d.path().join("not/yet/created");
        assert_eq!(nearest_existing(&missing), d.path());
        assert!(df_bytes(&nearest_existing(&missing)).is_some_and(|(_, total)| total > 0));
        assert_eq!(nearest_existing(d.path()), d.path());
    }

    #[test]
    fn a_leftover_folder_is_not_a_mounted_drive() {
        let d = tempfile::tempdir().unwrap();
        let fake = d.path().join("Bulk");
        fs::create_dir(&fake).unwrap();
        assert!(!is_mount(&fake), "a plain folder sits on its parent's device");
        assert!(is_mount(Path::new("/")));
        assert_eq!(volume_of(Path::new("/Volumes/Bulk/amux-tier/x")), Some(PathBuf::from("/Volumes/Bulk")));
        assert_eq!(volume_of(Path::new("/Users/e/x")), None);
        let e = ensure_cold_root(Path::new("/Volumes/amux-test-no-such-drive/tier")).unwrap_err();
        assert!(e.contains("not connected"), "{e}");
        assert!(!Path::new("/Volumes/amux-test-no-such-drive").exists(), "nothing was created");
    }

    #[test]
    fn clean_path_rejects_relative_dotdot_and_root() {
        assert!(clean_path("relative/x").is_err());
        assert!(clean_path("/a/../b").is_err());
        assert!(clean_path("/").is_err());
        assert_eq!(clean_path(" /a/b/ ").unwrap(), PathBuf::from("/a/b"));
    }

    #[test]
    fn location_reads_the_filesystem() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        fs::create_dir(&real).unwrap();
        assert_eq!(location(&folder(&real, None)), "mac");
        assert_eq!(location(&folder(&d.path().join("gone"), None)), "missing");
        let link = d.path().join("link");
        symlink(&real, &link).unwrap();
        assert_eq!(location(&folder(&link, None)), "foreign_link");
        assert_eq!(location(&folder(&link, Some(&real))), "hdd");
        fs::remove_dir(&real).unwrap();
        assert_eq!(location(&folder(&link, Some(&real))), "hdd_unavailable");
    }
}
