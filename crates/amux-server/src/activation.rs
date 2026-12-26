//! Verify installed bytes before deciding whether an mtime change merits exec,
//! and say which commit this process serves.
use std::path::{Path, PathBuf};

pub fn file_build_hash(path: &Path) -> std::io::Result<String> {
    use sha2::Digest;
    let mut file = std::fs::File::open(path)?;
    let mut hash = sha2::Sha256::new();
    std::io::copy(&mut file, &mut hash)?;
    Ok(hex::encode(&hash.finalize()[..8]))
}

/// The receipt the builder writes beside the installed binary:
/// `{"sha": <commit>, "build": <file_build_hash of the binary>}`.
pub fn receipt_path(exe: &Path) -> PathBuf {
    exe.with_file_name(format!(
        "{}.identity.json",
        exe.file_name().unwrap_or_default().to_string_lossy()
    ))
}

static COMPILED: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();

/// The commit this binary was built from, when its builder said so (AMUX_SOURCE_COMMIT, read
/// by main.rs). The library never reads it: a commit that changes no source must compile nothing.
pub fn set_compiled(commit: Option<&str>) {
    let sha = commit.map(str::trim).filter(|c| {
        let hex = c.strip_suffix("-dirty").unwrap_or(c);
        hex.len() >= 12 && hex.bytes().all(|b| b.is_ascii_hexdigit())
    });
    let _ = COMPILED.set(match sha {
        Some(c) => (c.to_owned(), format!("{}{}", &c[..12], if c.ends_with("-dirty") { "-dirty" } else { "" })),
        None => ("unknown".to_owned(), "unknown".to_owned()),
    });
}

/// (full, short) of [`set_compiled`], or "unknown": a deployed server's commit is in its receipt.
pub fn compiled() -> (&'static str, &'static str) {
    let c = COMPILED.get_or_init(|| ("unknown".to_owned(), "unknown".to_owned()));
    (&c.0, &c.1)
}

fn is_full_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The commit a process serves, and where that answer came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    pub full: String,
    pub short: String,
    /// "receipt": the builder's receipt names these exact bytes. "compiled":
    /// what the build named itself ([`compiled`]).
    pub source: &'static str,
    /// The dashboard snapshot the receipt names (`dashboard_dir`), served in
    /// place of the embedded copy. Only a receipt for these bytes names one.
    pub dashboard_dir: Option<PathBuf>,
}

/// A commit whose compile inputs equal the installed build's needs no compile
/// (scripts/rust-auto-build.sh re-stamps the receipt instead), so the bytes
/// can serve a later commit than the one they were compiled at. The receipt
/// names it, and is believed only when its `build` is this process's own hash:
/// a receipt for other bytes says nothing about these.
pub fn served_from(receipt: Option<&[u8]>, running_build: &str, compiled_full: &str, compiled_short: &str) -> Served {
    let compiled = Served {
        full: compiled_full.to_owned(),
        short: compiled_short.to_owned(),
        source: "compiled",
        dashboard_dir: None,
    };
    let Some(bytes) = receipt else { return compiled };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) else { return compiled };
    match (v["sha"].as_str(), v["build"].as_str()) {
        (Some(sha), Some(build)) if build == running_build && is_full_sha(sha) => Served {
            full: sha.to_owned(),
            short: sha[..12].to_owned(),
            source: "receipt",
            dashboard_dir: v["dashboard_dir"].as_str().filter(|d| !d.is_empty()).map(PathBuf::from),
        },
        _ => compiled,
    }
}

/// What [`advance`] took since the start. Each value is leaked: one small record per deploy.
static ADVANCED: std::sync::RwLock<Option<&'static Served>> = std::sync::RwLock::new(None);
/// Told after [`advance`], for what runs once per deployed commit (deploy_wake).
pub static ADVANCED_TO: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// The commit a re-stamped receipt moves this process to without a restart: a later commit, for
/// these exact bytes, that serves the dashboard already being served. Anything else is `None`,
/// and the caller execs as it always did.
pub fn advance_from(running: &Served, receipt: &[u8], running_build: &str) -> Option<Served> {
    let next = served_from(Some(receipt), running_build, "", "");
    (next.source == "receipt" && next.full != running.full && next.dashboard_dir == running.dashboard_dir).then_some(next)
}

/// Take the commit of the receipt beside `exe`, when [`advance_from`] allows it.
///
/// A restart is dear: on 2026-12-26 each one read 25 GB or more from disk, and 9 of that day's 45
/// (49 of 98 two days before) were for commits that changed nothing in the program.
pub fn advance(exe: &Path, running_build: &str) -> Option<&'static Served> {
    let next = advance_from(served(), &std::fs::read(receipt_path(exe)).ok()?, running_build)?;
    let next: &'static Served = Box::leak(Box::new(next));
    *ADVANCED.write().unwrap_or_else(|p| p.into_inner()) = Some(next);
    ADVANCED_TO.notify_one();
    Some(next)
}

