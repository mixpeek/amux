//! The Python amux's own hook runs under.
//!
//! The status hook runs before and after every tool call of every worker. On an
//! Apple Silicon Mac with an Intel Homebrew, `python3` has no arm64 slice, so
//! each run is translated by Rosetta and `arch -arm64` cannot help. Measured
//! 2026-12-23 at load 85: a start cost 130 ms of CPU and 229 ms of wall time
//! translated, 30 ms and 50 ms native, with about 11 Python starts a second.
//!
//! When `python3` is Intel-only and a native interpreter is on the disk, the
//! hook command goes through a launcher that starts the native one and falls
//! back to `python3` if it has since gone. Everywhere else (Linux, Intel Macs, a
//! native `python3`, no native interpreter) the command stays `python3`. The
//! user's own `python3` is never changed, and only standard-library scripts may
//! use this: packages installed for `python3` are not there.
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const LAUNCHER: &str = "amux-python";
const CPU_ARM64: u32 = 0x0100_000c;

/// Whether a Mach-O header holds an arm64 slice. `None`: not a Mach-O program (a
/// script, a shim), so nothing is known about what it starts.
fn has_arm64(head: &[u8]) -> Option<bool> {
    let be = |at: usize| head.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    match be(0)? {
        0xcffa_edfe => Some(head.get(4..8)? == CPU_ARM64.to_le_bytes()),
        0xcafe_babe => {
            let n = be(4)? as usize;
            // A Java class file shares this magic; its next word is a version far above any slice count.
            if n == 0 || n > 16 {
                return None;
            }
            Some((0..n).any(|i| be(8 + i * 20) == Some(CPU_ARM64)))
        }
        _ => None,
    }
}

fn program_has_arm64(path: &Path) -> Option<bool> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(path).ok()?.take(512).read_to_end(&mut head).ok()?;
    has_arm64(&head)
}

/// Native interpreters worth trying, newest version last in each folder.
fn candidates(home: &Path) -> Vec<PathBuf> {
    let mut found = vec![PathBuf::from("/opt/homebrew/bin/python3")];
    for (dir, tail) in [
        (home.join(".local/share/uv/python"), "bin/python3"),
        (PathBuf::from("/Library/Frameworks/Python.framework/Versions"), "bin/python3"),
    ] {
        let mut here: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten()
            .map(|e| e.path().join(tail)).collect();
        here.sort();
        found.extend(here);
    }
    found
}

/// The first candidate with an arm64 slice that `works`, but only when `default`
/// is known to have none.
fn choose(default: Option<&Path>, candidates: &[PathBuf], works: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    if program_has_arm64(default?) != Some(false) {
        return None;
    }
    candidates.iter().find(|p| program_has_arm64(p) == Some(true) && works(p)).cloned()
}

