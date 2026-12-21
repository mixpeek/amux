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
//!
//! `AMUX_SPAWN_GUARD=0` in `~/.amux/server.env` turns the handoff off: starts
//! run directly on the calling thread, as before 2026-12-20. It is read once,
//! so restart the server to apply it. The slow-start log stays on either way.
//! Tokio caps the threads a runtime may add (512 by default); starts past the
//! cap wait their turn.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

/// A process start slower than this means the host is stalling spawns.
pub const SLOW_SPAWN: Duration = Duration::from_secs(2);

static SLOW_TOTAL: AtomicU64 = AtomicU64::new(0);
static LAST_WARN_S: AtomicU64 = AtomicU64::new(0);

/// The off switch (A11), read at the first process start.
static HANDOFF: LazyLock<bool> = LazyLock::new(|| {
    let on = handoff_on(crate::environment::process("AMUX_SPAWN_GUARD").as_deref());
    if !on {
        tracing::warn!(
            verdict = "spawn_guard_off",
            measured = true,
            n_considered = 1,
            "AMUX_SPAWN_GUARD turned the process-start handoff off: a stalled start blocks its worker thread"
        );
    }
    on
});

fn handoff_on(v: Option<&str>) -> bool {
    !matches!(v.map(str::trim), Some("0" | "off" | "false"))
}

/// Run a call that may block in the kernel. On a multi-thread runtime the
/// worker's other tasks move to another thread first; anywhere else (a
/// current-thread runtime, a plain thread), or with `AMUX_SPAWN_GUARD=0`, it
/// runs directly.
pub fn off_worker<T>(f: impl FnOnce() -> T) -> T {
    let multi = *HANDOFF && tokio::runtime::Handle::try_current()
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

    #[test]
    fn many_starts_at_once_stay_inside_the_thread_cap_and_all_finish() {
        // 64 starts stall together on a runtime allowed 2 + 8 threads.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(8)
            .enable_all()
            .build()
            .unwrap();
        let running = std::sync::Arc::new(AtomicU64::new(0));
        let peak = std::sync::Arc::new(AtomicU64::new(0));
        let finished = rt.block_on(async {
            let starts: Vec<_> = (0..64)
                .map(|_| {
                    let (running, peak) = (running.clone(), peak.clone());
                    tokio::spawn(async move {
                        off_worker(|| {
                            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(now, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(50));
                            running.fetch_sub(1, Ordering::SeqCst);
                        })
                    })
                })
                .collect();
            let all = async {
                let mut n = 0;
                for s in starts {
                    s.await.unwrap();
                    n += 1;
                }
                n
            };
            tokio::time::timeout(Duration::from_secs(30), all).await
        });
        assert_eq!(finished.expect("the starts deadlocked at the thread cap"), 64);
        let peak = peak.load(Ordering::SeqCst);
        assert!((3..=10).contains(&peak), "peak concurrent starts {peak}, wanted 3..=10");
    }

    #[test]
    fn only_an_explicit_off_value_turns_the_handoff_off() {
        for v in ["0", " 0 ", "off", "false"] {
            assert!(!handoff_on(Some(v)), "{v:?}");
        }
        for v in [None, Some(""), Some("1"), Some("on")] {
            assert!(handoff_on(v), "{v:?}");
        }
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