/// The commit this process serves: the receipt's when it names these bytes,
/// else the compiled stamp. A new commit arrives by exec, or by [`advance`].
pub fn served() -> &'static Served {
    if let Some(s) = *ADVANCED.read().unwrap_or_else(|p| p.into_inner()) {
        return s;
    }
    static SERVED: std::sync::OnceLock<Served> = std::sync::OnceLock::new();
    SERVED.get_or_init(|| {
        let receipt = std::env::current_exe().ok().and_then(|exe| std::fs::read(receipt_path(&exe)).ok());
        // Hash the executable only when there is a receipt to check it against:
        // the first call can be inside a handler, and a binary with no receipt
        // (a test, a hand build) must not pay for reading itself there.
        let running = if receipt.is_some() { crate::build_hash() } else { String::new() };
        let mut served = served_from(receipt.as_deref(), &running,
            compiled().0, compiled().1);
        // A receipt that names a dashboard snapshot claims its commit only if
        // the snapshot is what this process serves. Otherwise it serves the
        // embedded copy and says the compiled commit, so the builder sees the
        // re-stamp was not adopted, restores the receipt and compiles.
        if let Some(dir) = served.dashboard_dir.clone() {
            match amux_dashboard::use_snapshot(&dir) {
                Ok(o) => tracing::info!(verdict = "dashboard_snapshot_served", dir = %dir.display(),
                    version = %o.version, embedded_version = amux_dashboard::ASSET_VER, commit = %served.full,
                    measured = true, n_considered = 1, "dashboard assets served from the deployed snapshot"),
                Err(error) => {
                    tracing::warn!(verdict = "dashboard_snapshot_refused", dir = %dir.display(), %error,
                        receipt_commit = %served.full, measured = true, n_considered = 1,
                        "the receipt's dashboard snapshot cannot be served; serving the embedded copy as the compiled commit");
                    served = served_from(None, "", compiled().0, compiled().1);
                }
            }
        }
        tracing::info!(verdict = "served_commit_measured", commit = %served.full, source = served.source,
            build_commit = compiled().0, measured = true,
            "this process serves this commit");
        served
    })
}

#[derive(Debug)]
pub struct Candidate {
    pub build: String,
    pub commit: Option<String>,
}

