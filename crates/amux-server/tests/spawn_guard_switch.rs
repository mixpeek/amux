//! `AMUX_SPAWN_GUARD=0` restores direct process starts (VISION.md A11). The
//! switch is read once per process, so this file holds one test and sets it
//! before anything else runs.

use amux_server::spawn_guard;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[test]
fn the_switch_runs_a_start_directly_on_the_worker_thread() {
    std::env::set_var("AMUX_SPAWN_GUARD", "0");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let ticks = Arc::new(AtomicU64::new(0));
        let t = ticks.clone();
        tokio::spawn(async move {
            loop {
                t.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(ticks.load(Ordering::Relaxed) > 0, "the ticker never ran");
        // The old behaviour: the only worker is held, so nothing else runs.
        let during = tokio::spawn(async move {
            spawn_guard::off_worker(|| {
                let before = ticks.load(Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(300));
                ticks.load(Ordering::Relaxed) - before
            })
        })
        .await
        .unwrap();
        assert_eq!(during, 0, "the handoff still ran with AMUX_SPAWN_GUARD=0");

        let out = spawn_guard::output(tokio::process::Command::new("/bin/sh").args(["-c", "printf ok"]))
            .await
            .unwrap();
        assert_eq!(out.stdout, b"ok");
    });
}
