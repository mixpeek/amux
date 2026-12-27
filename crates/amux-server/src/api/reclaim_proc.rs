//! The disk scan's walk, in a process of its own.
//!
//! A full walk takes from 10 minutes to about an hour, and this server restarts
//! on most commits to main. The walk ran on a thread of the server, so a restart
//! ended it: every scan from 2026-11-20 to 2026-12-25 finished `interrupted`, and
//! the Disk tab's map was five weeks old while the Mac ran out of space.
//!
//! Now the server starts itself again as `amux-server-rs disk-walk <dir>`. That
//! process only walks: it reads `cfg.json`, keeps `pos.json` current, and writes
//! `out.json` when done. The server follows those files, and after a restart the
//! new one picks up the same scan (`adoptable`). The database stays with the
//! server. The process holds a lock on `lock` for its whole life, which says it
//! is running better than a pid that may have been reused.

use super::{Acc, Finding, ProgressFn, ScanCfg, ScanPos, WalkOut};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const ARG: &str = "disk-walk";
/// How long a new process may take to lock its folder.
const START_GRACE: Duration = Duration::from_secs(20);

/// Set by the real server's `main`. A test binary would otherwise start itself.
static OWN_BINARY: AtomicBool = AtomicBool::new(false);

pub fn main_if_called() -> Option<i32> {
    OWN_BINARY.store(true, Ordering::Relaxed);
    let mut args = std::env::args_os().skip(1);
    if args.next()? != ARG {
        return None;
    }
    let Some(dir) = args.next().map(PathBuf::from) else {
        eprintln!("usage: amux-server-rs {ARG} <scan folder>");
        return Some(2);
    };
    match walk_here(&dir) {
        Ok(()) => Some(0),
        Err(e) => {
            eprintln!("{ARG}: {}: {e}", dir.display());
            Some(1)
        }
    }
}

pub(super) fn base() -> PathBuf {
    crate::config::amux_home().join("scans")
}

fn write_json(dir: &Path, name: &str, v: &Value) -> std::io::Result<()> {
    let tmp = dir.join(format!("{name}.tmp"));
    std::fs::write(&tmp, v.to_string())?;
    std::fs::rename(&tmp, dir.join(name))
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

/// A lock on the folder's `lock` file, or None when `wait` is false and another
/// process has it.
fn lock(dir: &Path, wait: bool) -> std::io::Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("lock"))?;
    let how = if wait { libc::LOCK_EX } else { libc::LOCK_EX | libc::LOCK_NB };
    // SAFETY: `f` is open for the call; the lock lasts as long as it does.
    if unsafe { libc::flock(f.as_raw_fd(), how) } == 0 {
        return Ok(Some(f));
    }
    let e = std::io::Error::last_os_error();
    if e.kind() == std::io::ErrorKind::WouldBlock { Ok(None) } else { Err(e) }
}

fn alive(dir: &Path) -> bool {
    dir.is_dir() && matches!(lock(dir, false), Ok(None))
}

/// Whether a scan left by an earlier server is still walking, or finished while
/// no server was there to take its result.
pub(super) fn adoptable(dir: &Path) -> bool {
    alive(dir) || dir.join("out.json").is_file()
}

// ── the walking process ─────────────────────────────────────────────────────

fn walk_here(dir: &Path) -> Result<(), String> {
    let _held = lock(dir, true).map_err(|e| e.to_string())?;
    let v = read_json(&dir.join("cfg.json")).ok_or("cfg.json is missing or not valid")?;
    let cfg = cfg_from(&v).ok_or("cfg.json lacks a field")?;
    let skip: HashSet<PathBuf> = paths(&v["skip"]).into_iter().collect();
    let pos = Arc::new(ScanPos::new());
    let counts: Arc<[AtomicU64; 3]> = Arc::default();
    let done = Arc::new(AtomicBool::new(false));
    let reporter = {
        let (pos, counts, done, dir) = (pos.clone(), counts.clone(), done.clone(), dir.to_path_buf());
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                let (path, phase, quiet) = pos.read();
                let [d, f, b] = [0, 1, 2].map(|i| counts[i].load(Ordering::Relaxed));
                let v = json!({"pid": std::process::id(), "path": path, "phase": phase, "quiet_s": quiet, "dirs": d, "files": f, "bytes": b});
                if let Err(e) = write_json(&dir, "pos.json", &v) {
                    eprintln!("{ARG}: could not report progress: {e}");
                }
                std::thread::sleep(Duration::from_millis(700));
            }
        })
    };
    let out = super::walk(&cfg, &AtomicBool::new(false), &pos, &skip, &mut |d, f, b, _, _| {
        for (i, n) in [d, f, b].into_iter().enumerate() {
            counts[i].store(n, Ordering::Relaxed);
        }
    });
    done.store(true, Ordering::Relaxed);
    if reporter.join().is_err() {
        eprintln!("{ARG}: the progress reporter failed");
    }
    write_json(dir, "out.json", &out_to(&out)).map_err(|e| format!("could not save the result: {e}"))
}

// ── the server's side ───────────────────────────────────────────────────────

