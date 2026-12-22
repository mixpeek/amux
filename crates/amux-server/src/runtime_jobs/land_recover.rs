//! Queue again the lands a restart ended (GitHub #571).
//!
//! The Mac restarted at 09:41 on 2026-12-21. A land that had waited 5 h 45 min,
//! second in line, ended with it: its waiter was a process with a ticket file,
//! nothing started it again and nothing told its lane. `amux land` now keeps a
//! record of each waiting land in `~/.amux/land-pending` that a signal does not
//! remove, and `amux land --recover` queues every recorded land whose process
//! is gone again at its old place, in arrival order, drops one whose commit is
//! already on the branch, and tells the lane of one it cannot queue again.
//!
//! This job is the "when the server starts" half: it runs that command once,
//! a minute after boot, and logs its summary line. One-shot, like
//! `deploy_wake`: the event is this process starting. `AMUX_LAND_RECOVER=0`
//! (server.env) turns the CLI's recovery off, and the line then says so.
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Let the rest of startup come up first, so a recovered land's own calls
/// (its messages, the queue policy) reach a server that answers.
const BOOT_DELAY_S: u64 = 60;
/// Each record waits up to a minute for its new land to take its ticket.
const RUN_TIMEOUT_S: u64 = 1800;

/// The amux CLI beside this server, else the PATH's.
fn amux_cli() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("amux")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("amux"))
}

/// The summary line `amux land --recover` ends with.
pub fn summary(out: &str) -> Option<&str> {
    out.lines()
        .rev()
        .find(|l| l.contains("verdict=land_recover_summary") || l.contains("verdict=land_recover_off"))
}

/// Run `<cli> land --recover` and log what it did. Returns its summary line,
/// or None when it could not run or printed none (logged as unmeasured).
pub async fn run_once(cli: &Path) -> Option<String> {
    let run = tokio::process::Command::new(cli)
        .args(["land", "--recover"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("AMUX_SESSION")
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(Duration::from_secs(RUN_TIMEOUT_S), run).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, cli = %cli.display(), measured = false, verdict = "land_recover_unavailable",
                "amux land --recover could not run; lands a restart ended stay unqueued until it does");
            return None;
        }
        Err(_) => {
            tracing::warn!(measured = false, timeout_s = RUN_TIMEOUT_S, verdict = "land_recover_timed_out",
                "amux land --recover did not finish in time");
            return None;
        }
    };
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    for line in text.lines().filter(|l| l.contains("not queued again") || l.contains("queued again at its place")) {
        tracing::info!(line, verdict = "land_recover_line", "land recovery after restart");
    }
    match summary(&text) {
        Some(s) => {
            tracing::info!(summary = s, rc = out.status.code().unwrap_or(-1), measured = true,
                verdict = "land_recover_ran", "lands a restart ended were checked (GitHub #571)");
            Some(s.to_string())
        }
        None => {
            let tail: String = text.lines().rev().take(5).collect::<Vec<_>>().join(" | ");
            tracing::warn!(rc = out.status.code().unwrap_or(-1), measured = false, tail, verdict = "land_recover_no_summary",
                "amux land --recover printed no summary; an older CLI, or it failed");
            None
        }
    }
}

/// Only the server whose home is `$HOME/.amux` recovers: the CLI keeps its
/// land records there, and a scratch server (an e2e run, a second home) must
/// never queue the machine's real lands again.
pub fn is_primary(amux_home: &Path, user_home: &Path) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    !user_home.as_os_str().is_empty() && canon(amux_home) == canon(&user_home.join(".amux"))
}

/// One-shot after boot.
pub fn spawn() {
    let amux_home = crate::config::amux_home();
    let user_home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    if !is_primary(&amux_home, &user_home) {
        tracing::info!(home = %amux_home.display(), measured = true, verdict = "land_recover_not_primary",
            "a server on a scratch home does not recover the machine's lands");
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(BOOT_DELAY_S)).await;
        run_once(&amux_cli()).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake_cli(dir: &Path, body: &str) -> PathBuf {
        let p = dir.join("amux");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[tokio::test]
    async fn the_boot_job_runs_land_recover_and_keeps_its_summary() {
        let d = tempfile::tempdir().unwrap();
        let args = d.path().join("args");
        let cli = fake_cli(
            d.path(),
            &format!(
                "echo \"$@\" > {}\necho 'amux land --recover: lb: queued again at its place as 001-2 (abc)'\n\
                 echo 'amux land --recover: 2 record(s): 1 queued again, 1 could not be, 0 already landed, 0 still running (verdict=land_recover_summary)'",
                args.display()
            ),
        );
        let got = run_once(&cli).await;
        assert_eq!(std::fs::read_to_string(&args).unwrap().trim(), "land --recover");
        assert!(got.unwrap().contains("1 queued again, 1 could not be"));
    }

    #[tokio::test]
    async fn a_cli_without_recover_reads_as_unmeasured() {
        let d = tempfile::tempdir().unwrap();
        let cli = fake_cli(d.path(), "echo 'unknown flag' >&2; exit 2");
        assert_eq!(run_once(&cli).await, None);
        assert_eq!(run_once(&d.path().join("missing")).await, None);
    }

    #[test]
    fn only_the_primary_home_recovers() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join(".amux")).unwrap();
        assert!(is_primary(&d.path().join(".amux"), d.path()));
        assert!(!is_primary(&d.path().join("scratch"), d.path()), "a scratch home");
        assert!(!is_primary(&d.path().join(".amux"), Path::new("")), "no HOME");
    }

    #[test]
    fn the_off_switch_line_counts_as_a_summary() {
        assert!(summary("x\namux land --recover: off (AMUX_LAND_RECOVER=0); verdict=land_recover_off\n").is_some());
        assert!(summary("nothing here").is_none());
    }
}
