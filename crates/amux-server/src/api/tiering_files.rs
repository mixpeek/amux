//! Storage tiers, file by file: old conversation transcripts, and large media in
//! a repository, move to the cold drive one at a time.
//!
//! `~/.claude/projects` held 74 GB in 17,000 folders on 2026-12-18, and the big
//! folders are never idle: each holds months of finished conversations beside
//! the one being written. Aging folders (`tiering.rs`) moves none of that, and
//! an entry per folder would slow every tick. So a `Place` marked `files` ages
//! each transcript instead, and keeps no list: what moved is a link into
//! `root_for(cold_root)`, found again by walking.
//!
//! What moves: a `.jsonl` of at least `MIN_BYTES` (most of the space, few of
//! the files), not written for the place's idle days, that is not a worker's
//! current conversation. Reads do not count: the ledger and the archive read
//! transcripts, and a slow read of an old one is fine.
//!
//! In a git repository the same holds for videos, archives and model files: they
//! sit beside the code that uses them, so no folder of theirs can move. There
//! only a file git ignores moves (a tracked one would show as changed), reads
//! count as use, and transcripts are left alone.
//!
//! Nothing here deletes a copy from the drive except by bringing it back. A link
//! may have been renamed along with its folder, so a copy whose first path is
//! gone is not known to be unwanted.
//!
//! A moved transcript still works: Claude Code resumes it by id and appends
//! through the link (tried with a real conversation, 2026-12-26). One written
//! since it moved comes back to the Mac once it is quiet.
//!
//! The copies sit beside the cold root, not in it. The nightly backup reads the
//! cold root and skips raw transcripts, because `trace_archive` keeps a
//! compressed copy that it does back up; inside, they would all be uploaded.
//!
//! No journal is needed. Until the last rename the original is untouched, that
//! rename is atomic, and a copy cut short is started over.

use super::{Config, LINK, NEW};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MIN_BYTES: u64 = 1 << 20;
/// A pass walks every folder of the place, so it runs a few times a day.
const EVERY_S: i64 = 6 * 3600;
/// ...and hourly while the Mac is critically short of space.
const EVERY_CRITICAL_S: i64 = 3600;
/// Never move what was written today, however short space is.
const MIN_IDLE_S: i64 = 86_400;
/// A conversation written on the drive comes back after this long without a write.
const QUIET_S: i64 = 600;
const PART: &str = ".amux-tier-part";

/// Written once and read from start to end, so a slower disk does not matter.
const MEDIA: &[&str] = &["mp4", "mov", "webm", "mkv", "m4v", "wav", "aiff", "flac", "tar", "tgz", "zip", "gguf", "safetensors", "pt", "onnx", "psd"];

static RUNNING: AtomicBool = AtomicBool::new(false);

pub(super) fn running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

/// What the last pass over a place found and did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FilesReport {
    pub at: i64,
    pub on_mac: u64,
    pub on_drive: u64,
    pub on_drive_files: u64,
    pub moved_files: u64,
    pub moved: u64,
    pub back_files: u64,
    pub failed: u64,
    /// The last failure, or why nothing could move.
    pub why: Option<String>,
}

/// Where a place's files go: `<cold root>-files`, next to the cold root.
pub(super) fn root_for(cold_root: &Path) -> PathBuf {
    super::sibling(cold_root, "-files")
}

fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    Ok(std::fs::metadata(a)?.len() == std::fs::metadata(b)?.len() && starts_with(a, b)?)
}