/// Start the walk for scan `id`. None when this binary cannot (a test) or the
/// start failed; the caller then walks on its own thread.
pub(super) fn start(id: &str, cfg: &ScanCfg, skip: &HashSet<PathBuf>) -> Option<PathBuf> {
    if !OWN_BINARY.load(Ordering::Relaxed) {
        return None;
    }
    let dir = base().join(id);
    match spawn(&dir, cfg, skip) {
        Ok(()) => Some(dir),
        Err(e) => {
            tracing::warn!(scan = %id, error = %e, verdict = "reclaim_walk_process_failed", "could not start the walk's own process; walking in the server");
            None
        }
    }
}

fn spawn(dir: &Path, cfg: &ScanCfg, skip: &HashSet<PathBuf>) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    std::fs::create_dir_all(dir)?;
    write_json(dir, "cfg.json", &cfg_to(cfg, skip))?;
    let log = std::fs::File::create(dir.join("stderr"))?;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.arg(ARG).arg(dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    // Its own session, so what stops the server's process group leaves it be.
    // SAFETY: setsid is async-signal-safe and the closure does nothing else.
    unsafe {
        cmd.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || child.wait()); // so it does not stay a zombie
    Ok(())
}

fn kill(dir: &Path) {
    let pid = read_json(&dir.join("pos.json")).and_then(|v| v["pid"].as_i64());
    if let Some(pid) = pid.filter(|p| *p > 1 && alive(dir)) {
        // SAFETY: a plain signal, to the process that holds this folder's lock.
        if unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } != 0 {
            tracing::warn!(pid, error = %std::io::Error::last_os_error(), verdict = "reclaim_walk_kill_failed", "could not stop the walk's process");
        }
    }
}

/// Follow the walk in `dir` to its end. None when its process ended with no
/// result. A cancelled scan's process is stopped and its result is empty.
pub(super) fn follow(dir: &Path, pos: &ScanPos, cancel: &AtomicBool, progress: &mut ProgressFn<'_>) -> Option<WalkOut> {
    let started = Instant::now();
    let mut last = (Value::Null, f64::MAX);
    let out = loop {
        if cancel.load(Ordering::Relaxed) {
            kill(dir);
            break Some(WalkOut::default());
        }
        // Asked before looking for the result: it is written before the lock goes.
        let running = alive(dir);
        if dir.join("out.json").is_file() {
            // Taken by rename, so of two servers only one records it.
            let taken = dir.join("taken.json");
            break std::fs::rename(dir.join("out.json"), &taken).ok().and_then(|()| read_json(&taken)).and_then(|v| out_from(&v));
        }
        if !running && started.elapsed() > START_GRACE {
            break None;
        }
        if let Some(mut v) = read_json(&dir.join("pos.json")) {
            let quiet = v["quiet_s"].as_f64().unwrap_or(0.0);
            v["quiet_s"] = Value::Null;
            // Only a walk that moved resets the stall clock and is reported.
            if v != last.0 || quiet < last.1 {
                let path = PathBuf::from(v["path"].as_str().unwrap_or(""));
                let n = |k: &str| v[k].as_u64().unwrap_or(0);
                progress(n("dirs"), n("files"), n("bytes"), &path, &mut Vec::new());
                pos.set(&path, intern(v["phase"].as_str().unwrap_or("")));
            }
            last = (v, quiet);
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    if out.is_none() {
        let said = std::fs::read_to_string(dir.join("stderr")).unwrap_or_default();
        tracing::warn!(dir = %dir.display(), said = %said.trim(), verdict = "reclaim_walk_process_lost", "the walk's process ended without a result");
    }
    if let Err(e) = std::fs::remove_dir_all(dir) {
        tracing::warn!(dir = %dir.display(), error = %e, verdict = "reclaim_walk_folder_left", "could not remove a finished scan's folder");
    }
    out
}

// ── what crosses between them ───────────────────────────────────────────────

/// Categories, kinds and phases are `&'static str` in the walk: a few fixed words.
fn intern(s: &str) -> &'static str {
    static WORDS: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut w = WORDS.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    if let Some(x) = w.get(s) {
        return x;
    }
    let x: &'static str = Box::leak(s.to_string().into_boxed_str());
    w.insert(x);
    x
}

fn text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn paths(v: &Value) -> Vec<PathBuf> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str()).map(PathBuf::from).collect()
}

fn cfg_to(c: &ScanCfg, skip: &HashSet<PathBuf>) -> Value {
    json!({"roots": c.roots.iter().map(|p| text(p)).collect::<Vec<_>>(), "tree_depth": c.tree_depth, "large_file_floor": c.large_file_floor,
        "stale_age_secs": c.stale_age_secs, "include_devtools": c.include_devtools, "home": text(&c.home),
        "skip": skip.iter().map(|p| text(p)).collect::<Vec<_>>()})
}

fn cfg_from(v: &Value) -> Option<ScanCfg> {
    Some(ScanCfg {
        roots: paths(&v["roots"]),
        tree_depth: v["tree_depth"].as_i64()? as i32,
        large_file_floor: v["large_file_floor"].as_u64()?,
        stale_age_secs: v["stale_age_secs"].as_i64()?,
        include_devtools: v["include_devtools"].as_bool()?,
        home: PathBuf::from(v["home"].as_str()?),
    })
}

