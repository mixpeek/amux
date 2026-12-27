#![recursion_limit = "256"] // 40-key json! literals (session card parity)
//! amux server: HTTP API, SQLite store, orchestrator runtime.
//!
//! Module layout mirrors docs/rust-rebuild-plan.md §Crate structure. Modules
//! land phase by phase; each `pub mod` line appears when its RR item starts.

pub mod test_tempdirs;
pub mod highlight;
pub mod api;
pub mod backend;
pub(crate) mod base_ref;
pub mod bridge;
mod cargo_target_guard;
pub mod config;
pub mod environment;
mod fanout_retirement;
mod boot_watch;
mod parent_watch;
pub mod fanout_workspace;
pub mod legacy_port;
pub mod listener_handoff;
pub mod log_dedupe;

/// Should this process exec itself when its binary changes on disk? (AEAB-52)
///
/// Opt-OUT: absent or empty means YES, so production keeps today's behaviour with
/// no configuration and only a caller that KNOWS it pinned a build has to say so.
/// The accepted spellings mirror the rest of amux's boolean env vars, and `0` /
/// `false` / `off` / `no` explicitly re-ENABLE — a var that disabled on any value
/// would make `AMUX_NO_SELF_ADOPT=0` mean the opposite of what it reads like,
/// which is the kind of surprise that gets discovered during an incident.
///
/// A free function rather than an inline `env::var` so the predicate can be
/// tested both ways. Inline, the only way to exercise it would be to boot a
/// server and touch its binary.
pub(crate) fn self_adopt_enabled() -> bool {
    match std::env::var("AMUX_NO_SELF_ADOPT") {
        Err(_) => true,
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "off" | "no"
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BootProvenance {
    FirstBoot,
    SelfAdopted,
    UnannouncedRestart,
}

fn boot_provenance(self_adopted: bool, store_existed: bool) -> BootProvenance {
    if self_adopted {
        BootProvenance::SelfAdopted
    } else if !store_existed {
        BootProvenance::FirstBoot
    } else {
        BootProvenance::UnannouncedRestart
    }
}

#[cfg(test)]
mod self_adopt_tests {
    use super::{boot_provenance, self_adopt_enabled, BootProvenance};

    /// The env var is process-global and cargo runs tests in parallel, so this
    /// takes a lock — the du-budget tests in autofix.rs were already bitten by
    /// exactly that (AEAB-33).
    fn lock() -> std::sync::MutexGuard<'static, ()> {
        static L: std::sync::Mutex<()> = std::sync::Mutex::new(());
        L.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// BOTH directions. A seam that disabled self-adoption unconditionally would
    /// pass any "does not exec" assertion perfectly while silently turning the
    /// feature off for the whole fleet — the default case is the one that
    /// protects production, so it is asserted first.
    #[test]
    fn self_adoption_is_on_by_default_and_off_only_when_asked() {
        let _g = lock();
        std::env::remove_var("AMUX_NO_SELF_ADOPT");
        assert!(
            self_adopt_enabled(),
            "absent must mean ENABLED — production sets nothing"
        );

        for on in ["1", "true", "yes", "TRUE", " 1 "] {
            std::env::set_var("AMUX_NO_SELF_ADOPT", on);
            assert!(
                !self_adopt_enabled(),
                "AMUX_NO_SELF_ADOPT={on:?} must disable"
            );
        }
        // The reading-comprehension case: `=0` must NOT disable. A var whose name
        // is a negative and whose value is a negative is where an operator gets
        // it backwards, so it is pinned rather than left to intuition.
        for off in ["0", "false", "off", "no", ""] {
            std::env::set_var("AMUX_NO_SELF_ADOPT", off);
            assert!(
                self_adopt_enabled(),
                "AMUX_NO_SELF_ADOPT={off:?} must leave it ENABLED"
            );
        }
        std::env::remove_var("AMUX_NO_SELF_ADOPT");
    }

    #[test]
    fn boot_provenance_never_invents_a_dead_predecessor_on_first_boot() {
        assert_eq!(boot_provenance(false, false), BootProvenance::FirstBoot);
        assert_eq!(boot_provenance(true, true), BootProvenance::SelfAdopted);
        assert_eq!(boot_provenance(true, false), BootProvenance::SelfAdopted);
        assert_eq!(
            boot_provenance(false, true),
            BootProvenance::UnannouncedRestart
        );
    }
}
pub mod activation;
pub mod db;
pub mod integrations;
pub mod invariants;
pub mod opencode;
pub mod orchestrator;
pub mod provider;
pub mod push;
pub mod reconciliation;
pub mod runtime_jobs;
pub mod search_firehose;
pub mod spawn_guard;
#[cfg(unix)]
pub mod rmux;
#[cfg(unix)]
pub mod tool_host;
pub(crate) mod macos_privacy;
pub mod mac_app;
pub mod tls;

use std::sync::Arc;
use std::time::Instant;

/// Content hash of this binary, computed once at startup. The discriminator
/// that answers "did the server change underneath me" (CLAUDE.md workflow
/// rule; ethos rule 4). Falls back to the compile-time version when the
/// binary path is unreadable.
pub fn build_hash() -> String {
    // Identity belongs to this process image. Re-hashing the installed path
    // per invariant row read tens of GB per pass while holding the sole writer
    // (AF-911 / AMUX-4744). A replaced executable is a candidate until exec;
    // activation::Candidate still hashes those on-disk candidates separately.
    static RUNNING_BUILD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RUNNING_BUILD
        .get_or_init(|| {
            let measured = std::env::current_exe()
                .ok()
                .and_then(|exe| activation::file_build_hash(&exe).ok());
            match measured {
                Some(build) => {
                    tracing::info!(verdict="running_build_measured", %build, measured=true,
                    "running executable identity measured once for this process");
                    build
                }
                None => {
                    tracing::warn!(
                        verdict = "running_build_unmeasured",
                        measured = false,
                        "running executable unreadable; using package version identity"
                    );
                    format!("v{}", env!("CARGO_PKG_VERSION"))
                }
            }
        })
        .clone()
}

/// Stack for every runtime worker thread. Tokio's default is 2 MiB, and a debug
/// build's board-drive pass overflowed it on `amux-maintenance` once tmux calls
/// went over the control connection (3126420d3): "thread 'amux-maintenance' has
/// overflowed its stack", aborting the server in the harness-recovery pool and
/// conversation-recycle scenarios. `AMUX_THREAD_STACK_MB` overrides it.
fn worker_stack_bytes() -> usize {
    std::env::var("AMUX_THREAD_STACK_MB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|mb| *mb >= 2)
        .unwrap_or(8)
        * 1024
        * 1024
}

pub fn run() {
    // Before any thread or child exists: a handed-over listener arrives with
    // close-on-exec cleared, and every process spawned before adopt_or_bind
    // (gh, bash, pgrep from boot jobs) would otherwise hold port 8824.
    listener_handoff::seal_inherited();
    crate::rmux::setup(&config::amux_home());
    let stack = worker_stack_bytes();
    let maintenance = tokio::runtime::Builder::new_multi_thread()
        .thread_name("amux-maintenance")
        .thread_stack_size(stack)
        .enable_all()
        .build()
        .expect("maintenance runtime");
    runtime_jobs::executor::install(maintenance.handle().clone());
    // AF-1006: board-drive and orchestrator-runtime hold a thread for seconds
    // per tick; two threads of their own keep that off the shared pool.
    let heavy = tokio::runtime::Builder::new_multi_thread()
        .thread_name("amux-heavy-jobs")
        .worker_threads(2)
        .thread_stack_size(stack)
        .enable_all()
        .build()
        .expect("heavy-job runtime");
    runtime_jobs::executor::install_heavy(heavy.handle().clone());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .thread_stack_size(stack)
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async_main());
}

/// When this machine started, from the kernel. None where it does not say.
pub(crate) fn boot_time() -> Option<std::time::SystemTime> {
    let s = sysinfo_boot_secs()?;
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(s))
}

#[cfg(target_os = "macos")]
fn sysinfo_boot_secs() -> Option<u64> {
    // SAFETY: sysctlbyname fills a timeval of the size given.
    unsafe {
        let mut tv: libc::timeval = std::mem::zeroed();
        let mut n = std::mem::size_of_val(&tv);
        let ok = libc::sysctlbyname(c"kern.boottime".as_ptr(), (&mut tv as *mut libc::timeval).cast(), &mut n, std::ptr::null_mut(), 0) == 0;
        (ok && tv.tv_sec > 0).then_some(tv.tv_sec as u64)
    }
}

#[cfg(not(target_os = "macos"))]
fn sysinfo_boot_secs() -> Option<u64> {
    std::fs::read_to_string("/proc/stat").ok()?.lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())
}

/// Store-backed [`opencode::structured::ConversationSink`] (AMUX-2613
/// gap 2): captured conversation refs land in `_amux_conversations`
/// (migration 0011) so backend::bootstrap hydrates them back after a
/// restart. Fire-and-forget by contract — a persistence hiccup must never
/// stall a turn's reader task, so failures are logged, not propagated.
/// `applied: false` on purpose: this is protocol plumbing state with no
/// entity/SSE consumer, so it must not bump the global revision (Invariant
/// 37 gates rev on entity-visible change; the write itself still commits).
struct StoreConversationSink {
    store: db::SharedStore,
}