/// Whether `whole` begins with everything in `part`.
fn starts_with(whole: &Path, part: &Path) -> std::io::Result<bool> {
    let mut p = std::fs::File::open(part)?;
    let mut w = std::fs::File::open(whole)?;
    let (mut x, mut y) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let n = p.read(&mut x)?;
        if n == 0 {
            return Ok(true);
        }
        match w.read_exact(&mut y[..n]) {
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
            r => r?,
        }
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

/// Copy `from` to the new file `to`, on disk and with its times and mode, and
/// read both back. Returns the open source, for `late_bytes`.
fn copy_checked(from: &Path, to: &Path, md: &std::fs::Metadata) -> Result<std::fs::File, String> {
    let e = |w: &str, e: std::io::Error| format!("{w} {}: {e}", from.display());
    let mut src = std::fs::File::open(from).map_err(|x| e("open", x))?;
    let mut out = std::fs::File::create(to).map_err(|x| e("create a copy of", x))?;
    std::io::copy(&mut src, &mut out).map_err(|x| e("copy", x))?;
    out.set_permissions(std::fs::Permissions::from_mode(md.mode() & 0o777)).map_err(|x| e("set the mode of", x))?;
    if let (Ok(m), Ok(a)) = (md.modified(), md.accessed()) {
        out.set_times(std::fs::FileTimes::new().set_modified(m).set_accessed(a)).map_err(|x| e("set the times of", x))?;
    }
    out.sync_all().map_err(|x| e("save", x))?;
    match same_bytes(from, to) {
        Ok(true) => Ok(src),
        Ok(false) => Err(format!("{} changed while it was copied, or the copy is wrong", from.display())),
        Err(x) => Err(e("check", x)),
    }
}

/// Whether `p` is still the file `md` described.
fn unchanged(p: &Path, md: &std::fs::Metadata) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|n| (n.ino(), n.len(), n.mtime(), n.mtime_nsec()) == (md.ino(), md.len(), md.mtime(), md.mtime_nsec()))
}

/// Append what a writer added to the old file between the check and the rename.
fn late_bytes(old: &mut std::fs::File, had: u64, to: &Path) -> std::io::Result<u64> {
    if old.metadata()?.len() <= had {
        return Ok(0);
    }
    old.seek(SeekFrom::Start(had))?;
    let mut more = Vec::new();
    old.read_to_end(&mut more)?;
    std::fs::OpenOptions::new().append(true).open(to)?.write_all(&more)?;
    Ok(more.len() as u64)
}

/// Give a link the time of what it stands for: a new link's own time is now,
/// and that must not read as a new conversation. It also marks when it moved.
fn set_link_time(link: &Path, md: &std::fs::Metadata) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(link.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let t = libc::timespec { tv_sec: md.mtime(), tv_nsec: md.mtime_nsec() as _ };
    // SAFETY: `c` is a valid C string and `times` two valid timespecs for the call.
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [t, t].as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    if rc == 0 { Ok(()) } else { Err(format!("set the time of {}: {}", link.display(), std::io::Error::last_os_error())) }
}

fn remove_if_there(p: &Path) -> Result<(), String> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("remove {}: {e}", p.display())),
        _ => Ok(()),
    }
}

/// Move one file to `dest` and leave a link. Ok(false) when it was written
/// meanwhile and so stays.
fn move_out(src: &Path, dest: &Path, md: &std::fs::Metadata) -> Result<bool, String> {
    let dir = dest.parent().ok_or("no folder for the copy")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    if dest.exists() && !starts_with(src, dest).map_err(|e| format!("compare {}: {e}", dest.display()))? {
        // A pass cut short leaves an equal or shorter copy. Anything else is not ours to replace.
        return Err(format!("{} already holds something else", dest.display()));
    }
    let part = super::sibling(dest, PART);
    let mut old = copy_checked(src, &part, md)?;
    std::fs::rename(&part, dest).map_err(|e| format!("rename {}: {e}", part.display()))?;
    let link = super::sibling(src, LINK);
    remove_if_there(&link)?;
    symlink(dest, &link).map_err(|e| format!("link {}: {e}", link.display()))?;
    let ready = set_link_time(&link, md);
    if ready.is_err() || !unchanged(src, md) {
        remove_if_there(&link)?;
        remove_if_there(dest)?;
        return ready.map(|()| false);
    }
    std::fs::rename(&link, src).map_err(|e| format!("swap {}: {e}", src.display()))?;
    late_bytes(&mut old, md.len(), dest).map_err(|e| format!("{}: could not carry over its last lines: {e}", src.display()))?;
    Ok(true)
}

/// Put a file written on the drive back in place of its link.
fn bring_back(link: &Path, target: &Path, md: &std::fs::Metadata) -> Result<bool, String> {
    let new = super::sibling(link, NEW);
    let mut old = copy_checked(target, &new, md)?;
    if !unchanged(target, md) {
        remove_if_there(&new)?;
        return Ok(false);
    }
    std::fs::rename(&new, link).map_err(|e| format!("swap {}: {e}", link.display()))?;
    late_bytes(&mut old, md.len(), link).map_err(|e| format!("{}: could not carry over its last lines: {e}", link.display()))?;
    remove_if_there(target)?;
    Ok(true)
}

