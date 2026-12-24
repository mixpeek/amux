//! The files a turn started from, kept so they can be put back.
//!
//! A "world" is a checkout described against a commit the remote already has:
//! the base commit, plus every path that differs from it (local commits, staged
//! and unstaged edits, deletions, untracked files). Contents are gzip blobs
//! named by hash under `~/.amux/replay/objects`; the manifest is split into 256
//! shards that are blobs too, so two turns that differ by one file share
//! everything else. The checkout, its index and its refs are only ever read.
//!
//! Why not git objects or `versions`: a snapshot ref in the worker's own
//! repository shows up in `git log --all` (a replayed worker could read its own
//! future there) and loose objects trigger the shared repository's gc; the
//! version store sweeps any blob without a version row.
//!
//! Left out, and named in the manifest: credential files, files over
//! [`max_file_bytes`], nested repositories and submodules. Ignored files are
//! not listed at all: git does not report them.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const GIT_TIMEOUT: Duration = Duration::from_secs(180);

pub fn max_file_bytes() -> u64 {
    std::env::var("AMUX_REPLAY_MAX_FILE_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(20) * 1_048_576
}

#[derive(Clone)]
pub struct ReplayStore {
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct World {
    pub id: String,
    pub files: usize,
    pub left_out: usize,
    pub bytes_added: u64,
}

/// What a file looked like when it was last hashed. A match means its bytes
/// are not read again.
type Seen = HashMap<String, (u64, i64, u64, String)>;

/// Bytes on disk per store, measured on first use and kept current by `put`.
/// Rows cannot answer this: files shared by two turns are charged to the first,
/// so deleting that turn would take bytes off the total that are still there.
static USED: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());

fn hex_sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// Run git at low priority, read only, killed after [`GIT_TIMEOUT`]: a hung
/// git must not hold the capture slot for ever.
fn git(dir: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let mut child = Command::new("nice")
        .args(["-n", "10", "git", "-C"])
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (Some(mut out), Some(mut err)) = (child.stdout.take(), child.stderr.take()) else {
        anyhow::bail!("git started without its output pipes");
    };
    let read_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        out.read_to_end(&mut b).map(|_| b)
    });
    let read_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Err(e) = err.read_to_end(&mut b) {
            tracing::warn!(error = %e, verdict = "replay_git_stderr_unread", "git's error text could not be read in full");
        }
        b
    });
    let t0 = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if t0.elapsed() > GIT_TIMEOUT {
            if let Err(e) = child.kill().and_then(|()| child.wait().map(|_| ())) {
                tracing::warn!(error = %e, verdict = "replay_git_kill_failed", "a git process past its time limit could not be ended");
            }
            anyhow::bail!("git {} did not finish in {}s", args.first().unwrap_or(&""), GIT_TIMEOUT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    let out = read_out.join().map_err(|_| anyhow::anyhow!("git output reader failed"))??;
    if !status.success() {
        let e = read_err.join().unwrap_or_default();
        anyhow::bail!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&e).trim());
    }
    Ok(out)
}

fn git_line(dir: &Path, args: &[&str]) -> Option<String> {
    git(dir, args).ok().map(|b| String::from_utf8_lossy(&b).trim().to_string()).filter(|s| !s.is_empty())
}

pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    git_line(dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

/// A remote address without the user name and password it may carry.
fn plain_url(u: &str) -> String {
    match u.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            format!("{scheme}://{}/{path}", host.rsplit('@').next().unwrap_or(host))
        }
        None => u.to_string(),
    }
}

/// A relative path that stays inside the folder it is joined to.
fn safe_rel(p: &str) -> bool {
    !p.is_empty()
        && Path::new(p).components().all(|c| matches!(c, Component::Normal(_)))
        && !p.split('/').any(|c| c.eq_ignore_ascii_case(".git"))
}

impl ReplayStore {
    pub fn at_home() -> Self {
        ReplayStore { dir: crate::config::amux_home().join("replay") }
    }

    fn blob_path(&self, sha: &str) -> PathBuf {
        self.dir.join("objects").join(&sha[..2]).join(format!("{sha}.gz"))
    }