impl opencode::structured::ConversationSink for StoreConversationSink {
    fn save(&self, worker: &amux_core::ids::WorkerId, family: &str, conversation_ref: &str) {
        let store = self.store.clone();
        let (w, f, c) = (
            worker.to_string(),
            family.to_string(),
            conversation_ref.to_string(),
        );
        tokio::spawn(async move {
            let (ww, ff, cc) = (w.clone(), f, c);
            let res = store
                .write_async(move |conn| {
                    conn.execute(
                        "INSERT INTO _amux_conversations
                             (worker_id, provider, conversation_ref, updated_at)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(worker_id) DO UPDATE SET
                             provider = ?2, conversation_ref = ?3, updated_at = ?4",
                        rusqlite::params![ww, ff, cc, chrono::Utc::now().to_rfc3339()],
                    )?;
                    Ok(db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    })
                })
                .await;
            if let Err(e) = res {
                tracing::warn!(worker = %w, error = %e, "conversation ref persist failed");
            }
        });
    }

    fn forget(&self, worker: &amux_core::ids::WorkerId) {
        let store = self.store.clone();
        let w = worker.to_string();
        tokio::spawn(async move {
            let ww = w.clone();
            let res = store
                .write_async(move |conn| {
                    conn.execute(
                        "DELETE FROM _amux_conversations WHERE worker_id = ?1",
                        rusqlite::params![ww],
                    )?;
                    Ok(db::WriteOutcome {
                        applied: false,
                        events: vec![],
                    })
                })
                .await;
            if let Err(e) = res {
                tracing::warn!(worker = %w, error = %e, "conversation ref forget failed");
            }
        });
    }
}

/// The niceness a server should drop to, if any: a SECONDARY instance on a
/// machine whose primary amux serves from `~/.amux` (its endpoint.json is
/// there) runs at nice 10, so a demo, a test home or a scratch copy never
/// competes with the fleet at full priority. CPU RCA 20261130-100234: a lane's
/// throwaway servers (fresh homes, restarted by a reset script) ran at 380% and
/// 162% at normal priority, each start paying the whole boot warm-up, while the
/// 15-minute load stood at 200% of 28 cores. The primary, and a server with no
/// primary beside it (a cloud container), keep their priority.
/// AMUX_SECONDARY_NICE overrides the value; 0 keeps full priority.
fn secondary_nice(amux_home: &std::path::Path, user_home: &std::path::Path, primary_published: bool, env: Option<&str>) -> Option<i32> {
    let n: i32 = match env.map(str::trim) {
        Some(v) if !v.is_empty() => v.parse().ok()?,
        _ => 10,
    };
    let primary = user_home.join(".amux");
    let same = |a: &std::path::Path, b: &std::path::Path| a == b || a.canonicalize().ok().zip(b.canonicalize().ok()).is_some_and(|(x, y)| x == y);
    (n > 0 && primary_published && !same(amux_home, &primary)).then_some(n)
}

fn lower_secondary_priority(amux_home: &std::path::Path) {
    let user_home = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let published = user_home.join(".amux").join("endpoint.json").is_file();
    let Some(n) = secondary_nice(amux_home, &user_home, published, std::env::var("AMUX_SECONDARY_NICE").ok().as_deref()) else { return };
    // SAFETY: setpriority changes this process's own scheduling priority and
    // touches no memory of ours.
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, n) };
    if rc == 0 {
        tracing::info!(nice = n, home = %amux_home.display(), measured = true, n_considered = 1, verdict = "secondary_server_niced",
            "a secondary amux server lowered its priority: the primary serves from ~/.amux on this machine");
    } else {
        tracing::warn!(nice = n, error = %std::io::Error::last_os_error(), measured = true, n_considered = 1,
            verdict = "secondary_server_nice_failed", "a secondary amux server could not lower its priority");
    }
}

#[cfg(test)]
mod secondary_nice_tests {
    use super::secondary_nice;
    use std::path::Path;

    #[test]
    fn only_a_server_beside_a_published_primary_is_niced() {
        let home = Path::new("/u");
        assert_eq!(secondary_nice(Path::new("/tmp/scratch/household"), home, true, None), Some(10), "a scratch home beside the primary");
        assert_eq!(secondary_nice(Path::new("/u/.amux"), home, true, None), None, "the primary itself");
        assert_eq!(secondary_nice(Path::new("/data/amux"), home, false, None), None, "no primary on this machine (a cloud container)");
        assert_eq!(secondary_nice(Path::new("/tmp/x"), home, true, Some("0")), None, "the switch keeps full priority");
        assert_eq!(secondary_nice(Path::new("/tmp/x"), home, true, Some("5")), Some(5));
    }
}