/// Starts it once, for at most 5 s: a broken or hung interpreter must not take
/// every worker's status with it.
fn starts_native(python: &Path) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    let python = python.to_path_buf();
    std::thread::spawn(move || {
        let ok = std::process::Command::new(&python)
            .args(["-c", "import fcntl,gzip,hashlib,json,ssl,subprocess,sys,urllib.request,platform; \
                          sys.exit(not (sys.version_info >= (3, 9) and platform.machine() == 'arm64'))"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        // Nobody is left to hear it: the 5 s below ran out and this one was passed over.
        if tx.send(ok).is_err() {
            tracing::warn!(python = %python.display(), started = ok, measured = true, n_considered = 1,
                verdict = "hook_python_slow_start", "a native Python took over 5 s to start and was passed over");
        }
    });
    rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or(false)
}

fn launcher_text(native: &Path) -> String {
    let native = super::native_status::sh_word(&native.to_string_lossy());
    format!(
        "#!/bin/sh\n# Written by amux (api/hook_python.rs): python3 here is Intel-only, so amux's own\n\
         # hooks start this native Python and fall back to python3 when it is gone.\n\
         [ -x {native} ] && exec {native} \"$@\"\nexec python3 \"$@\"\n"
    )
}

fn write_launcher(home: &Path, native: &Path) -> std::io::Result<PathBuf> {
    let path = home.join(LAUNCHER);
    let text = launcher_text(native);
    if std::fs::read_to_string(&path).ok().as_deref() == Some(&text) {
        return Ok(path);
    }
    let tmp = home.join(format!(".{LAUNCHER}-{}.tmp", ulid::Ulid::new()));
    let result = (|| {
        std::fs::write(&tmp, &text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        match std::fs::remove_file(&tmp) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(%error, path = %tmp.display(), measured = true, n_considered = 1,
                    verdict = "hook_python_tmp_left", "an unfinished launcher file could not be removed");
            }
            _ => {}
        }
    }
    result.map(|()| path)
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

/// The interpreter word of amux's hook command: `python3`, or the launcher.
/// Chosen once per server run; the launcher file is put back if it goes missing.
pub(crate) fn command(home: &Path) -> String {
    static NATIVE: OnceLock<Option<PathBuf>> = OnceLock::new();
    let native = NATIVE.get_or_init(|| {
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return None;
        }
        let default = on_path("python3");
        let user = std::env::var_os("HOME").map(PathBuf::from)?;
        let all = candidates(&user);
        let native = choose(default.as_deref(), &all, starts_native);
        let translated = default.as_deref().and_then(program_has_arm64) == Some(false);
        match &native {
            Some(p) => tracing::info!(measured = true, n_considered = all.len(), verdict = "hook_python_native",
                python = %p.display(), "python3 is Intel-only; amux's hooks start a native Python"),
            None if translated => tracing::warn!(measured = true, n_considered = all.len(), verdict = "hook_python_translated",
                "python3 is Intel-only and no native Python was found, so every hook runs under Rosetta; `uv python install 3.12` gives amux one"),
            None => {}
        }
        native
    });
    let Some(native) = native else { return "python3".into() };
    match write_launcher(home, native) {
        Ok(path) => super::native_status::sh_word(&path.to_string_lossy()),
        Err(error) => {
            tracing::warn!(%error, measured = false, n_considered = 1, verdict = "hook_python_launcher_unwritten",
                "the native Python launcher could not be written; hooks keep python3");
            "python3".into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARM: &[u8] = &[0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0, 0, 1];
    const INTEL: &[u8] = &[0xcf, 0xfa, 0xed, 0xfe, 0x07, 0, 0, 1];

    fn fat(cpus: &[u32]) -> Vec<u8> {
        let mut v = 0xcafe_babe_u32.to_be_bytes().to_vec();
        v.extend((cpus.len() as u32).to_be_bytes());
        for c in cpus {
            v.extend(c.to_be_bytes());
            v.extend([0; 16]);
        }
        v
    }

    #[test]
    fn the_header_says_which_programs_run_native() {
        assert_eq!(has_arm64(ARM), Some(true));
        assert_eq!(has_arm64(INTEL), Some(false));
        assert_eq!(has_arm64(&fat(&[0x0100_0007, CPU_ARM64])), Some(true));
        assert_eq!(has_arm64(&fat(&[0x0100_0007])), Some(false));
        assert_eq!(has_arm64(b"#!/bin/sh\n"), None, "a script says nothing about what it starts");
        assert_eq!(has_arm64(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 0x41]), None, "a Java class");
        assert_eq!(has_arm64(b"\x7fELF"), None);
        assert_eq!(has_arm64(b""), None);
    }

    #[test]
    fn only_an_intel_only_default_is_replaced_and_only_by_one_that_starts() {
        let dir = tempfile::tempdir().unwrap();
        let put = |n: &str, b: &[u8]| { let p = dir.path().join(n); std::fs::write(&p, b).unwrap(); p };
        let (intel, arm, broken, script) = (put("intel", INTEL), put("arm", ARM), put("broken", ARM), put("shim", b"#!/bin/sh"));
        let all = [dir.path().join("absent"), intel.clone(), broken.clone(), arm.clone()];
        let works = |p: &Path| p != broken;
        assert_eq!(choose(Some(&intel), &all, works), Some(arm.clone()));
        assert_eq!(choose(Some(&arm), &all, works), None, "a native default stays");
        assert_eq!(choose(Some(&script), &all, works), None, "a shim's target is unknown, so it stays");
        assert_eq!(choose(None, &all, works), None);
        assert_eq!(choose(Some(&intel), &all[..2], works), None, "nothing native: python3 stays");
    }

    #[cfg(unix)]
    #[test]
    fn the_launcher_starts_the_native_python_and_falls_back_when_it_goes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = |p: &Path, says: &str| {
            std::fs::write(p, format!("#!/bin/sh\necho {says} \"$@\"\n")).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let native = dir.path().join("a native python");
        fake(&native, "native");
        fake(&dir.path().join("python3"), "default");
        let launcher = write_launcher(dir.path(), &native).unwrap();
        let run = || {
            let path = format!("{}:/usr/bin:/bin", dir.path().display());
            let out = std::process::Command::new(&launcher).args(["x y", "claude"]).env("PATH", path).output().unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        assert_eq!(run(), "native x y claude\n");
        let written = std::fs::metadata(&launcher).unwrap().modified().unwrap();
        write_launcher(dir.path(), &native).unwrap();
        assert_eq!(std::fs::metadata(&launcher).unwrap().modified().unwrap(), written, "the same launcher is not rewritten");
        std::fs::remove_file(&native).unwrap();
        assert_eq!(run(), "default x y claude\n");
    }
}