    fn ensure(&self) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(self.dir.join("objects"))?;
        std::fs::create_dir_all(self.dir.join("seen"))?;
        // Workspaces hold whatever a worker was editing: this user only.
        std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))
    }

    /// Bytes the store's blobs take on disk. The first call walks the store.
    pub fn used(&self) -> u64 {
        *USED.lock().unwrap_or_else(|e| e.into_inner()).entry(self.dir.clone()).or_insert_with(|| {
            let shards = std::fs::read_dir(self.dir.join("objects")).into_iter().flatten().flatten();
            shards.flat_map(|s| std::fs::read_dir(s.path()).into_iter().flatten().flatten()).filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum()
        })
    }

    /// Store `bytes`; returns the hash and how many bytes that added on disk.
    fn put(&self, bytes: &[u8]) -> std::io::Result<(String, u64)> {
        let sha = hex_sha(bytes);
        let dest = self.blob_path(&sha);
        if dest.exists() {
            return Ok((sha, 0));
        }
        if let Some(shard) = dest.parent() {
            std::fs::create_dir_all(shard)?;
        }
        let tmp = dest.with_extension(format!("tmp-{}", ulid::Ulid::new()));
        let write = || -> std::io::Result<u64> {
            let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(&tmp)?, flate2::Compression::fast());
            gz.write_all(bytes)?;
            let n = gz.finish()?.metadata()?.len();
            std::fs::rename(&tmp, &dest)?;
            if let Some(used) = USED.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&self.dir) {
                *used += n;
            }
            Ok(n)
        };
        write().map(|n| (sha, n)).inspect_err(|_| {
            // Absent is the usual case: the file could not be created at all.
            if let Err(e) = std::fs::remove_file(&tmp) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(error = %e, path = %tmp.display(), verdict = "replay_partial_blob_left", "a partly written blob could not be removed");
                }
            }
        })
    }

    /// Read a blob and check it is what its name says.
    pub fn get(&self, sha: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()), "not a content hash: {sha:?}");
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(std::fs::File::open(self.blob_path(sha))?).read_to_end(&mut out)?;
        anyhow::ensure!(hex_sha(&out) == sha, "blob {sha} is damaged");
        Ok(out)
    }

    fn seen_path(&self, root: &Path) -> PathBuf {
        self.dir.join("seen").join(format!("{}.json.gz", &hex_sha(root.to_string_lossy().as_bytes())[..24]))
    }

    fn load_seen(&self, root: &Path) -> Seen {
        let read = || -> anyhow::Result<Seen> {
            let f = std::fs::File::open(self.seen_path(root))?;
            Ok(serde_json::from_reader(std::io::BufReader::new(flate2::read::GzDecoder::new(f)))?)
        };
        // Missing or unreadable means every file is hashed again, never that a
        // file is assumed unchanged.
        read().unwrap_or_default()
    }

    fn save_seen(&self, root: &Path, seen: &Seen) -> anyhow::Result<()> {
        let dest = self.seen_path(root);
        let tmp = dest.with_extension(format!("tmp-{}", ulid::Ulid::new()));
        let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(&tmp)?, flate2::Compression::fast());
        gz.write_all(&serde_json::to_vec(seen)?)?;
        gz.finish()?;
        std::fs::rename(&tmp, &dest)?;
        Ok(())
    }

    /// Record the checkout at `root` as it is now.
    pub fn capture(&self, root: &Path) -> anyhow::Result<World> {
        use std::os::unix::fs::MetadataExt;
        self.ensure()?;
        let head = git_line(root, &["rev-parse", "-q", "--verify", "HEAD^{commit}"]).unwrap_or_default();
        let base = ["origin/HEAD", "origin/main", "origin/master"]
            .iter()
            .filter(|_| !head.is_empty())
            .find_map(|r| git_line(root, &["merge-base", "HEAD", r]))
            .unwrap_or_default();
        // Every path that differs from the base. With no remote commit to
        // build on, that is every path, and the world stands alone.
        let mut paths: Vec<Vec<u8>> = Vec::new();
        if base.is_empty() {
            let all = git(root, &["ls-files", "-z", "-c", "-o", "--exclude-standard"])?;
            paths.extend(all.split(|b| *b == 0).filter(|s| !s.is_empty()).map(<[u8]>::to_vec));
        } else {
            let diff = git(root, &["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff", &base])?;
            let new = git(root, &["ls-files", "-z", "-o", "--exclude-standard"])?;
            for list in [&diff, &new] {
                paths.extend(list.split(|b| *b == 0).filter(|s| !s.is_empty()).map(<[u8]>::to_vec));
            }
        }
        paths.sort();
        paths.dedup();

        let (cap, old) = (max_file_bytes(), self.load_seen(root));
        let mut seen: Seen = HashMap::with_capacity(paths.len());
        let mut shards: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        let mut left_out: Vec<Value> = Vec::new();
        let (mut files, mut added) = (0usize, 0u64);
        for raw in paths {
            let Ok(rel) = String::from_utf8(raw) else {
                left_out.push(json!(["(a name that is not UTF-8)", "name", 0]));
                continue;
            };
            let rel = rel.trim_end_matches('/').to_string();
            let abs = root.join(&rel);
            let mut entry = |v: Value| {
                let parent = rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
                shards.entry(hex_sha(parent.as_bytes())[..2].to_string()).or_default().push(v);
            };
            let meta = match std::fs::symlink_metadata(&abs) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENOTDIR) => {
                    entry(json!([rel, "deleted"]));
                    continue;
                }
                Err(_) => {
                    left_out.push(json!([rel, "unreadable", 0]));
                    continue;
                }
            };
            if meta.is_symlink() {
                let target = std::fs::read_link(&abs)?;
                let (sha, n) = self.put(target.as_os_str().as_encoded_bytes())?;
                added += n;
                files += 1;
                entry(json!([rel, "link", sha]));
                continue;
            }
            let why = if meta.is_dir() {
                Some("nested repository")
            } else if !meta.is_file() {
                Some("not a regular file")
            } else if super::versions::never_store_reason(&abs).is_some() {
                Some("credential file")
            } else if meta.len() > cap {
                Some("too large")
            } else {
                None
            };
            if let Some(why) = why {
                left_out.push(json!([rel, why, meta.len()]));
                continue;
            }
            let stamp = (meta.len(), meta.mtime() * 1_000_000_000 + meta.mtime_nsec(), meta.ino());
            let known = old.get(&rel).filter(|(s, m, i, sha)| (*s, *m, *i) == stamp && self.blob_path(sha).exists());
            let sha = match known {
                Some((.., sha)) => sha.clone(),
                None => match std::fs::read(&abs) {
                    Ok(bytes) => {
                        let (sha, n) = self.put(&bytes)?;
                        added += n;
                        sha
                    }
                    Err(_) => {
                        left_out.push(json!([rel, "unreadable", meta.len()]));
                        continue;
                    }
                },
            };
            files += 1;
            entry(json!([rel, if meta.mode() & 0o111 != 0 { "exec" } else { "file" }, sha]));
            seen.insert(rel, (stamp.0, stamp.1, stamp.2, sha));
        }
        let mut index = BTreeMap::new();
        for (k, v) in &shards {
            let (sha, n) = self.put(&serde_json::to_vec(v)?)?;
            added += n;
            index.insert(k.clone(), sha);
        }
        let n_left = left_out.len();
        let manifest = json!({
            "v": 1, "root": root, "origin": git_line(root, &["remote", "get-url", "origin"]).map(|u| plain_url(&u)),
            "base": base, "head": head,
            "branch": git_line(root, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "shards": index, "files": files, "left_out": left_out,
        });
        let (id, n) = self.put(&serde_json::to_vec(&manifest)?)?;
        added += n;
        self.save_seen(root, &seen)?;
        Ok(World { id, files, left_out: n_left, bytes_added: added })
    }

    pub fn manifest(&self, world: &str) -> anyhow::Result<Value> {
        Ok(serde_json::from_slice(&self.get(world)?)?)
    }

    /// Every blob a world needs, itself included.
    pub fn blobs_of(&self, world: &str) -> anyhow::Result<HashSet<String>> {
        let mut out = HashSet::from([world.to_string()]);
        for sha in self.manifest(world)?["shards"].as_object().into_iter().flat_map(|m| m.values()).filter_map(Value::as_str) {
            out.insert(sha.to_string());
            let rows: Vec<Vec<Value>> = serde_json::from_slice(&self.get(sha)?)?;
            out.extend(rows.iter().filter_map(|r| r.get(2)).filter_map(Value::as_str).map(str::to_string));
        }
        Ok(out)
    }

    /// Rebuild a world in the new, empty folder `to`. The folder gets the base
    /// commit alone, with no later history, no remote and no other branches, so
    /// what runs in it cannot read what happened next.
    pub fn materialize(&self, world: &str, to: &Path) -> anyhow::Result<Value> {
        let m = self.manifest(world)?;
        let s = |k: &str| m[k].as_str().unwrap_or("").to_string();
        let (root, base, origin) = (s("root"), s("base"), s("origin"));
        std::fs::create_dir(to)?;
        git(to, &["init", "-q"])?;
        if !base.is_empty() {
            let from_disk = format!("file://{root}");
            let any_sha = "--upload-pack=git -c uploadpack.allowAnySHA1InWant=true upload-pack";
            if let Err(local) = git(to, &["fetch", "-q", "--no-tags", "--depth", "1", any_sha, &from_disk, &base]) {
                anyhow::ensure!(!origin.is_empty(), "the base commit could not be read: {local}");
                git(to, &["fetch", "-q", "--no-tags", "--depth", "1", &origin, &base])?;
            }
            git(to, &["-c", "advice.detachedHead=false", "-c", "core.hooksPath=/dev/null", "checkout", "-q", "--detach", &base])?;
        }
        let mut rows: Vec<Vec<String>> = Vec::new();
        for sha in m["shards"].as_object().into_iter().flat_map(|m| m.values()).filter_map(Value::as_str) {
            rows.extend(serde_json::from_slice::<Vec<Vec<String>>>(&self.get(sha)?)?);
        }
        // Deletions first and links last, so a file never lands through a link
        // and a folder can replace a file of the same name.
        rows.sort_by_key(|r| match r.get(1).map(String::as_str) {
            Some("deleted") => 0,
            Some("link") => 2,
            _ => 1,
        });
        let (mut written, mut deleted) = (0usize, 0usize);
        for r in &rows {
            let (rel, kind) = (r[0].as_str(), r[1].as_str());
            anyhow::ensure!(safe_rel(rel), "the manifest names a path outside the workspace: {rel:?}");
            let abs = to.join(rel);
            let mut up = to.to_path_buf();
            for c in Path::new(rel).parent().into_iter().flat_map(Path::components) {
                up.push(c);
                if std::fs::symlink_metadata(&up).is_ok_and(|m| !m.is_dir()) {
                    std::fs::remove_file(&up)?;
                }
            }
            if std::fs::symlink_metadata(&abs).is_ok_and(|m| !m.is_dir()) {
                std::fs::remove_file(&abs)?;
                deleted += (kind == "deleted") as usize;
            }
            if kind == "deleted" {
                continue;
            }
            if let Some(p) = abs.parent() {
                std::fs::create_dir_all(p)?;
            }
            // A folder the base had where this turn had a file: its files were
            // deleted above, so only empty folders are left.
            if abs.is_dir() {
                std::fs::remove_dir_all(&abs)?;
            }
            let bytes = self.get(r.get(2).map(String::as_str).unwrap_or(""))?;
            if kind == "link" {
                use std::os::unix::ffi::OsStrExt;
                std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(&bytes), &abs)?;
            } else {
                std::fs::write(&abs, bytes)?;
                if kind == "exec" {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&abs, std::fs::Permissions::from_mode(0o755))?;
                }
            }
            written += 1;
        }
        Ok(json!({"base": base, "head_then": m["head"], "branch_then": m["branch"], "files_written": written,
            "files_deleted": deleted, "left_out": m["left_out"]}))
    }

    /// Delete every blob no world in `keep` needs. The caller holds captures
    /// off. An unreadable kept world stops the sweep before anything goes.
    pub fn sweep(&self, keep: &HashSet<String>) -> anyhow::Result<(usize, u64)> {
        let mut live = HashSet::new();
        for w in keep {
            live.extend(self.blobs_of(w).map_err(|e| anyhow::anyhow!("world {w} could not be read, so nothing was deleted: {e}"))?);
        }
        // Measured again on the next use, also when this stops half way. Held
        // to the end, so nobody measures a half-swept store.
        let mut used = USED.lock().unwrap_or_else(|e| e.into_inner());
        used.remove(&self.dir);
        let (mut n, mut bytes) = (0, 0);
        for shard in std::fs::read_dir(self.dir.join("objects")).into_iter().flatten().flatten() {
            for f in std::fs::read_dir(shard.path()).into_iter().flatten().flatten() {
                let name = f.file_name().to_string_lossy().to_string();
                if !live.contains(name.split('.').next().unwrap_or("")) {
                    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                    std::fs::remove_file(f.path())?;
                    n += 1;
                    bytes += len;
                }
            }
        }
        Ok((n, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) {
        let ok = Command::new("git").arg("-C").arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
            .args(args).stdout(Stdio::null()).status().unwrap().success();
        assert!(ok, "git {args:?}");
    }

    /// A clone with a remote, one local commit, and every kind of change.
    fn lab() -> (tempfile::TempDir, PathBuf, ReplayStore) {
        let t = tempfile::tempdir().unwrap();
        let (up, wt) = (t.path().join("up"), t.path().join("wt"));
        std::fs::create_dir_all(up.join("dir")).unwrap();
        sh(&up, &["init", "-q", "-b", "main"]);
        for (f, c) in [("a.txt", "one\n"), ("gone.txt", "bye\n"), ("dir/keep.txt", "k\n"), (".gitignore", "*.log\n")] {
            std::fs::write(up.join(f), c).unwrap();
        }
        sh(&up, &["add", "-A"]);
        sh(&up, &["commit", "-q", "-m", "base"]);
        sh(t.path(), &["clone", "-q", up.to_str().unwrap(), wt.to_str().unwrap()]);
        std::fs::write(wt.join("local.txt"), "a local commit\n").unwrap();
        sh(&wt, &["add", "-A"]);
        sh(&wt, &["commit", "-q", "-m", "local"]);
        std::fs::write(wt.join("a.txt"), "two\n").unwrap();
        std::fs::remove_file(wt.join("gone.txt")).unwrap();
        std::fs::write(wt.join("new file.txt"), "untracked\n").unwrap();
        std::fs::write(wt.join("run.sh"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(wt.join("run.sh"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("a.txt", wt.join("ln")).unwrap();
        std::fs::write(wt.join("noise.log"), "ignored\n").unwrap();
        std::fs::write(wt.join("prod.env"), "SECRET=hunter2\n").unwrap();
        let store = ReplayStore { dir: t.path().join("replay") };
        (t, wt, store)
    }

    #[test]
    fn a_world_comes_back_exactly_and_the_checkout_is_untouched() {
        let (t, wt, store) = lab();
        let index = std::fs::read(wt.join(".git/index")).unwrap();
        let w = store.capture(&wt).unwrap();
        assert_eq!(std::fs::read(wt.join(".git/index")).unwrap(), index, "capture writes nothing to the checkout");
        assert_eq!(w.left_out, 1, "the credential file is named, not kept");

        // The worker goes on: edits and commits what happened next.
        std::fs::write(wt.join("a.txt"), "THE FUTURE\n").unwrap();
        sh(&wt, &["add", "-A"]);
        sh(&wt, &["commit", "-q", "-m", "the answer"]);

        let to = t.path().join("world");
        store.materialize(&w.id, &to).unwrap();
        let read = |f: &str| std::fs::read_to_string(to.join(f)).unwrap();
        assert_eq!((read("a.txt"), read("local.txt"), read("new file.txt")),
            ("two\n".into(), "a local commit\n".into(), "untracked\n".into()));
        assert_eq!(read("dir/keep.txt"), "k\n", "unchanged files come from the base commit");
        assert!(!to.join("gone.txt").exists() && !to.join("noise.log").exists() && !to.join("prod.env").exists());
        assert_eq!(std::fs::read_link(to.join("ln")).unwrap(), PathBuf::from("a.txt"));
        assert_ne!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(to.join("run.sh")).unwrap().permissions()) & 0o111, 0);
        let log = String::from_utf8(git(&to, &["log", "--all", "--format=%s"]).unwrap()).unwrap();
        assert_eq!(log.trim(), "base", "a rebuilt world must not hold later commits");
    }

    #[test]
    fn an_unchanged_checkout_adds_nothing_and_a_changed_one_is_a_new_world() {
        let (_t, wt, store) = lab();
        let a = store.capture(&wt).unwrap();
        assert!(a.bytes_added > 0);
        let b = store.capture(&wt).unwrap();
        assert_eq!((b.id == a.id, b.bytes_added), (true, 0));
        std::fs::write(wt.join("a.txt"), "six\n").unwrap();
        assert_ne!(store.capture(&wt).unwrap().id, a.id, "same size, new content");
    }

    #[test]
    fn a_repository_with_no_remote_is_kept_whole() {
        let t = tempfile::tempdir().unwrap();
        let wt = t.path().join("solo");
        std::fs::create_dir(&wt).unwrap();
        sh(&wt, &["init", "-q", "-b", "main"]);
        std::fs::write(wt.join("x"), "x\n").unwrap();
        sh(&wt, &["add", "-A"]);
        sh(&wt, &["commit", "-q", "-m", "x"]);
        let store = ReplayStore { dir: t.path().join("replay") };
        let w = store.capture(&wt).unwrap();
        std::fs::remove_dir_all(&wt).unwrap();
        store.materialize(&w.id, &t.path().join("out")).unwrap();
        assert_eq!(std::fs::read_to_string(t.path().join("out/x")).unwrap(), "x\n");
    }

    #[test]
    fn a_sweep_keeps_what_a_kept_world_needs_and_a_damaged_blob_is_refused() {
        let (t, wt, store) = lab();
        let a = store.capture(&wt).unwrap();
        std::fs::write(wt.join("a.txt"), "three\n").unwrap();
        let before = store.used();
        let b = store.capture(&wt).unwrap();
        assert_eq!(store.used(), before + b.bytes_added);
        let (n, freed) = store.sweep(&HashSet::from([b.id.clone()])).unwrap();
        assert!(n > 0);
        // The files `a` paid for and `b` still needs are still on disk, so
        // they still count against the cap.
        assert_eq!(store.used(), before + b.bytes_added - freed);
        assert!(store.used() > b.bytes_added);
        assert!(store.manifest(&a.id).is_err(), "the forgotten world is gone");
        store.materialize(&b.id, &t.path().join("b")).unwrap();
        // A hash that names other bytes is never handed back as the original.
        let sha = hex_sha(b"three\n");
        let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(store.blob_path(&sha)).unwrap(), flate2::Compression::fast());
        gz.write_all(b"other\n").unwrap();
        gz.finish().unwrap();
        assert!(store.materialize(&b.id, &t.path().join("c")).unwrap_err().to_string().contains("damaged"));
    }

    #[test]
    fn a_manifest_cannot_write_outside_the_workspace_and_urls_lose_their_password() {
        for bad in ["../x", "/etc/x", "a/../../x", "", ".git/hooks/post-checkout"] {
            assert!(!safe_rel(bad), "{bad}");
        }
        assert!(safe_rel("a/b c.txt") && safe_rel(".github/x"));
        assert_eq!(plain_url("https://user:tok@github.com/a/b.git"), "https://github.com/a/b.git");
        assert_eq!(plain_url("git@github.com:a/b.git"), "git@github.com:a/b.git");
    }
}