async fn async_main() {
    // The startup stagger counts from here (runtime_jobs::BOOT_STAGGER).
    runtime_jobs::mark_boot();
    // rustls refuses to guess when both ring and aws-lc-rs are in the
    // dependency graph (reqwest pulls one, axum-server the other), so the
    // provider is pinned or the first TLS handshake panics the accept loop.
    // It is aws-lc-rs, for hybrid post-quantum key exchange (tls.rs
    // crypto_provider); reqwest uses this default for every outbound call.
    let _ = tls::crypto_provider().install_default();

    // Config first: the log-file path below needs amux_home.
    let cfg = config::ServerConfig::from_process_env();
    // Before any job that runs git exists.
    api::customer_isolation::install_git(&config::amux_home());

    // Tracing tees to stdout AND ~/.amux/logs/server-rs.log (AMUX-2605):
    // the file is what GET /api/logs/raw tails — python parity, where the
    // Logs tab's raw view reads the server's own log. ANSI off so the file
    // (and the SPA's raw view) gets clean text. If the file cannot be
    // opened, stdout-only — logging setup must never stop the server.
    let env_filter =
        || tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    /// Is fd 1 the very file we just opened? See the call site for why this is
    /// (dev, ino) and not a path comparison. Non-unix has no `/dev/fd`, and no
    /// launchd either, so the tee is correct there.
    fn stdout_is_same_file(f: &std::fs::File) -> bool {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            use std::os::unix::fs::MetadataExt;
            // fstat the DESCRIPTOR, never stat("/dev/fd/1"): on macOS that path
            // stats the /dev entry itself and reports a character device, so it
            // never matches a regular file. The first cut of this fix did
            // exactly that, shipped, and reported tee_to_stdout=true against a
            // log that was provably still doubling — a probe guessing where the
            // answer lived and missing by one layer.
            //
            // try_clone_to_owned() dups fd 1; dropping the dup does not close
            // stdout, so this stays safe with no `unsafe` and no mem::forget.
            let Ok(a) = f.metadata() else { return false };
            let same = std::io::stdout()
                .as_fd()
                .try_clone_to_owned()
                .map(std::fs::File::from)
                .and_then(|sf| sf.metadata())
                .map(|b| a.dev() == b.dev() && a.ino() == b.ino())
                // Unknown: keep the tee. Over-logging is recoverable; losing the
                // log because a stat failed is not.
                .unwrap_or(false);
            same
        }
        #[cfg(not(unix))]
        {
            let _ = f;
            false
        }
    }
    let log_file = {
        let dir = cfg.amux_home.join("logs");
        std::fs::create_dir_all(&dir).ok();
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("server-rs.log"))
            .ok()
    };
    match log_file {
        Some(f) => {
            use tracing_subscriber::fmt::writer::MakeWriterExt;
            // ...but NOT when stdout ALREADY IS that file, which under launchd
            // it always is: com.amux.server-rs.plist sets both StandardOutPath
            // and StandardErrorPath to this exact path. Teeing then writes every
            // line twice — measured 2026-08-11 on the live log, 1,485 unique
            // lines out of 3,000.
            //
            // That is not merely wasted bytes, it is a CORRUPT INSTRUMENT: this
            // file is what `GET /api/logs/raw` tails and what the SPA's Logs tab
            // renders, so every count taken from it — by a human, a sweep, or an
            // autofix loop — was inflated ~2x, and inflated silently, because
            // duplicate log lines look exactly like a thing that really happened
            // twice. It cost me a wrong first reading of my own AMUX-2909 probe
            // (one delivery, reported by the log as two).
            //
            // Compared by (dev, ino) rather than by path: launchd hands us an
            // already-open fd and the path could be a symlink, a relative spelling
            // or a rotated file, so string comparison would silently miss.
            let dup = stdout_is_same_file(&f);
            let sub = tracing_subscriber::fmt()
                .with_env_filter(env_filter())
                .with_ansi(false);
            if dup {
                sub.with_writer(Arc::new(f)).init()
            } else {
                sub.with_writer(std::io::stdout.and(Arc::new(f))).init()
            }
            // Say which way it went, once, so "why is my log duplicated / empty"
            // is answerable from the log itself instead of from this comment.
            tracing::info!(
                tee_to_stdout = !dup,
                "log writer configured (stdout suppressed when it is the same file — AMUX-2906)"
            );
        }
        None => tracing_subscriber::fmt()
            .with_env_filter(env_filter())
            .init(),
    }

    let running_build = build_hash();
    tracing::info!(port = cfg.port, db = %cfg.db_path.display(), pid = std::process::id(),
        commit = %activation::served().full, build_commit = activation::compiled().0, build = %running_build,
        self_adopted = std::env::var("AMUX_SELF_ADOPTED").is_ok(), "starting amux-rust");
    lower_secondary_priority(&cfg.amux_home);
    {
        let dir = crate::api::session_verbs::tmux_fleet_shim_dir();
        match crate::api::session_verbs::refresh_fleet_shims(&dir) {
            Ok(true) => tracing::info!(dir = %dir.display(), measured = true, n_considered = 3, verdict = "fleet_shims_refreshed", "installed fleet shims match this build"),
            Ok(false) => {}
            Err(e) => tracing::warn!(dir = %dir.display(), error = %e, measured = false, n_considered = 0, verdict = "fleet_shims_refresh_failed", "installed fleet shims could not be refreshed; workers keep the old copies until a launch rewrites them"),
        }
    }
    tracing::info!(stack_bytes = worker_stack_bytes(), measured = true, n_considered = 2,
        verdict = "runtime_stack_configured", "runtime worker threads use this stack size");
    // Resolve the dashboard source now, so an unreadable AMUX_DASHBOARD_DIR
    // fails at startup instead of on the first page load, and say which
    // bytes this process serves. Production never sets it (embedded).
    if let Some(o) = amux_dashboard::dir_override() {
        tracing::info!(verdict = "dashboard_assets_from_dir", dir = %o.dir.display(),
            version = %o.version, embedded_version = amux_dashboard::ASSET_VER, measured = true,
            n_considered = 1, "dashboard assets served from AMUX_DASHBOARD_DIR, not the embedded copy");
    }
    let home = cfg.amux_home.canonicalize().unwrap_or(cfg.amux_home.clone());
    let temp = std::env::temp_dir()
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir());
    if home.starts_with(&temp)
        || ["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp"]
            .iter()
            .any(|root| home.starts_with(root))
    {
        tracing::warn!(home=%home.display(),db=%cfg.db_path.display(),measured=true,n_considered=1,
            verdict="volatile_amux_home","Amux state is under a temporary directory; board history and worker metadata may disappear while the advertised server URL remains configured");
    }

    // WAS THIS RESTART ANNOUNCED? (AF-176)
    //
    // A planned self-adoption sets AMUX_SELF_ADOPTED on the exec'd image. Its
    // ABSENCE means the previous process stopped without saying so — a death,
    // a SIGKILL, or a launchd stop — and until now nothing distinguished those
    // from the 27 routine self-adoptions that happen on a busy day. Measured
    // 2026-08-23: 28 starts, 27 announced, ONE not, and that one was a
    // 107-second outage with ~50 lanes attached that surfaced only because the
    // latency detector misfiled it as slow requests (AMUX-3570).
    //
    // The outage length needs no new state: the request log's newest row is
    // when the fleet last got an answer. `env::var` is read BEFORE the runtime
    // starts so nothing can have cleared it.
    boot_watch::start();
    boot_watch::step("store_open");
    let self_adopted = std::env::var("AMUX_SELF_ADOPTED").is_ok();
    // Read before Store::open creates the database. An absent store means
    // there cannot have been a predecessor to die; filesystem uncertainty
    // fails closed as "existing" so a real restart is never mislabeled first.
    let store_existed = cfg.db_path.try_exists().unwrap_or(true);
    std::env::remove_var("AMUX_SELF_ADOPTED");
    // SAY IT AT BOOT, not only when a duration threshold happens to trip. This
    // is one line rather than a new detector because heartbeat.rs already owns
    // outage reporting and is being extended by another session right now; a
    // second reporter beside it is how two spellings of one alarm start
    // drifting. The fact belongs on the record either way — an unannounced stop
    // is worth knowing at ANY length, and the 2026-08-23 22:28 one was 107s
    // against a 120s threshold, so nothing said anything at all.
    match boot_provenance(self_adopted, store_existed) {
        BootProvenance::FirstBoot => {
            tracing::info!("boot: first database start — there is no predecessor to classify")
        }
        BootProvenance::SelfAdopted => {
            tracing::info!(
                "boot: self-adoption (the previous process exec'd this one deliberately)"
            )
        }
        BootProvenance::UnannouncedRestart => {
            tracing::warn!(
                "boot: UNANNOUNCED — no self-adoption marker, so the previous process stopped \
                 without saying so (death, SIGKILL, or a launchd stop). A planned rebuild sets \
                 AMUX_SELF_ADOPTED; its absence is the discriminator (AF-176). Duration, if any, \
                 is reported separately by the heartbeat's downtime check."
            )
        }
    }

    let store = match db::Store::open(&cfg.db_path) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::error!(error = %e, "store open failed");
            std::process::exit(1);
        }
    };

    // AEAB-29: name the outage that preceded this boot, BEFORE anything else
    // reports a duration. amux was down 4h26m on 2026-08-18 and the only
    // evidence anywhere was a gap between two log lines — an absence nothing
    // counted. This runs before the background loops so a stall/rot/schedule
    // reader that starts up cannot report an age spanning the outage without
    // the outage itself already being on the record.
    runtime_jobs::heartbeat::record_boot(&store, cfg.port);
    tracing::info!(target: "runtime", verdict = "maintenance_runtime_isolated",
        runtime_pool = runtime_jobs::executor::pool_name(), pid = std::process::id(),
        commit = %activation::served().full,
        "registered maintenance jobs run on separate threads from HTTP and TLS");

    // Migration-rehearsal mode (Phase 11): open + migrate + report + exit.
    // Lets docs/rust-migration/migration-rehearsal.sh exercise the EXACT production
    // migration path against a DB copy without binding ports.
    if cfg
        .env
        .get("AMUX_RS_MIGRATE_ONLY")
        .map(|v| v == "1")
        .unwrap_or(false)
    {
        let conn = store.read().expect("read after migrate");
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(-1);
        let migrations: i64 = conn
            .query_row("SELECT COUNT(*) FROM _amux_migrations", [], |r| r.get(0))
            .unwrap_or(-1);
        println!(
            "{}",
            serde_json::json!({
                "migrate_only": true,
                "tables": tables,
                "migrations_applied": migrations,
            })
        );
        return;
    }

    // AMUX_AUTH_TOKEN parity (amux-server.py:701): a non-empty env value IS
    // the token, the literal "none" disables auth, otherwise the token file
    // shared with the Python server.
    let auth_token = match cfg.env.get("AMUX_AUTH_TOKEN").map(|s| s.trim()) {
        Some(v) if v.eq_ignore_ascii_case("none") => None,
        Some(v) if !v.is_empty() => Some(v.to_string()),
        _ => api::auth::load_or_create_token(&cfg.auth_token_path()).ok(),
    };

    // RR-0092: at boot no amux-launched Chrome exists, so Singleton* locks in
    // amux-owned profile dirs are stale by definition and would block the next
    // launch (AMUX-2070). Only touches ~/.amux/playwright-auth — never the
    // user's real Chrome dir. Logs WHAT was cleaned, not just that it ran.
    for (dir, removed) in integrations::browser::reconcile_locks_at_startup(&cfg.amux_home) {
        tracing::info!(dir = %dir.display(), locks = ?removed, "cleaned stale Chrome profile locks");
    }

    boot_watch::step("app_state");
    let reconciled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    api::human_proof::set_owner_credential_configured(auth_token.is_some());
    api::loopback_trust::set_owner_token_host(auth_token.is_some());
    // Governance PR 3: the secret a sign-in door or gateway returns for the
    // owner (loopback_trust.rs). Minted once, 0600; harmless where no door uses it.
    api::loopback_trust::init(&cfg.amux_home, cfg.env.get(api::loopback_trust::FRONT_DOOR_SECRET_ENV).map(String::as_str));
    // Before any tmux server can be created: it inherits this.
    api::health::raise_fd_limit();
    let state = api::AppState {
        store: store.clone(),
        started: Instant::now(),
        build_hash: running_build.clone(),
        auth_token,
        reconciled: reconciled.clone(),
    };
    // EVERY BACKGROUND LOOP BELOW GOES THROUGH `registry::spawn_loop`, and
    // that is not a style preference. Three of these were dead or had never
    // been spawned at all — for hours, silently, because a loop that is not
    // running and a loop with nothing to do are byte-identical from outside.
    // `spawn_loop` makes the spawn AND the visibility one call, so the two
    // cannot come apart; `runtime_jobs::registry` explains why the list is
    // derived here rather than declared somewhere, and tests/system_jobs.rs
    // fails if a bare `tokio::spawn` of a background loop reappears in this
    // file. The whole set is readable at `GET /api/system-jobs` and in the
    // dashboard's Scheduler tab under "System".
    boot_watch::step("spawn_jobs");
    use runtime_jobs::registry as jobs;
    let secs = std::time::Duration::from_secs;

    // Steering DELIVERY (AMUX-2617). `steer_enqueue` had three call sites and no
    // consumer: queued messages were stored durably and never handed to the lane,
    // so a busy worker's queue only grew (amux-rust: IDLE, 9 QUEUED, oldest 2h6m).
    // Spawned before the router takes `state` by value.
    jobs::spawn_loop(
        jobs::ids::STEER_DELIVER,
        Some(secs(api::session_verbs::STEER_TICK_SECS)),
        { let state = state.clone(); move || api::session_verbs::steer_deliver_loop(state.clone()) },
    );

    // pipe-pane reconciler (AMUX-2671). `pipe-pane` is attached in
    // start_session and nowhere else, so a pane that loses its writer stays
    // unlogged forever — indistinguishable from a lane that was never started.
    // Owner-theme inference for the ranked inbox (AMUX-3998). One meta-model
    // call per 6h at most, and it no-ops when the stored themes are still fresh
    // so a restart does not buy one.
    jobs::spawn_loop(
        jobs::ids::EMAIL_THEMES,
        Some(secs(api::email_intel::THEME_REFRESH_SECS)),
        api::email_intel::theme_refresh_loop,
    );

    // Memory curation (memory_dream.rs): asks a worker whose memory grew past
    // AMUX_MEMORY_DREAM_KB to rewrite it, at most weekly.
    jobs::spawn_loop(
        jobs::ids::MEMORY_DREAM,
        Some(secs(runtime_jobs::memory_dream::TICK_SECS)),
        { let state = state.clone(); move || runtime_jobs::memory_dream::dream_loop(state.clone()) },
    );

    jobs::spawn_loop(
        jobs::ids::PIPE_RECONCILE,
        Some(secs(api::session_verbs::PIPE_RECONCILE_SECS)),
        api::session_verbs::pipe_reconcile_loop,
    );

    // Continuous invariant checking (AMUX-2622). Spawned before the router
    // takes `state` by value. Runs forever; a panic in one pass is caught
    // inside so the monitor cannot die quietly — a dead monitor's silence
    // reads as health, which is the failure this module exists to prevent.
    jobs::spawn_loop(
        jobs::ids::INVARIANTS,
        Some(secs(invariants::monitor::TICK_SECS)),
        { let state = state.clone(); move || invariants::monitor::run(state.clone()) },
    );

    // Ghost-rescue (AMUX-2629): the FALLBACK sweep for the keystroke delivery
    // Board -> worker drive loop (AMUX-2637): auto-pickup + the advance nudge.
    // Python owned this entire loop and the cutover left it behind, so no card
    // was assigned and no nudge was sent to any of the fleet's python-owned
    // lanes — and NOTHING errored, because the failure is pure absence. It
    // delivers through the steering queue, so every nudge lands at a turn
    // boundary and survives a restart; `/api/debug/board-drive` is the trace
    // whose absence is why the outage went unnoticed for hours.
    drop(runtime_jobs::board_drive::spawn(state.clone()));

    // RESUME STARTS A RESTART CUT OFF. Deploys exec() this process on every
    // commit; a worker start (a large worktree checkout takes over a minute)
    // that was mid-flight died with no retry. Delayed so tmux and the
    // bootstrap loop are up first.
    {
        let state = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            let n = crate::api::session_verbs::resume_interrupted_starts(&state).await;
            tracing::info!(resumed = n, measured = true, "interrupted-start resume pass complete");
            let r = crate::api::session_verbs::resume_interrupted_recycles(&state).await;
            tracing::info!(resumed = r, measured = true, "interrupted-recycle resume pass complete");
            // A release that changes the instructions every worker gets
            // reaches the running ones too, not only their next start.
            crate::api::session_verbs::refresh_changed_worker_contexts(&state).await;
        });
    }
    // App releases and lands this exec() cut off: put the last version back where
    // one had already switched (api/app_release.rs), and settle a push.
    {
        let store = state.store.clone();
        tokio::spawn(async move {
            let home = crate::config::amux_home();
            let releases = crate::api::app_release::recover(&store, &home).await;
            // After recovery, so a version it ended is not started again.
            crate::api::app_run::spawn(store.clone());
            // Last: a land cut off in its push asks the remote what arrived.
            let lands = crate::api::app_land::recover(&store, &home).await;
            // An unread table already logged its own warning; it must not also read as a clean pass.
            if let (Some(releases), Some(lands)) = (releases, lands) {
                tracing::info!(releases, lands, measured = true, n_considered = releases + lands, verdict = "app_release_recovery_pass",
                    "App releases and lands a restart cut off were looked for once");
            }
        });
    }
    // Chat workers have no tmux to outlive this exec(): report turns it cut
    // off and resume their queued messages (api/chat_worker.rs).
    {
        let state = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            crate::api::session_verbs::purge_stale_rules_from_memory();
            let (workers, interrupted, resumed) =
                crate::api::chat_worker::recover_all(&state).await;
            let delegates = crate::api::chat_delegate::recover_all(&state).await;
            if delegates > 0 {
                tracing::info!(delegates, measured = true, n_considered = delegates,
                    verdict = "chat_delegate_recovery_pass", "chat delegates re-attached after restart");
            }
            tracing::info!(workers, interrupted, resumed, measured = true, n_considered = workers,
                verdict = "chat_recovery_pass", "chat worker restart recovery complete");
            // A browser tab still on a pre-2026-09-30 client creates a
            // `<worker>-chat` companion WORKER when Chat is turned on. The
            // startup pass cannot see one made after it, so keep folding them
            // into their worker's Chat tab until old tabs have reloaded. Each
            // fold logs verdict=chat_companion_migrated.
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                crate::api::chat_worker::migrate_legacy_companions(&state).await;
            }
        });
    }
    // Automatic accountability (AMUX-2990, the owner: "the accountability shit needs
    // to be automatic"). Sweeps for lanes with human messages but no board card
    // and steers each to open one — server-side, so it reaches any group. One
    // nudge per lane per 24h. Held like board-drive so the loop is not dropped.
    drop(api::accountability::accountability_spawn(state.clone()));
    // Outcome threads (o:<id>) resolve their worker from this registry.
    api::intent_store::load_registry(&state);
    // The retired worker channels' files become Messages direct messages
    // (ww:<a>|<b>), once: each imported file is renamed `.imported`.
    {
        let state = state.clone();
        tokio::spawn(async move {
            let home = crate::config::amux_home();
            api::conversations::import_worker_channels(&state, &home).await;
        });
    }

    // Pane-size restoration (AMUX-2634): a peek resizes the worker's tmux
    // window to the READER's viewport and tmux pins `window-size manual`, so
    // one phone glance used to narrow that worker's output permanently — the
    // fleet was found running at 50/94/102 columns instead of 220. Python had
    // this restorer (py:4443) and the cutover dropped it. Runs a one-shot
    // repair at boot, then holds the line on a 20s sweep against an
    // expiring viewer lease.
    drop(runtime_jobs::pane_size::spawn());
    drop(crate::rmux::spawn(state.clone()));
    // Phantom deletions in sparse worker worktrees (2026-09-30, gs12 workers).
    drop(runtime_jobs::worktree_hygiene::spawn());
    // Old worktrees (owner, 2026-12-25): a dry run until AMUX_WORKTREE_CLEAN=apply.
    drop(runtime_jobs::worktree_hygiene::spawn_clean());
    // AUTOFIX (AMUX-2681) — notice, file, hand off. Runs in the SERVER, on
    // purpose: the thing that watches for breakage must not share fate with
    // the thing that breaks, so nothing in it touches a pane, a send or a turn
    // boundary. It reads SQLite and writes a board card; `board_drive` above
    // then hands that card to a lane through the delivery path that already
    // exists. If every worker in the fleet is dead, the cards still get filed
    // and wait. Noticing is infrastructure; fixing is work.
    drop(runtime_jobs::autofix::spawn(state.clone()));
    boot_watch::step("ops_recover");
    // Before anything that reports a background operation: rows the last process
    // left open are run again or ended here (api/ops.rs).
    match crate::api::ops::recover(&state).await {
        Ok(_) => {}
        Err(e) => tracing::error!(error = %e, measured = false, n_considered = 0, verdict = "ops_not_recovered",
            "background operations the last server left unfinished could not be read"),
    }
    boot_watch::step("spawn_jobs_2");
    // AMUX-3579: enrol /api/board/commit-mentions, which had zero consumers.
    drop(runtime_jobs::commit_mention_notes::spawn(state.clone()));
    // AMUX-5238: close auto-captured intake cards on cited evidence and tag
    // the ones still open after 24h as unreconciled.
    drop(runtime_jobs::capture_reconcile::spawn(state.clone()));
    // AMUX-5240: one daily owner digest of pending outbound-email approvals.
    drop(runtime_jobs::email_approval_digest::spawn(state.clone()));
    // Messages reminders: push a post back to the person who asked (Doron, 2026-12-22).
    drop(api::conversations::reminders::spawn(state.clone()));
    drop(runtime_jobs::email_scheduled_send::spawn(state.clone()));
    drop(runtime_jobs::outbound_sender::spawn(state.clone()));
    // Expiring group membership (owner, 2026-12-08).
    drop(runtime_jobs::group_expiry::spawn(state.clone()));
    // Automatic reviews into the review record (owner, 2026-12-25).
    drop(api::reviews_import::spawn(state.store.clone()));
    api::event_subs::warm_catalog(&state);
    // Z15: daily digest of needsyou cards, dry run until the owner opts in.
    drop(runtime_jobs::decision_digest::spawn(state.clone()));
    drop(runtime_jobs::directive::spawn(state.clone()));
    // AMUX-5301: approve new needs-input items the owner's policy covers.
    drop(runtime_jobs::needs_input_auto::spawn(state.clone()));
    // AMUX-5239: a lane that pushed and said "live in ~40 min" was never told
    // when it was. This boot is that moment; tell the lanes whose commits it
    // carries. One-shot, deduped per (lane, sha), AMUX_DEPLOY_WAKE=0 to stop.
    runtime_jobs::deploy_wake::spawn(state.clone());
    // GitHub #571: a restart ended every waiting `amux land` and nothing queued
    // them again. One-shot: re-queue the recorded ones at their old places.
    runtime_jobs::land_recover::spawn();

    // STORAGE RETENTION (AMUX-2700). Seven append-only tables and three cache
    // directories had no retention at all — not leaking, just working as
    // written, forever. Driven by time rather than traffic on purpose: the
    // prune logic media-cache and uploads already had was correct and only ran
    // while those directories were GROWING, so a fleet that stopped transcoding
    // never evicted a transcode.
    drop(runtime_jobs::heartbeat::spawn(store.clone()));
    drop(runtime_jobs::storage::spawn(state.clone()));
    drop(runtime_jobs::disk_watch::spawn(state.clone()));
    // Storage tiers: watched folders between the internal disk and a cold drive.
    drop(crate::api::tiering::spawn(state.clone()));
    crate::api::file_visits::spawn_seed(state.store.clone());
    #[cfg(target_os = "macos")]
    if let Err(error) = tool_host::install(&config::amux_home()) {
        tracing::warn!(%error, verdict = "tool_group_install_failed", "builds and lands stay in the fleet's shared CPU group");
    }
    drop(runtime_jobs::host_metrics::spawn(state.clone()));
    drop(runtime_jobs::clipboard::spawn(state.clone()));
    drop(runtime_jobs::trace_archive::spawn(state.clone()));
    drop(runtime_jobs::ledger_checkpoint::spawn(state.clone()));
    drop(runtime_jobs::ledger_rollup::spawn(state.clone()));
    // Encryption at rest (governance PR 18): seal any plain connector grant
    // once per boot. Reads seal lazily too; this pass covers grants nothing reads.
    tokio::task::spawn_blocking(|| {
        crate::integrations::at_rest::migrate_home(&crate::config::amux_home());
    });
    drop(runtime_jobs::host_guard::spawn());
    drop(runtime_jobs::worker_resources::spawn(state.clone()));
    drop(api::network::spawn());
    drop(runtime_jobs::goal_keeper::spawn(state.clone()));
    drop(runtime_jobs::task_titles::spawn(state.clone()));
    // A change's priority reaches lands that join a queue after it was set.
    drop(api::pipelines_priority::spawn(state.clone()));
    // Record tab transcripts (AMUX-4624): the folder is the work list, so a
    // restart or a late model install resolves on the next tick.
    drop(runtime_jobs::recordings_transcribe::spawn(state.clone()));
    drop(runtime_jobs::recordings_live::spawn(state.clone()));
    drop(runtime_jobs::tailnet_watch::spawn());
    // Optional tools: idles unless AMUX_TOOLS=1 (docs/design/external-tools.md).
    drop(runtime_jobs::tools_sync::spawn());
    // Where CI/CD can be cut, every hour (docs/design/pipeline-opportunities.md).
    drop(api::opportunities::spawn(state.clone()));
    // Signatures: finished PDFs, reminders, expiry and queued email.
    drop(api::signatures::spawn(state.store.clone()));
    // Telegram long-poll (idles with no error when TELEGRAM_BOT_TOKEN is
    // unset — see runtime_jobs::telegram_poll's module doc for why polling,
    // not a webhook).
    drop(runtime_jobs::telegram_poll::spawn(state.clone()));
    // The chat bridge (bridge/mod.rs): replies back to the chat, and Discord's
    // channel reads. WhatsApp and Slack arrive by webhook (api/bridge.rs).
    drop(bridge::spawn(state.clone()));
    drop(bridge::adapters::spawn_discord(state.clone()));
    // The owner's WhatsApp self chat, read from the WhatsApp app on this Mac.
    drop(bridge::whatsapp_app::spawn(state.clone()));
    bridge::whatsapp_native::spawn();
    // The owner's own iMessage thread and email to themselves (bridge/self_chat.rs).
    drop(bridge::imessage::spawn(state.clone()));
    drop(bridge::email::spawn(state.clone()));
    // Compaction-generation watch (AMUX-3742): the reason "amux claude performs
    // worse than raw claude" was invisible for months is that nothing counted
    // how many times a lane's conversation had been summarized away.
    drop(runtime_jobs::context_health::spawn());
    drop(runtime_jobs::subscription_relaunch::spawn(state.clone()));
    // Example invocations for every skill, ready before the first `/`.
    crate::api::skill_examples::spawn_warmer(state.clone());
    // Recompose every lane's MEMORY.md once per boot (contract rule 13). A new
    // binary may compose differently, and nothing else rewrites the files until
    // a worker's identity changes: 2026-10-06 ~/Dev/mixpeek's file was still in
    // the pre-budget shape (35.6 KB against a 12 KB budget) a day after the
    // budget shipped, because only lanes' own pointer appends had touched it.
    tokio::task::spawn_blocking(|| {
        let n = crate::api::session_verbs::refresh_fleet_rosters();
        tracing::info!(lanes = n, measured = true, n_considered = n, verdict = "memory_recomposed_at_boot",
            "recomposed every live lane's MEMORY.md with this build's composer");
    });
    // AA-40: skills saved in the Skills tab before their command file was
    // written on save exist only in the table, where Claude Code cannot run
    // them. Give each one a file once per boot (create only). The skills amux
    // itself ships (skills/amux-contribute.md) are installed first.
    {
        let st = state.clone();
        tokio::task::spawn_blocking(move || {
            let dir = crate::api::skills::user_commands_dir();
            if !crate::config::amux_home_is_default() {
                tracing::info!(dir = %dir.display(), measured = true, n_considered = 0,
                    verdict = "shipped_skills_skipped_non_default_home",
                    "AMUX_HOME is not the default ~/.amux, so this server shares HOME with the owner's Claude config; left its commands folder alone");
                return;
            }
            let (written, n) = crate::api::skills::install_shipped(&dir, crate::api::skills::SHIPPED_COMMANDS);
            tracing::info!(written, measured = true, n_considered = n, verdict = "shipped_skills_installed",
                "installed or refreshed the skills amux ships (e.g. /amux-contribute)");
            let (copied, removed, n) = crate::api::skills::mirror_skills_to_codex(
                &crate::api::skills::claude_skills_dir(), &crate::api::skills::codex_skills_dir());
            tracing::info!(copied, removed, measured = true, n_considered = n, verdict = "claude_skills_mirrored_to_codex",
                "Codex workers have the skills in Claude Code's skills folder");
            let Ok(conn) = st.store.read() else { return };
            let (created, n) = crate::api::skills::materialize_missing(&conn, &dir);
            tracing::info!(created, measured = true, n_considered = n, verdict = "skill_command_files_reconciled",
                "gave every Skills-tab skill a command file Claude Code can run");
        });
    }
    // Contract rules 2b and 3 (AH-377, AH-378): post-deploy checks and reviewers.
    drop(runtime_jobs::contract_watch::spawn(state.clone()));
    // Contract rule 5 (AH-380): the server-owned land queue.
    drop(runtime_jobs::land_queue::spawn(state.clone()));
    // Install the passive status observer BEFORE the listener binds, so a
    // healthy /health implies the hook script is on disk. It used to arrive
    // only on status_history's first tick (a spawn_blocking task), which can
    // lose the race to /health: a server killed right after turning healthy
    // left no native-status.py, and a provider hook firing while it was down
    // had nothing to run (restart_persistence CI runs 38917609108,
    // 38845948860: "python3: can't open file .../native-status.py"). The tick
    // still repairs drift later; this makes the first install unconditional,
    // including on servers where that job is disabled.
    // A test harness killed before its teardown leaves this server orphaned
    // under a temp AMUX_HOME, running every loop for nobody (CPU RCA
    // 20261018-015302). It exits with its parent instead.
    parent_watch::start(&config::amux_home());

    if let Err(error) = api::native_status::ensure_observer(&config::amux_home()) {
        tracing::warn!(%error, measured = false, n_considered = 1, verdict = "native_status_observer_startup_install_failed",
            "passive observer could not be installed at startup; status_history's tick will retry");
    }
    // Before the hook is registered, so no worker is pointed at a missing file.
    if let Err(error) = runtime_jobs::turn_pace::install(&config::amux_home()) {
        tracing::warn!(%error, measured = false, n_considered = 1, verdict = "turn_pace_install_failed",
            "the turn pace hook and land's priority reader could not be written");
    }
    api::native_status::ensure_claude_hooks_here();
    // AMUX-3761: a durable record of WHICH RULE decided each lane's status,
    // so "was that badge accurate?" is answerable after the screenshot arrives.
    drop(runtime_jobs::status_history::spawn(state.clone()));
    drop(runtime_jobs::browser_login_sync::spawn());
    drop(runtime_jobs::connector_maintenance::spawn(state.clone()));
    drop(runtime_jobs::social_metrics::spawn(state.clone()));
    drop(runtime_jobs::social_publish::spawn(state.clone()));
    drop(runtime_jobs::episodes::spawn(state.clone()));
    // CDC poller (migration 0061): tails board_change_log so the catch-up
    // endpoint (/api/board/changes) stays current.
    drop(runtime_jobs::cdc_poller::spawn(state.clone()));
    // The token_ledger WRITER. Every reader of that table was ported at the
    // cutover and this was not, so /api/stats/daily served a confident
    // total_tokens: 0 for 36 hours (AMUX-2892).
    drop(runtime_jobs::token_ledger::spawn(state.clone()));
    drop(runtime_jobs::board_hygiene::spawn(state.clone()));
    drop(runtime_jobs::message_capture::spawn(state.clone()));
    // Live model catalog (this task, 2026-09-23): probes each vendor's own
    // list-models API when a key is configured, so /api/models and every
    // ProviderAdapter::models() serve the vendor's real current list instead
    // of only the hand-typed, dated fallback in provider::model_catalog.
    drop(runtime_jobs::model_catalog_refresh::spawn());
    // Converse tab: delete voice conversations past AMUX_CONVERSE_RETENTION_DAYS.
    drop(runtime_jobs::converse_retention::spawn());
    drop(runtime_jobs::versions_sweep::spawn());
    // Converse tab: stop the sidecars of a call nobody ended.
    drop(runtime_jobs::converse_sidecars::spawn());

    // THE SCHEDULE FIRING LOOP (AMUX-2647). `run_scheduler` existed, was
    // documented, was gated behind `AMUX_RS_SCHEDULER=1` — and had ZERO call
    // sites, so setting the gate armed a loop nobody started. Nothing errored,
    // because the failure is pure absence: the last cron fire on this fleet was
    // 19:41, the moment the python server stopped, and six schedules were
    // silently overdue by the time anyone looked. A capability that never
    // reaches the runtime does not exist (ethos rule 1).
    //
    // Shadow mode still runs: it journals what it WOULD have fired, and that
    // journal is the only evidence that the loop is alive at all when firing is
    // off. Delivery goes through `LiveDeliverer` — the one implementation, and
    // the same send path a human's message takes.
    {
        let store = store.clone();
        let firing = runtime_jobs::firing_enabled();
        // Say the mode once at boot. Shadow mode looks exactly like a working
        // scheduler in the UI (schedules save, next_run advances on screen)
        // while nothing ever runs, so the log is where a sweep can see it.
        if firing {
            tracing::info!(verdict = "scheduler_firing", "schedule firing is on");
        } else {
            tracing::warn!(
                verdict = "scheduler_shadow_mode",
                "AMUX_RS_SCHEDULER disables schedule firing; schedules are journaled, never run"
            );
        }
        let deliverer: std::sync::Arc<dyn runtime_jobs::scheduler::Deliverer> =
            std::sync::Arc::new(runtime_jobs::scheduler::LiveDeliverer::new(state.clone()));
        jobs::spawn_loop(
            jobs::ids::SCHEDULER,
            Some(secs(runtime_jobs::SCHEDULER_TICK_SECS)),
            move || runtime_jobs::run_scheduler(store.clone(), firing, deliverer.clone()),
        );
    }

    // Captured BEFORE the router takes `state` by value: the browser reaper is
    // spawned further down (after the listener is up) and now needs the store to
    // tell a lane its browser was released (AF-497).
    let reaper_store = state.store.clone();
    // Read once at boot for the retired-Proxies note (MSG-95893).
    let proxies_store = state.store.clone();
    let calls_state = state.clone();
    api::board_intake::initialize();
    api::history_ask::initialize();
    api::bluetooth::init_file();
    // After the helper model is installed: its first tick runs at once, and
    // spawned earlier it found no model and logged desc_refresh_no_model.
    drop(runtime_jobs::desc_refresh::spawn(state.clone()));
    drop(runtime_jobs::request_rollup::spawn(state.clone()));
    drop(runtime_jobs::release_keeper::spawn(state.clone()));
    drop(runtime_jobs::pipeline_watch::spawn(state.clone()));
    drop(runtime_jobs::event_dispatch::spawn(state.clone()));
    drop(runtime_jobs::email_events::spawn(state.clone()));
    drop(runtime_jobs::linkedin_events::spawn(state.clone()));
    drop(runtime_jobs::conversation_schedule::spawn(state.clone()));
    drop(runtime_jobs::crm_sender::spawn(state.clone()));
    drop(runtime_jobs::crm_watch::spawn(state.clone()));
    boot_watch::step("router");
    let idle_state = state.clone();
    let app = api::router(state);

    // SNI dual-cert: Tailscale LE cert for the tailnet hostname, self-signed
    // for localhost/IPs — Python-server parity (its _sni_cb), so the PWA's
    // service worker registers over https://<host>.ts.net:<port>.
    boot_watch::step("tls");
    let server_config = tls::build_server_config(&cfg.tls_dir()).expect("tls material");
    let rustls_cfg =
        axum_server::tls_rustls::RustlsConfig::from_config(std::sync::Arc::new(server_config));

    // Terminal backends (RR-0031/0032): tmux always; herdr joins when
    // AMUX_HERDR_SESSION names the herdr session hosting amux workspaces
    // (backend::backends_from_env — constructing it against a missing herdr
    // server would make every probe a failure report).
    boot_watch::step("backends");
    let backends = backend::backends_from_env(&cfg.env);
    // Publish the backend set for API handlers (worker peek, AMUX-2613
    // gap 4): AppState is constructed at 40+ sites, so the accessor is a
    // process-wide slot rather than a new required field on every one.
    backend::set_process_backends(backends.clone());
    // ONE protocol instance shared by the runtime pump, the scan demotion
    // check, and the bootstrap registrar — two instances would disagree
    // about which workers have live sessions (ethos rule 4).
    //
    // Conversation refs the protocol captures persist to
    // `_amux_conversations` (AMUX-2613 gap 2) so bootstrap re-hydrates them
    // after a restart — an in-memory-only ref is fiction (the D1 report-
    // table lesson: this process re-execs on every deploy).
    let protocol = Arc::new(
        opencode::structured::StructuredCliProtocol::with_conversation_sink(Arc::new(
            StoreConversationSink {
                store: store.clone(),
            },
        )),
    );
    opencode::set_process_protocol(protocol.clone());

    // Orchestrator runtime: reconcile once, then tick (RR-0041).
    let durable_fleet_state = {
        use rusqlite::OptionalExtension;
        let conn = store
            .read()
            .expect("fleet state must be readable before the orchestrator starts");
        let raw = conn
            .query_row(
                "SELECT state FROM _amux_fleet_state WHERE singleton=1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .expect("durable fleet state must be queryable");
        raw.map(|value| {
            serde_json::from_str(&value).expect("durable fleet state must be valid JSON")
        })
        .unwrap_or(amux_core::circuit::FleetState::Normal)
    };
    boot_watch::step("orchestrator_runtime");
    // The tick loop is off unless AMUX_RS_ORCH=1 (primitive integrity audit
    // 2026-11-26, step 2): it planned over rust-managed workers while the board
    // dispatcher does the real dispatch. Reconciliation below still runs, it is
    // what /health's `reconciled` waits on.
    let orch_loop = orchestrator::runtime::loop_decision(
        cfg.env.get(orchestrator::runtime::LOOP_SWITCH).map(String::as_str),
    );
    orchestrator::runtime::record_loop_decision(&orch_loop);
    tracing::warn!(job = jobs::ids::ORCH_RUNTIME, on = orch_loop.on, measured = true, n_considered = 1,
        verdict = orch_loop.verdict, "{}", orch_loop.reason);
    let runtime = Arc::new(orchestrator::runtime::Runtime {
        store: store.clone(),
        backends: backends.clone(),
        tick_secs: cfg
            .env
            .get("AMUX_RS_TICK_SECS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(3),
        heartbeat_every: 10,
        breaker: amux_core::circuit::FleetCircuitBreaker {
            window_budget_tokens: cfg
                .env
                .get("AMUX_FLEET_WINDOW_TOKENS")
                .and_then(|value| value.parse().ok())
                .unwrap_or(5_000_000),
            window_secs: cfg
                .env
                .get("AMUX_FLEET_WINDOW_SECS")
                .and_then(|value| value.parse().ok())
                .unwrap_or(3600),
            min_progress_per_window: cfg
                .env
                .get("AMUX_FLEET_MIN_PROGRESS")
                .and_then(|value| value.parse().ok())
                .unwrap_or(1),
            max_failures_per_window: cfg
                .env
                .get("AMUX_FLEET_MAX_FAILURES")
                .and_then(|value| value.parse().ok())
                .unwrap_or(50),
        },
        fleet_state: std::sync::Mutex::new(durable_fleet_state),
        protocol: Some(protocol.clone() as Arc<dyn opencode::AgentProtocol>),
        pickup_unowned: cfg
            .env
            .get("AMUX_RS_PICKUP_UNOWNED")
            .map(|v| v == "1")
            .unwrap_or(false),
        // RR-0044b: staggered un-park interval after a provider rate-limit
        // reset (thundering-herd prevention).
        resume_stagger_secs: cfg
            .env
            .get("AMUX_RS_RESUME_STAGGER_SECS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(amux_core::provider_fleet::DEFAULT_RESUME_STAGGER_SECS),
    });
    // AMUX-3969b: reconciliation runs in the BACKGROUND so the listener can
    // bind immediately. The old sequence blocked here for ~88s (50 lanes ×
    // 2 sequential tmux calls each), during which the port was not listening
    // and the entire fleet got connection-refused. Now the fleet gets 503s
    // (via the `reconciled` flag on /health) while reconciliation finishes
    // in the background, and the orch tick loop starts only after it completes.
    {
        let runtime = runtime.clone();
        let store = store.clone();
        let reconciled = reconciled.clone();
        tokio::spawn(async move {
            match runtime.reconcile_on_startup().await {
                Ok(report) => tracing::info!(
                    interrupted = report.interrupted.len(),
                    stale = report.stale_backend.len(),
                    probe_failures = report.backend_probe_failures.len(),
                    "startup reconciliation complete"
                ),
                Err(e) => tracing::warn!(error = %e, "startup reconciliation failed"),
            }
            crate::api::reclaim::reap_orphaned_scans(&store);
            reconciled.store(true, std::sync::atomic::Ordering::Release);
            let orch_tick_secs = runtime.tick_secs.max(1);
            if orch_loop.on {
                jobs::spawn_loop(
                    jobs::ids::ORCH_RUNTIME,
                    Some(secs(orch_tick_secs)),
                    move || runtime.clone().run(),
                );
            } else {
                // Inert but visible: /api/system-jobs shows it `disabled` with
                // the reason, never a loop that reads `stalled`.
                jobs::register_disabled(jobs::ids::ORCH_RUNTIME, "loop", Some(secs(orch_tick_secs)), orch_loop.reason);
            }
        });
    }

    // Worker event processors (RR-0065, AMUX-2613 gap 1): the durable
    // subscriber to protocol.events(). Without this spawn the whole event
    // module was test-only plumbing — a headless turn ran, completed, and
    // the worker's DB row said `idle` throughout, with turn outcomes
    // visible only in a tracing line (a store the reader never opens is
    // the same failure as no tag, ethos rule 4). One processor per worker
    // with a live session; TurnStarted -> Active{turn}, TurnCompleted ->
    // Idle + command confirmation + the drift-note path, all journaled
    // with payloads (RR-0111a). The scan loop stays the FALLBACK voice:
    // it already demotes any worker whose protocol session is live.
    jobs::spawn_loop(
        jobs::ids::EVENT_PROCESSORS,
        Some(secs(orchestrator::events::SUPERVISE_SECS)),
        { let store = store.clone(); let protocol = runtime.protocol.clone().expect("protocol constructed above");
            move || orchestrator::events::run_event_processors(store.clone(), protocol.clone()) },
    );

    // Terminal scan loop (RR-0067): the fallback voice for hookless
    // interactive workers, with structured-session demotion built in.
    let scan = Arc::new(orchestrator::scan::ScanLoop::new(
        store.clone(),
        runtime.backends.clone(),
        runtime.protocol.clone(),
    ));
    let scan_secs = cfg
        .env
        .get("AMUX_RS_SCAN_SECS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(15);
    jobs::spawn_loop(
        jobs::ids::SCAN,
        Some(secs(scan_secs.max(5))),
        move || scan.clone().run(scan_secs),
    );

    // Session bootstrap (backend::bootstrap): the spawn/registration glue
    // that turns the API's durable Starting/ended records into real backend
    // processes and structured-protocol sessions. Without it a started
    // worker never gets a terminal and the pump sees NoSession forever —
    // see the module docs for the incident.
    let boot = Arc::new(backend::bootstrap::Bootstrap {
        store: store.clone(),
        backends,
        registry: Arc::new(provider::default_registry()),
        registrar: protocol,
    });
    let boot_secs = cfg
        .env
        .get("AMUX_RS_BOOTSTRAP_SECS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    jobs::spawn_loop(
        jobs::ids::BOOTSTRAP,
        Some(secs(boot_secs.max(1))),
        move || boot.clone().run(boot_secs),
    );

    // Self-adoption (parity with the Python server's own-mtime watch): when
    // the INSTALLED binary changes underneath us — the builder agent just
    // installed a new build — replace this process with the new code. The
    // binary is the unit of deploy; a server that keeps running stale code
    // after a deploy is the Python shared-checkout staleness incident wearing
    // a compiled coat.
    //
    // exec(), NOT exit (AMUX-3458, gtm-ticker's capacity signal): exiting for
    // launchd's KeepAlive relaunch paid launchd's ThrottleInterval on every
    // adoption — measured at a flat 10.09s exit-to-start across six restarts
    // in one evening, even after 25 minutes of clean uptime — and with the
    // high commit cadence of a busy day that was a connection-refused window
    // per commit, which cost real consumer reads (/api/email/inbox mid-scan,
    // twice). exec replaces the process image in place: same PID, launchd
    // uninvolved, no throttle, and the refusal window shrinks to the new
    // binary's boot (~1s). Crash respawns still go through launchd and KEEP
    // the 10s damping, which is correct — a crash loop should damp; a
    // deliberate deploy should not. exit(0) stays as the fallback if exec
    // itself fails (missing/unreadable binary), because the old behavior is
    // strictly better than a server running stale code.
    // AEAB-52: self-adoption is right in PRODUCTION and wrong in a TEST HARNESS.
    //
    // `e2e/serve-head.sh` exists to pin a SPECIFIC build, and playwright.config.ts
    // starts three servers from it (desktop 18823, mobile 18833, ios 18843). Each
    // one builds, and every build rewrites the shared binary — so each server
    // already running sees its own mtime move and exec's, refusing connections
    // for ~1s. Whichever specs are mid-`page.goto` at that instant fail with
    // ERR_CONNECTION_REFUSED, which is what three days of "flaky" desktop
    // failures were: 3 failures, then 9 on a re-run of the SAME commit, then 2,
    // then 2.
    //
    // The signature is why this is structural rather than random. Execs per port
    // in run 32645871348, against server start order:
    //     18823 desktop, started 1st -> 2 execs
    //     18833 mobile,  started 2nd -> 1 exec
    //     18843 ios,     started 3rd -> 0 execs
    // Each server exec's once per server that starts AFTER it; the last never
    // does, because nothing rebuilds after it. Only WHICH tests get caught is
    // random.
    //
    // A server that hot-swaps itself mid-suite is also running a different binary
    // from the one the suite chose, so this is a correctness problem for the
    // RESULTS and not only noise.
    //
    // Opt-OUT, not opt-in: production keeps today's behaviour with no
    // configuration, and only the harness that knows it pinned a build says so.
    if !self_adopt_enabled() {
        // NOT an early return: everything after this block is the rest of server
        // startup (the port binds, the router). Skipping it would trade a flaky
        // suite for a server that never listens.
        jobs::register_disabled(
            jobs::ids::SELF_ADOPT,
            "loop",
            Some(secs(5)),
            "AMUX_NO_SELF_ADOPT".into(),
        );
        tracing::info!(
            "self-adoption DISABLED by AMUX_NO_SELF_ADOPT — this process will not exec on a \
             binary change (AEAB-52: a test harness pins its build on purpose)"
        );
    } else {
        jobs::spawn_loop(jobs::ids::SELF_ADOPT, Some(secs(5)), move || {
            let running_build = running_build.clone();
            async move {
            let Ok(exe) = std::env::current_exe() else {
                return;
            };
            if std::fs::metadata(&exe).is_err() {
                return;
            }
            // The receipt is watched too: a deploy with no compile re-stamps it
            // and leaves the binary as it is.
            let receipt = activation::receipt_path(&exe);
            let stamp = || (std::fs::metadata(&exe).ok().and_then(|m| m.modified().ok()),
                            std::fs::metadata(&receipt).ok().and_then(|m| m.modified().ok()));
            let mut observed = stamp();
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            // An in-flight shell schedule run used to hold adoption (up to
            // 900s), because an exec killed it. A shell run is now detached
            // and adopted by the next process (runtime_jobs/shell_detached.rs),
            // so the hold defaults to 0. AMUX_ADOPT_SHELL_DEFER_MAX_S=<s>
            // brings it back if adoption ever has to be bypassed.
            let defer_max = std::time::Duration::from_secs(
                std::env::var("AMUX_ADOPT_SHELL_DEFER_MAX_S").ok().and_then(|v| v.parse().ok()).unwrap_or(0));
            let mut defer_since: Option<std::time::Instant> = None;
            let mut defer_logged: Option<std::time::Instant> = None;
            loop {
                interval.tick().await;
                jobs::tick(jobs::ids::SELF_ADOPT);
                let current = stamp();
                if current.0.is_some() && current != observed {
                    let busy = runtime_jobs::scheduler::shell_runs_in_flight(defer_max);
                    if !busy.is_empty() {
                        let since = *defer_since.get_or_insert_with(std::time::Instant::now);
                        if since.elapsed() < defer_max {
                            if defer_logged.is_none_or(|t| t.elapsed().as_secs() >= 60) {
                                defer_logged = Some(std::time::Instant::now());
                                tracing::info!(verdict = "adoption_deferred_shell_run", runs = ?busy,
                                    held_s = since.elapsed().as_secs(), max_s = defer_max.as_secs(),
                                    measured = true, n_considered = busy.len(),
                                    "self-adoption held: a shell schedule run is in flight and an exec would kill it");
                            }
                            continue;
                        }
                        tracing::warn!(verdict = "adoption_shell_defer_expired", runs = ?busy,
                            held_s = since.elapsed().as_secs(), measured = true, n_considered = busy.len(),
                            "self-adoption proceeding: shell schedule runs still in flight after the hold cap");
                    }
                    defer_since = None;
                    defer_logged = None;
                    let path = exe.clone();
                    let candidate = match tokio::task::spawn_blocking(move || {
                        activation::Candidate::read(&path)
                    })
                    .await
                    {
                        Ok(Ok(candidate)) => candidate,
                        error => {
                            tracing::warn!(
                                verdict = "adoption_identity_unmeasured",
                                ?error,
                                pid = std::process::id(),
                                "self-adoption deferred: cannot verify installed image"
                            );
                            continue;
                        }
                    };
                    let running_commit = activation::served().full.as_str();
                    if let Some(reason) = candidate.skip_reason(running_commit, &running_build) {
                        tracing::warn!(verdict = reason, pid = std::process::id(),
                            running_commit, running_build = %running_build,
                            candidate_commit = ?candidate.commit, candidate_build = %candidate.build,
                            "self-adoption skipped: installation did not advance the running revision");
                        observed = current;
                        continue;
                    }
                    if candidate.build == running_build {
                        if let Some(now) = activation::advance(&exe, &running_build) {
                            tracing::info!(verdict = "adopted_without_restart", from = running_commit, commit = %now.full,
                                pid = std::process::id(), measured = true, n_considered = 1,
                                "a deploy that changed nothing in this program: serving its commit from here on");
                            observed = current;
                            continue;
                        }
                    }
                    tracing::info!(pid = std::process::id(), running_commit, running_build = %running_build,
                        candidate_commit = ?candidate.commit, candidate_build = %candidate.build,
                        revision_only = candidate.build == running_build,
                        "binary changed on disk — exec'ing the new build in place (self-adoption, \
                         AMUX-3458: no exit means no launchd throttle window)"
                    );
                    // TELL THE SUCCESSOR THIS WAS PLANNED (AF-176). exec()
                    // replaces the image, so the new server cannot otherwise
                    // know whether it arrived by self-adoption or because the
                    // previous process died — and those look identical in the
                    // log: 28 starts on 2026-08-23, 27 of them routine.
                    let mut next = std::process::Command::new(&exe);
                    next.env("AMUX_SELF_ADOPTED", "1");
                    // Hand the listening socket to the new image so clients
                    // never see the port closed (listener_handoff.rs).
                    listener_handoff::prepare_exec(&mut next);
                    let err = std::os::unix::process::CommandExt::exec(&mut next);
                    // Only reachable when exec FAILED. Fall back to the old
                    // exit-for-relaunch path — slower (throttle) but correct.
                    listener_handoff::exec_failed();
                    tracing::warn!(%err, "exec failed — falling back to exit-for-relaunch");
                    std::process::exit(0);
                }
            }
            }
        });
    }

    // RELEASE IDLE BROWSERS (AMUX-3829, the owner: "it should clean up
    // automatically after idle use"). Nothing reaped one before, which is how a
    // browser sat 18.1h with zero tabs and blocked him.
    boot_watch::step("reapers");
    runtime_jobs::browser_reaper::spawn(reaper_store);

    // STOP IDLE COMPUTER-USE SANDBOXES (AMUX-5300). Each is a 4 GB Docker
    // desktop; idle, exited, duplicate and unowned ones are removed by label.
    runtime_jobs::computer_reaper::spawn();

    // STOP IDLE WORKERS, keeping their conversations (owner, 2026-12-20).
    runtime_jobs::idle_reaper::spawn(idle_state);

    // REAP ORPHAN ZOMBIES (Mac RCA 2026-10-13: 616 unreaped children). A self-
    // exec keeps the pid, so the previous build's children are ours to wait on.
    runtime_jobs::zombie_reaper::spawn();

    // SEARCH INDEX FOR LOGS AND TRANSCRIPTS. Incremental FTS5 ingest into
    // ~/.amux/search-firehose.db; /api/log-search and /api/search read it.
    runtime_jobs::search_ingest::spawn();

    // MAC PROCESS HEALTH (2026-08-30). Reaps orphaned Ray workers and logs
    // when the claude-process count exceeds the ceiling. Neither the browser
    // reaper nor disk_watch covers these.
    drop(runtime_jobs::mac_health::spawn());

    // Phone calls under way when the last process stopped (every deploy).
    tokio::spawn(crate::api::calls_live::resume(calls_state));

    // AUTO-START THE CHATGPT APP RELAY when the owner published the connector
    // (AMUX-5396). `maybe_boot_start` owns that decision and returns what it
    // did, so the log records a fact rather than an intention.
    //
    // Not a `spawn_loop`: it is a one-shot that ADOPTS the relay's own task
    // under `ids::TUNNEL` if it manages to start one.
    //
    // The same shot notes saved Proxies-tab rows. That tab is retired
    // (MSG-95893) and nothing reads the table any more; the rows are the
    // owner's data, so they stay on disk and get one line saying so.
    tokio::spawn(async move {
        let outcome = runtime_jobs::tunnel::maybe_boot_start().await;
        if outcome != "no token" && outcome != "not published" {
            tracing::info!(outcome, "tunnel: boot autostart");
        }
        let saved = proxies_store
            .read()
            .ok()
            .and_then(|c| c.query_row("SELECT COUNT(*) FROM proxies", [], |r| r.get::<_, i64>(0)).ok())
            .unwrap_or(0);
        if saved > 0 {
            tracing::info!(saved, verdict = "retired_proxies_data_present",
                "proxies: the Proxies tab is retired; its saved rows are kept on disk and no longer read (use the Apps tab)");
        }
    });

    // THE LEGACY 8822 BIND IS GONE (owner, 2026-08-11: "no more 8822 just rust").
    //
    // It existed because the python retirement stranded every running lane:
    // AMUX_URL was baked into live process envs that cannot be rotated, so the
    // rust server answered the old port too — same router, same TLS, same auth.
    // It was always a countdown rather than a feature, and this is the owner
    // calling it, ahead of the automatic 7-day-quiet exit.
    //
    // WHAT REPLACED IT, so nobody re-adds the bind to fix the symptom: sessions
    // are launched with AMUX_URL derived from `config::canonical_port()`
    // (session_verbs.rs), the CLI defaults to the canonical port, and
    // `publish_endpoint` below writes the real address for the one client class
    // that can be told no other way — a hook spawned by a pre-cutover process,
    // which inherits the stale variable and whose DEFAULT therefore never
    // fires. Any lane still holding the old address gets connection-refused,
    // which is loud and fixed by restarting that lane.
    //
    // tests/legacy_port_guard.rs fails the build if the retired address
    // reappears in code, scripts or e2e.
    boot_watch::step("publish_endpoint");
    legacy_port::publish_endpoint(&cfg.amux_home, cfg.port, None);

    let addr = std::net::SocketAddr::new(cfg.bind, cfg.port);
    if let Some(bad) = &cfg.bind_rejected {
        tracing::warn!(value = %bad, fallback = %cfg.bind, verdict = "bind_value_rejected",
            "AMUX_RS_BIND is not an IP address; binding the default instead");
    }
    // HOW LONG AFTER `record_boot` DID WE ACTUALLY START SERVING (AMUX-3647).
    //
    // The card proposed a `ready_at` COLUMN on `_amux_request_log` so the
    // restart filter could ask "did this request arrive before the server was
    // serving". It cannot: nothing accepts a connection before this bind, so
    // `ts < ready_at` is false for every row, and the column would have bought
    // a schema change and no rows. The load-bearing assumption is that this gap
    // is small, and asserting that in a comment is exactly the shape this repo
    // keeps getting wrong, so it is MEASURED on every boot instead. If it is
    // ever seconds rather than milliseconds, the number is already in the log
    // and the column argument can be reopened with evidence.
    //
    // Note what it does NOT include: migrations. Those run inside
    // `Store::open`, before `record_boot`, with the port closed. A 186-second
    // migration (0031, 2026-08-24) shows up as downtime and connection-refused,
    // never as a slow request.
    if let Some(b) = runtime_jobs::heartbeat::boot_at() {
        tracing::info!(
            ready_after_boot_ms = ((runtime_jobs::registry::unix_now() - b) * 1000.0).round(),
            "ready: binding the listener; no request can be stamped before this instant"
        );
    }
    // Inherited from the previous image on a self-adoption, so the port never
    // closes across a rebuild; bound fresh on a cold start.
    let (listener, listener_source) =
        listener_handoff::adopt_or_bind(addr).expect("bind listener");
    boot_watch::bound();
    tracing::info!(%addr, listener_source, verdict = if listener_source == "inherited" {
        "listener_inherited"
    } else {
        "listener_bound"
    }, "listening (https, plain-http redirected)");
    // The apps origin (api/static_files/apps_origin.rs): a second listener that
    // serves only /app/<id>/, so an app inside amux never shares the dashboard's
    // origin. A failure to bind is logged and leaves the dashboard serving.
    if let Some(apps_port) = api::static_files::apps_origin::apps_port(cfg.port) {
        let apps_addr = std::net::SocketAddr::new(addr.ip(), apps_port);
        let apps_tls = rustls_cfg.clone();
        // Each app also gets a port of its own, with the app at `/`
        // (static_files/app_ports.rs); apps that had one are served again now.
        api::static_files::app_ports::set_tls(addr.ip(), rustls_cfg.clone());
        // The Craft apps' own origin, bound before any app takes a port.
        if let Some(craft_port) = api::static_files::apps_origin::craft_port(cfg.port) {
            let (craft_addr, craft_tls) = (std::net::SocketAddr::new(addr.ip(), craft_port), rustls_cfg.clone());
            let down = move |error: std::io::Error| {
                api::static_files::apps_origin::CRAFT_DOWN.store(true, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(%craft_addr, %error, measured = true, n_considered = 1, verdict = "craft_origin_down",
                    "the Craft apps' port is not served; files open in the built-in viewer");
            };
            match std::net::TcpListener::bind(craft_addr).and_then(|l| l.set_nonblocking(true).map(|()| l)) {
                Ok(l) => {
                    tracing::info!(%craft_addr, measured = true, n_considered = 1, verdict = "craft_origin_listening", "Craft apps listening");
                    tokio::spawn(async move {
                        if let Err(error) = axum_server::from_tcp_rustls(l, craft_tls).serve(api::craft_router().into_make_service()).await {
                            down(error);
                        }
                    });
                }
                Err(error) => down(error),
            }
        }
        api::static_files::app_ports::resume();
        tokio::spawn(async move {
            tracing::info!(%apps_addr, measured = true, n_considered = 1, verdict = "apps_origin_listening",
                "apps origin listening: /app/<id>/ only");
            if let Err(error) = axum_server::bind_rustls(apps_addr, apps_tls)
                .serve(api::apps_router().into_make_service())
                .await
            {
                tracing::warn!(%apps_addr, %error, measured = true, n_considered = 1, verdict = "apps_origin_bind_failed",
                    "the apps origin could not listen; apps inside amux will not open");
            }
        });
    }
    api::model_relay::start();
    if api::customer_isolation::mode() == api::customer_isolation::Mode::Enforce && api::sealed_net::wanted() {
        api::sealed_live::end_outdated();
        api::sealed_net::resume(&cfg.amux_home);
    }
    let acceptor = tls::RedirectingAcceptor::new(
        axum_server::tls_rustls::RustlsAcceptor::new(rustls_cfg),
        format!("localhost:{}", cfg.port),
    );
    axum_server::from_tcp(listener)
        .acceptor(acceptor)
        // with_connect_info: the auth middleware's localhost bypass (Python
        // parity) needs the PEER address; without this every request looks
        // remote and local tokenless CLI calls 401.
        .serve(app.into_make_service_with_connect_info::<std::net::SocketAddr>())
        .await
        .expect("server run");
}
