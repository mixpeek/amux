//! How long one permission decision takes, and what the grants cost to hold.
//!
//! ```text
//! cargo run --release -p amux-core --example access_bench
//! ```
//!
//! Standard output is one JSON line. Standard error says where the time and the
//! memory go. `authorize` takes the grants of ONE artifact, so 10,000 here is the
//! worst case: one table shared 10,000 ways. The memory figure is bytes asked of
//! the allocator (MB is 1,000,000 bytes), not what the allocator rounds them to.

use amux_core::access::{authorize, Artifact, Caller, Grant, Kind, Limits, Rows, Verb};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeSet;
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes to the system allocator unchanged; only a count is added.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.fetch_add(l.size(), Ordering::Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const NOW: i64 = 1_800_000_000;
const SAMPLES: usize = 50_000;
const TARGET_US: f64 = 50.0;
const TARGET_MB: f64 = 64.0;

fn grant(n: usize, principal: String) -> Grant {
    let mut verbs = BTreeSet::from([Verb::Read]);
    if n % 2 == 0 {
        verbs.extend([Verb::Add, Verb::Change]);
    }
    Grant {
        id: format!("g_{n:026}"),
        principal,
        verbs,
        rows: if n % 3 == 0 { Rows::All } else { Rows::Own },
        // One in four names its columns.
        columns: (n % 4 == 0).then(|| ["id", "status", "price"].map(String::from).into()),
        until: (n % 5 == 0).then_some(NOW + 3600),
        alone: false,
    }
}

/// `n` grants, spread over people, workers, apps, keys and app accounts.
fn grants(n: usize) -> Vec<Grant> {
    let mut all = Vec::with_capacity(n);
    for i in 0..n {
        let principal = match i % 8 {
            0..=3 => format!("person:someone{i}@example.com"),
            4 => format!("worker:builder-{i}"),
            5 => format!("app:console-{i}"),
            6 => format!("key:repairs/{i}"),
            _ => format!("user:repairs/{i}"),
        };
        all.push(grant(i, principal));
    }
    all
}

/// Everybody the decision can involve: a person, a worker, an app and two tokens.
fn caller() -> Caller {
    let token = Limits { artifact: "a_1".into(), verbs: BTreeSet::from([Verb::Read]), rows: Rows::All, columns: None, until: NOW + 600 };
    Caller {
        person: Some("person:dana@example.com".into()),
        person_proven: true,
        also: vec!["users:repairs".into()],
        worker: Some("worker:fixer".into()),
        app: Some("app:repairs".into()),
        tokens: vec![token.clone(), token],
    }
}

/// p50 and p99, in microseconds, of one allowed decision over `n` grants.
fn time(n: usize) -> (f64, f64) {
    let mut held = grants(n);
    // The caller's own three sit at the start, the middle and the end.
    for (at, who) in [(0, "person:dana@example.com"), (n / 2, "worker:fixer"), (n - 1, "app:repairs")] {
        held[at] = grant(at, who.into());
    }
    let (caller, artifact) = (caller(), Artifact { id: "a_1".into(), kind: Kind::Table });
    let decide = || authorize(black_box(&caller), black_box(&artifact), black_box(&held), Verb::Read, NOW);
    let first = decide().expect("the bench must time an allowed decision");
    assert_eq!(first.grants().len(), 3, "it must rest on all three grants");
    for _ in 0..SAMPLES / 10 {
        let _ = black_box(decide());
    }
    let mut took: Vec<u64> = (0..SAMPLES)
        .map(|_| {
            let start = Instant::now();
            let answer = black_box(decide());
            let t = start.elapsed().as_nanos() as u64;
            drop(answer);
            t
        })
        .collect();
    took.sort_unstable();
    (took[SAMPLES / 2] as f64 / 1e3, took[SAMPLES * 99 / 100] as f64 / 1e3)
}

fn main() {
    if cfg!(debug_assertions) {
        eprintln!("access_bench: this is a debug build, so the numbers mean nothing. Use --release.");
        std::process::exit(2);
    }
    for n in [10, 100, 1_000] {
        let (p50, p99) = time(n);
        eprintln!("{n:>6} grants: p50 {p50:.2} us, p99 {p99:.2} us");
    }
    let (p50, p99) = time(10_000);
    eprintln!("{:>6} grants: p50 {p50:.2} us, p99 {p99:.2} us (target p99 under {TARGET_US} us: {})", 10_000, if p99 < TARGET_US { "met" } else { "MISSED" });

    const MANY: usize = 1_000_000;
    let before = LIVE.load(Ordering::Relaxed);
    let held = black_box(grants(MANY));
    let mb = (LIVE.load(Ordering::Relaxed) - before) as f64 / 1e6;
    let part = |bytes: usize| bytes as f64 / 1e6;
    let structs = part(held.capacity() * size_of::<Grant>());
    let names = part(held.iter().map(|g| g.id.capacity() + g.principal.capacity()).sum());
    eprintln!("{MANY} grants: {mb:.1} MB (target under {TARGET_MB} MB: {})", if mb < TARGET_MB { "met" } else { "MISSED" });
    eprintln!("  Grant itself, {} bytes each: {structs:.1} MB", size_of::<Grant>());
    eprintln!("  id and principal text: {names:.1} MB");
    eprintln!("  verb and column sets: {:.1} MB", mb - structs - names);
    println!("{{\"authorize_us_p99_at_10k_grants\":{p99:.2},\"authorize_mb_at_1m_grants\":{mb:.1}}}");
}