impl Candidate {
    pub fn read(exe: &Path) -> anyhow::Result<Self> {
        let build = file_build_hash(exe)?;
        let receipt = receipt_path(exe);
        let commit = match std::fs::read(receipt) {
            Ok(bytes) => {
                let v: serde_json::Value = serde_json::from_slice(&bytes)?;
                anyhow::ensure!(v["build"].as_str() == Some(build.as_str()), "installed identity hash does not match executable; install may still be in flight");
                Some(
                    v["sha"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("installed identity has no sha"))?
                        .to_owned(),
                )
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        Ok(Self { build, commit })
    }

    pub fn skip_reason(&self, running_commit: &str, running_build: &str) -> Option<&'static str> {
        if self.build == running_build {
            // The same bytes with a receipt for another commit is a deploy that
            // needed no compile: exec so the new process serves that commit.
            return match self.commit.as_deref() {
                Some(c) if is_full_sha(c) && c != running_commit => None,
                _ => Some("same_binary"),
            };
        }
        let clean = is_full_sha(running_commit);
        if clean && self.commit.as_deref() == Some(running_commit) {
            return Some("same_revision");
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_bytes_and_receipt_control_adoption() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("server");
        let receipt = d.path().join("server.identity.json");
        let sha = "a".repeat(40);
        std::fs::write(&exe, b"first build").unwrap();
        let original = file_build_hash(&exe).unwrap();
        assert_eq!(
            Candidate::read(&exe).unwrap().skip_reason(&sha, &original),
            Some("same_binary")
        );
        // A non-reproducible rebuild of the SAME revision must not exec.
        std::fs::write(&exe, b"same source, different build directory").unwrap();
        let build = file_build_hash(&exe).unwrap();
        std::fs::write(
            &receipt,
            serde_json::json!({"sha":sha,"build":build}).to_string(),
        )
        .unwrap();
        let candidate = Candidate::read(&exe).unwrap();
        assert_eq!(
            candidate.skip_reason(&sha, &original),
            Some("same_revision")
        );
        assert_eq!(candidate.skip_reason(&"b".repeat(40), &original), None);
        assert_eq!(candidate.skip_reason("unknown", &original), None);
        // A foreign overwrite cannot borrow the previous install's identity.
        std::fs::write(&exe, b"foreign overwrite").unwrap();
        assert!(Candidate::read(&exe)
            .unwrap_err()
            .to_string()
            .contains("hash does not match"));
        std::fs::remove_file(&receipt).unwrap();
        assert_eq!(
            Candidate::read(&exe).unwrap().skip_reason(&sha, &original),
            None
        );
    }

    #[test]
    fn a_receipt_for_these_bytes_and_a_new_commit_is_adopted() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("server");
        std::fs::write(&exe, b"one build").unwrap();
        let build = file_build_hash(&exe).unwrap();
        let (old, new) = ("a".repeat(40), "b".repeat(40));
        let stamp = |sha: &str| std::fs::write(receipt_path(&exe), serde_json::json!({"sha":sha,"build":build}).to_string()).unwrap();
        stamp(&old);
        assert_eq!(Candidate::read(&exe).unwrap().skip_reason(&old, &build), Some("same_binary"));
        stamp(&new);
        assert_eq!(Candidate::read(&exe).unwrap().skip_reason(&old, &build), None,
            "same bytes re-stamped for a later commit is a deploy");
        stamp("not-a-sha");
        assert_eq!(Candidate::read(&exe).unwrap().skip_reason(&old, &build), Some("same_binary"));
    }

    /// Equal source must be an equal program, so nothing cargo compiles into the library or its
    /// tests may name the commit (2026-12-26: 131 s of compile for a docs commit).
    #[test]
    fn the_library_never_reads_the_commit() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let script = std::fs::read_to_string(dir.join("build_script.rs")).unwrap();
        for word in ["rustc-env", "rev-parse", "Command::new"] {
            assert!(!script.contains(word), "build_script.rs has {word}: its output is compiled into every target");
        }
        let (mut todo, mut found, mut read) = (vec![dir.join("src")], Vec::new(), 0);
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    todo.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") && p != dir.join("src/main.rs") && p != dir.join("src/activation.rs") {
                    read += 1;
                    let s = std::fs::read_to_string(&p).unwrap();
                    if s.contains("env!(\"AMUX_SOURCE_COMMIT") || s.contains("env!(\"AMUX_BUILD_COMMIT") {
                        found.push(p);
                    }
                }
            }
        }
        assert!(read > 300, "read only {read} files");
        assert!(found.is_empty(), "{found:?} compile the commit in; use activation::compiled()");
    }

    #[test]
    fn a_restart_is_saved_only_for_these_bytes_and_this_dashboard() {
        let (old, new) = ("a".repeat(40), "b".repeat(40));
        let running = |dir: Option<&str>| Served { full: old.clone(), short: old[..12].into(), source: "receipt", dashboard_dir: dir.map(PathBuf::from) };
        let receipt = |sha: &str, build: &str, dir: Option<&str>| serde_json::json!({"sha": sha, "build": build, "dashboard_dir": dir}).to_string().into_bytes();
        for dir in [None, Some("/snaps/x")] {
            let got = advance_from(&running(dir), &receipt(&new, "b1", dir), "b1").expect("nothing changed but the commit");
            assert_eq!((got.full.as_str(), got.short.as_str(), got.dashboard_dir), (new.as_str(), &new[..12], dir.map(PathBuf::from)));
        }
        for (why, r) in [
            ("other bytes", receipt(&new, "b2", None)),
            ("a changed dashboard", receipt(&new, "b1", Some("/snaps/y"))),
            ("the commit it already serves", receipt(&old, "b1", None)),
            ("no commit", receipt("main", "b1", None)),
            ("no receipt", b"{".to_vec()),
        ] {
            assert_eq!(advance_from(&running(None), &r, "b1"), None, "{why}");
        }
        assert_eq!(advance_from(&running(Some("/snaps/x")), &receipt(&new, "b1", None), "b1"), None, "back to the embedded dashboard");
    }

    #[test]
    fn the_served_commit_comes_from_a_receipt_only_for_these_bytes() {
        let sha = "c".repeat(40);
        let receipt = serde_json::json!({"sha":sha,"build":"0123456789abcdef"}).to_string();
        let served = served_from(Some(receipt.as_bytes()), "0123456789abcdef", "f".repeat(40).as_str(), "ffffffffffff");
        assert_eq!((served.full.as_str(), served.short.as_str(), served.source), (sha.as_str(), &sha[..12], "receipt"));
        for (bytes, build) in [(Some(receipt.as_bytes()), "fedcba9876543210"), (None, "0123456789abcdef"),
                               (Some(b"not json".as_slice()), "0123456789abcdef")] {
            let s = served_from(bytes, build, "deadbeef", "deadbeef");
            assert_eq!((s.full.as_str(), s.source), ("deadbeef", "compiled"));
        }
        assert_eq!(served.dashboard_dir, None);
        let with_dir = serde_json::json!({"sha":sha,"build":"0123456789abcdef","dashboard_dir":"/snap/x"}).to_string();
        let s = served_from(Some(with_dir.as_bytes()), "0123456789abcdef", "deadbeef", "deadbeef");
        assert_eq!(s.dashboard_dir.as_deref(), Some(Path::new("/snap/x")));
        let s = served_from(Some(with_dir.as_bytes()), "fedcba9876543210", "deadbeef", "deadbeef");
        assert_eq!(s.dashboard_dir, None, "a receipt for other bytes names no snapshot");
    }
}