/// Whether this place moves files of `p`'s kind.
fn wanted_kind(p: &Path, in_repo: bool) -> bool {
    let ext = p.extension().map(|x| x.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if in_repo { MEDIA.contains(&ext.as_str()) } else { ext == "jsonl" }
}

/// Which of `files`, all under `root`, git ignores. Asked once for all of them:
/// one question loads the whole index.
fn ignored(root: &Path, files: &[(PathBuf, std::fs::Metadata)]) -> Result<BTreeSet<PathBuf>, String> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    if files.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut child = std::process::Command::new("git")
        .args(["--no-optional-locks", "-C"]).arg(root).args(["check-ignore", "-z", "--stdin"])
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null())
        .spawn().map_err(|e| format!("could not run git: {e}"))?;
    let asked: Vec<u8> = files.iter().flat_map(|(p, _)| p.as_os_str().as_bytes().iter().copied().chain([0])).collect();
    let mut to = child.stdin.take().ok_or("could not write to git")?;
    // Written from another thread: git answers as it reads, and a full pipe each way would hang both.
    let writer = std::thread::spawn(move || to.write_all(&asked));
    let out = child.wait_with_output().map_err(|e| format!("git check-ignore: {e}"))?;
    // 0: some are ignored. 1: none is. Anything else is a failure, not an answer.
    if !matches!(out.status.code(), Some(0 | 1)) || !matches!(writer.join(), Ok(Ok(()))) {
        return Err(format!("git could not say which files it ignores under {}", root.display()));
    }
    Ok(out.stdout.split(|b| *b == 0).filter(|b| !b.is_empty()).map(|b| PathBuf::from(std::ffi::OsString::from_vec(b.to_vec()))).collect())
}

pub(super) struct Pass<'a> {
    pub now: i64,
    pub files_root: &'a Path,
    pub idle_s: i64,
    /// Conversation ids workers are on now.
    pub claimed: &'a BTreeSet<String>,
    /// False: only count (automatic moves are off).
    pub move_files: bool,
    /// False while the Mac is short of space.
    pub recall: bool,
}

impl Pass<'_> {
    /// A worker's current conversation, or a file of its subagents.
    fn is_claimed(&self, p: &Path) -> bool {
        p.components().any(|c| self.claimed.contains(c.as_os_str().to_string_lossy().trim_end_matches(".jsonl")))
    }

    /// Walk `root`. `blocked` is asked before each move, so an unplugged or full
    /// drive ends the moving and not the counting.
    pub fn run(&self, root: &Path, blocked: &dyn Fn(u64) -> Option<String>) -> FilesReport {
        let mut r = FilesReport { at: self.now, ..Default::default() };
        let in_repo = root.ancestors().any(|a| a.join(".git").exists());
        let mut stack = vec![root.to_path_buf()];
        let mut found: Vec<(PathBuf, std::fs::Metadata)> = Vec::new();
        let mut stopped = false;
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let (p, Ok(t)) = (e.path(), e.file_type()) else { continue };
                if t.is_dir() {
                    if !p.join(".git").exists() && !matches!(e.file_name().to_str(), Some(".git" | "node_modules" | ".venv")) {
                        stack.push(p);
                    }
                    continue;
                }
                if !wanted_kind(&p, in_repo) {
                    continue;
                }
                let Ok(lmd) = std::fs::symlink_metadata(&p) else { continue };
                let done = if t.is_symlink() {
                    let Some(target) = std::fs::read_link(&p).ok().filter(|t| t.starts_with(self.files_root)) else { continue };
                    let Ok(md) = std::fs::metadata(&target) else { continue };
                    let written = md.mtime() > lmd.mtime() && self.now - md.mtime() >= QUIET_S;
                    if !(written && self.recall && self.move_files) {
                        r.on_drive += md.len();
                        r.on_drive_files += 1;
                        continue;
                    }
                    let back = bring_back(&p, &target, &md);
                    // Asked of the path: a step can fail before the swap or after it.
                    if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) {
                        r.back_files += 1;
                        r.on_mac += md.len();
                    } else {
                        r.on_drive += md.len();
                        r.on_drive_files += 1;
                    }
                    back.map(|_| ())
                } else {
                    let used = if in_repo { lmd.mtime().max(lmd.atime()) } else { lmd.mtime() };
                    let idle = self.now - used >= self.idle_s.max(MIN_IDLE_S);
                    if !(self.move_files && lmd.len() >= MIN_BYTES && idle && !self.is_claimed(&p)) {
                        r.on_mac += lmd.len();
                    } else if in_repo {
                        found.push((p, lmd));
                    } else {
                        self.send(&p, &lmd, blocked, &mut stopped, &mut r);
                    }
                    continue;
                };
                if let Err(why) = done {
                    failed(&mut r, &p, why);
                }
            }
        }
        let ignored = ignored(root, &found).unwrap_or_else(|why| {
            r.why = Some(why);
            BTreeSet::new()
        });
        for (p, md) in found {
            if ignored.contains(&p) {
                self.send(&p, &md, blocked, &mut stopped, &mut r);
            } else {
                r.on_mac += md.len();
            }
        }
        r
    }

    /// Move one file, unless the drive has already said no.
    fn send(&self, p: &Path, md: &std::fs::Metadata, blocked: &dyn Fn(u64) -> Option<String>, stopped: &mut bool, r: &mut FilesReport) {
        if let Some(why) = (!*stopped).then(|| blocked(md.len())).flatten() {
            r.why = Some(why);
            *stopped = true;
        }
        if *stopped {
            r.on_mac += md.len();
            return;
        }
        let out = move_out(p, &super::dest_for(self.files_root, p), md);
        if matches!(out, Ok(true)) {
            r.moved_files += 1;
            r.moved += md.len();
            r.on_drive += md.len();
            r.on_drive_files += 1;
        } else {
            r.on_mac += md.len();
        }
        if let Err(why) = out {
            failed(r, p, why);
        }
    }
}

