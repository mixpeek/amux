//! Start child processes without freezing the async runtime.
//!
//! `tokio::process::Command::spawn` calls `posix_spawn` synchronously on the
//! worker thread that polls it, and a timeout around `output()` cannot fire
//! while that call is inside the kernel. On 2026-12-20 the Mac stalled every
//! process start for about eight minutes; git and tmux calls from request
//! handlers took every worker thread of the main runtime, TLS handshakes
//! stopped completing, and remote clients could not connect at all
//! (watchdog: "port open, /health did not answer").
//!
//! [`off_worker`] runs a blocking call through `block_in_place`, so the
//! runtime hands this thread's queued tasks (accepts, handshakes, /health) to
//! another thread while the call blocks. A start slower than
//! [`SLOW_SPAWN`] logs `process_spawn_slow`, at most once a minute.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A process start slower than this means the host is stalling spawns.
pub const SLOW_SPAWN: Duration = Duration::from_secs(2);

static SLOW_TOTAL: AtomicU64 = AtomicU64::new(0);
static LAST_WARN_S: AtomicU64 = AtomicU64::new(0);

/// Process starts that took longer than [`SLOW_SPAWN`] since boot.
pub fn slow_spawns() -> u64 {
    SLOW_TOTAL.load(Ordering::Relaxed)
}

/// Run a call that may block in the kernel. On a multi-thread runtime the
/// worker's other tasks move to another thread first; anywhere else (a
/// current-thread runtime, a plain thread) it runs directly.
pub fn off_worker<T>(f: impl FnOnce() -> T) -> T {
    let multi = tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
    if multi {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

/// `cmd.spawn()` through [`off_worker`], timed.
pub fn spawn(cmd: &mut tokio::process::Command) -> std::io::Result<tokio::process::Child> {
    let started = Instant::now();
    let child = off_worker(|| cmd.spawn());
    note(cmd, started.elapsed());
    child
}

/// Same as `cmd.output()` (stdin null, stdout and stderr captured), with the
/// start through [`off_worker`]. Dropping the future drops the child, so a
/// caller's `kill_on_drop(true)` still applies on timeout.
pub async fn output(cmd: &mut tokio::process::Command) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    spawn(cmd)?.wait_with_output().await
}

fn note(cmd: &tokio::process::Command, took: Duration) {
    if took < SLOW_SPAWN {
        return;
    }
    let total = SLOW_TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let last = LAST_WARN_S.load(Ordering::Relaxed);
    if now_s.saturating_sub(last) < 60
        || LAST_WARN_S
            .compare_exchange(last, now_s, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    tracing::warn!(
        verdict = "process_spawn_slow",
        program = %cmd.as_std().get_program().to_string_lossy(),
        took_ms = took.as_millis() as u64,
        slow_total = total,
        measured = true,
        n_considered = 1,
        "starting a child process took over 2s: the host is stalling process starts; the runtime kept serving"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blocked_start_leaves_the_runtime_serving_other_tasks() {
        // One worker: without block_in_place the blocked call would hold the
        // only thread and the ticker could not run until it returned.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let ticks = std::sync::Arc::new(AtomicU64::new(0));
        let during = rt.block_on({
            let ticks = ticks.clone();
            async move {
                tokio::spawn({
                    let ticks = ticks.clone();
                    async move {
                        loop {
                            ticks.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                });
                tokio::time::sleep(Duration::from_millis(30)).await;
                tokio::spawn({
                    let ticks = ticks.clone();
                    async move {
                        off_worker(|| {
                            let before = ticks.load(Ordering::Relaxed);
                            std::thread::sleep(Duration::from_millis(400));
                            ticks.load(Ordering::Relaxed) - before
                        })
                    }
                })
                .await
                .unwrap()
            }
        });
        assert!(during >= 5, "other tasks stalled while a start blocked: {during} ticks");
    }

    #[tokio::test]
    async fn output_matches_command_output_on_a_current_thread_runtime() {
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args(["-c", "printf out; printf err >&2; exit 3"]);
        let out = output(&mut cmd).await.unwrap();
        assert_eq!(out.stdout, b"out");
        assert_eq!(out.stderr, b"err");
        assert_eq!(out.status.code(), Some(3));
    }
}