/// The scan's settings, for the server that takes it over.
pub(super) fn cfg_of(dir: &Path) -> Option<ScanCfg> {
    cfg_from(&read_json(&dir.join("cfg.json"))?)
}

fn out_to(o: &WalkOut) -> Value {
    json!({
        "dirs": o.dirs, "files": o.files, "bytes": o.bytes,
        "skipped": o.skipped.iter().map(|p| text(p)).collect::<Vec<_>>(),
        "timed_out": o.timed_out.iter().map(|p| text(p)).collect::<Vec<_>>(),
        "tree": o.tree.iter().map(|(p, a)| json!([text(p), a.bytes, a.files, a.newest_mtime, a.kinds])).collect::<Vec<_>>(),
        "findings": o.findings.iter().map(|f| json!({"category": f.category, "path": text(&f.path), "bytes": f.bytes, "file_count": f.file_count,
            "mtime": f.mtime, "regenerable": f.regenerable, "detail": f.detail})).collect::<Vec<_>>(),
    })
}

fn out_from(v: &Value) -> Option<WalkOut> {
    let mut o = WalkOut {
        dirs: v["dirs"].as_u64()?,
        files: v["files"].as_u64()?,
        bytes: v["bytes"].as_u64()?,
        skipped: paths(&v["skipped"]),
        timed_out: paths(&v["timed_out"]),
        ..Default::default()
    };
    for t in v["tree"].as_array()? {
        let kinds = t[4].as_object()?.iter().map(|(k, n)| (intern(k), n.as_u64().unwrap_or(0))).collect();
        let acc = Acc { bytes: t[1].as_u64()?, files: t[2].as_u64()?, newest_mtime: t[3].as_i64()?, kinds, guarded: Vec::new() };
        o.tree.insert(PathBuf::from(t[0].as_str()?), acc);
    }
    for f in v["findings"].as_array()? {
        o.findings.push(Finding {
            category: intern(f["category"].as_str()?),
            path: PathBuf::from(f["path"].as_str()?),
            bytes: f["bytes"].as_u64()?,
            file_count: f["file_count"].as_u64()?,
            mtime: f["mtime"].as_i64()?,
            regenerable: f["regenerable"].as_bool()?,
            detail: f["detail"].as_str()?.to_string(),
        });
    }
    Some(o)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A tree to scan and a folder for its scan, as `start` lays it out.
    fn ready() -> (tempfile::TempDir, ScanCfg, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let b = d.path().canonicalize().unwrap();
        fs::create_dir_all(b.join("home/a/b")).unwrap();
        fs::write(b.join("home/a/b/big.mp4"), vec![1u8; 300_000]).unwrap();
        fs::write(b.join("home/a/small.txt"), "x").unwrap();
        let cfg = ScanCfg { roots: vec![b.join("home")], tree_depth: 3, large_file_floor: 100_000, stale_age_secs: 86_400, include_devtools: false, home: b.join("home") };
        let dir = b.join("scans/S1");
        fs::create_dir_all(&dir).unwrap();
        write_json(&dir, "cfg.json", &cfg_to(&cfg, &HashSet::new())).unwrap();
        (d, cfg, dir)
    }

    fn follow_quietly(dir: &Path, cancel: bool) -> Option<WalkOut> {
        follow(dir, &ScanPos::new(), &AtomicBool::new(cancel), &mut |_, _, _, _, _| {})
    }

    #[test]
    fn a_walk_in_its_own_process_returns_what_a_walk_here_does() {
        let (_d, cfg, dir) = ready();
        let here = super::super::walk(&cfg, &AtomicBool::new(false), &ScanPos::new(), &HashSet::new(), &mut |_, _, _, _, _| {});
        assert!(here.files == 2 && !here.findings.is_empty() && !here.tree.is_empty());
        walk_here(&dir).unwrap();
        assert!(adoptable(&dir) && !alive(&dir), "finished with no server there: its result waits");
        let there = follow_quietly(&dir, false).unwrap();
        assert_eq!(out_to(&there)["findings"], out_to(&here)["findings"]);
        assert_eq!((there.dirs, there.files, there.bytes, there.tree.len()), (here.dirs, here.files, here.bytes, here.tree.len()));
        for (p, a) in &here.tree {
            assert_eq!((there.tree[p].bytes, &there.tree[p].kinds), (a.bytes, &a.kinds), "{}", p.display());
        }
        assert!(!dir.exists(), "nothing is left behind");
    }

    #[test]
    fn a_walk_still_running_is_known_by_its_lock_and_a_cancel_ends_the_wait() {
        let (_d, _cfg, dir) = ready();
        assert!(!adoptable(&dir), "never started");
        let held = lock(&dir, true).unwrap();
        assert!(alive(&dir) && adoptable(&dir));
        drop(held);
        assert!(!alive(&dir));
        assert_eq!(follow_quietly(&dir, true).unwrap().files, 0);
        assert!(!alive(Path::new("/nonexistent/scan")));
    }
}