fn failed(r: &mut FilesReport, p: &Path, why: String) {
    r.failed += 1;
    tracing::warn!(path = %p.display(), error = %why, verdict = "tier_file_failed", "tiering: a file could not be moved; it stays where it is");
    r.why = Some(why);
}

fn due(c: &Config, asked: bool, critical: bool, now: i64) -> bool {
    let every = if critical { EVERY_CRITICAL_S } else { EVERY_S };
    asked || c.places.iter().any(|p| p.files && p.on && c.files.get(&p.pattern).is_none_or(|r| now - r.at >= every))
}

/// Start a pass over the file places when one is due. Runs beside the ticks: a
/// first pass copies tens of GB, and folders must not wait for it.
pub(super) fn start_if_due(asked: bool, uptime: Duration) {
    let Ok(c) = super::load() else { return }; // the tick that called this already said why
    if c.cold_root.is_empty() || !c.places.iter().any(|p| p.files && p.on) || (!asked && uptime < super::BOOT_QUIET) {
        return;
    }
    let (free, total) = super::df_bytes(&super::home_dir()).unwrap_or((0, 0));
    let pct = free.saturating_mul(100).checked_div(total).unwrap_or(100);
    let pressure = pct < u64::from(c.pressure_free_pct);
    let critical = pct < u64::from(c.critical_free_pct);
    if !due(&c, asked, critical, super::now_secs()) || RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        run_all(c, pressure, critical).await;
        RUNNING.store(false, Ordering::SeqCst);
    });
}

async fn run_all(c: Config, pressure: bool, critical: bool) {
    let cold = PathBuf::from(&c.cold_root);
    // The same three questions a folder move asks of the drive.
    if super::offline_volume(&cold).is_some() || super::cold_root_blocked(&cold).await.is_some() {
        return; // the tick reports it, and a pass now would count links as gone
    }
    let files_root = root_for(&cold);
    let res = tokio::task::spawn_blocking(move || {
        super::ensure_cold_root(&files_root)?;
        std::fs::set_permissions(&files_root, std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("{}: {e}", files_root.display()))?;
        let cut_off = super::cut_off_refusal(super::workers_can_read(&[], &files_root)).map(|(_, why)| why);
        let claimed: BTreeSet<String> = crate::api::session_verbs::conversation_claims().into_keys().collect();
        let blocked = |len: u64| {
            cut_off.clone().or_else(|| match super::df_bytes(&files_root) {
                _ if super::offline_volume(&files_root).is_some() => Some("the cold drive went away".into()),
                Some((free, _)) if free > len + (1 << 30) => None,
                Some(_) => Some("the cold drive is full".into()),
                None => Some("could not read the cold drive's free space".into()),
            })
        };
        for place in c.places.iter().filter(|p| p.files && p.on) {
            let started = Instant::now();
            let pass = Pass {
                now: super::now_secs(),
                files_root: &files_root,
                idle_s: super::idle_limit_s(place.idle_days, pressure, critical),
                claimed: &claimed,
                move_files: c.auto,
                recall: !pressure,
            };
            let mut sum = FilesReport { at: pass.now, ..Default::default() };
            for root in super::expand_place(&place.pattern, &super::home_dir()) {
                let r = pass.run(&root, &blocked);
                sum.on_mac += r.on_mac;
                sum.on_drive += r.on_drive;
                sum.on_drive_files += r.on_drive_files;
                sum.moved_files += r.moved_files;
                sum.moved += r.moved;
                sum.back_files += r.back_files;
                sum.failed += r.failed;
                sum.why = r.why.or(sum.why);
            }
            tracing::info!(place = %place.pattern, moved = sum.moved_files, moved_bytes = sum.moved, back = sum.back_files, failed = sum.failed,
                on_mac = sum.on_mac, on_drive = sum.on_drive, secs = started.elapsed().as_secs(), why = ?sum.why, measured = true,
                n_considered = sum.on_drive_files, verdict = "tier_files_pass", "tiering: looked through a place's files");
            super::update(|x| x.files.insert(place.pattern.clone(), sum))?;
        }
        Ok::<(), String>(())
    })
    .await;
    if let Err(e) = res.map_err(|e| e.to_string()).and_then(|r| r) {
        tracing::warn!(error = %e, verdict = "tier_files_pass_failed", "tiering: could not look through a place's files");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const DAY: i64 = 86_400;

    struct T {
        _d: tempfile::TempDir,
        root: PathBuf,
        cold: PathBuf,
        claimed: BTreeSet<String>,
    }

    fn setup() -> T {
        let d = tempfile::tempdir().unwrap();
        let b = d.path().canonicalize().unwrap();
        fs::create_dir_all(b.join("projects/p/conv/subagents")).unwrap();
        fs::create_dir_all(b.join("cold-files")).unwrap();
        T { root: b.join("projects"), cold: b.join("cold-files"), claimed: BTreeSet::new(), _d: d }
    }

    fn write(p: &Path, len: usize, age_days: i64) {
        fs::write(p, (0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>()).unwrap();
        age(p, age_days * DAY);
    }

    fn age(p: &Path, secs: i64) {
        let t = std::time::SystemTime::now() - Duration::from_secs(secs as u64);
        fs::File::options().append(true).open(p).unwrap().set_times(fs::FileTimes::new().set_modified(t)).unwrap();
    }

    impl T {
        fn pass(&self) -> Pass<'_> {
            Pass { now: crate::api::tiering::now_secs(), files_root: &self.cold, idle_s: 14 * DAY, claimed: &self.claimed, move_files: true, recall: true }
        }
        fn is_link(&self, rel: &str) -> bool {
            fs::symlink_metadata(self.root.join(rel)).unwrap().file_type().is_symlink()
        }
    }

    const BIG: usize = MIN_BYTES as usize + 7;

    #[test]
    fn only_old_large_unclaimed_transcripts_move_and_each_still_reads_the_same() {
        let mut t = setup();
        t.claimed.insert("current".into());
        fs::create_dir_all(t.root.join("p/current/subagents")).unwrap();
        for (rel, len, days) in [("p/old.jsonl", BIG, 30), ("p/conv/subagents/a.jsonl", BIG, 30), ("p/new.jsonl", BIG, 2), ("p/small.jsonl", 10, 30),
            ("p/current.jsonl", BIG, 30), ("p/current/subagents/b.jsonl", BIG, 30), ("p/notes.md", BIG, 30)] {
            write(&t.root.join(rel), len, days);
        }
        let before = fs::read(t.root.join("p/old.jsonl")).unwrap();
        let time = fs::metadata(t.root.join("p/old.jsonl")).unwrap().modified().unwrap();
        let r = t.pass().run(&t.root, &|_| None);
        assert_eq!((r.moved_files, r.on_drive, r.failed, r.why.clone()), (2, 2 * BIG as u64, 0, None), "{r:?}");
        for (rel, link) in [("p/old.jsonl", true), ("p/conv/subagents/a.jsonl", true), ("p/new.jsonl", false), ("p/small.jsonl", false),
            ("p/current.jsonl", false), ("p/current/subagents/b.jsonl", false), ("p/notes.md", false)] {
            assert_eq!(t.is_link(rel), link, "{rel}");
        }
        assert_eq!(fs::read(t.root.join("p/old.jsonl")).unwrap(), before);
        assert_eq!(fs::metadata(t.root.join("p/old.jsonl")).unwrap().modified().unwrap(), time, "readers that go by time see no change");
        assert_eq!(fs::symlink_metadata(t.root.join("p/old.jsonl")).unwrap().modified().unwrap(), time, "nor in the link itself");
        let again = t.pass().run(&t.root, &|_| None);
        assert_eq!((again.moved_files, again.back_files, again.on_drive_files), (0, 0, 2), "{again:?}");
    }

    #[test]
    fn a_conversation_resumed_on_the_drive_comes_back_whole_once_quiet() {
        let t = setup();
        let p = t.root.join("p/old.jsonl");
        write(&p, BIG, 30);
        t.pass().run(&t.root, &|_| None);
        let target = fs::read_link(&p).unwrap();
        fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"more\n").unwrap();
        let r = t.pass().run(&t.root, &|_| None);
        assert_eq!((r.back_files, r.on_drive_files), (0, 1), "written a moment ago: left alone");
        age(&target, QUIET_S + 5);
        let short = Pass { recall: false, ..t.pass() }.run(&t.root, &|_| None);
        assert_eq!(short.back_files, 0, "not while the Mac is short of space");
        let r = t.pass().run(&t.root, &|_| None);
        assert_eq!((r.back_files, r.failed), (1, 0), "{r:?}");
        assert!(!t.is_link("p/old.jsonl") && !target.exists());
        let body = fs::read(&p).unwrap();
        assert!(body.len() == BIG + 5 && body.ends_with(b"more\n"));
    }

    #[test]
    fn a_file_that_could_not_come_back_is_still_counted_on_the_drive() {
        let t = setup();
        let p = t.root.join("p/old.jsonl");
        write(&p, BIG, 30);
        t.pass().run(&t.root, &|_| None);
        age(&fs::read_link(&p).unwrap(), QUIET_S + 5);
        // A folder where the copy would be written makes the copy fail, for root too.
        fs::create_dir(crate::api::tiering::sibling(&p, NEW)).unwrap();
        let r = t.pass().run(&t.root, &|_| None);
        assert_eq!((r.failed, r.back_files, r.on_drive, r.on_drive_files, r.on_mac), (1, 0, BIG as u64, 1, 0), "{r:?}");
        assert!(t.is_link("p/old.jsonl") && fs::metadata(&p).unwrap().len() == BIG as u64);
    }

    #[test]
    fn a_blocked_drive_moves_nothing_and_says_why() {
        let t = setup();
        write(&t.root.join("p/old.jsonl"), BIG, 30);
        let r = t.pass().run(&t.root, &|_| Some("the cold drive is full".into()));
        assert_eq!((r.moved_files, r.on_mac, r.why.as_deref()), (0, BIG as u64, Some("the cold drive is full")));
        assert!(!t.is_link("p/old.jsonl"));
        let off = Pass { move_files: false, ..t.pass() }.run(&t.root, &|_| None);
        assert_eq!((off.moved_files, off.on_mac), (0, BIG as u64), "automatic moves are off");
    }

    #[test]
    fn in_a_repository_only_idle_media_git_ignores_moves_and_git_sees_nothing() {
        let t = setup();
        let git = |a: &[&str]| {
            let o = std::process::Command::new("git").arg("-C").arg(&t.root).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).output().unwrap();
            assert!(o.status.success(), "{a:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8(o.stdout).unwrap()
        };
        git(&["init", "-q"]);
        fs::write(t.root.join(".gitignore"), "*.mp4\n*.jsonl\n").unwrap();
        for rel in ["p/old clip.mp4", "p/tracked.mp4", "p/used.mp4", "p/not-ignored.mov", "p/data.jsonl"] {
            write(&t.root.join(rel), BIG, 30);
            let old = std::time::SystemTime::now() - Duration::from_secs(30 * DAY as u64);
            let read = if rel == "p/used.mp4" { std::time::SystemTime::now() } else { old };
            fs::File::options().append(true).open(t.root.join(rel)).unwrap().set_times(fs::FileTimes::new().set_modified(old).set_accessed(read)).unwrap();
        }
        git(&["add", "-f", ".gitignore", "p/tracked.mp4"]);
        git(&["commit", "-qm", "x"]);
        // Adding it read it.
        let old = std::time::SystemTime::now() - Duration::from_secs(30 * DAY as u64);
        fs::File::options().append(true).open(t.root.join("p/tracked.mp4")).unwrap().set_times(fs::FileTimes::new().set_modified(old).set_accessed(old)).unwrap();
        let before = git(&["status", "--porcelain"]);
        let r = t.pass().run(&t.root.join("p"), &|_| None);
        assert_eq!((r.moved_files, r.failed, r.why.clone()), (1, 0, None), "{r:?}");
        for (rel, link) in [("p/old clip.mp4", true), ("p/tracked.mp4", false), ("p/used.mp4", false), ("p/not-ignored.mov", false), ("p/data.jsonl", false)] {
            assert_eq!(t.is_link(rel), link, "{rel}");
        }
        assert_eq!(git(&["status", "--porcelain"]), before);
        assert_eq!(fs::metadata(t.root.join("p/old clip.mp4")).unwrap().len(), BIG as u64);
    }

    #[test]
    fn a_copy_left_by_a_pass_cut_short_is_finished_and_a_foreign_one_is_kept() {
        let t = setup();
        let (p, q) = (t.root.join("p/cut.jsonl"), t.root.join("p/foreign.jsonl"));
        write(&p, BIG, 30);
        write(&q, BIG, 30);
        let (dp, dq) = (crate::api::tiering::dest_for(&t.cold, &p), crate::api::tiering::dest_for(&t.cold, &q));
        fs::create_dir_all(dp.parent().unwrap()).unwrap();
        fs::write(&dp, &fs::read(&p).unwrap()[..1000]).unwrap();
        fs::write(&dq, b"somebody else's").unwrap();
        let r = t.pass().run(&t.root, &|_| None);
        assert_eq!((r.moved_files, r.failed), (1, 1), "{r:?}");
        assert_eq!(fs::metadata(&p).unwrap().len(), BIG as u64);
        assert!(t.is_link("p/cut.jsonl") && !t.is_link("p/foreign.jsonl"));
        assert_eq!(fs::read(&dq).unwrap(), b"somebody else's");
    }

    #[test]
    fn a_write_during_the_move_is_never_lost() {
        let t = setup();
        let p = t.root.join("p/old.jsonl");
        write(&p, BIG, 30);
        let md = fs::symlink_metadata(&p).unwrap();
        // Written after it was looked at, before the swap: it stays.
        fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"x").unwrap();
        let dest = crate::api::tiering::dest_for(&t.cold, &p);
        assert_eq!(move_out(&p, &dest, &md), Ok(false));
        assert!(!t.is_link("p/old.jsonl") && !dest.exists());
        // Written between the last check and the swap: carried over.
        let mut old = fs::File::open(&p).unwrap();
        let to = t.cold.join("copy");
        fs::write(&to, &fs::read(&p).unwrap()[..BIG]).unwrap();
        assert_eq!(late_bytes(&mut old, BIG as u64, &to).unwrap(), 1);
        assert_eq!(fs::read(&to).unwrap(), fs::read(&p).unwrap());
    }

    #[test]
    fn a_pass_is_due_when_never_run_or_old_and_sooner_when_critical() {
        let place = |on| super::super::Place { pattern: "~/.claude/projects".into(), idle_days: 14, on, files: true };
        let mut c = Config { places: vec![place(true)], ..Config::default() };
        assert!(due(&c, false, false, 1_000_000));
        c.files.insert("~/.claude/projects".into(), FilesReport { at: 1_000_000 - 2 * 3600, ..Default::default() });
        assert!(!due(&c, false, false, 1_000_000));
        assert!(due(&c, false, true, 1_000_000) && due(&c, true, false, 1_000_000));
        c.places = vec![place(false)];
        assert!(!due(&c, false, true, 1_000_000));
    }
}
