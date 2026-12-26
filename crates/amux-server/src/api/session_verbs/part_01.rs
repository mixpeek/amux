use super::*;

/// WHO SAID IT reaches the lane from the authenticated request, never from
/// whichever composer happened to send. Only the dashboard's main composer
/// stamped "[time email]"; the focus view, suggestions, drafts and bulk sends
/// posted bare text, so in a shared cloud workspace a teammate's message read
/// as nobody's. A human send carries the gateway's `x-amux-user-email`; the
/// local owner carries none and is left alone, as is an isolated worker
/// (direct owner-to-CLI transport) and a worker's chat tab.
pub(super) fn stamp_human_author(name: &str, headers: &HeaderMap, text: &mut String) {
    if !hdr_worker(headers).is_empty() || session_is_isolated(name) || super::super::chat_worker::companion_parent(name).is_some() {
        return;
    }
    let email = headers
        .get("x-amux-user-email")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim();
    if let Some(stamped) = with_send_author(text, email) {
        tracing::info!(session = name, author = email, measured = true, n_considered = 1,
            verdict = "send_author_stamped", "the send named its human author for the lane");
        *text = stamped;
    }
}

/// `text` with the human `author` in its leading "[time]" stamp, or a new
/// "[author]" prefix when it has none. `None` when there is nothing to add: no
/// author, a slash command (sent verbatim), or a stamp that already names one.
pub(super) fn with_send_author(text: &str, author: &str) -> Option<String> {
    if author.is_empty() || author.contains(']') || text.trim_start().starts_with('/') {
        return None;
    }
    let stamp = cached_re!(r"(?i)^\[\s*(\d{1,2}:\d{2}(?::\d{2})?\s*(?:[AP]\.?M\.?)?)([^\]]*)\]\s");
    match stamp.captures(text) {
        Some(c) if !c[2].trim().is_empty() => None,
        Some(c) => {
            let end = c.get(0).map(|m| m.end()).unwrap_or(0);
            Some(format!("[{} {author}] {}", c[1].trim(), &text[end..]))
        }
        None => Some(format!("[{author}] {text}")),
    }
}

pub(super) const OP_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);
/// A live=1 peek's capture budget. The dashboard aborts a live poll at 3s
/// (`refreshPeek`), so a capture still running past that answers nobody and,
/// while the tmux server is stalled, stacks one more `capture-pane` child per
/// open view on it. Measured 2026-11-02 (AF-1165): live peeks of 10-13s, each
/// finishing beside a saved tmux-stall evidence file at load 45-70 on 28 cores.
pub(super) const LIVE_CAPTURE_TIMEOUT: Duration = Duration::from_millis(2500);
/// `git worktree add` checks out the WHOLE tree into a new directory --
/// tens of thousands of files on this repo (owner, 2026-09-18: "the ephemeral
/// worker was expired again"). OP_TIMEOUT (5s) is sized for a quick metadata
/// query, not a full checkout under real box contention (measured this
/// session: 47,223 files; other lanes' cargo builds have SIGKILLed under the
/// same load). A `git worktree add` killed mid-checkout by a too-short
/// timeout is exactly what left three ephemeral workers' worktrees
/// "locked initializing" and one "prunable: gitdir file points to a
/// non-existent location" (AMUX-4767's leaked-lock report only ever saw the
/// SYMPTOM, never traced it to this) -- and since `git worktree add`'s own
/// exit status is separately checked against `materialized` before this
/// timeout was widened, a killed process was ALREADY refused correctly; it
/// just kept getting killed on every retry, so isolation could never
/// actually establish itself, only fail loudly and leave a fresh corpse.
pub(super) const WORKTREE_ADD_TIMEOUT: Duration = Duration::from_secs(120);
/// Python: MAX_LOG_BYTES = 10MB (py:892).
pub(super) const MAX_LOG_BYTES: usize = 10 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Fleet paths (Python: CC_HOME/CC_SESSIONS/CC_LOGS/CC_MEMORY/CC_TRANSCRIPTS,
// py:59-69; CLAUDE_HOME py:862). Read at call time like sessions_legacy — the
// AppState-captured-home refactor is a named deviation there.
// ---------------------------------------------------------------------------

pub(crate) fn home() -> PathBuf {
    crate::environment::process("AMUX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".amux"))
}
/// Shell prelude for a HEADLESS provider turn (worker types whose adapter
/// runs turns outside a terminal, ACW-4). Same environment a tmux launch
/// gives a lane: profile, global -> group -> worker scope env layers, the
/// harness routing vars (suppressed for an isolated worker), and the Claude
/// OAuth/API-key rule. One definition of "a worker's environment", so scope
/// settings and connectors reach every worker type identically.
/// WORKSPACE ISOLATION (celery-retirement for the owner, 2026-09-29). One scoped
/// switch, AMUX_WORKSPACE_ISOLATION=1 at worker, group or global scope,
/// default off. When on, the worker gets its own durable worktree at
/// origin/main (see start), its own TMPDIR, and AMUX_PUSH_STRATEGY=rebase,
/// which the repo's push script reads to refuse whole-file graft pushes.
///
/// Named "workspace" isolation on purpose: CC_ISOLATED already means an
/// owner-only raw CLI with no harness automation, a different thing.
pub(crate) fn workspace_isolation_on(name: &str) -> bool {
    rule4_on(name) || auto_continue_on(scoped_setting_in(&home(), name, "AMUX_WORKSPACE_ISOLATION").as_deref())
}

/// Orchestration contract rule 4 (AH-381): one writer per worktree. On a lane
/// where the rule is on, isolation is not opt-in: the launch always uses the
/// worker's own worktree, refuses rather than falling back to the shared
/// checkout, and exports AMUX_RULE4_ISOLATED=1 so the guards that exist only
/// for shared checkouts (staged-guard, git-shared-guard, the freshness hook)
/// can stand down inside it.
pub(crate) fn rule4_on(name: &str) -> bool {
    crate::api::contract::rule_on(&home(), name, "4")
}

/// The shell exports workspace isolation adds to a worker's launch, or "".
/// TMPDIR is per worker because /tmp is shared by every lane (CLAUDE.md,
/// "SNAPSHOT TO A UNIQUE PATH"). An explicit AMUX_PUSH_STRATEGY at any scope
/// wins over the rebase default.
pub(crate) fn workspace_isolation_exports(name: &str) -> String {
    if !workspace_isolation_on(name) {
        return String::new();
    }
    let tmp = home().join("tmp").join(name);
    let _ = std::fs::create_dir_all(&tmp);
    let mut out = format!(
        "export TMPDIR={}; export AMUX_PUSH_STRATEGY=\"${{AMUX_PUSH_STRATEGY:-rebase}}\"; ",
        sh_quote(&tmp.to_string_lossy())
    );
    if rule4_on(name) {
        out.push_str("export AMUX_RULE4_ISOLATED=1; ");
    }
    out.push_str(&runtime_isolation_exports(name));
    if auto_continue_on(scoped_setting_in(&home(), name, "AMUX_KUBE_IMPERSONATE").as_deref()) {
        let src = std::env::var("KUBECONFIG")
            .ok()
            .and_then(|v| v.split(':').next().map(PathBuf::from))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".kube").join("config"));
        let dst = home().join("kube").join(format!("{name}.config"));
        match impersonating_kubeconfig(&src, &dst, name) {
            Ok(n) => {
                tracing::info!(session = name, users = n, kubeconfig = %dst.display(), measured = true,
                    n_considered = n, verdict = "kube_identity_on",
                    "worker kubeconfig impersonates amux:worker:<name>");
                out.push_str(&format!("export KUBECONFIG={}; ", sh_quote(&dst.to_string_lossy())));
            }
            Err(e) => tracing::warn!(session = name, error = %e, source = %src.display(),
                verdict = "kube_identity_failed",
                "AMUX_KUBE_IMPERSONATE is on but the worker kubeconfig could not be built; it keeps the shared one"),
        }
    }
    out
}

/// SHARED DOCKER VM (DESKT-72). One scoped knob, AMUX_DOCKER_VM=<colima
/// profile>, at worker, group or global scope, default unset. When set, the
/// worker's shell gets DOCKER_CONTEXT=colima-<profile>, so every `docker` it
/// runs talks to that VM, and a shim directory first on PATH whose `colima` and
/// `limactl` refuse to create or start any other VM (scripts/shims/
/// docker-vm-shim.sh). AMUX_DOCKER_VM_ENFORCE=0 keeps the routing and drops the
/// refusal.
///
/// Measured 2026-10-01: eight goal-spec lanes had each started a private VM
/// (16 to 32G apiece); with five running the Mac hit load 116, memory pressure 2
/// and 10G of free disk. A brief line reached only the lanes that read that
/// brief; this reaches every worker of every provider the scope covers.
pub(crate) const DOCKER_VM_SHIM: &str = include_str!("../../../../../scripts/shims/docker-vm-shim.sh");

pub(crate) fn docker_vm_shim_dir() -> PathBuf {
    home().join("shims").join("docker-vm")
}

/// Write the shim as `colima` and `limactl` when the installed bytes differ.
/// Atomic (rename), because a running shell may be executing the old copy.
pub(crate) fn install_docker_vm_shims(dir: &Path) -> std::io::Result<()> {
    install_shims(dir, &["colima", "limactl"], DOCKER_VM_SHIM)
}

/// Write `body` under each of `names` in `dir` when the installed bytes differ.
pub(super) fn install_shims(dir: &Path, names: &[&str], body: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for name in names {
        let dst = dir.join(name);
        if std::fs::read_to_string(&dst).ok().as_deref() == Some(body) {
            continue;
        }
        let tmp = dir.join(format!(".{name}.tmp.{}", std::process::id()));
        std::fs::write(&tmp, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&tmp, &dst)?;
    }
    Ok(())
}

/// FLEET TMUX SHIM. Every worker's shell gets a `tmux` first on PATH
/// (scripts/shims/tmux-fleet-shim.sh) that refuses `kill-server` and
/// `kill-session -a` aimed at the fleet's server, and lets a caller-chosen
/// TMUX_TMPDIR win over the pane's $TMUX.
///
/// 2026-10-17: a worker's demo reset script ran `TMUX_TMPDIR=$T tmux
/// kill-server`. Inside a pane $TMUX beats TMUX_TMPDIR, so it killed the
/// fleet's server and every lane, at 14:31 and again at 14:51. The command
/// guard saw only `reset.sh`; a shim on PATH also covers what scripts run.
pub(crate) const TMUX_FLEET_SHIM: &str = include_str!("../../../../../scripts/shims/tmux-fleet-shim.sh");

/// PKILL/PGREP GUARD, installed beside the tmux shim in the same directory
/// (already first on every worker's PATH): refuses an option after the
/// pattern, and a pkill matching more than AMUX_PKILL_MAX (20) processes.
///
/// 2026-10-21 10:54: a worker's subagent ran `pkill -f "explore.js" -P 1`.
/// BSD pkill reads options after the pattern as more patterns, "1" matched
/// 226 processes, and the SIGTERM took down every worker on the Mac plus 36
/// crashpad handlers (Mac crashes RCA 20261021-105917). Same class as the
/// 2026-10-19 test cleanup that killed 184.
pub(crate) const PKILL_GUARD_SHIM: &str = include_str!("../../../../../scripts/shims/pkill-guard-shim.sh");

pub(crate) fn tmux_fleet_shim_dir() -> PathBuf {
    home().join("shims").join("tmux-fleet")
}

/// Bring the installed fleet shims up to this build's bytes. They were written
/// only when a worker launched, so a deploy that fixed a shim left every
/// running worker on the old copy until some unrelated launch: 13b4d3a6b (a
/// shim exec'ing another copy of itself) was live for minutes with the old
/// copies still installed. Called at server start. A home with no shim dir
/// yet is left alone; the first launch creates it.
pub(crate) fn refresh_fleet_shims(dir: &Path) -> std::io::Result<bool> {
    if !dir.is_dir() {
        return Ok(false);
    }
    install_shims(dir, &["pkill", "pgrep"], PKILL_GUARD_SHIM)?;
    if crate::rmux::active() { crate::rmux::link(dir, &crate::rmux::program(&home()))? } else { install_shims(dir, &["tmux"], TMUX_FLEET_SHIM)? };
    Ok(true)
}

/// The shell exports that put the fleet tmux shim first on a worker's PATH.
/// Goes last in the launch line so a profile that reorders PATH cannot bury it.
pub(crate) fn tmux_fleet_exports(name: &str) -> String {
    let dir = tmux_fleet_shim_dir();
    if let Err(e) = install_shims(&dir, &["pkill", "pgrep"], PKILL_GUARD_SHIM) {
        tracing::warn!(session = name, error = %e, dir = %dir.display(), measured = true, n_considered = 1,
            verdict = "pkill_guard_shim_install_failed",
            "the pkill/pgrep guard could not be installed; a misordered pkill from this worker can kill the whole machine");
    }
    // amux's own `tmux` refuses to end the fleet by itself.
    let installed = if crate::rmux::active() { crate::rmux::link(&dir, &crate::rmux::program(&home())) } else { install_shims(&dir, &["tmux"], TMUX_FLEET_SHIM) };
    match installed {
        Ok(()) => format!(
            "export AMUX_FLEET_TMUX_SOCKET={}; export PATH={}:\"$PATH\"; ",
            sh_quote(&crate::backend::tmux_health::default_socket()),
            sh_quote(&dir.to_string_lossy())
        ),
        Err(e) => {
            tracing::warn!(session = name, error = %e, dir = %dir.display(), measured = true, n_considered = 1,
                verdict = "tmux_fleet_shim_install_failed",
                "the fleet tmux shim could not be installed; this worker can kill the fleet's tmux server");
            String::new()
        }
    }
}

/// A colima profile name amux will put into a shell export: letters, digits,
/// `-`, `_` and `.`, at most 64 characters.
pub(crate) fn valid_docker_vm(v: &str) -> bool {
    !v.is_empty() && v.len() <= 64 && v.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// The shell exports the shared-VM knob adds to a worker's launch, or "".
/// grpc defaults every worker shell inherits (Mac crashes RCA 20261018-045202).
///
/// 26 Python crashes in 24h on this Mac had one stack: a process with grpc
/// loaded (the google-cloud clients) forked, and in the child grpc's resolver
/// ran c-ares, which calls macOS dns_configuration_copy into libxpc between
/// fork and exec ("crashed on child side of fork pre-exec"). Mixpeek's test
/// conftest already sets these (0a14e384b3f); the crashes went on from plain
/// `python script.py` runs and other interpreters no conftest reaches. Here
/// every worker gets them. `${VAR:-default}` after the scope layers, so a
/// value set at any scope (or by the lane) wins.
pub(crate) fn grpc_fork_safe_exports(name: &str) -> String {
    tracing::info!(session = name, measured = true, n_considered = 1,
        verdict = "grpc_fork_safe_defaults",
        "worker shell defaults GRPC_ENABLE_FORK_SUPPORT=false and GRPC_DNS_RESOLVER=native unless a scope sets them");
    "export GRPC_ENABLE_FORK_SUPPORT=\"${GRPC_ENABLE_FORK_SUPPORT:-false}\"; \
     export GRPC_DNS_RESOLVER=\"${GRPC_DNS_RESOLVER:-native}\"; "
        .to_string()
}

/// The parallelism knobs a worker's own tools read, defaulted to its CPU
/// budget (`AMUX_WORKER_CPUS`, worker > group > global). Before this the
/// profile was declare-only: `amux resources` printed it and nothing read it, so
/// Rust test binaries, cargo, rayon, tokio and `pytest -n auto` sized themselves
/// to all 28 cores. Mac CPU RCA 20261018-085309: one isolated lane held ~1100%
/// (a `mvs_shard` test binary at 777% plus ten xdist workers) at load15 40.6/28.
///
/// Unset used to mean no budget, and no worker had one, so the exports above
/// reached nobody. Mac CPU RCA 20261108-120929: one mixpeek-research Python
/// (numpy/sklearn/torch on OpenBLAS) held 1653% at load15 71.4/28. Unset now
/// means a quarter of the machine (at least 2); `off` keeps machine-wide
/// defaults. The BLAS pools (OpenBLAS, MKL, Accelerate) are capped too.
/// `${VAR:-N}`, so a value the lane or any scope sets explicitly still wins.
pub(crate) fn worker_cpu_budget_exports(name: &str) -> String {
    let raw = scoped_setting_in(&home(), name, "AMUX_WORKER_CPUS");
    let (n, source) = match raw.as_deref().map(str::trim) {
        None | Some("") => (default_worker_cpus(), "default"),
        Some(v) if v.eq_ignore_ascii_case("off") => {
            tracing::info!(session = name, measured = true, n_considered = 1,
                verdict = "worker_cpu_budget_off",
                "AMUX_WORKER_CPUS=off: the worker's tools keep their machine-wide defaults");
            return String::new();
        }
        Some(v) => match v.parse::<f64>().ok().filter(|f| f.is_finite() && *f >= 1.0) {
            Some(f) => (f.floor() as u32, "declared"),
            None => {
                tracing::warn!(session = name, value = %v, measured = true, n_considered = 1,
                    verdict = "worker_cpus_invalid",
                    "AMUX_WORKER_CPUS is not a number of at least 1 (or off); using the default budget");
                (default_worker_cpus(), "default")
            }
        },
    };
    tracing::info!(session = name, cpus = n, source, measured = true, n_considered = 1,
        verdict = "worker_cpu_budget_applied",
        "worker shell defaults cargo, Rust test, rayon, tokio, OpenMP, BLAS and pytest-xdist parallelism to its CPU budget");
    let mut out: String = WORKER_CPU_KNOBS.iter().map(|k| format!("export {k}=\"${{{k}:-{n}}}\"; ")).collect();
    // tool_host.rs moves a knob still at this value when the setting changes later.
    out.push_str(&format!("export AMUX_WORKER_CPUS_APPLIED={n}; "));
    out
}

/// The CPU budget now in force for `name`, None when it is `off`.
pub(crate) fn worker_cpu_budget(home: &Path, name: &str) -> Option<u32> {
    match scoped_setting_in(home, name, "AMUX_WORKER_CPUS").as_deref().map(str::trim) {
        Some(v) if v.eq_ignore_ascii_case("off") => None,
        v => Some(v.and_then(|v| v.parse::<f64>().ok()).filter(|f| f.is_finite() && *f >= 1.0).map(|f| f.floor() as u32).unwrap_or_else(default_worker_cpus)),
    }
}

pub(crate) const WORKER_CPU_KNOBS: [&str; 10] = ["CARGO_BUILD_JOBS", "RUST_TEST_THREADS", "RAYON_NUM_THREADS",
    "TOKIO_WORKER_THREADS", "OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS",
    "VECLIB_MAXIMUM_THREADS", "NUMEXPR_MAX_THREADS", "PYTEST_XDIST_AUTO_NUM_WORKERS"];

/// A quarter of the machine, at least 2: four busy workers fill it.
pub(super) fn default_worker_cpus() -> u32 {
    let cores = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(8);
    (cores / 4).max(2)
}

pub(crate) fn docker_vm_exports(name: &str) -> String {
    let Some(vm) = scoped_setting_in(&home(), name, "AMUX_DOCKER_VM") else {
        return String::new();
    };
    if !valid_docker_vm(&vm) {
        tracing::warn!(session = name, vm = %vm, measured = true, n_considered = 1,
            verdict = "docker_vm_invalid",
            "AMUX_DOCKER_VM is not a valid colima profile name; the worker keeps its default Docker context");
        return String::new();
    }
    let dir = docker_vm_shim_dir();
    let mut out = format!(
        "export AMUX_DOCKER_VM={vm}; export DOCKER_CONTEXT=colima-{vm}; export AMUX_DOCKER_VM_DERIVED=1; "
    );
    match install_docker_vm_shims(&dir) {
        Ok(()) => out.push_str(&format!("export PATH={}:\"$PATH\"; ", sh_quote(&dir.to_string_lossy()))),
        Err(e) => tracing::warn!(session = name, error = %e, dir = %dir.display(),
            verdict = "docker_vm_shim_install_failed",
            "AMUX_DOCKER_VM is set but the colima/limactl shims could not be installed; Docker is routed, private VMs are not refused"),
    }
    tracing::info!(session = name, vm = %vm, measured = true, n_considered = 1,
        verdict = "docker_vm_shared", "worker routed to the shared colima VM (AMUX_DOCKER_VM)");
    out
}

/// Docker Compose names a project's containers, networks and volumes after its
/// folder, and worktrees of one repo often share a folder name, so two
/// isolated workers' `docker compose up` landed on the same project, and both
/// started servers on the same ports (GitHub #501). Each isolated worker gets
/// its own Compose project (a scope value wins) and a block of ports of its own
/// (always the registry's, so no two workers can share one). Ports a compose file or a script hard-codes still collide; this
/// gives a stack a place to read its own from.
pub(crate) const PORT_BLOCK: u16 = 100;
pub(super) const PORT_FIRST: u16 = 20_000;
pub(super) const PORT_LAST: u16 = 59_900;

pub(crate) fn compose_project_name(name: &str) -> String {
    let n: String = name.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    format!("amux-{n}")
}

/// Every read-modify-write of ~/.amux/port-blocks.json holds this one lock,
/// so an assignment and a delete cannot each write a map missing the other's
/// change (land review F1).
pub(super) static PORT_BLOCKS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The worker's port block, kept in ~/.amux/port-blocks.json so it stays the
/// same across restarts and no two workers share one. None when every block is
/// taken or the file cannot be written.
pub(crate) fn port_block(name: &str) -> Option<u16> {
    let _g = PORT_BLOCKS_LOCK.lock().ok()?;
    let path = home().join("port-blocks.json");
    let mut m: std::collections::BTreeMap<String, u16> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if let Some(b) = m.get(name) {
        return Some(*b);
    }
    let taken: std::collections::HashSet<u16> = m.values().copied().collect();
    let base = (PORT_FIRST..=PORT_LAST).step_by(PORT_BLOCK as usize).find(|b| !taken.contains(b));
    let Some(base) = base else {
        tracing::warn!(session = name, measured = true, n_considered = m.len(), verdict = "port_block_exhausted",
            "every worker port block is taken; this worker gets no AMUX_PORT_BASE");
        return None;
    };
    m.insert(name.to_string(), base);
    let tmp = path.with_extension("json.tmp");
    let saved = serde_json::to_vec_pretty(&m).map_err(|e| e.to_string()).and_then(|b| std::fs::write(&tmp, b).map_err(|e| e.to_string())).and_then(|_| std::fs::rename(&tmp, &path).map_err(|e| e.to_string()));
    if let Err(e) = saved {
        tracing::warn!(session = name, error = %e, measured = true, n_considered = 1, verdict = "port_block_not_saved",
            "a worker port block could not be saved; this worker gets no AMUX_PORT_BASE");
        return None;
    }
    tracing::info!(session = name, base, measured = true, n_considered = m.len(), verdict = "port_block_assigned",
        "an isolated worker got its own block of ports");
    Some(base)
}

/// Change a worker's entry in the port-block registry: `to = None` frees its
/// block (the worker was deleted), `Some(new)` moves it (renamed). Without
/// this a deleted worker kept its block for good, and the 400 blocks would
/// run out. Returns whether an entry changed.
pub(crate) fn port_block_update(name: &str, to: Option<&str>) -> bool {
    let Ok(_g) = PORT_BLOCKS_LOCK.lock() else { return false };
    let path = home().join("port-blocks.json");
    let Some(mut m) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<std::collections::BTreeMap<String, u16>>(&b).ok()) else {
        return false;
    };
    let Some(base) = m.remove(name) else { return false };
    if let Some(new) = to {
        m.insert(new.to_string(), base);
    }
    let tmp = path.with_extension("json.tmp");
    let saved = serde_json::to_vec_pretty(&m).ok().is_some_and(|b| std::fs::write(&tmp, b).is_ok() && std::fs::rename(&tmp, &path).is_ok());
    tracing::info!(session = name, to = ?to, base, saved, measured = true, n_considered = m.len(),
        verdict = if to.is_some() { "port_block_moved" } else { "port_block_released" },
        "a worker's port block followed its delete or rename");
    saved
}

pub(super) fn runtime_isolation_exports(name: &str) -> String {
    let mut out = format!("export COMPOSE_PROJECT_NAME=\"${{COMPOSE_PROJECT_NAME:-{}}}\"; ", compose_project_name(name));
    if let Some(base) = port_block(name) {
        // Always the registry's block, never a scope value: a base set by hand is
        // a block the registry does not know, so a later worker was given the
        // same ports (land review F1).
        out.push_str(&format!("export AMUX_PORT_BASE={base} AMUX_PORT_COUNT={PORT_BLOCK}; "));
    }
    out
}

/// What a SURVIVING tmux shell needs on restart to match a fresh start: undo
/// the values an earlier workspace-isolation start exported (so turning the
/// switch off works too), re-source the scope layers, then re-apply the
/// isolation exports. Found 2026-09-29 (iso-e2e2): a restart that reuses the
/// tmux session sent only `cd`, so a scope setting changed after the shell was
/// created (any setting, not only isolation) never reached the new process.
pub(crate) fn surviving_shell_scope_rc(name: &str) -> String {
    let tmpd = home().join("tmp").join(name);
    let kc = home().join("kube").join(format!("{name}.config"));
    let mut rc = format!(
        "case \"${{TMPDIR:-}}\" in {}*) export TMPDIR=\"$(getconf DARWIN_USER_TEMP_DIR 2>/dev/null || echo /tmp/)\";; esac; \
         [ \"${{KUBECONFIG:-}}\" = {} ] && unset KUBECONFIG; unset AMUX_PUSH_STRATEGY; \
         [ \"${{COMPOSE_PROJECT_NAME:-}}\" = {} ] && unset COMPOSE_PROJECT_NAME; unset AMUX_PORT_BASE AMUX_PORT_COUNT; \
         if [ \"${{AMUX_DOCKER_VM_DERIVED:-}}\" = 1 ]; then unset DOCKER_CONTEXT AMUX_DOCKER_VM AMUX_DOCKER_VM_DERIVED; \
         PATH=\"$(printf '%s' \"$PATH\" | tr ':' '\\n' | grep -vxF {} | paste -sd: -)\"; fi; ",
        sh_quote(&tmpd.to_string_lossy()),
        sh_quote(&kc.to_string_lossy()),
        sh_quote(&compose_project_name(name)),
        sh_quote(&docker_vm_shim_dir().to_string_lossy())
    );
    for f in scope_env_layers(&home(), name) {
        rc.push_str(&format!("set -a; source {} 2>/dev/null; set +a; ", sh_quote(&f.to_string_lossy())));
    }
    rc.push_str(&workspace_isolation_exports(name));
    rc.push_str(&docker_vm_exports(name));
    rc.push_str(&grpc_fork_safe_exports(name));
    rc.push_str(&worker_cpu_budget_exports(name));
    rc.push_str(&crate::tool_host::start_exports(&home(), name));
    rc.push_str(&tmux_fleet_exports(name));
    rc
}

/// AMUX_KUBE_IMPERSONATE=1 (AH-223): copy `src` to `dst` with every user set to
/// impersonate `amux:worker:<name>` in group `amux:workers`. The worker still
/// authenticates as the shared identity (amux-ops), which may impersonate, and
/// the cluster audit log then names the worker. The group is bound to the same
/// role amux-ops holds (mixpeek server/infra/gke/rbac-amux-worker-identities.yaml),
/// so this adds a name, not power. Rebuilt on every start; written 0600 via
/// rename. Returns how many users were rewritten.
pub(crate) fn impersonating_kubeconfig(src: &Path, dst: &Path, name: &str) -> Result<usize, String> {
    let text = std::fs::read_to_string(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    let mut doc: serde_yaml::Value =
        serde_yaml::from_str(&text).map_err(|e| format!("parse {}: {e}", src.display()))?;
    let users = doc
        .get_mut("users")
        .and_then(|u| u.as_sequence_mut())
        .ok_or_else(|| format!("{} has no users", src.display()))?;
    let mut n = 0;
    for u in users.iter_mut() {
        if let Some(m) = u.get_mut("user").and_then(|v| v.as_mapping_mut()) {
            m.insert("as".into(), format!("amux:worker:{name}").into());
            m.insert("as-groups".into(), serde_yaml::Value::Sequence(vec!["amux:workers".into()]));
            n += 1;
        }
    }
    if n == 0 {
        return Err(format!("{} has no user entries to rewrite", src.display()));
    }
    let body = serde_yaml::to_string(&doc).map_err(|e| e.to_string())?;
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = dst.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, dst).map_err(|e| e.to_string())?;
    Ok(n)
}

pub(crate) fn headless_turn_prelude(name: &str, provider: &str, work_dir: &str) -> String {
    let cfg = parse_env(name);
    let isolated = env_flag_on(cfg.get("CC_ISOLATED"));
    let mut rc = String::new();
    if provider == "claude" {
        rc.push_str("unset CLAUDECODE CLAUDE_CODE_ENTRYPOINT; ");
        let has_oauth = std::fs::read_to_string(
            PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".claude.json"),
        )
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .is_some_and(|v| !v["oauthAccount"].is_null() && v["oauthAccount"] != json!({}))
            || claude_subscription_token_saved();
        if has_oauth {
            rc.push_str("unset ANTHROPIC_API_KEY; ");
        }
    }
    let home_dir = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    rc.push_str(&startup_profile_command(&home_dir, work_dir));
    for f in scope_env_layers(&home(), name) {
        rc.push_str(&format!(
            "set -a; source {} 2>/dev/null; set +a; ",
            sh_quote(&f.to_string_lossy())
        ));
    }
    rc.push_str(&workspace_isolation_exports(name));
    rc.push_str(&docker_vm_exports(name));
    rc.push_str(&grpc_fork_safe_exports(name));
    rc.push_str(&worker_cpu_budget_exports(name));
    rc.push_str(&crate::tool_host::start_exports(&home(), name));
    let local_cli_dir = home().join("bin");
    if local_cli_dir.join("amux").is_file() {
        rc.push_str(&format!(
            "export PATH={}:\"$PATH\"; ",
            sh_quote(&local_cli_dir.to_string_lossy())
        ));
    }
    if !isolated {
        let scheme = if std::env::args().any(|a| a == "--no-tls") {
            "http"
        } else {
            "https"
        };
        let endpoint = format!("{scheme}://localhost:{}", crate::config::canonical_port());
        for (key, value) in worker_harness_env(name, &home(), &endpoint) {
            rc.push_str(&format!("export {key}={}; ", sh_quote(&value)));
        }
    }
    rc.push_str(&format!("cd {}; ", sh_quote(work_dir)));
    rc
}

/// Where a lane's own worktree lives: under its registered root (CC_DIR, or
/// the launch dir when unset), and never under another worktree. Any path
/// inside a `.worktrees` tree is cut back to the directory that holds the
/// FIRST `.worktrees`, so a worktree can never be created inside another.
pub(crate) fn worktree_base(cc_dir: &str, fallback: &str) -> String {
    let raw = if cc_dir.trim().is_empty() { fallback } else { cc_dir.trim() };
    let p = expanduser(raw);
    let p = p.canonicalize().unwrap_or(p);
    let mut out = PathBuf::new();
    for c in p.components() {
        if c.as_os_str() == ".worktrees" {
            break;
        }
        out.push(c);
    }
    out.to_string_lossy().into_owned()
}

/// The CLI reads CC_HOME/AMUX_API while hooks read AMUX_HOME/AMUX_URL.
/// Keep all consumers attached to the server that launched this worker.
pub(super) fn worker_harness_env(name: &str, root: &Path, endpoint: &str) -> Vec<(String, String)> {
    [
        ("TMUX_SESSION_NAME", name),
        ("AMUX_WORKER", name),
        ("AMUX_SESSION", name),
        ("AMUX_URL", endpoint),
        ("AMUX_API", endpoint),
        ("AMUX_HOME", root.to_str().unwrap_or_default()),
        ("CC_HOME", root.to_str().unwrap_or_default()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

pub(crate) fn sessions_dir() -> PathBuf {
    home().join("sessions")
}
pub(super) fn logs_dir() -> PathBuf {
    home().join("logs")
}
pub(crate) fn memory_dir() -> PathBuf {
    home().join("memory")
}
pub(super) fn transcripts_dir() -> PathBuf {
    home().join("transcripts")
}
pub(crate) fn claude_home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".claude")
}
/// The words a schedule fire refused for a paused worker carries. The owner
/// paused the worker on purpose, so schedule_failure.rs reads a refusal with
/// these words as neither a pass nor a failure (owner, 2026-12-16: Needs you
/// "should be an extremely high bar"; 254 "SCHED-x is failing and its worker
/// is paused" cards in a week).
pub(crate) const SCHEDULE_TARGET_PAUSED: &str = "is paused — not delivered, not woken";

pub(crate) fn env_path(name: &str) -> PathBuf {
    // `../amux` named the file every worker reads, and every caller writes here.
    if super::super::worker_control::name_leaves_its_folder(name) {
        tracing::warn!(name = ?name, verdict = "worker_name_is_a_path", measured = true, n_considered = 1, "no such worker file");
        return sessions_dir().join(".not-a-worker").join("none.env");
    }
    sessions_dir().join(format!("{name}.env"))
}
pub(super) fn meta_path(name: &str) -> PathBuf {
    sessions_dir().join(format!("{name}.meta.json"))
}
pub(super) fn log_path(name: &str) -> PathBuf {
    logs_dir().join(format!("{name}.log"))
}
pub(super) fn plain_log_path(name: &str) -> PathBuf {
    // Hidden subdir so it never collides with a real `<name>.log` (py:5457).
    logs_dir().join(".plain").join(format!("{name}.log"))
}
pub(super) fn mem_file(name: &str) -> PathBuf {
    memory_dir().join(format!("{name}.md"))
}

/// Python's `_VALID_SESSION_NAME_RE` (py:25529): `^[a-zA-Z0-9_.\-]+$`.
pub(crate) fn valid_session_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub(super) fn is_session_blocked(name: &str) -> bool {
    std::fs::read_to_string(home().join("blocked-sessions.txt"))
        .map(|t| {
            t.lines()
                .map(str::trim)
                .any(|l| !l.is_empty() && !l.starts_with('#') && l == name)
        })
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Session .env I/O. Python's parse keeps dict insertion order and _write_env
// rewrites `# updated: <iso>` + K="V" with 0600 atomic replace (py:4180-4283).
// Ordered Vec so a rewrite preserves the user's key order.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub(crate) struct EnvFile {
    pub(super) pairs: Vec<(String, String)>,
    pub(super) dirty: Vec<(String, Option<String>)>,
}

/// The refusal body for a failed session-env write, WITH THE CAUSE.
///
/// `EnvFile::write` returns `io::Result`, and every HTTP call site threw the
/// error away (`cfg.write(&f).is_err()`), so a 500 said only "could not write
/// session env". That names the operation and not one fact about why it
/// failed: no path, no errno, nothing separating a full disk from a bad
/// permission from a missing parent directory.
///
/// TSPIN-2497, reported by `tailspin` 2026-09-08: one PATCH
/// /api/sessions/tailspin/config answered exactly that on 2026-09-07
/// 15:59:05 and never reproduced. A one-shot 5xx whose body carries no operand
/// cannot be diagnosed afterwards, and `runtime_jobs::autofix` files a card per
/// distinct 5xx signature, so the card inherits the same silence and a lane
/// spends a turn on it.
///
/// The docstring on `env_tmp_path` above already quotes the SHAPE this used to
/// have — `500 could not write session env: No such file or directory (os
/// error 2)` — so this restores a form the file still documents rather than
/// inventing one.
///
/// The path is included deliberately: these writes go to per-session env files
/// and the failing one is the operand the reader needs. It is a local path
/// under ~/.amux, not a credential, and the VALUES in that file are never
/// touched here.
pub(super) fn env_write_error(path: &std::path::Path, e: &std::io::Error) -> String {
    format!("could not write session env at {}: {e}", path.display())
}

pub(super) fn env_write_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

/// A temp path unique to THIS CALL, for the write-then-rename dance (AF-104).
///
/// It used to be keyed on `std::process::id()` alone, which is constant for the
/// life of the server — so two concurrent writes of the SAME env file inside one
/// process chose the SAME temp path. The first rename consumed it and the second
/// got ENOENT. Observed in production 2026-08-19 13:18:22.734: two POST
/// /api/sessions arriving in the same millisecond from one browser (a double
/// submit), one 201 and one
/// `500 could not write session env: No such file or directory (os error 2)`.
///
/// The 500 was the mild outcome. The same collision has the loser truncating and
/// rewriting the winner's temp file WHILE it is being written, so a torn env file
/// can be renamed into place and a worker boots with half its environment.
///
/// pid still distinguishes processes (two servers, or a test binary sharing the
/// dir); the counter distinguishes calls within one. Callers in BOTH modules use
/// this one function, because the previous duplication is exactly why the bug had
/// to be found and fixed twice.
pub(crate) fn unique_tmp_path(path: &Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    path.with_file_name(format!(
        ".{}.{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("env"),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

impl EnvFile {
    /// The key names this file defines, in file order. Names only: the VALUES
    /// are credentials (these files are 0600), and every caller so far wants to
    /// know which file defines a key rather than what it holds.
    pub(crate) fn keys(&self) -> Vec<String> {
        self.pairs.iter().map(|(k, _)| k.clone()).collect()
    }

    /// Escape a value for a DOUBLE-QUOTED shell assignment.
    ///
    /// THIS FILE IS SOURCED. Before this existed, `write_unlocked` emitted
    /// `K="<raw value>"` with no escaping at all, so:
    ///
    ///   * a value containing `$(...)` or a backtick EXECUTED on every source. Observed
    ///     2026-09-20 on a CC_WORKTREE_VERIFY value, which ran `git rev-parse` and
    ///     printed `graft_inflight_order_key: command not found` from a shell that was
    ///     only meant to read variables.
    ///   * a value containing a bare `"` ended the string early and turned the remainder
    ///     of the line into commands. That is why CC_ACCEPTANCE_CRITERIA, which stores a
    ///     JSON array of quoted strings, breaks `amux info` with `search: command not
    ///     found`.
    ///
    /// The four characters that keep their meaning inside double quotes are `\`, `"`,
    /// `$` and a backtick, so those are exactly the four escaped here.
    ///
    /// NEWLINES ARE DELIBERATELY LEFT ALONE. A literal newline inside double quotes is
    /// valid shell and survives `source`, so escaping it would change the value a
    /// consumer sees. `load` is line-based and will not round-trip one, which is a
    /// pre-existing limit this change neither fixes nor worsens.
    pub(super) fn env_quote(v: &str) -> String {
        let mut out = String::with_capacity(v.len() + 8);
        for c in v.chars() {
            if matches!(c, '\\' | '"' | '$' | '`') {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }

    /// Reverse `env_quote`.
    ///
    /// Only the four sequences `env_quote` can emit are consumed; any other backslash is
    /// left exactly as it was. That matters for BACKWARD COMPATIBILITY: 154 session env
    /// files existed when this landed, written by the unescaped writer, and none of them
    /// contained a backslash at all, so no stored value changes meaning. A legacy value
    /// that did contain one keeps it unless it happens to precede one of the four.
    pub(super) fn env_unquote(v: &str) -> String {
        let mut out = String::with_capacity(v.len());
        let mut chars = v.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.peek() {
                    Some(&n) if matches!(n, '\\' | '"' | '$' | '`') => {
                        out.push(n);
                        chars.next();
                    }
                    _ => out.push(c),
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    pub(crate) fn load(path: &Path) -> Self {
        let mut pairs = Vec::new();
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self {
                pairs,
                dirty: Vec::new(),
            };
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                continue;
            }
            let v = v.trim();
            let (v, was_double_quoted) = if v.starts_with('"') && v.ends_with('"') && v.len() >= 2 {
                (&v[1..v.len() - 1], true)
            } else if v.starts_with('\'') && v.ends_with('\'') && v.len() >= 2 {
                (&v[1..v.len() - 1], false)
            } else {
                (v, false)
            };
            // Only a DOUBLE-quoted value was escaped on the way out, and single quotes
            // in shell do not take escapes at all, so unescaping one would corrupt it.
            let owned;
            let v = if was_double_quoted {
                owned = Self::env_unquote(v);
                owned.as_str()
            } else {
                v
            };
            match pairs.iter_mut().find(|(pk, _)| pk == k) {
                Some((_, pv)) => *pv = v.to_string(),
                None => pairs.push((k.to_string(), v.to_string())),
            }
        }
        Self {
            pairs,
            dirty: Vec::new(),
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
    pub(crate) fn get_or<'a>(&'a self, key: &str, default: &'a str) -> &'a str {
        self.get(key).unwrap_or(default)
    }
    pub(crate) fn set(&mut self, key: &str, value: &str) {
        match self.pairs.iter_mut().find(|(k, _)| k == key) {
            Some((_, v)) => *v = value.to_string(),
            None => self.pairs.push((key.to_string(), value.to_string())),
        }
        self.dirty.retain(|(k, _)| k != key);
        self.dirty.push((key.to_string(), Some(value.to_string())));
    }
    pub(crate) fn remove(&mut self, key: &str) {
        self.pairs.retain(|(k, _)| k != key);
        self.dirty.retain(|(k, _)| k != key);
        self.dirty.push((key.to_string(), None));
    }

    /// Python `_write_env` (py:4252): `# updated:` header + K="V", atomic 0600.
    pub(crate) fn write(&self, path: &Path) -> std::io::Result<()> {
        let _guard = env_write_lock().lock().unwrap_or_else(|e| e.into_inner());
        let mut latest = if self.dirty.is_empty() {
            self.clone()
        } else {
            Self::load(path)
        };
        for (key, value) in &self.dirty {
            match value {
                Some(value) => latest.set(key, value),
                None => latest.remove(key),
            }
        }
        latest.write_unlocked(path)
    }

    pub(super) fn write_unlocked(&self, path: &Path) -> std::io::Result<()> {
        use std::io::Write as _;
        let mut out = format!(
            "# updated: {}\n",
            chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.6f")
        );
        for (k, v) in &self.pairs {
            out.push_str(&format!("{k}=\"{}\"\n", Self::env_quote(v)));
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = unique_tmp_path(path);
        {
            let mut f = std::fs::File::create(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            f.write_all(out.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    }

    pub(crate) fn replace_text(path: &Path, text: &str) -> std::io::Result<()> {
        let _guard = env_write_lock().lock().unwrap_or_else(|e| e.into_inner());
        use std::io::Write as _;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = unique_tmp_path(path);
        {
            let mut f = std::fs::File::create(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    }

    /// A value as it must appear in a file bash sources and both env parsers
    /// read (2026-09-30). Unquoted, `CC_DESC=Orchestrator for goal spec 12`
    /// ran `for` as a command when `amux start` sourced the worker file: the
    /// scope writer used to write every value bare, and rewriting a worker's
    /// file stripped the quotes Self::write had put there. Plain values stay
    /// bare; anything else is single-quoted, which bash, Self::load and
    /// crate::config::parse_env_file all read literally; a value containing a
    /// single quote falls back to Self::write's escaped double quotes.
    pub(super) fn plain_quote(value: &str) -> String {
        if !value.is_empty()
            && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./:,@+=%".contains(&b))
        {
            value.to_string()
        } else if !value.contains('\'') {
            format!("'{value}'")
        } else {
            format!("\"{}\"", Self::env_quote(value))
        }
    }

    /// Merge key deltas into the legacy unquoted `KEY=value` representation.
    /// Scope configuration historically writes this shape, while worker env
    /// files use [`Self::write`]'s quoted/header form. Both paths share the
    /// same lock and reload under it, so concurrent UI saves cannot resurrect
    /// a stale copy of another setting merely because their serialization
    /// formats differ.
    /// The file's text with `updates` applied IN PLACE: the line that sets a
    /// key is replaced (or removed for `None`), a new key is appended, and
    /// every other line, comments and order included, is kept byte for byte.
    /// It used to rebuild the file from a sorted map, so one Scope-tab change
    /// re-sorted the owner's global env and deleted his comments (2026-11-18:
    /// the note explaining the numeric thread caps after a CPU RCA).
    pub(crate) fn merge_plain_text(old: &str, updates: &[(String, Option<String>)]) -> String {
        let key_of = |line: &str| -> Option<String> {
            let t = line.trim_start();
            let t = t.strip_prefix("export ").unwrap_or(t);
            if t.starts_with('#') { return None; }
            let (k, _) = t.split_once('=')?;
            let k = k.trim();
            (!k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).then(|| k.to_string())
        };
        let mut lines: Vec<String> = old.lines().map(str::to_string).collect();
        for (key, value) in updates {
            let mut placed = false;
            let mut i = 0;
            while i < lines.len() {
                if key_of(&lines[i]).as_deref() == Some(key.as_str()) {
                    match value {
                        Some(v) if !placed => {
                            // An `export KEY=` line stays an export (land review F1).
                            let export = if lines[i].trim_start().starts_with("export ") { "export " } else { "" };
                            lines[i] = format!("{export}{key}={}", Self::plain_quote(v));
                            placed = true;
                            i += 1;
                        }
                        _ => { lines.remove(i); }
                    }
                } else {
                    i += 1;
                }
            }
            if let (Some(v), false) = (value, placed) {
                lines.push(format!("{key}={}", Self::plain_quote(v)));
            }
        }
        let mut text = lines.join("\n");
        if !text.is_empty() { text.push('\n'); }
        text
    }

    pub(crate) fn merge_plain(
        path: &Path,
        updates: &[(String, Option<String>)],
    ) -> std::io::Result<()> {
        let _guard = env_write_lock().lock().unwrap_or_else(|e| e.into_inner());
        let text = Self::merge_plain_text(&std::fs::read_to_string(path).unwrap_or_default(), updates);
        use std::io::Write as _;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = unique_tmp_path(path);
        {
            let mut file = std::fs::File::create(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    }
}

pub(crate) fn parse_env(name: &str) -> EnvFile {
    if let Some(hit) = ENV_MEMO.with(|m| m.borrow().as_ref().and_then(|m| m.get(name).cloned())) {
        return hit;
    }
    let env = EnvFile::load(&env_path(name));
    ENV_MEMO.with(|m| {
        if let Some(m) = m.borrow_mut().as_mut() {
            m.insert(name.to_string(), env.clone());
        }
    });
    env
}

thread_local! {
    pub(super) static ENV_MEMO: std::cell::RefCell<Option<std::collections::HashMap<String, EnvFile>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with each worker's env file read from disk at most once. A roster
/// asks the send check about every pair of workers, and each check re-read
/// several env files: at every server start (every deploy) composing all 65
/// workers' rosters read about 25,000 files and held amux-server-rs over 300%
/// CPU on two cleanup ticks in a row (Mac RCA 20261118-153034). Nested calls
/// share the outer memo; it is dropped when the outermost call returns.
pub(crate) fn with_env_memo<T>(f: impl FnOnce() -> T) -> T {
    // Dropped on return AND on unwind: a panic inside `f` must not leave this
    // thread reading stale env files for the rest of its life (land review F2).
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            let read = ENV_MEMO.with(|m| m.borrow_mut().take().map(|m| m.len()).unwrap_or(0));
            tracing::debug!(env_files_read = read, measured = true, n_considered = read, verdict = "env_memo_scope",
                "a listing read each worker env file once");
        }
    }
    if ENV_MEMO.with(|m| m.borrow().is_some()) {
        return f();
    }
    ENV_MEMO.with(|m| *m.borrow_mut() = Some(std::collections::HashMap::new()));
    let _clear = Clear;
    f()
}

/// One setting for a lane, resolved WORKER > GROUP > GLOBAL (AMUX-2930).
///
/// `parse_env` reads a single file — the worker's own env — which is right for
/// per-worker facts like CC_DIR or CC_PROVIDER. It is wrong for POLICY, and
/// standing-order switches are policy: `/api/scope` has advertised `env` at
/// `["global", "group", "worker"]` since the cutover, backed by real files
/// (`~/.amux/amux.env`, `~/.amux/env/<group>.env`,
/// `~/.amux/sessions/<worker>.env`), and the scope UI writes all three. But
/// every consumer read the worker file only, so turning a standing order off
/// globally or for a group wrote a file that nothing consulted — the setting
/// appeared to save and changed nothing.
///
/// That is ethos rule 1's exact shape: a view that does not share the predicate
/// of the mechanism it describes. The mechanism is fixed here rather than the
/// view narrowed, because the scoped view is what the owner asked for.
///
/// GLOBAL is the amux.env that lane shells already source at startup, so this
/// does not introduce a new file or a new spelling — it makes the gates read
/// the layer that was always there. Worker wins over group, group over global;
/// first match wins, so an explicit `=1` at worker level overrides a `=0` set
/// fleet-wide, which is the direction a per-worker exception has to run.
/// The resolution itself, over an explicit home.
///
/// Parameterised for the same reason `config::resolve_home` is: `AMUX_HOME` is
/// process-global and `cargo test` runs a binary's tests in PARALLEL, so tests
/// that set it race each other over ONE `amux.env` — three of these tests
/// failed exactly that way on the first run, each having its global layer
/// rewritten mid-assertion by a sibling. Serialising them with a mutex or
/// `--test-threads=1` would have made them green while quietly making them
/// order-dependent.
/// The env files that make up a lane's scope, IN SOURCE ORDER: global, then each
/// group, then the worker (AMUX-3106). Only files that exist are returned.
///
/// Source order IS the precedence, because `source` lets the last assignment
/// win — so this yields worker > group > global, matching `scoped_setting_in`
/// exactly. That match is the point: `scoped_setting_in` resolves ONE key for a
/// gate to read, this delivers the WHOLE layer into the launched process, and if
/// their precedence ever diverged a key would mean one thing to a gate and
/// another inside the lane's own shell.
///
/// Parameterised on `home` for the reason `scoped_setting_in` spells out:
/// `AMUX_HOME` is process-global and cargo runs a binary's tests in PARALLEL, so
/// tests that set it race each other over one `amux.env`.
///
/// Groups come from CC_TAGS in the worker's own file — the same source
/// `lane_groups` reads, not a second spelling.
pub(crate) fn scope_env_layers(home: &std::path::Path, lane: &str) -> Vec<std::path::PathBuf> {
    crate::environment::scope_env_layers(home, lane)
}

/// A DEFAULT-ON kill switch for an automatic behaviour, resolved the way the
/// other scoped gates are: the process env (`~/.amux/server.env`) wins, then
/// the worker > group > global scope files. Only an explicit `0`, `false`,
/// `off` or `no` turns it off; an absent or unreadable value leaves it on, so a
/// typo cannot silently disable a guard.
pub(crate) fn scoped_gate_on(lane: &str, key: &str) -> bool {
    scoped_gate_on_in(&home(), lane, key, crate::environment::process(key).as_deref())
}

pub(crate) fn scoped_gate_on_in(
    home: &std::path::Path,
    lane: &str,
    key: &str,
    process_value: Option<&str>,
) -> bool {
    fn is_off(v: &str) -> bool {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    }
    if let Some(v) = process_value.filter(|v| !v.trim().is_empty()) {
        return !is_off(v);
    }
    if lane.is_empty() {
        return true;
    }
    !scoped_setting_in(home, lane, key)
        .as_deref()
        .is_some_and(is_off)
}

/// Worker > group > global scope files for one key, the resolution the long
/// note above `scope_env_layers` explains. The body is
/// `environment::scope_files_in`, the one resolver.
pub(crate) fn scoped_setting_in(home: &std::path::Path, lane: &str, key: &str) -> Option<String> {
    crate::environment::scope_files_in(home, lane, key).map(|r| r.value)
}

/// The worker and group layers of `scoped_setting_in`, without the global one.
/// For a switch that only means something when somebody chose it for this
/// worker or its group, such as whether the worker uses the board at all.
pub(crate) fn lane_setting_in(home: &std::path::Path, lane: &str, key: &str) -> Option<String> {
    crate::environment::lane_layers_in(home, lane, key).map(|r| r.value)
}

/// The effective cross-group sender policy and the explanation shown beside it.
///
/// `CC_SEND_ALLOW` is an allow-list, not an ordinary scalar setting. Nonempty
/// values therefore compose additively across global/group/worker layers; a
/// lower nonempty list must not silently narrow an explicit global `*` grant.
/// An explicit empty value is the one deny/reset operation. A still-more-
/// specific nonempty value can reopen that lane, preserving ordinary scope
/// precedence while making the deny visible instead of implied by omission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CrossGroupAllowResolution {
    pub(crate) value: String,
    pub(crate) source: String,
    pub(crate) reason: String,
    pub(crate) configured: bool,
    pub(crate) explicit_deny: bool,
    pub(crate) worker_defined: bool,
}

pub(crate) fn cross_group_allow_resolution_in(
    home: &std::path::Path,
    lane: &str,
) -> CrossGroupAllowResolution {
    let worker_path = home.join("sessions").join(format!("{lane}.env"));
    let mut values = std::collections::BTreeSet::<String>::new();
    let mut sources = Vec::<String>::new();
    let mut configured = false;
    let mut explicit_deny = false;
    let mut worker_defined = false;

    for path in scope_env_layers(home, lane) {
        let cfg = EnvFile::load(&path);
        let Some(raw) = cfg.get("CC_SEND_ALLOW") else {
            continue;
        };
        let source = if path == home.join("amux.env") {
            "global".to_string()
        } else if path == worker_path {
            worker_defined = true;
            "worker".to_string()
        } else {
            format!(
                "group:{}",
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown")
            )
        };
        let layer: std::collections::BTreeSet<String> = raw
            .trim()
            .trim_matches('"')
            .split(',')
            .map(|token| token.trim().trim_matches('"').to_lowercase())
            .filter(|token| !token.is_empty())
            .collect();
        configured = true;
        if layer.is_empty() {
            values.clear();
            sources.clear();
            sources.push(source);
            explicit_deny = true;
            continue;
        }
        if explicit_deny {
            values.clear();
            sources.clear();
        }
        values.extend(layer);
        if !sources.contains(&source) {
            sources.push(source);
        }
        explicit_deny = false;
    }

    if !configured {
        return CrossGroupAllowResolution {
            value: "*".into(),
            source: "default".into(),
            reason:
                "Open product default: no global, group, or worker CC_SEND_ALLOW is configured."
                    .into(),
            configured: false,
            explicit_deny: false,
            worker_defined: false,
        };
    }
    let source = sources.join(" + ");
    if explicit_deny {
        return CrossGroupAllowResolution {
            value: String::new(),
            reason: format!("Explicit {source} deny: CC_SEND_ALLOW is empty."),
            source,
            configured,
            explicit_deny: true,
            worker_defined,
        };
    }
    let value = if values.contains("*") {
        "*".to_string()
    } else {
        values.into_iter().collect::<Vec<_>>().join(",")
    };
    let reason = if value == "*" {
        format!(
            "Allowed for every group by {source}; nonempty lower-level allow-lists are additive and cannot narrow an explicit * grant."
        )
    } else {
        format!("Allowed groups composed from {source}: {value}.")
    };
    CrossGroupAllowResolution {
        value,
        source,
        reason,
        configured,
        explicit_deny: false,
        worker_defined,
    }
}

pub(crate) fn provider_of(cfg: &EnvFile) -> String {
    let p = cfg.get_or("CC_PROVIDER", "claude").trim().to_lowercase();
    if SESSION_PROVIDERS.contains(&p.as_str()) && !p.is_empty() {
        p
    } else {
        "claude".into()
    }
}

pub(super) fn work_dir_of(cfg: &EnvFile) -> String {
    let wd = cfg.get_or("CC_DIR", "").trim();
    normalize_work_dir(wd)
}

pub(super) fn normalize_work_dir(wd: &str) -> String {
    if wd.is_empty() {
        return String::new();
    }
    expanduser(wd)
        .canonicalize()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| expanduser(wd).to_string_lossy().into_owned())
}

pub(crate) fn session_work_dir(name: &str) -> String {
    work_dir_of(&parse_env(name))
}

pub(crate) fn expanduser(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        return PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest);
    }
    if p == "~" {
        return PathBuf::from(std::env::var("HOME").unwrap_or_default());
    }
    PathBuf::from(p)
}

// ---------------------------------------------------------------------------
// Meta I/O (py:12229-12251).
// ---------------------------------------------------------------------------

pub(crate) fn load_meta(name: &str) -> Map<String, Value> {
    std::fs::read_to_string(meta_path(name))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Bumped after every save_meta, so `conversation_claims` never serves a
/// claim set older than this process's last meta write.
pub(super) static META_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many meta writes this process has made: a cache of meta reads keys on
/// it so a write is never hidden by the cache (sessions_legacy::load_meta).
pub(crate) fn meta_generation() -> u64 {
    META_GEN.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn save_meta(name: &str, meta: &Map<String, Value>) {
    write_meta(name, meta);
    // After the write, so a claim set built mid-write is never kept.
    META_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub(super) fn write_meta(name: &str, meta: &Map<String, Value>) {
    let _ = std::fs::create_dir_all(sessions_dir());
    // Write-then-rename. A plain write truncates first, and `load_meta` maps
    // an unparsable (half-written) file to an EMPTY map, so a concurrent
    // update_meta could read nothing and save only its own keys, wiping the
    // rest (conversation id included). rename(2) is atomic on one filesystem.
    let path = meta_path(name);
    let tmp = path.with_extension(format!("json.{}.tmp", ulid::Ulid::new()));
    let body = Value::Object(meta.clone()).to_string();
    if std::fs::write(&tmp, &body).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
        return;
    }
    let _ = std::fs::remove_file(&tmp);
    tracing::warn!(session = %name, measured = true, n_considered = 1,
        verdict = "meta_atomic_write_fallback", "atomic meta write failed; writing in place");
    let _ = std::fs::write(&path, body);
}

pub(crate) fn update_meta(name: &str, updates: &[(&str, Value)]) {
    let mut meta = load_meta(name);
    for (k, v) in updates {
        meta.insert((*k).to_string(), v.clone());
    }
    save_meta(name, &meta);
}

pub(crate) fn meta_str(meta: &Map<String, Value>, key: &str) -> String {
    meta.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// Every lane currently holding unsubmitted text, with the epoch second it
/// started. The detector's only input (AMUX-5057).
///
/// THE STAMP IS THE PREDICATE, and this function exists so nobody re-derives
/// it. `rate_limit_sweep` writes `composer_stuck_since` from
/// `composer_state(&pane).typed()` with the live-turn and agents-live arms
/// already applied; a reader that walked panes itself would answer a different
/// question while looking like the same one (ethos rule 1: a view must share
/// the predicate of the mechanism it describes).
///
/// Reading is cheap enough to do inline: 233 lanes on this box, 3.0 MB of meta
/// total, 12 ms in Python and less in Rust. Measured rather than assumed,
/// because the detector pass holds a lock and the two slow detectors beside it
/// (disk, connectors) are computed outside it for exactly that reason.
///
/// `since > 0` AND the lane is running, for every returned lane, by
/// construction.
/// Whether typed composer text counts as stuck, given background agents.
///
/// Returns (stuck text, new "seen" record to store if it changed). Without live
/// agents, typed text is stuck at once, as before. With live agents, the SAME
/// text must sit unchanged for `grace_s` seconds; a new or changed text starts
/// the clock, and no text clears it.
pub(crate) fn agents_grace_decision(
    typed: Option<&str>,
    agents_live: bool,
    seen_text: &str,
    seen_since: i64,
    now: i64,
    grace_s: i64,
) -> (Option<String>, Option<(String, i64)>) {
    match (typed, agents_live) {
        (None, _) => (None, (seen_since > 0).then(|| (String::new(), 0))),
        (Some(t), false) => (Some(t.to_string()), None),
        (Some(t), true) if seen_since > 0 && seen_text == t => {
            ((now - seen_since >= grace_s).then(|| t.to_string()), None)
        }
        (Some(t), true) => (None, Some((t.to_string(), now))),
    }
}

/// An integer seconds setting from the process env, or `default`.
pub(super) fn env_secs_i64(key: &str, default: i64) -> i64 {
    std::env::var(key).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

pub(crate) async fn composer_stuck_lanes() -> Vec<(String, i64)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(sessions_dir()) else {
        return out;
    };
    for ent in rd.flatten() {
        let fname = ent.file_name();
        let Some(fname) = fname.to_str() else { continue };
        let Some(name) = fname.strip_suffix(".meta.json") else {
            continue;
        };
        let since = meta_i64(&load_meta(name), "composer_stuck_since");
        if since <= 0 {
            continue;
        }
        // A LANE THAT IS NOT RUNNING CANNOT BE HOLDING TEXT, and its stamp can
        // never be cleared either: `rate_limit_sweep` is the only writer and it
        // skips `!is_running`, so a lane stamped once and then stopped keeps
        // that stamp forever. Measured 2026-09-24: lifecycle-haiku-r3-0915 read
        // 206.5h "stuck" with `running: false`, no tmux session at all, and a
        // preview of `[1]+Stopped claude --model ...`, which is bash job
        // control rather than anything a person typed.
        //
        // The SAME predicate the fleet list already uses for this field
        // (`sessions_legacy`: `is_running && ... && composer_stuck_since > 0`),
        // so the detector and the status display cannot disagree about which
        // lanes count (ethos rule 1).
        if !is_running(name).await {
            continue;
        }
        out.push((name.to_string(), since));
    }
    // Stable order so a card's evidence does not reshuffle between passes.
    out.sort();
    out
}

/// Read an integer out of a session's meta.
///
/// ALWAYS reach for this instead of `load_meta(name)["key"]`. `load_meta`
/// returns a `serde_json::Map`, NOT a `Value`, and the two index identically to
/// the eye while behaving oppositely: `Value["missing"]` yields `Null`, but
/// `Map["missing"]` forwards to `BTreeMap::index` and PANICS with "no entry
/// found for key". That is not a hypothetical — it took the whole server down
/// on the first boot after the Python->Rust cutover (see below), because no
/// pre-cutover `*.meta.json` carries `rate_limited_since` and the sweep indexes
/// it on every lane.
pub(crate) fn meta_i64(meta: &Map<String, Value>, key: &str) -> i64 {
    meta.get(key).and_then(|v| v.as_i64()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// tmux ops. Targets come ONLY from backend::tmux's L2 helpers; the fleet's
// tmux name is `amux-<name>` (py:4307 tmux_name — legacy cmux-/cc- migration
// dropped: nothing in the fleet carries those prefixes anymore).
// ---------------------------------------------------------------------------

pub(crate) fn tmux_name(name: &str) -> String {
    format!("amux-{name}")
}
/// Session-level target (`=amux-<n>`), exact match (py:4323 tmux_target notes
/// the 2026-08-08 prefix-match kill; L2 keeps the format in tmux.rs).
pub(crate) fn st(name: &str) -> String {
    session_target(&tmux_name(name))
}
/// Pane-level target (`=amux-<n>:`).
pub(crate) fn pt(name: &str) -> String {
    pane_target(&tmux_name(name))
}

pub(crate) async fn run_cmd(
    bin: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<std::process::Output> {
    if bin == "tmux" && crate::rmux::active() {
        return crate::rmux::run(args, timeout).await;
    }
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(timeout, crate::spawn_guard::output(&mut cmd)).await {
        Ok(Ok(out)) => Some(out),
        _ => None,
    }
}

/// Every tmux command here goes through the control connection when it can
/// (`backend::tmux_ctl`), and inside a send is added to its profile.
pub(crate) async fn tmux(args: &[&str]) -> Option<std::process::Output> {
    let t = std::time::Instant::now();
    let (out, control) = crate::backend::tmux_ctl::run_traced(args, OP_TIMEOUT).await;
    crate::api::send_profile::note_tmux(args.first().copied().unwrap_or(""), t.elapsed().as_micros() as u64, control);
    if matches!(args.first(), Some(&("send-keys" | "paste-buffer" | "respawn-pane" | "kill-session" | "new-session"))) {
        forget_look();   // the screen it saw is about to change
    }
    out
}

/// Workers with a live tmux session (`amux-<name>`), by worker name. The
/// Vault uses it to tell "receives at next start" from "running now".
pub(crate) async fn running_workers() -> std::collections::BTreeSet<String> {
    tmux_sessions_set()
        .await
        .into_iter()
        .filter_map(|s| s.strip_prefix("amux-").map(str::to_string))
        .collect()
}

/// [`running_workers`], or `None` when tmux did not answer, so a caller can
/// say "not counted" rather than "none running".
pub(crate) async fn running_workers_measured() -> Option<std::collections::BTreeSet<String>> {
    Some(
        tmux_sessions_measured()
            .await?
            .into_iter()
            .filter_map(|s| s.strip_prefix("amux-").map(str::to_string))
            .collect(),
    )
}

pub(super) async fn tmux_sessions_set() -> std::collections::BTreeSet<String> {
    tmux_sessions_measured().await.unwrap_or_default()
}

/// `None` means tmux never answered (a stall or timeout), so nothing was
/// measured. A non-zero exit is an answer: no server means no sessions.
pub(super) async fn tmux_sessions_measured() -> Option<std::collections::BTreeSet<String>> {
    let out = tmux(&["list-sessions", "-F", "#{session_name}"]).await?;
    if !out.status.success() {
        return Some(Default::default());
    }
    Some(String::from_utf8_lossy(&out.stdout).lines().map(|l| l.trim().to_string()).collect())
}

/// The pane process ids of a worker's tmux session, for reading what its
/// processes actually hold. Empty for a herdr worker or when tmux does not
/// answer, which the caller reports as unmeasured.
pub(crate) async fn worker_pane_pids(name: &str) -> Vec<u32> {
    if session_backend(name) == "herdr" {
        return Vec::new();
    }
    let st = st(name);
    let Some(out) = tmux(&["list-panes", "-s", "-t", &st, "-F", "#{pane_pid}"]).await else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect()
}

/// tmux capture-pane -e; lines<=0 → visible screen only (py:4406).
pub(crate) async fn tmux_capture(name: &str, lines: i64) -> String {
    tmux_capture_within(name, lines, CAPTURE_TIMEOUT).await.unwrap_or_default()
}

/// The capture the selector checks read: the screen plus 30 lines of
/// scrollback, cut at the newest Claude Code start banner. A dialog left above
/// that banner belonged to a session that exited (GitHub #502), and reading it
/// held every boot prompt and owner send as "session at a selector".
pub(crate) async fn tmux_capture_live_frame(name: &str) -> String {
    let raw = tmux_capture(name, 30).await;
    let live = since_last_start_banner(&raw);
    if live.len() < raw.len()
        && detect_claude_status(&raw[..raw.len() - live.len()]) == "waiting"
    {
        tracing::info!(session = %name, measured = true, n_considered = 1,
            dropped_chars = raw.len() - live.len(),
            verdict = "selector_above_restart_ignored",
            "a dialog in the scrollback sits above a newer Claude Code start banner; it belongs to an exited session and is not read as a live selector");
    }
    live.to_string()
}

/// [`tmux_capture`] with its own budget, and `None` when tmux did not answer
/// within it, so a caller can tell a stalled server from an empty pane. A
/// capture tmux answered with an error (no such pane) is still `Some("")`.
pub(super) async fn tmux_capture_within(name: &str, lines: i64, budget: Duration) -> Option<String> {
    if session_backend(name) == "herdr" {
        return Some(herdr_capture(name, lines.max(1)).await);
    }
    let pane = iterm2_id(&parse_env(name));
    if !pane.is_empty() {
        return Some(super::super::iterm2::capture(&pane).await.unwrap_or_else(str::to_string));
    }
    if (0..=PaneLook::SCROLLBACK as i64).contains(&lines) {
        if let Some(look) = pane_look(name).await {
            return Some(look.lines(lines as usize));
        }
    }
    let pt = pt(name);
    let start;
    let mut args = vec!["capture-pane", "-t", pt.as_str(), "-p", "-e"];
    if lines > 0 {
        start = format!("-{lines}");
        args.push("-S");
        args.push(&start);
    }
    match run_cmd("tmux", &args, budget).await {
        Some(out) if out.status.success() => {
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        Some(_) => Some(String::new()),
        None => None,
    }
}

/// One look at a pane: its screen, some scrollback, and its shell's pid, from one
/// tmux call. A send asked for the same screen up to six times, each a new
/// process, before it typed a key (median send 5.7 s, owner, 2026-12-22:
/// "optimize the same for sending messages/commands").
#[derive(Clone)]
pub(super) struct PaneLook {
    pub(super) name: String,
    pub(super) at: std::time::Instant,
    pub(super) pid: Option<i32>,
    pub(super) dead: bool,
    pub(super) height: usize,
    /// Scrollback lines at the top of `rows`.
    pub(super) above: usize,
    pub(super) rows: std::sync::Arc<Vec<String>>,
}

impl PaneLook {
    pub(super) const SCROLLBACK: usize = 30;
    /// The checks of one send run back to back; a look older than this is retaken.
    pub(super) const FRESH: Duration = Duration::from_millis(250);
    pub(super) const FORMAT: &'static str = "#{pane_pid} #{pane_dead} #{pane_height} #{history_size}";

    pub(super) fn parse(name: &str, raw: &str) -> Option<Self> {
        let (head, screen) = raw.split_once('\n')?;
        let mut f = head.split_whitespace();
        let pid = f.next()?.parse().ok();
        let dead = f.next()? == "1";
        let height: usize = f.next()?.parse().ok()?;
        let above = f.next()?.parse::<usize>().ok()?.min(Self::SCROLLBACK);
        let rows: Vec<String> = screen.lines().map(str::to_string).collect();
        Some(Self { name: name.into(), at: std::time::Instant::now(), pid, dead, height, above, rows: std::sync::Arc::new(rows) })
    }

    /// What `capture-pane -S -<n>` prints: `n` lines of scrollback, then the screen.
    pub(super) fn lines(&self, n: usize) -> String {
        let skip = self.above.saturating_sub(n).min(self.rows.len());
        self.rows[skip..].iter().take(self.height + n).map(String::as_str).collect::<Vec<_>>().join("\n").trim().to_string()
    }
}

tokio::task_local! {
    /// The look the running send shares. Any key it sends drops it (`tmux`).
    pub(super) static LOOK: std::cell::RefCell<Option<PaneLook>>;
}

/// The shared look, taken now when there is none or it is old. None outside a
/// send, or when tmux did not answer: the caller then asks in its own way.
pub(super) async fn pane_look(name: &str) -> Option<PaneLook> {
    let held = LOOK.try_with(|l| l.borrow().clone()).ok()?;
    if let Some(look) = held.filter(|l| l.name == name && l.at.elapsed() < PaneLook::FRESH) {
        return Some(look);
    }
    let (pt, from) = (pt(name), format!("-{}", PaneLook::SCROLLBACK));
    let out = tmux(&["display-message", "-p", "-t", &pt, PaneLook::FORMAT, ";", "capture-pane", "-t", &pt, "-p", "-e", "-S", &from]).await?;
    if !out.status.success() {
        return None;
    }
    let look = PaneLook::parse(name, &String::from_utf8_lossy(&out.stdout))?;
    keep_look(Some(look.clone()));
    Some(look)
}

pub(super) fn forget_look() {
    keep_look(None);
}

/// Only a send holds a look. Anywhere else there is nothing to keep or drop.
pub(super) fn keep_look(look: Option<PaneLook>) {
    if LOOK.try_with(|l| *l.borrow_mut() = look).is_err() {
        tracing::trace!(verdict = "pane_look_outside_send", "no send is running, so no screen is held");
    }
}

/// `#{alternate_on}` probe (py:4480). herdr keeps scrollback under alt.
pub(super) async fn tmux_alt_screen(name: &str) -> bool {
    if session_backend(name) == "herdr" {
        return false;
    }
    let pt = pt(name);
    match tmux(&["display-message", "-t", &pt, "-p", "#{alternate_on}"]).await {
        Some(out) => String::from_utf8_lossy(&out.stdout).trim() == "1",
        None => false,
    }
}

pub(crate) async fn send_key(name: &str, key: &str) {
    let pt = pt(name);
    let _ = tmux(&["send-keys", "-t", &pt, key]).await;
}
/// Message text as text, never keystrokes. tmux hands every byte to the pane
/// as typed input, in both delivery modes: an Escape, a carriage return or an
/// end-of-paste sequence inside a message would act as a key in the receiving
/// worker. Control characters other than newline and tab are dropped and a
/// carriage return becomes a newline. Logs `send_control_chars_removed`.
pub(crate) fn pane_text(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return std::borrow::Cow::Borrowed(text);
    }
    let unified = text.replace("\r\n", "\n");
    let mut removed = 0usize;
    let out: String = unified
        .chars()
        .filter_map(|c| match c {
            '\n' | '\t' => Some(c),
            '\r' => Some('\n'),
            c if c.is_control() => {
                removed += 1;
                None
            }
            c => Some(c),
        })
        .collect();
    tracing::warn!(removed, measured = true, n_considered = 1, verdict = "send_control_chars_removed",
        "a message carried control characters; they were removed so the pane receives text, not keys");
    std::borrow::Cow::Owned(out)
}
pub(crate) async fn send_literal(name: &str, text: &str) -> Result<(), String> {
    let text = &*pane_text(text);
    let pt = pt(name);
    match tmux(&["send-keys", "-t", &pt, "-l", text]).await {
        Some(o) if o.status.success() => Ok(()),
        Some(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            let code = o.status.code().unwrap_or(-1);
            Err(format!(
                "send-keys exit {code}: {}", stderr.trim().chars().take(200).collect::<String>()
            ))
        }
        None => Err("send-keys timed out".into()),
    }
}

/// Pastes `text` into the lane's composer through a named tmux buffer and
/// `paste-buffer -p` (py:25630): a newline in it does not submit, and a
/// trailing @-mention does not pick a file.
pub(super) async fn paste_into_composer(name: &str, text: &str) -> Result<(), &'static str> {
    let text = &*pane_text(text);
    let buf_name = format!("amux-{}-{}", name, (now_f64() * 1000.0) as i64);
    let tmp = std::env::temp_dir().join(format!("{buf_name}.txt"));
    if std::fs::write(&tmp, text.as_bytes()).is_err() {
        return Err("could not stage paste buffer");
    }
    let tmp_s = tmp.to_string_lossy().into_owned();
    let ptq = pt(name);
    let ok1 = matches!(tmux(&["load-buffer", "-b", &buf_name, &tmp_s]).await, Some(o) if o.status.success());
    let ok2 = ok1
        && matches!(
            tmux(&["paste-buffer", "-p", "-b", &buf_name, "-t", &ptq]).await,
            Some(o) if o.status.success()
        );
    let _ = tmux(&["delete-buffer", "-b", &buf_name]).await;
    let _ = std::fs::remove_file(&tmp);
    if ok2 { Ok(()) } else { Err("paste-buffer failed") }
}

/// Whether the lane's transcript has any record written at or after `since`:
/// proof its reader works, so a message missing from it is missing.
pub(super) fn jsonl_live_since(name: &str, since: f64) -> bool {
    let Some(path) = session_jsonl_path(name) else {
        return false;
    };
    jsonl_records_since(&iter_jsonl_tail(&path, 262_144), since)
}

/// The scan behind `jsonl_live_since`, pure so a planted transcript tests it.
pub(crate) fn jsonl_records_since(recs: &[Value], since: f64) -> bool {
    recs.iter().any(|r| r["timestamp"].as_str().and_then(parse_iso8601).is_some_and(|ts| ts >= since))
}

/// Whether `session_jsonl_path` names the worker's own conversation, not the
/// folder's newest guess.
pub(crate) fn transcript_is_bound(name: &str) -> bool {
    let conv = meta_str(&load_meta(name), "cc_conversation_id");
    session_jsonl_path(name).is_some_and(|p| transcript_file_is(&conv, &p))
}

pub(super) fn transcript_file_is(conv_id: &str, path: &Path) -> bool {
    !conv_id.is_empty() && path.file_stem().and_then(|s| s.to_str()) == Some(conv_id)
}

/// What the held-message watcher does when the composer is empty after its
/// grace: `Lost` when the transcript is live and does not have the message.
/// An empty composer alone is not a delivery (MSG-92727, 2026-10-22: the
/// owner's queued message read "Cleared" four times, then the watcher called
/// the empty box "resolved", and the message never reached the worker).
#[derive(Debug, PartialEq)]
pub(crate) enum EmptyComposer {
    /// Inside the grace: a restoration may still be on its way.
    Wait,
    /// The transcript is live and lacks the message: send it again, once.
    Redeliver,
    /// Already sent again, still missing after its own grace.
    Lost,
    /// No live transcript to check against: nothing proves it lost.
    LeftUnverified,
}

/// How long an empty, unverified composer is still watched for the message to
/// come back (AF-1089). Claude Code returns a message queued mid-turn to the
/// input box when the turn ends: 2026-10-31 on mixpeek-frustrations, the watch
/// ended "left composer" at 07:18:56, the text was back in the box by 07:19:10,
/// and with nothing watching it steering preserved it as a human draft for an
/// hour while four queued messages waited behind it.
pub(crate) const RESTORE_WINDOW_S: f64 = 300.0;
/// How far before the send the last look ahead of a resend reaches.
pub(crate) const RESEND_LOOKBACK_S: f64 = 300.0;

pub(crate) fn empty_composer_verdict(now: f64, grace_until: f64, redelivered_at: Option<f64>, transcript_live: bool) -> EmptyComposer {
    if now < grace_until {
        return EmptyComposer::Wait;
    }
    match (transcript_live, redelivered_at) {
        (false, _) if now < grace_until + RESTORE_WINDOW_S => EmptyComposer::Wait,
        (false, _) => EmptyComposer::LeftUnverified,
        (true, None) => EmptyComposer::Redeliver,
        (true, Some(at)) if now < at + 30.0 => EmptyComposer::Wait,
        (true, Some(_)) => EmptyComposer::Lost,
    }
}

pub(super) async fn sleep_ms(ms: u64) {
    crate::api::send_profile::note_sleep(ms);
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

// ---------------------------------------------------------------------------
// Backend selection (py:4673-4692). CC_BACKEND wins, then AMUX_BACKEND env.
// ---------------------------------------------------------------------------

/// The backend precedence as a pure rule over the one per-session value and
/// the process default.
///
/// ONE DEFINITION, TWO READERS (AMUX-4943), the same discipline
/// [`TargetRefusal`] is written under. The four sites that branch on `herdr`
/// call this through [`backend_of_cfg`]; `/api/sessions` REPORTS it through
/// this function directly, because it holds a plain env map rather than an
/// [`EnvFile`]. Restating the precedence at the reporting site is how a field
/// starts disagreeing with the behaviour it claims to describe, which is the
/// defect one layer up from the one this fixes.
pub(crate) fn backend_from(cc_backend: Option<&str>) -> String {
    let b = cc_backend.unwrap_or_default().trim().to_lowercase();
    if b == "herdr" || b == "tmux" {
        return b;
    }
    let ab = crate::environment::process("AMUX_BACKEND")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if ab == "herdr" {
        "herdr".into()
    } else {
        "tmux".into()
    }
}

pub(super) fn backend_of_cfg(cfg: &EnvFile) -> String {
    backend_from(cfg.get("CC_BACKEND"))
}
pub(super) fn session_backend(name: &str) -> String {
    backend_of_cfg(&parse_env(name))
}
pub(super) fn iterm2_id(cfg: &EnvFile) -> String {
    cfg.get_or("CC_ITERM2_SESSION_ID", "").trim().to_string()
}

// ---------------------------------------------------------------------------
// herdr ops through the BACKEND (backend::herdr), not a second CLI client.
//
// ADDRESSING IS THE WHOLE POINT. A herdr-hosted worker is a herdr *workspace*
// labelled `amux-{worker_id}` — `backend_ref` owns that derivation (Invariant
// 43). The path retired here spoke to herdr directly and derived a herdr
// *agent name* from the DISPLAY NAME instead, which nothing ever created:
// measured 2026-08-20 against herdr 0.8.0, `agent get sphinx-frontend` answers
// `agent_not_found` while `workspace list` shows the pane under
// `amux-wrk_01M0EJKXQ8Q4P2FPKE0730GVP3`. So every herdr peek read BLANK and
// every herdr send reported "not running" — the two symptoms this replaces.
//
// Delegating also means one herdr client in the process: the backend already
// owns `--session` routing, the JSON envelope, timeouts, and a pane-id cache
// with cold-retry on eviction. Duplicating that here is how the two copies
// drifted into disagreeing about what a worker is called.
// ---------------------------------------------------------------------------

/// The store this server opened, by the SAME rule `ServerConfig::load` uses:
/// `AMUX_DB` if set, else `<home>/amux.db`, where `<home>` comes from
/// `config::amux_home` — `AMUX_HOME`, legacy `CC_HOME`, `~/.amux`, `/.amux`.
/// `server.env` is exported into the process env at load, so `AMUX_DB` is
/// visible here.
///
/// Both halves are deliberate. Ignoring `AMUX_DB` would point at a file that
/// is usually absent, so every worker would look unknown and herdr peek/send
/// would answer "not addressable" on a correctly configured server. And
/// resolving the home locally is what config.rs's own history warns about:
/// `CC_HOME` used to be honoured by one of ten copies, which is how one
/// server came to read two data directories. There is one resolver; this uses
/// it. (`home()` and `dirs_home()` in this file still predate it and skip
/// `CC_HOME` — untouched here, but they are the same hazard.)
pub(super) fn store_db_path() -> PathBuf {
    match crate::environment::process("AMUX_DB") {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p.trim()),
        _ => crate::config::amux_home().join("amux.db"),
    }
}

/// The herdr backend plus this worker's process ref, or `None` when herdr is
/// not a configured backend, the backend set was never published (unit tests,
/// migrate-only mode), or `name` is not a worker in the store.
///
/// `None` is "cannot address", never "not running": callers map it to a read
/// failure rather than an empty terminal, so a misconfiguration cannot
/// masquerade as a quiet session.
pub(super) fn herdr_target(name: &str) -> Option<(Arc<dyn crate::backend::SessionBackend>, ProcessRef)> {
    let backend = crate::backend::process_backend("herdr")?;
    let conn = rusqlite::Connection::open_with_flags(
        store_db_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .ok()?;
    // Resolves ids, display names, and post-rename aliases (Invariant 17) —
    // the same lookup the worker API uses, so an alias that peeks also sends.
    let row = crate::db::queries::get_worker(&conn, name).ok().flatten()?;
    let id = WorkerId::parse(&row.id).ok()?;
    Some((
        backend,
        ProcessRef {
            backend_ref: crate::backend::backend_ref(&id),
            pid: None,
        },
    ))
}

pub(super) async fn herdr_agent_running(name: &str) -> bool {
    let Some((backend, proc)) = herdr_target(name) else {
        return false;
    };
    // Only a positive `Running` counts. An `Err` here is the herdr server
    // being unreadable, which is NOT evidence the worker stopped (#84's rule,
    // applied to a single worker instead of the fleet).
    matches!(backend.status(&proc).await, Ok(BackendStatus::Running))
}

pub(super) async fn herdr_capture(name: &str, lines: i64) -> String {
    let Some((backend, proc)) = herdr_target(name) else {
        return String::new();
    };
    let lines = lines.clamp(1, u32::MAX as i64) as u32;
    match backend.capture(&proc, lines).await {
        Ok(out) => out.trim().to_string(),
        Err(e) => {
            tracing::debug!(worker = name, "herdr capture failed: {e}");
            String::new()
        }
    }
}

/// A herdr-backed lane the backend cannot address: no herdr backend
/// configured (`AMUX_HERDR_SESSION` unset), or no worker row to derive the
/// workspace label from. A CAPABILITY GAP, not a failed delivery — classified
/// 501 by `send_failure_status`, which reads this same constant so the
/// producer and the classifier cannot drift apart.
pub(crate) const HERDR_NOT_ADDRESSABLE: &str = "herdr lane is not addressable";

/// Submit `text` to the worker's agent. Shared by `send` and by the `/exit`
/// stop path, so both address the pane the same way.
pub(super) async fn herdr_prompt(name: &str, text: &str) -> Result<(), String> {
    let Some((backend, proc)) = herdr_target(name) else {
        return Err(HERDR_NOT_ADDRESSABLE.into());
    };
    backend
        .send_text(&proc, text)
        .await
        .map_err(|e| e.to_string())
}

pub(super) async fn herdr_send(name: &str, text: &str) -> (bool, String) {
    // ONE resolution for the whole send: the status probe, the picker read and
    // the delivery all address the same pane, and a rename mid-send cannot
    // land the text in a different worker than the one we checked.
    let Some((backend, proc)) = herdr_target(name) else {
        return (false, HERDR_NOT_ADDRESSABLE.into());
    };
    match backend.status(&proc).await {
        Ok(BackendStatus::Running) => {}
        Ok(_) => return (false, "not running".into()),
        // A herdr server we cannot read is NOT a stopped worker (#84's rule).
        // Reporting "not running" here would auto-wake a lane that is already
        // up the moment herdr answers again.
        Err(e) => return (false, format!("herdr status unreadable: {e}")),
    }
    let cap = backend.capture(&proc, 15).await.unwrap_or_default();
    if !cap.trim().is_empty() && at_resume_picker(cap.trim()) {
        return (false, "session is in resume picker".into());
    }
    match backend.send_text(&proc, text).await {
        Ok(()) => (true, "sent".into()),
        // NAME THE REASON. "herdr prompt failed" was one string for a closed
        // workspace, a pane herdr does not recognize as an agent, and a dead
        // herdr server — three different fixes for the human reading it.
        Err(e) => (false, format!("herdr prompt failed: {e}")),
    }
}

// ---------------------------------------------------------------------------
// Text utilities (py:5346-5455, 5958-6010).
// ---------------------------------------------------------------------------

/// Blank-run collapse, ANSI-aware (py:5359 _collapse_blank_runs, keep=1).
pub(super) fn collapse_blank_runs(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut blanks = 0;
    for ln in text.split('\n') {
        if strip_ansi(ln).trim().is_empty() {
            blanks += 1;
            if blanks <= 1 {
                out.push("");
            }
        } else {
            blanks = 0;
            out.push(ln);
        }
    }
    out.join("\n")
}

/// py:5393 _strip_scroll_pill — Claude's "Jump to bottom (click) ↓" overlay.
pub(super) fn strip_scroll_pill(text: &str) -> String {
    if !text.contains("Jump to bottom") {
        return text.to_string();
    }
    let re = cached_re!(r"\s*Jump to bottom \(click\)\s*[↓]?\s*");
    re.replace_all(text, " ").into_owned()
}

pub(super) fn launch_markers() -> &'static regex::Regex {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"--dangerously-skip-permissions\s+--name\b|unset CLAUDECODE CLAUDE_CODE_ENTRYPOINT|Resume this session with:|claude --resume\b|The default interactive shell is now zsh|please visit https://support\.apple\.com/kb/HT208050",
        )
        .expect("launch markers regex")
    })
}

/// py:5405 _strip_launch_noise — cut through amux's relaunch scaffolding.
pub(super) fn strip_launch_noise(text: &str) -> String {
    // This cheap pre-filter must not be able to disagree with
    // `launch_markers()`, which is the regex that actually decides what gets
    // cut. It could: the marker set matches `claude --resume`, but the filter
    // did not, so a RESUMED pane — whose launch line carries `--resume` and
    // (before AMUX-2612) no `--name` — returned here unstripped and handed the
    // whole boot command line to every state/model heuristic downstream. Both
    // existing fixtures happened to contain `--name`, so nothing could fail on
    // it. `--resume` is listed here for the same reason it is listed there.
    if text.is_empty()
        || (!text.contains("--name")
            && !text.contains("--resume")
            && !text.contains("Resume this session with")
            && !text.contains("shell is now zsh"))
    {
        return text.to_string();
    }
    let bare_prompt = cached_re!(r"^[A-Za-z0-9._-]{1,24}\$$");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut last: isize = -1;
    for (i, ln) in lines.iter().enumerate() {
        if launch_markers().is_match(&strip_ansi(ln)) {
            last = i as isize;
        }
    }
    if last < 0 {
        return text.to_string();
    }
    let mut j = (last + 1) as usize;
    while j < lines.len() {
        let clean = strip_ansi(lines[j]).trim().to_string();
        if clean.is_empty() || bare_prompt.is_match(&clean) {
            j += 1;
        } else {
            break;
        }
    }
    let kept = &lines[j..];
    if !kept.iter().any(|l| !strip_ansi(l).trim().is_empty()) {
        return text.to_string();
    }
    kept.join("\n")
}

pub(super) fn cursor_move_re() -> &'static regex::Regex {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\x1b\[(?:\d+;\d+H|\?25[lh]|\d+[ABCD]|H)").unwrap())
}

/// py:5346 _log_looks_torn.
pub(super) fn log_looks_torn(text: &str) -> bool {
    if text.len() < 2000 {
        return false;
    }
    let c = cursor_move_re().find_iter(text).count();
    c >= 20 && (c as f64) / (text.len() as f64 / 1024.0) >= 2.0
}

/// py:5958 _trim_live_overlap — live frame minus what the transcript covers.
pub(super) fn trim_live_overlap(transcript: &str, live: &str) -> String {
    if transcript.is_empty() || live.is_empty() {
        return live.to_string();
    }
    fn norm(s: &str) -> String {
        let s = strip_ansi(s);
        let re = cached_re!(
            "[*#`_|\u{2502}\u{250c}\u{2510}\u{2514}\u{2518}\u{251c}\u{2524}\u{252c}\u{2534}\u{253c}\u{2500}=>\u{2022}\u{00b7}\u{00bb}\u{276f}\u{23bf}\u{23fa}\u{273b}\u{2726}\u{25cf}]+"
        );
        let s = re.replace_all(&s, " ");
        let ws = cached_re!(r"\s+");
        ws.replace_all(s.trim(), " ").to_lowercase()
    }
    // `transcript` is already response-bounded by the caller. Restricting the
    // overlap search to its final 140 rendered lines lost submitted prompts
    // whenever one long tool response followed them. The live viewport then
    // repeated those prompts and the client rendered both copies.
    let tlines: Vec<&str> = transcript.split('\n').collect();
    let transcript_norm: Vec<String> = tlines
        .iter()
        .map(|x| norm(x))
        .filter(|n| n.chars().count() >= 12)
        .collect();
    let transcript_set: std::collections::BTreeSet<&str> =
        transcript_norm.iter().map(|s| s.as_str()).collect();
    let long_transcript: Vec<&String> = transcript_norm
        .iter()
        .filter(|n| n.chars().count() >= 46)
        .collect();
    let in_transcript = |n: &str| -> bool {
        if n.chars().count() < 12 {
            return false;
        }
        if transcript_set.contains(n) {
            return true;
        }
        if n.chars().count() >= 24 {
            for tv in &long_transcript {
                if n.contains(tv.as_str()) || tv.contains(n) {
                    return true;
                }
            }
        }
        false
    };
    let ll: Vec<&str> = live.split('\n').collect();
    // SCAN FROM THE END (AMUX-4802/peek latency). This used to normalise and
    // test EVERY live line, then use exactly two things: the count is at least
    // three, and the LAST matching index. Both are answerable from the tail, so
    // stop after the third match instead of walking the whole capture.
    //
    // It matters because `in_transcript` is O(transcript) per line: for lines
    // of 24+ chars it scans every long transcript line doing containment in
    // both directions. Measured on the live server with a 600-line peek, which
    // is the shape CLAUDE.md tells every worker to use: 113.8ms with the trim
    // against 50.6ms with `notrim=1`, so the trim was 55% of the request. At
    // lines=5000 it was 688ms against 90ms, or 87%.
    //
    // Exactly equivalent, not an approximation: `found[0]` is the first match
    // seen while descending, which is the maximum index, which is the old
    // `matches[matches.len() - 1]`. And finding three while descending is the
    // same predicate as the old `matches.len() >= 3`. When fewer than three
    // exist this walks the whole capture exactly as before and falls through to
    // the prompt-anchor path below.
    let mut found: Vec<usize> = Vec::with_capacity(3);
    for (i, x) in ll.iter().enumerate().rev() {
        if in_transcript(&norm(x)) {
            found.push(i);
            if found.len() == 3 {
                break;
            }
        }
    }
    if found.len() >= 3 {
        // ANCHOR AT THE TRANSCRIPT'S END, not at any line it ever contained
        // (owner, 2026-10-07, amux-helper: "the amux ui peek is still not
        // parity"). A lane whose tool output once quoted Claude Code's own
        // chrome ("✔ Update installed · Restart to update", a peek of a peer)
        // made that chrome line, live in its OWN frame below the spinner,
        // count as overlap, and the cut went through the running tool, the
        // spinner and the tip, leaving only the composer and footer. The
        // live frame continues where the transcript stops, so the cut follows
        // the newest transcript line the frame shows; the old last-match cut
        // stays an upper bound.
        let mut after = found[0] + 1;
        let live_norm: Vec<String> = ll.iter().map(|x| norm(x)).collect();
        let same = |t: &str, l: &str| {
            let (tc, lc) = (t.chars().count(), l.chars().count());
            lc >= 12 && (t == l || (tc >= 24 && lc >= 24 && (t.contains(l) || l.contains(t))))
        };
        let anchor = tlines.iter().rev().map(|x| norm(x)).filter(|t| t.chars().count() >= 12).find_map(|t| {
            live_norm.iter().rposition(|l| same(&t, l))
        });
        if let Some(at) = anchor {
            if at + 1 < after {
                tracing::debug!(cut_was = after, cut = at + 1, measured = true, n_considered = ll.len(),
                    verdict = "peek_live_cut_at_transcript_end", "a live line quoted earlier in the transcript no longer hides the frame below it");
                after = at + 1;
            }
        }
        return ll[after.min(ll.len())..]
            .join("\n")
            .trim_start_matches('\n')
            .to_string();
    }

    // A timestamped prompt is an amux-stamped submission identity, so one
    // exact prompt is a stronger overlap anchor than three generic output
    // lines. This covers short seams without mistaking an ordinary repeated
    // status line for overlap.
    let prompt_re = cached_re!(r"^[❯›>]\s*\[\d{1,2}:\d{2}(?:\s*[AaPp][Mm])?\]\s+\S");
    let all_transcript_norm: Vec<String> = tlines.iter().map(|line| norm(line)).collect();
    let live_norm: Vec<String> = ll.iter().map(|line| norm(line)).collect();
    let mut anchor = None;
    for (li, raw) in ll.iter().enumerate() {
        if !prompt_re.is_match(strip_ansi(raw).trim()) {
            continue;
        }
        if let Some(hi) = tlines.iter().rposition(|candidate| {
            prompt_re.is_match(strip_ansi(candidate).trim()) && norm(candidate) == live_norm[li]
        }) {
            anchor = Some((li, hi));
        }
    }
    let Some((live_at, transcript_at)) = anchor else {
        return live.to_string();
    };
    let mut matched = 1;
    while live_at + matched < live_norm.len()
        && transcript_at + matched < all_transcript_norm.len()
        && live_norm[live_at + matched] == all_transcript_norm[transcript_at + matched]
    {
        matched += 1;
    }
    ll[(live_at + matched).min(ll.len())..]
        .join("\n")
        .trim_start_matches('\n')
        .to_string()
}

pub(super) fn chars_truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

// ---------------------------------------------------------------------------
// Pane-state detectors (py:8229-8330, 18466-18580). D1 territory: these are
// the scraper FALLBACK Python still runs; ported verbatim-enough that the
// send/start choreography behaves the same.
// ---------------------------------------------------------------------------

pub(super) const PROMPT_GLYPHS: [char; 3] = ['\u{276f}', '\u{203a}', '>'];

pub(super) fn is_prompt_line(s: &str) -> bool {
    s.chars()
        .next()
        .map(|c| PROMPT_GLYPHS.contains(&c))
        .unwrap_or(false)
}

/// py:8229 _claude_ui_visible (claude + codex + gemini + muse markers).
/// Is an AGENT's composer up in this pane — for ANY provider, not just Claude.
///
/// The name said claude and the body already answered for codex too, which is how muse got
/// missed: nothing about `claude_ui_visible` invites you to add a provider to it. Muse then
/// never read as ready, and `send_after_ready` polled for its whole 60s timeout and DROPPED
/// the start/wake prompt — measured on worker-muse, twice in one minute, logged as "Claude UI
/// never became ready" on a lane that runs no Claude. Renamed so the next provider added to
/// amux is a grep away from this function instead of a silent timeout.
pub(super) fn agent_ui_visible(clean_output: &str) -> bool {
    let mut lines: Vec<&str> = clean_output
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    // Claude Code draws its agent list under the footer while subagents run
    // ("● main", "◯ general-purpose ..."). Read the footer above it: with those
    // rows in the 3-line window the footer was missed, the status line read as a
    // shell prompt, and every send to a working mxp-gs12 queued as a boot prompt
    // for 30 minutes (mixpeek-dev, 2026-11-02).
    while lines.last().is_some_and(|l| agent_list_row(l)) {
        lines.pop();
    }
    let shell_prompt = cached_re!(r"^.*[$%]\s");
    let n = lines.len();
    for l in &lines[n.saturating_sub(3)..] {
        let ls = l.trim().to_lowercase();
        if shell_prompt.is_match(&ls) {
            continue;
        }
        // Permission-mode footer, ALL modes. The list used to hold only the
        // bypass (⏵⏵ / "bypass permissions") and "plan mode" footers, so a
        // session booted WITHOUT --dangerously-skip-permissions (the default
        // for a worker created from the dashboard modal) shows the footer
        // "⏸ manual mode on · ? for shortcuts" and was NEVER detected as ready.
        // send_after_ready then polled for its whole timeout and dropped the
        // create-modal start prompt on the floor (AMUX-3055). "for shortcuts"
        // is the mode-independent idle-composer footer Claude Code prints in
        // every permission mode and no shell prints it, so it is a safe
        // positive marker that closes the whole mode family at once.
        if l.contains("\u{23f5}\u{23f5}")
            || ls.contains("bypass permissions")
            || ls.contains("plan mode")
            || ls.contains("manual mode")
            || ls.contains("for shortcuts")
        {
            return true;
        }
        if ls.contains("codex")
            && (ls.contains("full-auto")
                || ls.contains("suggest")
                || ls.contains("workspace")
                || ls.contains("approval")
                || ls.contains("-a never"))
        {
            return true;
        }
        // Muse Code. Its composer frame prints the voice-input hint and its footer is
        // "<model> · <effort> · <cwd>"; both are present the moment the TUI is up and no
        // shell prints either. The model prefix is the second marker rather than the only
        // one because a model rename would silently take the check with it.
        if ls.contains("voice input") || ls.contains("muse-spark") {
            return true;
        }
        // OpenCode's TUI composer footer (measured v2.0.29): two hints unique
        // to it and printed by no shell. NOTE: this is terminal-scrape
        // recognition — the documented FALLBACK (amux README: "terminal
        // scraping is the fallback, not the plan"). M2 (opencode over its
        // structured protocol: `run --format json` / `serve`) makes the
        // interactive composer unnecessary, at which point this matcher (and
        // opencode_composer_state below) can be deleted with their call sites.
        if ls.contains("shift+tab agents") || ls.contains("ctrl+p commands") {
            return true;
        }
    }
    for l in &lines[n.saturating_sub(12)..] {
        let s = l.trim();
        if let Some(c) = s.chars().next() {
            if ('\u{2700}'..='\u{27bf}').contains(&c) && c != '\u{276f}' {
                return true;
            }
        }
    }
    let gpt_re = cached_re!(r"gpt-\d|o[34][-m]");
    for l in &lines[n.saturating_sub(12)..] {
        let s = l.trim();
        let sl = s.to_lowercase();
        if s.starts_with('\u{2022}') && sl.contains("working") && sl.contains("esc to interrupt") {
            return true;
        }
        if s.contains('\u{00b7}') && gpt_re.is_match(s) {
            return true;
        }
    }
    let head: Vec<&str> = lines.iter().take(15).copied().collect();
    let tail20: Vec<&str> = lines[n.saturating_sub(20)..].to_vec();
    let has_codex = head
        .iter()
        .chain(tail20.iter())
        .any(|l| l.to_lowercase().contains("codex"));
    if has_codex {
        for l in &lines[n.saturating_sub(5)..] {
            let ls = l.trim();
            if ls == ">" || ls.starts_with("> ") || ls.starts_with('\u{203a}') {
                return true;
            }
            if ls.contains('\u{00b7}')
                && (ls.contains("gpt-") || ls.contains("o3") || ls.contains("o4"))
            {
                return true;
            }
        }
    }
    // Launch commands mention `gemini --yolo`; those are shell echoes,
    // not a ready provider. Require the actual input box and Gemini footer.
    let raw_lines: Vec<&str> = clean_output
        .lines()
        .filter(|l| !strip_ansi(l).trim().is_empty())
        .collect();
    let stripped: Vec<String> = raw_lines.iter().map(|l| strip_ansi(l)).collect();
    if gemini_composer_state(&raw_lines, &stripped).is_some() {
        return true;
    }
    false
}

/// py:8288 _at_resume_picker.
pub(super) fn at_resume_picker(clean_output: &str) -> bool {
    !clean_output.is_empty()
        && (clean_output.contains("Resume Session")
            || clean_output.contains("Type to Search")
            || clean_output.contains("Enter to select")
            || clean_output.contains("Esc to cancel"))
        && clean_output.contains('\u{2315}')
}

/// py:8307 _at_shell_prompt.
/// A row of Claude Code's agent list, drawn below its footer.
pub(super) fn agent_list_row(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with('\u{25cf}') || t.starts_with('\u{25ef}')
}

pub(super) fn at_shell_prompt(clean_output: &str) -> bool {
    if agent_ui_visible(clean_output) {
        return false;
    }
    let lines: Vec<&str> = clean_output
        .lines()
        .filter(|l| !l.trim().is_empty() && !agent_list_row(l))
        .collect();
    // A percentage ("wk 47%", a usage meter) is not a prompt: a prompt's `%`
    // never follows a digit.
    let ends = cached_re!(r"(^|[^0-9])[$%]\s*$");
    let leaks = cached_re!(r"^\S+[$%]\s");
    for l in &lines[lines.len().saturating_sub(5)..] {
        let ls = l.trim();
        if ends.is_match(ls) && !ls.contains('\u{276f}') {
            return true;
        }
        if leaks.is_match(ls) && !ls.contains('\u{276f}') {
            return true;
        }
    }
    false
}

/// py:18479 _detect_claude_status → 'active' | 'waiting' | 'idle' | ''.
/// Is this pane sitting on Claude Code's RATE-LIMIT menu?
///
/// ```text
/// What do you want to do?
/// > 1. Stop and wait for limit to reset
///   2. Switch to usage credits
///   3. Switch to Team plan
/// ```
///
/// THE DISTINCTION THIS EXISTS TO DRAW (AMUX-2820). `detect_claude_status`
/// returns "waiting" for this menu and for an AskUserQuestion picker alike, and
/// everything downstream then refuses to type — correctly for the second and
/// catastrophically for the first:
///
///   - An AskUserQuestion picker is A QUESTION FOR THE USER. Typing into it, or
///     the picker-closing Escape, REJECTS a pending tool call. It must wait, and
///     the deadline must not override it (the 2026-07-15 kill).
///   - A rate-limit menu is INFRASTRUCTURE. Nobody is being asked anything a
///     model or a human needs to weigh; option 1 is "wait", which is what the
///     lane would do anyway. amux owns this one (ethos D2 — the POLICY is the
///     human's, set once via `rate_limit_action`, not a decision per occurrence).
///
/// Conflating them is a PERMANENT DEADLOCK, observed live on mvs-infra
/// 2026-08-10: two of the owner's messages queued 400s+ behind a menu that nothing
/// would ever answer, because the send path parked on the selector and no other
/// code path dismisses one. Pressing Enter in the dashboard just queued another
/// message behind the same menu.
///
/// Matched on all three option lines plus the question, not on any one of them:
/// "Stop and wait for limit to reset" alone could appear in a transcript being
/// discussed, and this decides whether amux presses a key.
pub(crate) fn is_rate_limit_menu(raw: &str) -> bool {
    let clean = strip_ansi(raw).to_lowercase();
    let lines: Vec<_> = clean.lines().collect();
    let start = lines
        .iter()
        .rposition(|line| matches!(line.trim(), "❯" | "›"))
        .unwrap_or_else(|| lines.len().saturating_sub(12));
    let clean = lines[start..].join("\n");
    clean.contains("what do you want to do?")
        && clean.contains("stop and wait for limit to reset")
        && clean.contains("switch to usage credits")
}

/// Claude's "you have hit your usage limit, continuing on usage credits" BANNER.
/// This is the state the owner sees ("workers with a rate limit") that the menu misses:
/// a lane past the menu, still working but ON CREDITS (2026-08-16, general-canvas-
/// apps / backend / sherpa showed it while amux's menu-only detection reported 0).
///
/// Reliability rests on two things, and the caller MUST honour the first. First,
/// the caller passes ONLY THE FOOTER (the last ~8 lines of the live frame, the
/// Claude status region above the input box), never the whole pane: the earlier
/// whole-pane scrape flagged `amux` for CODING the banner strings, because that
/// code sits in scrollback (ethos rule 7, content-vs-state), and Claude renders
/// this banner one line above the spinner, so footer-scoping excludes scrollback.
/// Second, it matches Claude's FULL user-facing SENTENCE, not the bare words, and
/// a lane discussing usage credits does not emit that exact sentence as a footer
/// line. Validated live across all 47 running lanes: flags exactly the 3 on-credits
/// lanes and leaves amux (mid-edit on this very code) clean.
pub(crate) fn is_rate_limited_credit_banner(footer: &str) -> bool {
    // Claude uses a curly apostrophe in "you're"; normalise before matching.
    let clean = strip_ansi(footer).to_lowercase().replace('\u{2019}', "'");
    clean.contains("usage-credits to finish what you're working on")
        || clean.contains("reached your usage limit and")
        // The 2026-08 wording: "⚠ Usage limit reached · continuing automatically
        // at 2am · esc to cancel". Found the hard way on 2026-08-19: 11 lanes
        // sat limit-parked while /api/sessions reported credit_limited for NONE
        // of them, so the fleet view showed a wall of "needs input" and the one
        // question it exists to answer — which workers are limited right now —
        // was answered wrong. Matched through the interpunct separator (a
        // sentence no lane emits as prose), footer-scoped like the others.
        || clean.contains("usage limit reached \u{00b7} continuing automatically at")
}

/// One observation shared by the sweep and its chaos tests. Native automatic
/// resumption is a clocked subscription limit, never a purchased-credit cap.
pub(crate) struct ClaudeLimitObservation {
    pub menu: bool,
    pub kind: &'static str,
    pub reset_at: i64,
}

/// Is a CONFIRMED limit the weekly one? Only called once the sweep has already
/// observed a limit, so this classifies a known limit and never detects one.
///
/// Either signal is enough. A reset more than six hours out cannot be the
/// five-hour session limit, and needs no text at all. Otherwise the provider's
/// own sentence ("You've hit your weekly limit") in the last 40 lines of the
/// pane; the newest "hit your ... limit" line wins, so an earlier session-limit
/// line above a weekly one (or the reverse) reads as the current kind.
pub(crate) fn is_weekly_limit(pane: &str, reset_at: i64, now: i64) -> bool {
    if reset_at > now + 6 * 3600 {
        return true;
    }
    let clean = strip_ansi(pane).to_lowercase().replace('\u{2019}', "'");
    let lines: Vec<_> = clean.lines().collect();
    lines[lines.len().saturating_sub(40)..]
        .iter()
        .rev()
        .find_map(|l| {
            if l.contains("you've hit your weekly limit") {
                Some(true)
            } else if l.contains("you've hit your session limit") {
                Some(false)
            } else {
                None
            }
        })
        .unwrap_or(false)
}

/// The provider's own record of a limit: the conversation ended on Claude
/// Code's synthetic 429 (`error: "rate_limit"`, `isApiErrorMessage`,
/// `quotaLimits.status: "rejected"`). Returns the reset epoch (0 when absent).
///
/// WHY (owner, 2026-09-24: mvs-infra hit "You've hit your session limit" and
/// read `idle`, so "continue all limited" skipped it). The screen check only
/// sees the last 8 lines, and a "Remote Control disconnected" notice printed
/// under the limit message pushed it out of that window. The transcript says
/// it structurally, whatever else the pane prints. A later user message (the
/// owner's "continue") or any other assistant turn ends it.
/// The last real record is any other API error Claude Code ended a turn on
/// ("API Error: The response stopped arriving", 529 Overloaded, ...): an
/// assistant record with `isApiErrorMessage`. Returns its `error` kind.
///
/// WHY (owner, 2026-09-24: amux-chat-worker ended a turn on "The response
/// stopped arriving" and read `idle`). The screen check only knows
/// "API Error: 5xx" and only looks at the last 8 lines; this message has no
/// status code. Usage limits are `transcript_rate_limit`'s, not this.
pub(crate) fn transcript_api_error(records: &[Value]) -> Option<String> {
    let last = last_turn_record(records)?;
    let is_error = last.get("type").and_then(Value::as_str) == Some("assistant")
        && last.get("isApiErrorMessage").and_then(Value::as_bool).unwrap_or(false)
        && last.get("error").and_then(Value::as_str) != Some("rate_limit");
    is_error.then(|| last.get("error").and_then(Value::as_str).unwrap_or("api_error").to_string())
}

pub(super) fn last_turn_record(records: &[Value]) -> Option<&Value> {
    records.iter().rev().find(|r| {
        matches!(r.get("type").and_then(Value::as_str), Some("user" | "assistant"))
            && !r.get("isSidechain").and_then(Value::as_bool).unwrap_or(false)
            && !r.get("isMeta").and_then(Value::as_bool).unwrap_or(false)
    })
}

pub(crate) fn transcript_rate_limit(records: &[Value]) -> Option<i64> {
    open_limit_record(records)
        .map(|r| r.pointer("/quotaLimits/resetsAt").and_then(Value::as_i64).unwrap_or(0))
}

/// The transcript record of the limit the main turn ended on, if it ended on one.
pub(super) fn open_limit_record(records: &[Value]) -> Option<&Value> {
    let last = records.iter().rev().find(|r| {
        matches!(r.get("type").and_then(Value::as_str), Some("user" | "assistant"))
            && !r.get("isSidechain").and_then(Value::as_bool).unwrap_or(false)
            && !r.get("isMeta").and_then(Value::as_bool).unwrap_or(false)
    })?;
    let limited = last.get("type").and_then(Value::as_str) == Some("assistant")
        && last.get("error").and_then(Value::as_str) == Some("rate_limit")
        && last.pointer("/quotaLimits/status").and_then(Value::as_str) == Some("rejected");
    limited.then_some(last)
}

/// When that limit was hit: the record's own timestamp (unix seconds). Unlike
/// the sweep's `rate_limited_since` stamp it never moves and is not cleared by
/// a resume, so it can say "this limit came from the previous account".
pub(crate) fn transcript_rate_limit_hit_at(records: &[Value]) -> Option<i64> {
    let ts = open_limit_record(records)?.get("timestamp")?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(ts).ok().map(|d| d.timestamp())
}

/// When the limit a Codex worker stopped on resets, from Codex's own rollout.
///
/// Codex writes the account's rate-limit snapshot on every `token_count`
/// event (`payload.rate_limits`, with `primary`/`secondary` windows of
/// `used_percent`, `window_minutes` and `resets_at` in epoch seconds), and on a
/// usage-limit 429 it writes the snapshot from that response, with
/// `rate_limit_reached_type` set (codex-rs core `UsageLimitReached` ->
/// `update_rate_limits`). Only the NEWEST snapshot counts: an older one
/// describes an earlier state of the account.
///
/// The reset is the latest `resets_at` among the windows at 100%, or among
/// all windows when Codex says a limit was reached without a full window.
/// `None` when the newest snapshot shows no limit, or there is no snapshot.
/// This replaces reading the English "try again at Nov 18th, 2026 4:59 PM"
/// (local time, no zone), which AMUX-2088 rightly refused to guess-parse.
pub(crate) fn codex_rollout_limit_reset(lines: &[Value]) -> Option<i64> {
    let snapshot = lines.iter().rev().find_map(|l| {
        let token_count = l.get("type").and_then(Value::as_str) == Some("event_msg")
            && l.pointer("/payload/type").and_then(Value::as_str) == Some("token_count");
        token_count
            .then(|| l.pointer("/payload/rate_limits"))
            .flatten()
            .filter(|v| v.is_object())
    })?;
    let windows: Vec<&Value> = ["primary", "secondary"]
        .iter()
        .filter_map(|k| snapshot.get(*k).filter(|w| w.is_object()))
        .collect();
    let full: Vec<&Value> = windows
        .iter()
        .copied()
        .filter(|w| {
            w.get("used_percent")
                .and_then(Value::as_f64)
                .is_some_and(|p| p >= 100.0)
        })
        .collect();
    let reached = snapshot
        .get("rate_limit_reached_type")
        .is_some_and(|t| !t.is_null());
    let candidates = if !full.is_empty() {
        full
    } else if reached {
        windows
    } else {
        return None;
    };
    candidates
        .iter()
        .filter_map(|w| w.get("resets_at").and_then(Value::as_i64))
        .filter(|t| *t > 0)
        .max()
}

/// The `rate_limited_by` kind of a Codex usage limit.
pub(crate) const CODEX_LIMIT_KIND: &str = "codex-limit";

/// The sweep's Codex arm: a `codex` lane whose screen shows the usage-limit
/// message, AND whose rollout names the reset, is limited until that reset.
/// `rollout_reset` is only called once the message is on screen, so an
/// unlimited lane never pays for a rollout read.
///
/// No reset, no stamp. A stamp without a clock holds the lane in
/// `lane_block_reason` until the message leaves the screen, and on an idle
/// Codex lane nothing but a new prompt moves it: a held lane would wait for a
/// human. Without a clock the lane keeps its pre-existing behaviour and the
/// sweep logs `codex_limit_reset_unknown`. With one, the existing
/// provider-clock rules release it at the reset.
pub(crate) fn codex_sweep_observation(
    provider: &str,
    pane: &str,
    recorded_reset: i64,
    now: i64,
    rollout_reset: impl FnOnce() -> Option<i64>,
) -> Option<ClaudeLimitObservation> {
    if provider != "codex" || !crate::backend::adapter::codex_usage_limit_on_screen(pane) {
        return None;
    }
    let reset = rollout_reset()?;
    Some(ClaudeLimitObservation {
        menu: false,
        kind: CODEX_LIMIT_KIND,
        reset_at: effective_rate_limit_reset(recorded_reset, reset, now),
    })
}

/// Does a Claude login switch release this lane's limit? Only a limit on the
/// Claude account does: a Codex limit is the OpenAI account's, which the
/// Claude rotator does not change.
pub(crate) fn limit_released_by_account_switch(
    kind: &str,
    limited_since: i64,
    account_changed_at: i64,
) -> bool {
    kind != CODEX_LIMIT_KIND && account_switched_since_limit(limited_since, account_changed_at)
}

/// Screen-only observation; production passes the transcript through
/// `observe_claude_limit_with`.
#[cfg(test)]
pub(crate) fn observe_claude_limit(
    pane: &str,
    recorded_reset: i64,
    now: chrono::DateTime<chrono::Local>,
) -> Option<ClaudeLimitObservation> {
    observe_claude_limit_with(pane, recorded_reset, now, None)
}

/// `observe_claude_limit` plus the transcript's structured limit record.
pub(crate) fn observe_claude_limit_with(
    pane: &str,
    recorded_reset: i64,
    now: chrono::DateTime<chrono::Local>,
    transcript_reset: Option<i64>,
) -> Option<ClaudeLimitObservation> {
    let menu = is_rate_limit_menu(pane);
    let auto_resume = crate::backend::adapter::claude_auto_resume_banner(pane);
    let lines: Vec<_> = pane.lines().collect();
    let footer = lines[lines.len().saturating_sub(8)..].join("\n");
    // "You've hit your session limit · resets 2:50am (America/New_York)" (or
    // the weekly one) is a clocked limit the screen states outright. It was
    // matched by no detector here, only by the transcript's synthetic 429,
    // and when that record was not found the lane read as not limited for
    // auto-resume: nine gs12 lanes sat idle past a 2:50am reset on 2026-10-02
    // until a hand-sent continue (amux-helper).
    let clean_footer = strip_ansi(&footer).to_lowercase().replace('\u{2019}', "'");
    let hit_limit = clean_footer.contains("you've hit your session limit")
        || clean_footer.contains("you've hit your weekly limit");
    if !menu && auto_resume.is_none() && !hit_limit && !is_rate_limited_credit_banner(&footer) {
        let reset = transcript_reset?;
        return Some(ClaudeLimitObservation {
            menu: false,
            kind: "transcript",
            reset_at: effective_rate_limit_reset(recorded_reset, reset, now.timestamp()),
        });
    }
    // A banner with a clock is a SESSION LIMIT, never a credit cap: a cap has
    // no reset and auto-resume skips it by design.
    let banner_reset = if !menu && auto_resume.is_none() {
        parse_rate_limit_reset_at(&footer, now).or(transcript_reset.filter(|t| *t > 0))
    } else {
        None
    };
    let kind = if menu {
        "menu"
    } else if auto_resume.is_some() {
        "auto-resume"
    } else if banner_reset.is_some() {
        "session-limit"
    } else {
        "credit-banner"
    };
    if let Some(r) = banner_reset {
        return Some(ClaudeLimitObservation {
            menu: false,
            kind,
            reset_at: effective_rate_limit_reset(recorded_reset, r, now.timestamp()),
        });
    }
    let reset_at = if menu || auto_resume.is_some() {
        // The transcript's structured `resetsAt` backs up the screen: a banner
        // wording this parser has not met yet still gets a reset time.
        let parsed = parse_rate_limit_reset_at(auto_resume.as_deref().unwrap_or(&footer), now)
            .or(transcript_reset.filter(|t| *t > 0))
            .unwrap_or(0);
        effective_rate_limit_reset(recorded_reset, parsed, now.timestamp())
    } else {
        0
    };
    Some(ClaudeLimitObservation {
        menu,
        kind,
        reset_at,
    })
}

/// WHEN the limit in [`is_rate_limited_credit_banner`]'s banner lifts, as an
/// epoch — or `None` when the banner does not say (AMUX-3815).
///
/// The banner Claude renders carries the answer in the same sentence the
/// detector above already matches:
///
/// ```text
/// You've hit your session limit · resets 8:30pm (America/New_York)
/// ⚠ Usage limit reached · continuing automatically at 8:30pm · esc to cancel
/// ```
///
/// amux read the first half of that line and threw the second half away. The
/// cost is a wrong CLAIM, not just a missing field: `rate_limited_until` was
/// only ever read, never written, so it was a permanent zero, and the steering
/// detector told the board "this queue will not drain on its own" about a lane
/// that was going to resume by itself in 35 minutes. `lane_block_reason_from`
/// says the opposite in a comment three files away ("a rate limit is by
/// definition temporary. The row waits, which is the whole point of the card").
///
/// `None` is a real answer and must stay distinguishable from "resets at the
/// epoch": a credit cap has no reset clock at all, and a caller that reads a
/// missing time as zero re-creates exactly the bug above.
///
/// Local time, because the server and its lanes share a machine and a clock. A
/// parsed time already past is tomorrow's — Claude writes "resets 2am" at
/// 11pm — with a two-minute grace so a reset landing exactly now does not jump
/// a day.
pub(crate) fn parse_rate_limit_reset(footer: &str) -> Option<i64> {
    parse_rate_limit_reset_at(footer, chrono::Local::now())
}

/// `8:30pm` / `2am` / `12am` at the head of `s`, as (hour24, minute).
///
/// 12-HOUR ONLY, deliberately. A bare `20:30` is ambiguous against `8:30` once
/// the meridiem is optional, and Claude does not emit 24-hour times here.
/// Refusing to read one is honest; guessing would put a silent 12-hour error
/// into a field the steering detector suppresses cards on.
pub(super) fn parse_clock12(s: &str) -> Option<(u32, u32)> {
    let mut chars = s.chars().peekable();
    let mut hour = String::new();
    while chars.peek().is_some_and(char::is_ascii_digit) {
        hour.push(chars.next()?);
    }
    if hour.is_empty() || hour.len() > 2 {
        return None;
    }
    let mut minute = 0u32;
    if chars.peek() == Some(&':') {
        chars.next();
        let m: String = chars.by_ref().take(2).collect();
        if m.len() != 2 || !m.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        minute = m.parse().ok()?;
    }
    while chars.peek() == Some(&' ') {
        chars.next();
    }
    let mer: String = chars.take(2).collect();
    let mut h: u32 = hour.parse().ok()?;
    if !(1..=12).contains(&h) || minute > 59 {
        return None;
    }
    match mer.as_str() {
        "am" => {
            if h == 12 {
                h = 0
            }
        }
        "pm" => {
            if h != 12 {
                h += 12
            }
        }
        _ => return None,
    }
    Some((h, minute))
}

/// [`parse_rate_limit_reset`] against a caller-supplied "now", so the rollover
/// and the already-past cases are testable without waiting for a clock.
pub(crate) fn parse_rate_limit_reset_at(
    footer: &str,
    now: chrono::DateTime<chrono::Local>,
) -> Option<i64> {
    use chrono::TimeZone;
    let clean = strip_ansi(footer).to_lowercase().replace('\u{2019}', "'");
    // Both phrasings. "resets" is the wording of the session-limit line,
    // "continuing automatically at" of the footer warning; a pane often shows
    // both and they agree. Most specific FIRST, and each candidate is parsed
    // rather than merely located: "resets at 8pm" matches the bare "resets "
    // too, leaving "at 8pm", which must lose to the marker that leaves "8pm".
    //
    // A WEEKLY limit names a date as well: "resets Oct 2 at 3am", and the menu
    // option "continue automatically at Oct 2 at 3am". Reading only a bare clock
    // there returned None, so a weekly-limited lane kept `rate_limited_until = 0`
    // and every bulk "continue" control, which selects on a future reset, left
    // it out without a word (2026-09-26, gs-3-bucket-objects).
    let (date, h, minute) = [
        "continuing automatically at ",
        "continue automatically at ",
        "resets at ",
        "resets ",
    ]
    .iter()
    .filter_map(|m| clean.find(m).map(|i| &clean[i + m.len()..]))
    .find_map(|rest| {
        if let Some((h, m)) = parse_clock12(rest) {
            return Some((None, h, m));
        }
        let (month, day, rest) = parse_month_day(rest)?;
        let rest = rest.trim_start_matches(',').trim_start();
        let rest = rest.strip_prefix("at ").unwrap_or(rest);
        let (h, m) = parse_clock12(rest)?;
        Some((Some((month, day)), h, m))
    })?;

    let today = now.date_naive();
    let at = |d: chrono::NaiveDate| -> Option<i64> {
        let naive = d.and_hms_opt(h, minute, 0)?;
        match chrono::Local.from_local_datetime(&naive) {
            chrono::offset::LocalResult::Single(t) => Some(t.timestamp()),
            // A DST spring-forward can make a wall-clock time not exist and a
            // fall-back can make it exist twice. Take the earliest candidate
            // rather than dropping the reading: an hour of error beats
            // reporting "no reset time known" and re-filing the card.
            chrono::offset::LocalResult::Ambiguous(a, _) => Some(a.timestamp()),
            chrono::offset::LocalResult::None => Some(
                chrono::Local
                    .from_local_datetime(&d.and_hms_opt(h.min(22) + 1, minute, 0)?)
                    .earliest()?
                    .timestamp(),
            ),
        }
    };
    if let Some((month, day)) = date {
        // A named date is this year's unless that is more than a day gone, in
        // which case it is next year's ("resets Jan 2" read on Dec 30).
        use chrono::Datelike;
        let this_year = chrono::NaiveDate::from_ymd_opt(today.year(), month, day)?;
        let d = if this_year < today.pred_opt()? {
            chrono::NaiveDate::from_ymd_opt(today.year() + 1, month, day)?
        } else {
            this_year
        };
        return at(d);
    }
    let ts = at(today)?;
    if ts < now.timestamp() - 120 {
        return at(today.succ_opt()?);
    }
    Some(ts)
}

/// `oct 2` / `october 2` at the head of `s` (already lowercased), as
/// (month, day, rest).
pub(super) fn parse_month_day(s: &str) -> Option<(u32, u32, &str)> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let word_end = s.find(|c: char| !c.is_ascii_alphabetic())?;
    let word = &s[..word_end];
    if word.len() < 3 {
        return None;
    }
    let month = MONTHS.iter().position(|m| word.starts_with(m))? as u32 + 1;
    let rest = s[word_end..].trim_start_matches('.').trim_start();
    let digits_end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    if digits_end == 0 || digits_end > 2 {
        return None;
    }
    let day: u32 = rest[..digits_end].parse().ok()?;
    Some((month, day, rest[digits_end..].trim_start()))
}

/// The policy for what amux does with a rate-limit menu (ethos D2).
///
/// `wait` (default) presses 1. `off` leaves the menu for a human and reports it.
/// Deliberately a POLICY set once, not a prompt per occurrence: a human pressing
/// 1 on sixty lanes is not a workflow, and the answer is the same every time.
pub(crate) fn rate_limit_action() -> String {
    crate::environment::process("AMUX_RATE_LIMIT_ACTION")
        .map(|v| v.trim().to_lowercase())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "wait".into())
}

// ---------------------------------------------------------------------------
// AUTOMATIC RESUME (AMUX-5235)
//
// 2026-09-26: celery-retirement, mvs-infra and mixpeek-frustrations hit the
// weekly limit at ~15:11Z ("Goal paused · usage limit reached · send a message
// after it resets to continue") and nothing moved for ~80 minutes, until
// The owner typed "continue" at 16:32Z right after the machine's signed-in Claude
// account changed. mac-ops died on "API Error: The response stopped arriving"
// the same day and sat idle until a human continue.
//
// What the sweep did at reset time: it logged `delivery_gate_open` and let the
// steering queue drain. That only moves a lane with something QUEUED. A goal
// that Claude paused on a limit needs a new message and nobody queued one, so
// the open gate had nothing to deliver. An account switch was not observed at
// all, and an ordinary API error was stamped (`api_error_since`) and read by
// the list, never acted on.
// ---------------------------------------------------------------------------

/// Scope key for automatic resume. DEFAULT ON. Named apart from
/// `CC_AUTO_CONTINUE`, which is the per-lane YOLO "never stop" switch and a
/// different thing: this one only re-sends the "continue" a human would have
/// typed after an infrastructure stop.
pub(crate) const AUTO_RESUME_KEY: &str = "AMUX_AUTO_RESUME";

/// Same resolver ladder as `dispatch_backlog_when_idle_in`: process env wins
/// (the operator switch in `~/.amux/server.env`), then worker > group > global.
pub(crate) fn auto_resume_enabled_in(
    home: &std::path::Path,
    session: &str,
    process_value: Option<&str>,
) -> bool {
    fn is_off(v: &str) -> bool {
        matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")
    }
    if let Some(v) = process_value.filter(|v| !v.trim().is_empty()) {
        return !is_off(v);
    }
    scoped_setting_in(home, session, AUTO_RESUME_KEY)
        .as_deref()
        .map(|v| !is_off(v))
        .unwrap_or(true)
}

pub(crate) fn auto_resume_enabled(session: &str) -> bool {
    let process_value = crate::environment::process(AUTO_RESUME_KEY);
    auto_resume_enabled_in(&home(), session, process_value.as_deref())
}

/// Is an API error a turn ended on worth one automatic retry?
///
/// The kinds come from the live transcripts (2026-09-16..26, every
/// `isApiErrorMessage` record on the machine): `server_error` covers "The
/// response stopped arriving", "Server error mid-response", 500 and 529
/// Overloaded. `authentication_failed` ("Not logged in") and
/// `oauth_org_not_allowed` need a human; a retry cannot fix them and a loop of
/// "continue" into a logged-out lane is noise. Unknown kinds are not retried.
pub(crate) fn api_error_is_retryable(kind: &str) -> bool {
    matches!(kind, "server_error" | "overloaded_error")
}

/// Is the lane at rest, so a "continue" lands as a new turn and cannot be typed
/// into a live one? Every signal the sweep already uses for "not working":
/// no generating bar, no picker or limit menu, no background agent or shell,
/// nothing typed in the composer.
pub(crate) fn auto_resume_pane_idle(pane: &str, agents_live: bool) -> bool {
    !agents_live
        && !is_rate_limit_menu(pane)
        && !pane_bar_says_generating(pane)
        && !matches!(detect_claude_status(pane).as_str(), "active" | "waiting")
        && !provider_background_working(pane)
        && composer_state(pane).typed().is_none()
}

/// A transcript-confirmed transport failure ended the foreground turn. Live
/// background shells/agents may finish independently; they must not prevent
/// the parent from receiving its bounded retry. Require a normal empty composer
/// and recheck generation/selectors, never infer this boundary from silence.
pub(super) fn failed_foreground_at_boundary(pane: &str, api_error: Option<&str>) -> bool {
    api_error.is_some_and(api_error_is_retryable) && empty_foreground_boundary(pane)
}

pub(super) fn empty_foreground_boundary(pane: &str) -> bool {
    !pane_bar_says_generating(pane)
        && !is_rate_limit_menu(pane)
        && !is_resume_mode_prompt(pane)
        && idle_hook_frame(pane) != IdleHookFrame::Selector
        && matches!(composer_state(pane), ComposerState::Empty | ComposerState::Placeholder(_))
}

// A limit hit on the PREVIOUS account has ended the parent, and the account
// has since changed. Background shells or agents left running must not hold
// the continue: on 2026-10-20 mixpeek-frustrations hit getmixpeek's weekly
// limit at 10:30Z with "1 shell still running", the fleet switched accounts at
// 12:07Z, and the resume was held as lane_busy until the owner typed continue
// at 14:43Z. `hit_at` is when the limit was hit (the transcript record's time,
// else the sweep's stamp), so a limit hit on the new account never qualifies.
pub(crate) fn switched_limit_foreground_at_boundary(
    pane: &str,
    limit: Option<&ClaudeLimitObservation>,
    api_error: Option<&str>,
    hit_at: i64,
    account_changed_at: i64,
) -> bool {
    api_error.is_none_or(api_error_is_retryable)
        && limit.is_some_and(|l| !l.menu && l.kind != "credit-banner")
        && account_changed_at > 0
        && hit_at > 0
        && hit_at <= account_changed_at
        && empty_foreground_boundary(pane)
}

// A clocked quota stop has ended the parent too. Only a passed reset with the
// provider's grace qualifies; future and unclocked caps still park all input.
pub(super) fn expired_limit_foreground_at_boundary(pane: &str, limit: Option<&ClaudeLimitObservation>, api_error: Option<&str>, now: i64) -> bool {
    api_error.is_none_or(api_error_is_retryable) && limit.is_some_and(|l| !l.menu && l.kind != "credit-banner" && l.reset_at > 0
        && now >= l.reset_at.saturating_add(AUTO_RESUME_RESET_GRACE_S))
        && empty_foreground_boundary(pane)
}

/// Seconds a lane must sit idle on a retryable API error before amux retries.
pub(crate) const AUTO_RESUME_API_IDLE_S: i64 = 120;
/// Grace after a provider reset before amux speaks: Claude's own
/// "continuing automatically at" banner gets the first chance.
pub(crate) const AUTO_RESUME_RESET_GRACE_S: i64 = 60;
/// Retries of API errors per lane per window. An outage that fails every
/// retry must not become a "continue" every two minutes forever; each is a
/// distinct occurrence, so the per-occurrence key alone would not stop it.
pub(crate) const AUTO_RESUME_API_MAX: i64 = 3;
pub(crate) const AUTO_RESUME_API_WINDOW_S: i64 = 1800;

/// Everything the decision reads, gathered by the sweep. Pure so the controls
/// (credit cap, working lane, repeat) are tested without a pane or a send.
pub(crate) struct AutoResumeInputs<'a> {
    pub enabled: bool,
    pub idle: bool,
    pub now: i64,
    /// This tick's limit observation, if any.
    pub limit: Option<&'a ClaudeLimitObservation>,
    /// `rate_limited_since` as stamped BEFORE this tick (0 = not yet stamped).
    pub limited_since: i64,
    /// When amux last saw the machine's Claude account change (0 = never).
    pub account_changed_at: i64,
    pub api_error: Option<&'a str>,
    pub api_error_since: i64,
    /// The dedupe key of the last resume this lane got (`auto_resume_for`).
    pub last_key: &'a str,
    pub api_window_start: i64,
    pub api_count: i64,
    /// The newest death among this worker's background agents that a usage
    /// limit or a logout killed and whose stop is now over (0 = none). Lets a
    /// worker that is NOT limited itself, but sat idle after its agents died,
    /// be resumed at their reset (gs12 review finding 1).
    pub agents_over_at: i64,
    /// When the owner last did something that may lift a limit amux has no
    /// clock for (#565): sent `/usage-credits` or `/model`, or had amux apply
    /// a model change (0 = never). Stamped as `limit_lift_at`.
    pub limit_lift_at: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AutoResume {
    /// No resumable condition, or this occurrence was already resumed.
    Nothing,
    /// A resumable condition exists but amux will not send; `why` says what
    /// holds it. `key` is the occurrence, so the hold is logged once.
    Hold { reason: &'static str, key: String, why: &'static str },
    Send { reason: &'static str, key: String },
}

pub(crate) fn auto_resume_decision(i: &AutoResumeInputs) -> AutoResume {
    // A current authentication/unknown failure wins over older quota chrome.
    // Infrastructure continuation cannot repair or authorize that failure.
    if i.api_error.is_some_and(|kind| !api_error_is_retryable(kind)) {
        return AutoResume::Nothing;
    }
    // THE OWNER MAY HAVE LIFTED IT (#565). A spend limit ends when credits are
    // added and a one-model limit when the worker changes model, on the same
    // account, so neither a reset clock nor an account change ever fires. One
    // worker got 20 hand-typed "continue"s in three days for this. Only an
    // owner action after the limit was hit counts, and its time is the key,
    // so each action sends one continue at most.
    let lifted = (i.limit_lift_at > 0 && i.limited_since > 0 && i.limited_since <= i.limit_lift_at)
        .then(|| ("limit_lifted", format!("lift:{}", i.limit_lift_at)));
    let candidate: Option<(&'static str, String)> = match i.limit {
        // The menu is answered by the sweep's own Enter first; typing text
        // into it would pick an option.
        Some(l) if l.menu => None,
        // A credit cap has no clock: nothing resumes it but the owner.
        Some(l) if l.kind == "credit-banner" => lifted,
        Some(l) => {
            if l.reset_at > 0 && i.now >= l.reset_at + AUTO_RESUME_RESET_GRACE_S {
                Some(("usage_reset", format!("reset:{}", l.reset_at)))
            } else if i.account_changed_at > 0
                && i.limited_since > 0
                && i.limited_since <= i.account_changed_at
            {
                // Only a limit hit BEFORE the switch. A lane limited on the new
                // account gets a later `since` and waits for its own reset, so a
                // switch to an account that is also limited cannot loop.
                Some(("account_changed", format!("account:{}", i.account_changed_at)))
            } else {
                lifted
            }
        }
        None => match i.api_error {
            Some(kind)
                if api_error_is_retryable(kind)
                    && i.api_error_since > 0
                    && i.now - i.api_error_since >= AUTO_RESUME_API_IDLE_S =>
            {
                Some(("api_error", format!("api:{}", i.api_error_since)))
            }
            None if i.agents_over_at > 0 => {
                Some(("agents_reset", format!("agents:{}", i.agents_over_at)))
            }
            _ => None,
        },
    };
    let Some((reason, key)) = candidate else {
        return AutoResume::Nothing;
    };
    if i.last_key == key {
        return AutoResume::Nothing;
    }
    if !i.enabled {
        return AutoResume::Hold { reason, key, why: "disabled" };
    }
    if !i.idle {
        return AutoResume::Hold { reason, key, why: "lane_busy" };
    }
    if reason == "api_error"
        && i.now - i.api_window_start < AUTO_RESUME_API_WINDOW_S
        && i.api_count >= AUTO_RESUME_API_MAX
    {
        return AutoResume::Hold { reason, key, why: "api_retry_cap" };
    }
    AutoResume::Send { reason, key }
}

/// The identity of the signed-in Claude account from `~/.claude.json`.
/// Account AND organization: the provider's banner fires on either ("signed-in
/// claude.ai account or organization changed on this machine").
pub(crate) fn claude_account_fingerprint(claude_json: &Value) -> Option<String> {
    let acct = claude_json.pointer("/oauthAccount/accountUuid").and_then(Value::as_str)?;
    let org = claude_json
        .pointer("/oauthAccount/organizationUuid")
        .and_then(Value::as_str)
        .unwrap_or("");
    (!acct.is_empty()).then(|| format!("{acct}/{org}"))
}

/// Fold one reading into the persisted (fingerprint, changed_at). A first
/// reading records without calling it a change, and a missing reading (logged
/// out, file mid-write) keeps the old one: neither is a switch to resume on.
pub(crate) fn next_account_state(
    prev_fp: &str,
    prev_changed_at: i64,
    current: Option<&str>,
    now: i64,
) -> (String, i64, bool) {
    match current {
        Some(cur) if !prev_fp.is_empty() && cur != prev_fp => (cur.to_string(), now, true),
        Some(cur) => (cur.to_string(), prev_changed_at, false),
        None => (prev_fp.to_string(), prev_changed_at, false),
    }
}

/// When the machine's Claude account last changed, observed from
/// `~/.claude.json` and persisted in `~/.amux/claude-account-seen.json` so a
/// server restart neither loses a change nor invents one. The file is only
/// parsed when its mtime moves; it can be megabytes.
///
/// WHY the file and not the "Remote Control disconnected ... signed-in claude.ai
/// account or organization changed" banner: the banner lands on EVERY pane at
/// once and stays in scrollback, so it cannot say which switch it was, and a
/// pane-text trigger re-fires after the lane is limited again on the new
/// account. The file carries the account's identity.
pub(crate) fn observe_claude_account_change(now: i64) -> i64 {
    use std::sync::{Mutex, OnceLock};
    static SEEN_MTIME: OnceLock<Mutex<Option<std::time::SystemTime>>> = OnceLock::new();
    let state_path = home().join("claude-account-seen.json");
    let saved: Value = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    let prev_fp = saved["fingerprint"].as_str().unwrap_or("").to_string();
    let prev_changed_at = saved["changed_at"].as_i64().unwrap_or(0);
    let src = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".claude.json");
    let mtime = std::fs::metadata(&src).and_then(|m| m.modified()).ok();
    {
        let mut g = SEEN_MTIME.get_or_init(|| Mutex::new(None)).lock().unwrap();
        if mtime.is_some() && *g == mtime && !prev_fp.is_empty() {
            return prev_changed_at;
        }
        *g = mtime;
    }
    let current = std::fs::read_to_string(&src)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| claude_account_fingerprint(&v));
    let (fp, changed_at, changed) =
        next_account_state(&prev_fp, prev_changed_at, current.as_deref(), now);
    if fp != prev_fp {
        let body = json!({"fingerprint": fp, "changed_at": changed_at});
        let tmp = state_path.with_extension("json.tmp");
        if std::fs::write(&tmp, body.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, &state_path);
        }
    }
    if changed {
        tracing::warn!(target: "amux::usage_reset", verdict = "claude_account_changed",
            changed_at, "the machine's signed-in Claude account changed; lanes limited before now may resume");
    }
    changed_at
}

/// Is this pane sitting on Claude Code's RESUME-MODE selector?
///
/// ```text
/// This session is 2d old and 725.5k tokens.
/// Resuming the full session will consume a substantial portion of your
/// usage limits. We recommend resuming from a summary.
/// ❯ 1. Resume from summary (recommended)
///   2. Resume full session as-is
///   3. Don't ask me again
/// ```
///
/// Shown by `claude --resume` on old/large sessions — which is every lane after
/// a machine reboot (the 2026-08-19 panic restart parked a third of the fleet
/// on this exact selector). Like the rate-limit menu it is INFRASTRUCTURE, not
/// a question anyone needs to weigh per-occurrence: The owner set the policy once
/// (2026-08-19, "resume from summary; it should work across different models").
///
/// Matched on the two numbered option LINES (line-anchored, optional highlight
/// pointer) plus the third option's text, never on the header sentence — the
/// header carries the session's age and token count, which vary per lane and
/// per model, and matching prose is how the credit-banner scrape false-flagged
/// lanes that were merely CODING the strings (2026-08-16). Line-anchored
/// `1.`/`2.` shapes do not appear when this source file itself is on screen
/// (quoted strings carry a leading `"`).
pub(crate) fn is_resume_mode_prompt(raw: &str) -> bool {
    let clean = strip_ansi(raw).to_lowercase().replace('\u{2019}', "'");
    let opt1 = cached_re!(r"(?m)^\s*(?:[\u{276f}>]\s*)?1\.\s+resume from summary");
    let opt2 = cached_re!(r"(?m)^\s*(?:[\u{276f}>]\s*)?2\.\s+resume full session");
    opt1.is_match(&clean) && opt2.is_match(&clean) && clean.contains("don't ask me again")
}

/// The policy for the resume-mode selector (ethos D2, same shape as
/// `rate_limit_action`).
///
/// `summary` (default) presses the digit 1 — "Resume from summary". `off`
/// leaves the selector for a human, and the sweep then stamps it
/// input-required like any other picker. The digit, NOT Enter: Enter selects
/// whatever happens to be highlighted, and a stray Down before the answer
/// lands would silently pick "Resume full session" (burns the usage limits
/// this prompt exists to protect) or "Don't ask me again" (a persistent
/// config change amux must never make by accident — ethos rule 8).
///
/// SCOPE (owner, 2026-08-19): this menu and the rate-limit menu are the ONLY
/// prompts amux auto-answers (yolo's own permission flags aside). Do not
/// generalize this mechanism to other selectors. Third and last addition,
/// by owner request 2026-12-09: the account-switch dialog
/// (`account_switch_action`), which amux's own login rotator causes.
pub(crate) fn resume_mode_action() -> String {
    crate::environment::process("AMUX_RESUME_MODE_ACTION")
        .map(|v| v.trim().to_lowercase())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "summary".into())
}

/// The key and name of the answer. A worker amux itself stopped for being idle
/// resumes in full: left running it would have kept its whole context, and the
/// provider cache has expired either way, so a summary would only lose detail.
/// An owner who set AMUX_RESUME_MODE_ACTION keeps that answer everywhere.
pub(super) fn resume_mode_answer(name: &str) -> (&'static str, &'static str) {
    let set = crate::environment::process("AMUX_RESUME_MODE_ACTION").is_some_and(|v| !v.trim().is_empty());
    if !set && load_meta(name).get("resumed_from_idle_stop") == Some(&json!(true)) {
        ("2", "resume-full")
    } else {
        ("1", "resume-from-summary")
    }
}

/// The policy for Claude Code's "This session belongs to another account"
/// dialog (ethos D2, owner request 2026-12-09, AF-1747): `continue` (default)
/// picks "Continue, and don't ask again for A → B", `copy` picks "Copy to B and
/// continue", `off` (or any unrecognised value) leaves it for a human.
///
/// Default on because the rotator (`scripts/claude-rotate.py`) is
/// owner-enabled and its premise is that a login switch disrupts nothing;
/// without an answer every switch froze every worker started under the old
/// account, behind a menu whose highlighted default is Exit.
pub(crate) fn account_switch_action() -> crate::api::account_switch::Action {
    crate::api::account_switch::Action::parse(
        crate::environment::process("AMUX_ACCOUNT_SWITCH_ACTION").as_deref(),
    )
}

/// Answer the account-switch dialog if `pane` shows it. None: not on screen.
/// Some(true): answered and gone. Some(false): present and left (policy off,
/// no safe step, or still up after the answer).
///
/// Navigation reads the frame before EVERY key (`account_switch::next_step`),
/// so a reordered menu moves the highlight to the named option, and Enter is
/// pressed only when the re-read frame shows that option highlighted. Takes
/// no lock: callers either hold the lane's send lock or, like the rate-limit
/// answer, run before taking it. `state` None (the held-draft watcher has
/// none) skips the session event; the log verdict is written either way.
pub(crate) async fn answer_account_switch_prompt(
    state: Option<&AppState>,
    name: &str,
    pane: &str,
    detected_by: &str,
) -> Option<bool> {
    use crate::api::account_switch::{parse, next_step, Action, Step};
    let first = parse(pane)?;
    let action = account_switch_action();
    let (from, to) = (first.from.clone(), first.to.clone());
    if action == Action::Off {
        // Once an hour per lane and pair, so a parked lane does not flood.
        static LEFT: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, i64>>> =
            std::sync::OnceLock::new();
        let key = format!("{name}\u{0}{from}\u{0}{to}");
        let mut seen = LEFT.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        if seen.get(&key).is_none_or(|t| now_i64() - t >= 3600) {
            seen.insert(key, now_i64());
            tracing::warn!(worker = %name, %from, %to, action = "off", detected_by, measured = true,
                n_considered = 1, verdict = "claude_account_switch_left",
                "Claude Code's account-switch dialog is up and AMUX_ACCOUNT_SWITCH_ACTION=off; left for a human");
        }
        return Some(false);
    }
    let mut cur = first;
    let mut keys: Vec<&'static str> = Vec::new();
    let mut entered = false;
    let mut stopped: Option<&'static str> = None;
    // Two stages (menu, then confirmation), each at most a handful of moves.
    for _ in 0..12 {
        let key = match next_step(&cur, action) {
            Step::Leave(why) => {
                stopped = Some(why);
                break;
            }
            Step::Key(k) => k,
            Step::Enter => "Enter",
        };
        let (ok, msg) = send_keys_op(name, key).await;
        if !ok {
            tracing::warn!(worker = %name, key, detail = %msg, measured = true, n_considered = 1,
                verdict = "claude_account_switch_key_failed", "could not press a key on the account-switch dialog");
            stopped = Some("key_failed");
            break;
        }
        keys.push(key);
        entered |= key == "Enter";
        sleep_ms(if key == "Enter" { 600 } else { 250 }).await;
        match parse(&tmux_capture_live_frame(name).await) {
            Some(p) => cur = p,
            None => break,
        }
    }
    let still_up = parse(&tmux_capture_live_frame(name).await).is_some();
    let answered = entered && !still_up;
    let verdict = if answered { "claude_account_switch_answered" } else { "claude_account_switch_unresolved" };
    tracing::warn!(worker = %name, %from, %to, action = action.as_str(), keys = %keys.join(","),
        stopped = stopped.unwrap_or(""), still_up, detected_by, measured = true, n_considered = 1, verdict,
        "Claude Code's account-switch dialog (D2: amux answers it per AMUX_ACCOUNT_SWITCH_ACTION)");
    let Some(state) = state else {
        return Some(answered);
    };
    emit_event(
        state,
        name,
        "session.account_switch_answered",
        Some(json!({"from": from, "to": to, "action": action.as_str(), "keys": keys,
            "answered": answered, "still_up": still_up, "stopped": stopped, "detected_by": detected_by})),
        None,
        "status",
    )
    .await;
    Some(answered)
}

/// A transient 5xx / Overloaded API-error banner sitting at the TAIL of the pane
/// — the lane is currently STUCK on it (a retry would help), not merely that a
/// 529 happened earlier and the lane moved on. Anchored on the marker line
/// (`API Error: 5xx`) and tail-only (last ~8 non-empty lines), so a lane that
/// recovered and produced newer output does not read as errored. The owner
/// 2026-08-18: capture this as its own status (tested on @backend, which had a
/// 529 Overloaded and read as `idle`).
pub(crate) fn has_current_api_error(raw_output: &str) -> bool {
    if raw_output.is_empty() {
        return false;
    }
    let clean = strip_ansi(raw_output);
    let lines: Vec<&str> = clean.lines().filter(|l| !l.trim().is_empty()).collect();
    let n = lines.len();
    let re = cached_re!(r"(?i)^(?:[\x{23fa}\x{25cf}\x{2022}]\s*)?API Error:\s*5\d\d\b");
    lines[n.saturating_sub(8)..]
        .iter()
        .any(|l| re.is_match(l.trim()))
}

/// A spinner frame whose glyph is OUTSIDE the dingbat/braille ranges
/// (AMUX-3426). Claude Code's spinner cycles through ·✢✶✻✽* — the plain
/// middle-dot and asterisk phases are ordinary characters, so a capture
/// landing on one of them read a GENERATING turn as idle. The live specimen:
/// proseware, 21m48s into a turn, frame `· Befuddling… (21m 48s · ↓ 15.0k
/// tokens)`, with the bar's esc-to-interrupt rightly discounted for its
/// agents hint (AMUX-2959) — so nothing was left to say active, the ❯
/// fallback said idle, and the idle->active contradiction rule (whose
/// evidence is THIS detector) could never fire. Recognise the frame by its
/// SHAPE, not its glyph: a verb ending in … plus the elapsed-time
/// parenthetical only the spinner line carries. A prose bullet quoting an
/// ellipsis has no `(21m 48s` suffix.
pub(super) fn is_plain_spinner_line(s: &str) -> bool {
    let Some(first) = s.chars().next() else {
        return false;
    };
    (first == '\u{b7}' || first == '*')
        && s.contains('\u{2026}')
        && cached_re!(r"\((\d+h )?(\d+m )?\d+s\b").is_match(s)
}

/// The class-kill half of AMUX-3426: when the ❯ fallback is about to say
/// idle, a spinner-SHAPED line (… + elapsed-time suffix, symbol first char)
/// that none of the glyph rules classified means a spinner variant this
/// parser does not know. Say so ONCE per glyph — the next variant announces
/// itself in the log instead of costing another screenshot investigation.
pub(super) fn warn_once_on_unrecognized_spinner(lines: &[&str]) {
    use std::sync::Mutex;
    static SEEN: Mutex<Option<std::collections::BTreeSet<char>>> = Mutex::new(None);
    let timer_re = cached_re!(r"\((\d+h )?(\d+m )?\d+s\b");
    let n = lines.len();
    for l in lines[n.saturating_sub(30)..].iter() {
        let s = l.trim();
        if !s.contains('\u{2026}')
            || is_prompt_line(s)
            || is_plain_spinner_line(s)
            || !timer_re.is_match(s)
        {
            continue;
        }
        let Some(c) = s.chars().next() else { continue };
        if c.is_alphanumeric()
            || ('\u{2700}'..='\u{27bf}').contains(&c)
            || ('\u{2800}'..='\u{28ff}').contains(&c)
        {
            continue;
        }
        let mut g = SEEN.lock().unwrap_or_else(|p| p.into_inner());
        let set = g.get_or_insert_with(Default::default);
        if set.insert(c) {
            tracing::warn!(
                "unrecognized spinner glyph U+{:04X} on a generating-shaped line ({:?}) — \
                 detect_claude_status reads this frame as idle; teach the glyph to the \
                 spinner rules (AMUX-3426 class)",
                c as u32,
                s.chars().take(48).collect::<String>()
            );
        }
    }
}

/// Is a picker footer ("Enter to select ... Esc to cancel") the live bottom of
/// the frame? True when every line after it is chrome: a rule line, a bare
/// prompt, or the status bar (mode, shells, agents, "esc to interrupt").
pub(super) fn picker_footer_is_live(lines: &[&str]) -> bool {
    let Some(footer) = lines.iter().rposition(|l| {
        let ll = l.to_lowercase();
        ll.contains("enter to select") && ll.contains("esc to cancel")
    }) else {
        return false;
    };
    lines[footer + 1..].iter().all(|l| {
        let t = l.trim();
        let tl = t.to_lowercase();
        t.starts_with('\u{2500}')
            || matches!(t, "\u{276f}" | "\u{203a}")
            || t.contains("\u{23f5}\u{23f5}")
            || tl.contains("bypass permissions")
            || tl.contains("plan mode")
            || tl.contains("esc to interrupt")
    })
}

/// The part of a capture that belongs to the newest Claude Code session: from
/// the line holding its last start banner on, or all of it when no banner is
/// in view. A dialog ABOVE that banner belongs to a session that exited.
///
/// GitHub #502: a worker stopped at an unanswered permission dialog and a new
/// session started in the same pane. The old "❯ 1. Yes / 2. No" sat 3 to 9
/// lines into the scrollback the captures read, so the new idle session read
/// as "waiting" and every boot prompt and owner send was held as "session at a
/// selector" until someone cleared the pane's history (12 of 12 held boots).
pub(crate) fn since_last_start_banner(clean: &str) -> &str {
    match clean.rfind("Claude Code v") {
        Some(i) => &clean[clean[..i].rfind('\n').map_or(0, |n| n + 1)..],
        None => clean,
    }
}

pub(crate) fn detect_claude_status(raw_output: &str) -> String {
    if raw_output.is_empty() {
        return String::new();
    }
    // Claude Code's account-switch dialog (AF-1747) highlights its row with
    // the composer's own glyph, so the prompt scan below read a lane parked
    // on it as idle, and a delivery typed into it picked the default, Exit.
    // A lane on that dialog is waiting for an answer.
    if crate::api::account_switch::parse(raw_output).is_some() {
        return "waiting".into();
    }
    let clean = strip_ansi(raw_output);
    let clean = since_last_start_banner(&clean).to_string();
    let lines: Vec<&str> = clean.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return String::new();
    }
    let n = lines.len();
    let current_start = lines
        .iter()
        .rposition(|line| matches!(line.trim(), "❯" | "›") || line.contains("Type your message"))
        .unwrap_or(0);
    let current_lines = &lines[current_start..];
    let current = current_lines.join("\n");
    // Codex keeps an apparently empty prompt shell on screen while a command
    // continues in its background terminal. Its provider-owned active row is
    // already parsed structurally by the adapter (including adjacency to the
    // newest prompt); reuse it so quoted prose cannot become activity.
    let codex_state = crate::backend::adapter::codex_pane_generation_state(&clean);
    if codex_state == Some(true) {
        return "active".into();
    }
    let reading_re = cached_re!(r"^Reading \d+ file");
    // A LIVE picker blocks the main turn even while background agents run
    // (gs-3-bucket-objects, 2026-09-24): its footer sits ABOVE the prompt,
    // and the agents' "esc to interrupt" would otherwise read as active. It
    // is live only when nothing but chrome follows the footer. A picker
    // QUOTED in output is followed by more output ("⏺ Finished normally."),
    // which a whole-frame scan for the footer could not tell apart
    // (status_chaos_tests::current_questions_survive_but_quoted_questions_do_not).
    if picker_footer_is_live(&lines) {
        return "waiting".into();
    }
    // Claude Code yields the main composer while background agents continue,
    // so every ordinary main-turn signal looks idle. This provider-owned row
    // is the positive lifecycle statement; share its exact parser with the
    // adapter rather than maintaining a second spelling here (ATE-45).
    if crate::backend::adapter::claude_background_agents_working(&clean) {
        return "active".into();
    }
    // 0. Active spinner, wide window.
    // Codex's own footer says it is idle, so glyph guesses below must not
    // overrule it: Codex 0.163 draws its welcome logo in braille, and a line
    // starting with a braille character reads as a spinner. Every freshly
    // started Codex worker was "active" until its logo scrolled away, and its
    // start prompt waited out the 10 minute steering deadline (amux Cloud
    // e2e, 2026-10-18).
    let glyph_lines = if codex_state == Some(false) { &lines[n..] } else { &lines[n.saturating_sub(30)..] };
    for l in glyph_lines.iter().rev() {
        let s = l.trim();
        if is_prompt_line(s) {
            continue;
        }
        if let Some(c) = s.chars().next() {
            if ('\u{2700}'..='\u{27bf}').contains(&c) && s.contains('\u{2026}') {
                return "active".into();
            }
            // GEMINI/CODEX spin with BRAILLE glyphs (U+2800-28FF), not the
            // dingbat range above — found live 2026-08-11 (AMUX-2913): a
            // gemini tool turn (`⠙ Thinking... (esc to cancel, 9s)`) read as
            // not-active for its entire run, and a stale picker stamp showed
            // through as `waiting` while the lane was demonstrably working.
            // A line STARTING with a braille char is spinner chrome; prose
            // does not start mid-word with braille.
            if ('\u{2800}'..='\u{28ff}').contains(&c) {
                return "active".into();
            }
        }
        // The ·/* spinner phases — ordinary chars, matched by SHAPE (AMUX-3426).
        if is_plain_spinner_line(s) {
            return "active".into();
        }
        if s.starts_with("Running\u{2026}") || reading_re.is_match(s) {
            return "active".into();
        }
    }
    // 1. Status bar in the bottom 3 lines.
    let mut status_bar = String::new();
    for l in lines[n.saturating_sub(3)..].iter().rev() {
        let ls = l.trim();
        let lsl = ls.to_lowercase();
        if ls.contains("\u{23f5}\u{23f5}")
            || lsl.contains("bypass permissions")
            || lsl.contains("plan mode")
        {
            status_bar = lsl;
            break;
        }
    }
    if status_bar.is_empty() {
        if current.contains("Resume from summary") && current.contains("Resume full session") {
            return "waiting".into();
        }
        for l in &lines[n.saturating_sub(5)..] {
            if l.to_lowercase().contains("esc to interrupt") {
                return "active".into();
            }
        }
    } else {
        // The agent-count badge also remains after agents finish. Only the
        // live interrupt footer or structured background-work row is activity.
        if status_bar.contains("esc to interrupt") {
            return "active".into();
        }
    }
    // 2. Bottom-up scan of the last 12 lines.
    let completed_re = cached_re!(r" for \d+\s*[hms]\b");
    for l in current_lines[current_lines.len().saturating_sub(12)..]
        .iter()
        .rev()
    {
        let s = l.trim();
        let sl = s.to_lowercase();
        if let Some(c) = s.chars().next() {
            if ('\u{2700}'..='\u{27bf}').contains(&c)
                && s.contains('\u{2026}')
                && !is_prompt_line(s)
            {
                return "active".into();
            }
            if ('\u{2700}'..='\u{27bf}').contains(&c)
                && !s.contains('\u{2026}')
                && completed_re.is_match(s)
                && !is_prompt_line(s)
            {
                return "idle".into();
            }
        }
        if s.starts_with("Running\u{2026}") || reading_re.is_match(s) {
            return "active".into();
        }
        // Waiting: selector cursor / numbered options with a footer hint.
        if (sl.contains("do you want") || sl.contains("would you like"))
            && (current.contains("\u{276f} 1.") || current.contains("1. Yes"))
        {
            return "waiting".into();
        }
        if sl.contains("esc to cancel")
            && (current.contains("\u{276f} 1.") || sl.contains("enter to select"))
        {
            return "waiting".into();
        }
    }
    if current.contains("\u{276f} 1.") || (current.contains("\u{2502} \u{276f} 1.")) {
        return "waiting".into();
    }
    if crate::backend::adapter::provider_picker_reason(&current, "codex").is_some() {
        return "waiting".into();
    }
    // GEMINI's picker cursor is `●` (U+25CF) inside a `│`-bordered box —
    // third provider, third selector spelling, found on the same day as the
    // codex one. The border char on the cursor's own line is the chrome
    // anchor prose cannot fake (same trick as the `│ ❯ 1.` claude form).
    //
    // Gemini can retain its boxed composer placeholder beneath a live picker.
    // A newer bare Claude/Codex prompt, however, closes a quoted historical
    // picker. Reading that old box as current blocks automatic steering.
    if let Some(picker) = lines
        .iter()
        .rposition(|line| line.contains("\u{2502} \u{25cf} 1."))
    {
        let newer_prompt = lines[picker + 1..]
            .iter()
            .any(|line| matches!(line.trim(), "❯" | "›"));
        if !newer_prompt {
            return "waiting".into();
        }
        tracing::debug!(target: "amux::steering", verdict = "stale_picker_ignored",
            "historical boxed picker precedes the current empty composer");
    }
    let raw_lines: Vec<&str> = raw_output
        .lines()
        .filter(|l| !strip_ansi(l).trim().is_empty())
        .collect();
    let stripped: Vec<String> = raw_lines.iter().map(|l| strip_ansi(l)).collect();
    if gemini_composer_state(&raw_lines, &stripped).is_some() {
        // Gemini's box is drawn whether or not a turn runs; its own status
        // rows above the box say which (GitHub #507).
        if gemini_turn_marker(&stripped).is_some() {
            return "active".into();
        }
        return "idle".into();
    }
    // OpenCode draws its composer too, and — like gemini — with NO ❯/› glyph,
    // so without this the function falls to the empty-string return and
    // `pane_is_at_boundary` reads an idle opencode lane as NOT at boundary:
    // the boot gate never clears (every send queues "waiting for fresh boot
    // readiness" forever) and the steer sweep refuses the queued row with
    // `boundary_refused_unknown_state` (agent_state unknown, authority
    // inferred). Measured live 2026-10-16 on a server-started worker,
    // opencode 2.0.30.
    if opencode_composer_state(&stripped).is_some() {
        return "idle".into();
    }
    if clean.contains('\u{276f}') {
        // About to settle on idle: if a generating-shaped line sits in frame
        // unclassified, that is the next AMUX-3426 — make it self-announce.
        warn_once_on_unrecognized_spinner(&lines);
        return "idle".into();
    }
    String::new()
}

/// Is the lane mid-turn according to its STATUS BAR — the only place that
/// string is a status rather than a word?
///
/// py:25650 tests `"esc to interrupt" in tmux_capture(name, 12)`, i.e. a
/// substring match over the whole pane. That is a content-dependent, permanent
/// self-block, and it cost amux-rust four hours on 2026-08-09: the lane was
/// genuinely idle (composer empty, status bar `⏵⏵ bypass permissions on
/// (shift+tab to cycle) · ← 2 agents`, self-report `idle`), but lines 26-27 of
/// its own pane were prose it had just written ABOUT the string —
/// `Workers with "bypass permissions on" + "esc to interrupt" on the status bar
/// were misdetected as IDLE`. Every steering delivery therefore refused with
/// "session started generating", the tick took one row per lane oldest-first
/// and stopped, and 10 messages sat queued for up to 229 minutes. The lane most
/// likely to hit this is the one working on the terminal-scraping code, which
/// is exactly the lane it hit.
///
/// So: look only at the bottom 3 non-blank lines. That also fixes the inverse
/// "esc to interrupt" on the STATUS BAR means the lane is generating — unless
/// the prompt ❯ is also visible, which means idle with background agents.
///
/// This is a scraper reading a rendered UI, so it is D1 debt either way — the
/// durable answer is the lane's own reported state, which `steer_lane_at_boundary`
/// already prefers. This narrows the fallback's blast radius; it does not make
/// the fallback good.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum IdleHookFrame {
    Selector,
    Active,
    Idle,
}

// A hook controls queue admission; this fresh frame controls destructive keys.
pub(super) fn idle_hook_frame(raw: &str) -> IdleHookFrame {
    if detect_claude_status(raw) == "waiting" {
        IdleHookFrame::Selector
    } else if pane_bar_says_generating(raw) {
        IdleHookFrame::Active
    } else {
        IdleHookFrame::Idle
    }
}

pub(crate) fn pane_bar_says_generating(raw_output: &str) -> bool {
    let clean = strip_ansi(raw_output);
    let nonblank: Vec<&str> = clean.lines().filter(|l| !l.trim().is_empty()).collect();
    // `esc interrupt` (no "to") is opencode's in-flight footer; measured
    // 2026-10-16 on 2.0.29/2.0.30. Claude/codex print `esc to interrupt`
    // (which does not contain this string) and gemini `esc to cancel`, so the
    // opencode spelling is a safe positive marker rather than a loose one.
    let has_esc = nonblank
        .iter()
        .rev()
        .take(3)
        .any(|l| {
            let ll = l.to_lowercase();
            ll.contains("esc to interrupt") || ll.contains("esc interrupt")
        });
    // AN EMPTY COMPOSER DOES NOT MAKE IT IDLE. A peer's in-flight edit added a
    // `prompt_visible` exception on the theory that "empty ❯ + esc to interrupt
    // = idle with background agents". Measured against a lane provably mid-turn
    // (a 3000-word essay streaming), the frame is:
    //
    //   '  In medical science, twenty-three holds particular significance…'
    //   '────────────────────────────────────────────────────────────────'
    //   '❯\u{a0}'
    //   '────────────────────────────────────────────────────────────────'
    //   '  ⏵⏵ bypass permissions on (shift+tab to cycle) · esc to interrupt · ← 2 agents'
    //
    // i.e. Claude Code ALWAYS draws its composer, empty, while generating — so
    // the exception describes the generating case, not the idle one. (The edit
    // also did not match its own fixture: `ends_with('❯')` is false for `❯\u{a0}`,
    // so its own test failed.)
    //
    // The ambiguous case it was reaching for is real — a lane can be idle while
    // background agents run — and it is settled by the SELF-REPORT, not the
    // pane: `steer_decide` reads the report first and only falls back here for
    // a hookless lane. For that fallback the asymmetry decides it. Reading an
    // ambiguous frame as BUSY costs at most `AMUX_STEER_MAX_AGE_S`, after which
    // the message is delivered anyway; reading it as IDLE types into a live turn,
    // which is the regression 336097d exists to prevent. So: fail closed.
    has_esc || claude_spinner_live(&nonblank)
}

/// Claude Code 2.1.30x no longer prints "esc to interrupt" anywhere: its footer
/// is `⏵⏵ bypass permissions on (shift+tab to cycle) · ← 5 agents` whether or
/// not a turn is running. The live turn is the spinner row above the composer,
/// `✶ Calculating… (1m 31s · ↓ 837 tokens)`, or a tool row
/// `⎿  Running… (12s · timeout 5m)`: a verb, an ellipsis, then an elapsed time
/// in parentheses. Finished rows (`✻ Worked for 11s · done 9:09 AM`) and an idle
/// main turn waiting on agents (`✻ Waiting for 2 background agents to finish`)
/// have no ellipsis-then-elapsed. Without this every live frame read as not
/// generating, so the re-check before the leading Escape always passed and the
/// Escape rejected tool calls mid-turn (mixpeek-cicd 2026-10-19T14:07:41Z,
/// mixpeek-frustrations 2026-10-18T13:12:23Z).
pub(super) fn claude_spinner_live(nonblank: &[&str]) -> bool {
    let re = cached_re!(r"^\S\s+[^()\n]{1,40}\u{2026}\s+\(\d+[hms]");
    nonblank
        .iter()
        .rev()
        .take(8)
        .any(|l| re.is_match(l.trim_start().trim_start_matches('\u{23bf}').trim_start_matches(['\u{a0}', ' '])) || re.is_match(l.trim()))
}

/// py:18676 _clean_gemini_frame — keep only the LAST instance of each chrome
/// line class.
pub(super) fn clean_gemini_frame(text: &str) -> String {
    let patterns = [
        r"^\s*workspace \(/directory\)",
        r"^\s*/model\s*$",
        r"no sandbox",
        r"^\s*Auto\s*$",
        r"^\s*YOLO Ctrl\+Y",
        r"^\s*\? for shortcuts",
        r"^\s*\d+ GEMINI\.md file",
    ];
    let lines: Vec<&str> = text.split('\n').collect();
    let plain: Vec<String> = lines.iter().map(|l| strip_ansi(l)).collect();
    let mut keep = vec![true; lines.len()];
    for p in patterns {
        let re = regex::Regex::new(p).unwrap();
        let idxs: Vec<usize> = plain
            .iter()
            .enumerate()
            .filter(|(_, pl)| re.is_match(pl))
            .map(|(i, _)| i)
            .collect();
        for i in idxs.iter().take(idxs.len().saturating_sub(1)) {
            keep[*i] = false;
        }
    }
    lines
        .iter()
        .enumerate()
        .filter(|(i, _)| keep[*i])
        .map(|(_, l)| *l)
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Claude-project JSONL plumbing (py:20535 _project_name, py:8166
// _iter_jsonl_tail, py:5483-5661 jsonl path resolution).
// ---------------------------------------------------------------------------

/// Claude's project-dir encoding: EVERY non-alphanumeric char becomes '-'.
/// The readable end of `name`'s conversation with `provider`.
pub(crate) fn readable_conversation(name: &str, provider: &str, budget: usize) -> Result<String, &'static str> {
    transcript_history::snapshot(name, provider, budget).map(|p| strip_ansi(&p.text))
}

pub(crate) fn project_name(work_dir: &str) -> String {
    let resolved = expanduser(work_dir)
        .canonicalize()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| expanduser(work_dir).to_string_lossy().into_owned());
    resolved
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Parsed entries from the tail of a JSONL file (bounded read).
pub(crate) fn iter_jsonl_tail(path: &Path, max_bytes: u64) -> Vec<Value> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return vec![];
    };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    if size > max_bytes && f.seek(SeekFrom::Start(size - max_bytes)).is_err() {
        return vec![];
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return vec![];
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    if size > max_bytes {
        lines.next(); // discard partial first line
    }
    lines
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

/// The `--resume`/`--name` flags for a claude launch (AMUX-2612).
///
/// Pure so the decision is testable: the branch it came from needs a session
/// env, a meta file and a transcript on disk to reach, which is why the
/// original defect had no test that could fail on it.
///
/// **`--name` rides along with `--resume`.** Dropping it was not a python port
/// regression — python's `session_flag` was either/or too — but it leaves a
/// renamed session's harness pinned to the name it was BORN with, forever,
/// because every subsequent start takes the resume branch. Live specimen:
/// session `amux` resumes conv 1dd2cd21, whose transcript carries
/// `customTitle: 'amux-rust'` on all 923 name records out to line 20748 — the
/// name it had before the rename. The rename cascade migrates env, meta, tmux
/// and every DB reference; the one thing it cannot reach is the running
/// harness's own idea of its name, and this is where that converges.
///
/// Measured, not assumed: `claude -p --resume <id> --name X` exits 0, does NOT
/// fork a new conversation, and APPENDS a fresh `customTitle: X` record to the
/// existing transcript. Line 0 keeps the original name for the life of the
/// file, which is why the reader half ([`transcript_display_name`]) must take
/// the LAST record and not the first — either half alone is inert.
pub(super) fn claude_session_flag(name: &str, conv_id: &str, resumable: bool) -> String {
    if resumable && !conv_id.is_empty() {
        format!("--resume {conv_id} --name {}", sh_quote(name))
    } else {
        format!("--name {}", sh_quote(name))
    }
}

/// Shell lines that take the owner's git and GitHub credentials away from a
/// worker of a server that is not the primary (a demo or private server, whose
/// AMUX_HOME is not ~/.amux). `None` for the primary server, or when the server
/// sets AMUX_WORKER_GIT_CREDENTIALS=1.
///
/// 2026-11-02: a demo worker found ~/Dev/amux and pushed a branch to the public
/// repo with the owner's gh login and ssh-agent. This stops accidents only: the
/// keychain and any key file stay readable to the same macOS user.
pub(super) fn private_server_git_rc(amux_home: &Path, user_claude_home: &Path) -> Option<String> {
    if crate::environment::process("AMUX_WORKER_GIT_CREDENTIALS").as_deref() == Some("1") {
        return None;
    }
    let primary = user_claude_home.parent()?.join(".amux");
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if canon(amux_home) == canon(&primary) {
        return None;
    }
    let dir = amux_home.join("worker-git");
    let config = dir.join("gitconfig");
    let gh = dir.join("gh");
    std::fs::create_dir_all(&gh).ok()?;
    // An empty credential.helper resets every helper a lower config named.
    std::fs::write(
        &config,
        "[user]\n\tname = amux demo worker\n\temail = demo-worker@amux.invalid\n[credential]\n\thelper =\n",
    )
    .ok()?;
    let q = |p: &Path| sh_quote(&p.to_string_lossy());
    Some(format!(
        "export GIT_CONFIG_GLOBAL={} GIT_CONFIG_NOSYSTEM=1 GH_CONFIG_DIR={} GIT_TERMINAL_PROMPT=0 \
         GIT_SSH_COMMAND='ssh -F /dev/null -o IdentitiesOnly=yes -o IdentityFile=/dev/null -o BatchMode=yes'; \
         unset GH_TOKEN GITHUB_TOKEN GH_ENTERPRISE_TOKEN SSH_AUTH_SOCK GIT_ASKPASS SSH_ASKPASS; ",
        q(&config),
        q(&gh)
    ))
}

#[cfg(test)]
pub(super) mod private_server_git_tests {
    use super::private_server_git_rc;

    #[test]
    fn only_a_non_primary_server_scrubs_its_workers_git_credentials() {
        let user = tempfile::tempdir().unwrap();
        let primary = user.path().join(".amux");
        std::fs::create_dir_all(&primary).unwrap();
        let claude = user.path().join(".claude");
        assert_eq!(private_server_git_rc(&primary, &claude), None);

        let demo = tempfile::tempdir().unwrap();
        let rc = private_server_git_rc(demo.path(), &claude).expect("a demo server scrubs");
        for needle in ["GIT_CONFIG_GLOBAL=", "GIT_CONFIG_NOSYSTEM=1", "GH_CONFIG_DIR=",
            "GIT_TERMINAL_PROMPT=0", "IdentityFile=/dev/null", "unset GH_TOKEN GITHUB_TOKEN",
            "SSH_AUTH_SOCK"] {
            assert!(rc.contains(needle), "{needle} missing from {rc}");
        }
        let cfg = std::fs::read_to_string(demo.path().join("worker-git/gitconfig")).unwrap();
        assert!(cfg.contains("helper =\n"), "{cfg}");
        assert!(!cfg.contains("osxkeychain") && !cfg.contains("gh auth"), "{cfg}");
    }
}

/// Can Claude resume this conversation when launched in `work_dir`?
///
/// Claude files a transcript under the directory it STARTED in and keeps it
/// there; `--resume <id>` finds it from any directory (checked on 2.1.351,
/// `-p` and interactive). Looking only under the new directory's project
/// called it missing, so changing a worker's directory started it with an
/// empty conversation (niche-channels, 2026-12-17).
pub(super) fn resumable_conversation(name: &str, projects: &Path, work_dir: &str, conv_id: &str) -> bool {
    let file = format!("{conv_id}.jsonl");
    if projects.join(project_name(work_dir)).join(&file).is_file() {
        return true;
    }
    let Some(found) = find_conversation_jsonl(projects, conv_id) else {
        return false;
    };
    tracing::info!(session = name, conv_id, transcript = %found.display(), work_dir, measured = true,
        n_considered = 1, verdict = "conversation_resumed_across_directories",
        "the worker's directory changed; its conversation is resumed from where Claude filed it");
    true
}

/// The other active worker a conversation belongs to, by the name its
/// transcript last carried. `None` for the worker's own, one with a free title,
/// one whose worker is gone or archived, or one that followed a rename.
///
/// 2026-12-21: after a reboot mixpeek-frustrations resumed 0e0b762d, whose every
/// title record since the 17th said amux-cloud. Its saved id was wrong and
/// nothing between that id and `--resume` asked whose conversation it was.
pub(super) fn conversation_of_another_worker(name: &str, transcript: &Path, renamed_to_us: &dyn Fn(&str) -> bool) -> Option<String> {
    let title = transcript_display_name(transcript)?;
    if title == name || title.contains(['/', '\\']) || !env_path(&title).is_file() {
        return None;
    }
    (!env_flag_on(parse_env(&title).get("CC_ARCHIVED")) && !renamed_to_us(&title)).then_some(title)
}

/// The newest conversation filed for `work_dir` that carries this worker's own
/// name and that no other worker claims.
pub(super) fn own_latest_conversation(name: &str, projects: &Path, work_dir: &str) -> Option<String> {
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(projects.join(project_name(work_dir)))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("jsonl"))
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .collect();
    files.sort_by_key(|e| std::cmp::Reverse(e.0));
    files.into_iter().find_map(|(_, p)| {
        let id = p.file_stem()?.to_str()?.to_string();
        (transcript_display_name(&p).as_deref() == Some(name) && conversation_owned_by_other(&id, name).is_empty()).then_some(id)
    })
}

/// This worker's own newest conversation, from the folder its Claude runs in.
/// Every launch passes `--name <worker>`, so its transcripts carry its name.
/// The newest file in a folder is never proof: other workers run there too.
pub(super) fn own_conversation(name: &str) -> Option<String> {
    let cfg = parse_env(name);
    let dir = work_dir_of(&cfg);
    let ran_in = meta_str(&load_meta(name), "cc_cwd");
    let copy = env_flag_on(cfg.get("CC_WORKTREE")).then(|| format!("{}/.worktrees/{name}", dir.trim_end_matches('/')));
    let projects = super::super::claude_config::for_session(name).join("projects");
    [Some(ran_in), copy, Some(dir)].into_iter().flatten().filter(|d| !d.trim().is_empty())
        .find_map(|d| own_latest_conversation(name, &projects, &d))
}

/// The conversation of a Work terminal with no live process: its own by name,
/// else the one its launch recorded, unless that is another worker's.
///
/// 2026-12-24: every read took the newest file in the repo's folder instead, so
/// live-check-ppbv showed amux-cloud's conversation and then amux-admin's.
pub(super) fn work_conversation(name: &str, recorded: Option<&str>) -> Option<String> {
    if let Some(own) = own_conversation(name) {
        return Some(own);
    }
    let id = recorded?;
    let transcript = find_conversation_jsonl(&super::super::claude_config::for_session(name).join("projects"), id);
    let titled = transcript.and_then(|t| conversation_of_another_worker(name, &t, &|_| false));
    let owner = titled.or_else(|| Some(conversation_owned_by_other(id, name)).filter(|o| !o.is_empty()));
    let Some(owner) = owner else { return Some(id.to_string()) };
    tracing::warn!(session = name, refused = id, %owner, measured = true, n_considered = 1,
        verdict = "work_conversation_refused_other_worker",
        "a Work terminal's saved conversation is another worker's; it is dropped and none is shown");
    None
}

/// Why a worker that has run before is about to start with no conversation to
/// resume. `None` for a first start, or when it will resume.
pub(super) fn conversation_lost_reason(conv_id: &str, resumable: bool, start_count: i64) -> Option<&'static str> {
    if resumable {
        None
    } else if !conv_id.is_empty() {
        Some("transcript_missing")
    } else if start_count > 0 {
        Some("no_conversation_id")
    } else {
        None
    }
}

/// Records the reason a sender is told, and the line a log sweep counts. Resume
/// failure used to swap a worker's conversation with no trace at all.
pub(super) fn note_conversation_lost(name: &str, meta: &mut Map<String, Value>, reason: Option<&str>) {
    let Some(reason) = reason else {
        meta.remove("start_conversation_lost");
        return;
    };
    tracing::warn!(session = name, reason, measured = true, n_considered = 1,
        verdict = "worker_started_new_conversation",
        "a worker that had run before started a new conversation; its earlier context is gone");
    meta.insert("start_conversation_lost".into(), json!(reason));
}

#[cfg(test)]
pub(super) mod resume_ownership_tests {
    use super::*;

    const THEIRS: &str = "0e0b762d-3e8c-4b52-b232-73ecbd532a85";
    const OURS: &str = "158fd9c2-4a81-47bd-90fe-39c9ad5283db";

    fn home() -> (tempfile::TempDir, crate::api::settings::test_env::HomeGuard, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::api::settings::test_env::set_home(dir.path());
        std::env::set_var("HOME", dir.path());
        std::fs::create_dir_all(sessions_dir()).unwrap();
        let projects = claude_home().join("projects");
        for w in ["cloud", "frustrations"] {
            std::fs::write(env_path(w), format!("CC_DIR=\"/r/{w}\"\n")).unwrap();
        }
        (dir, guard, projects)
    }

    fn transcript(projects: &Path, dir: &str, id: &str, titles: &[&str]) -> PathBuf {
        let d = projects.join(project_name(dir));
        std::fs::create_dir_all(&d).unwrap();
        let body: String = titles.iter().map(|t| format!("{}\n", json!({"type": "custom-title", "customTitle": t}))).collect();
        let p = d.join(format!("{id}.jsonl"));
        std::fs::write(&p, body).unwrap();
        p
    }

    /// The 2026-12-21 case: the other worker's conversation is refused, and the
    /// worker's own newest one is found.
    #[test]
    fn a_worker_never_resumes_another_active_workers_conversation() {
        let (_d, _g, projects) = home();
        let t = transcript(&projects, "/r/cloud", THEIRS, &["a first prompt", "cloud"]);
        transcript(&projects, "/r/frustrations", OURS, &["frustrations"]);
        let no = |_: &str| false;
        assert_eq!(conversation_of_another_worker("frustrations", &t, &no).as_deref(), Some("cloud"));
        assert_eq!(conversation_of_another_worker("cloud", &t, &no), None, "its own");
        assert_eq!(own_latest_conversation("frustrations", &projects, "/r/frustrations").as_deref(), Some(OURS));
        assert_eq!(own_latest_conversation("cloud", &projects, "/r/frustrations"), None);
    }

    #[test]
    fn a_rename_a_free_title_and_a_retired_worker_still_resume() {
        let (_d, _g, projects) = home();
        let t = transcript(&projects, "/r/cloud", THEIRS, &["cloud"]);
        assert_eq!(conversation_of_another_worker("frustrations", &t, &|old| old == "cloud"), None, "an explicit rename");
        let free = transcript(&projects, "/r/x", OURS, &["fix the login page"]);
        assert_eq!(conversation_of_another_worker("frustrations", &free, &|_| false), None, "a title that is no worker");
        std::fs::write(env_path("cloud"), "CC_ARCHIVED=\"1\"\n").unwrap();
        assert_eq!(conversation_of_another_worker("frustrations", &t, &|_| false), None, "an archived worker's");
    }

    /// The claim can expire while the conversation is still the other worker's.
    #[test]
    fn a_report_cannot_adopt_a_conversation_named_for_another_worker() {
        let (_d, _g, projects) = home();
        transcript(&projects, "/r/cloud", THEIRS, &["cloud"]);
        update_meta("frustrations", &[("cc_conversation_id", json!(OURS))]);
        assert_eq!(adopt_reported_conv_id("frustrations", THEIRS), ConvAdopt::Conflict { owner: "cloud".into() });
        assert_eq!(meta_str(&load_meta("frustrations"), "cc_conversation_id"), OURS);
        assert_eq!(adopt_reported_conv_id("cloud", THEIRS), ConvAdopt::Adopted { was: String::new() });
    }

    const PEER: &str = "05431010-d5c5-469c-a6e6-efc7f9875138";

    fn job(name: &str, extra: &str, cwd: &str, saved: &str) {
        std::fs::write(env_path(name), format!("CC_DIR=\"/r/repo\"\nCC_WORK=\"1\"\n{extra}")).unwrap();
        update_meta(name, &[("cc_conversation_id", json!(saved)), ("cc_cwd", json!(cwd))]);
    }

    /// 2026-12-24 (MSG-163049): reading a job whose client had ended saved the
    /// newest conversation in the shared repo as its own, and showed it.
    #[tokio::test]
    async fn reading_an_ended_job_never_takes_a_peers_conversation() {
        let (_d, _g, projects) = home();
        let peers: [&[&str]; 3] = [&[], &["cloud"], &["a free title"]];
        for (extra, cwd) in [("CC_WORKTREE=\"1\"\n", "/r/repo/.worktrees/job"), ("", "/r/repo")] {
            for peer in peers {
                job("job", extra, cwd, OURS);
                transcript(&projects, cwd, OURS, &["job"]);
                std::thread::sleep(std::time::Duration::from_millis(15));
                transcript(&projects, "/r/repo", PEER, peer);
                for _ in 0..2 {
                    assert_eq!(keep_live_conversation("job").await.as_deref(), Some(OURS), "{cwd} {peer:?}");
                }
                assert_eq!(meta_str(&load_meta("job"), "cc_conversation_id"), OURS);
                // One already pointed at the peer comes back to its own.
                update_meta("job", &[("cc_conversation_id", json!(PEER))]);
                assert_eq!(keep_live_conversation("job").await.as_deref(), Some(OURS), "healed: {cwd} {peer:?}");
            }
        }
    }

    /// Before its transcript is written the launch's id stands; a peer's is dropped.
    #[tokio::test]
    async fn a_job_with_no_conversation_yet_shows_none_of_the_folders_others() {
        let (_d, _g, projects) = home();
        job("job", "", "/r/repo", OURS);
        transcript(&projects, "/r/repo", PEER, &[]);
        assert_eq!(keep_live_conversation("job").await.as_deref(), Some(OURS));
        assert_eq!(session_jsonl_path("job"), None, "the only file in the folder is not this job's");
        transcript(&projects, "/r/repo", THEIRS, &["cloud"]);
        update_meta("job", &[("cc_conversation_id", json!(THEIRS))]);
        assert_eq!(keep_live_conversation("job").await, None);
        assert_eq!(meta_str(&load_meta("job"), "cc_conversation_id"), "");
    }
}

#[cfg(test)]
pub(super) mod conversation_lost_tests {
    use super::conversation_lost_reason as reason;

    #[test]
    fn only_a_worker_that_ran_before_and_cannot_resume_has_lost_a_conversation() {
        assert_eq!(reason("id", true, 3), None);
        assert_eq!(reason("", false, 0), None, "a first start has nothing to lose");
        assert_eq!(reason("id", false, 3), Some("transcript_missing"));
        assert_eq!(reason("", false, 3), Some("no_conversation_id"));
    }
}

/// The one marker that means "the conversation was compacted here".
///
/// A single compaction writes SEVERAL records: a `system` row with
/// `subtype:"compact_boundary"` (carrying `compactMetadata`), and a separate
/// row flagged `isCompactSummary`. The first draft of the census behind
/// AMUX-3742 counted any of the three and reported exactly 2x the truth —
/// median 17 where the answer was 8. Count boundaries, not their debris.
pub(super) const COMPACT_BOUNDARY_MARKER: &[u8] = b"\"subtype\":\"compact_boundary\"";

/// The transcript file backing a lane's CURRENT conversation, if there is one.
pub(super) fn transcript_path_for(name: &str) -> Option<PathBuf> {
    let conv = meta_str(&load_meta(name), "cc_conversation_id");
    if conv.is_empty() || !cached_re!(r"^[0-9a-fA-F-]{36}$").is_match(&conv) {
        return None;
    }
    let wd = work_dir_of(&parse_env(name));
    let projects = super::super::claude_config::for_session(name).join("projects");
    let p = projects.join(project_name(&wd)).join(format!("{conv}.jsonl"));
    if p.exists() {
        return Some(p);
    }
    // Under another project when the worker's directory changed since the
    // conversation began. A miss is remembered: this runs on every list build.
    if conversation_miss_is_cached(&conv) {
        return None;
    }
    let found = find_conversation_jsonl(&projects, &conv);
    if found.is_none() {
        remember_conversation_miss(&conv);
    }
    found
}

/// How many times this lane's conversation has been compacted — the meter for
/// the degradation AMUX-3742 measured (amux lanes median 8, max 215; raw
/// terminal sessions median 0).
///
/// `None` means the measurement could not RUN — no conversation id yet, or the
/// transcript is missing. That is a different fact from zero and every payload
/// reporting this must keep them apart: a pristine lane and an unmeasurable one
/// look identical otherwise, which is the shape ethos rule 4 is about.
///
/// INCREMENTAL, because transcripts reach 648MB on this machine and rescanning
/// one per request is not acceptable. The cache holds (bytes_scanned, count)
/// per path and reads only what was appended since; a Claude transcript is
/// append-only, so this is exact rather than approximate. The offset advances
/// only to the last complete line, so a record caught mid-write is counted on
/// the next pass instead of being split and missed. A file that SHRANK was
/// rotated or replaced, so it is rescanned from zero.
pub(super) fn conversation_generations(name: &str) -> Option<u32> {
    count_compact_boundaries(&transcript_path_for(name)?)
}

/// The lane's compaction sizes, from the same cached scan as its generations.
pub(crate) fn compact_scan_of(name: &str) -> Option<CompactScan> {
    compact_pre_tokens(&transcript_path_for(name)?)
}

/// The incremental counter behind [`conversation_generations`], split out so
/// the scanning is testable against a real file without a `$HOME` full of
/// lanes — the census one is a smoke test at best, since it passes vacuously
/// on a machine with no sessions (ethos rule 7).
pub fn count_compact_boundaries(path: &Path) -> Option<u32> {
    count_compact_boundaries_with_chunk(path, 64 * 1024 * 1024)
}

/// [`count_compact_boundaries`] with the per-iteration read size exposed.
///
/// The chunk size is a MEMORY bound, never a scan bound — but proving that
/// needs a fixture bigger than the chunk, and a 64MB fixture is not worth
/// writing. So the test drives this with a tiny chunk instead. Without this
/// seam the EOF-scan test is vacuous: any fixture small enough to write fits
/// in one 64MB read, so it passes against the single-read bug it exists to
/// catch.
pub fn count_compact_boundaries_with_chunk(path: &Path, chunk: u64) -> Option<u32> {
    scan_compact_boundaries_with_chunk(path, chunk).map(|s| s.count)
}

/// What the incremental boundary scan knows about one transcript.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CompactScan {
    pub count: u32,
    /// `compactMetadata.preTokens` of the second-newest and newest boundary:
    /// the context size each compaction fired at (gs12 review finding 12).
    pub pre_tokens_prev: Option<u64>,
    pub pre_tokens_last: Option<u64>,
}

/// The context size the last two compactions fired at, from the same
/// incremental scan that counts generations.
pub fn compact_pre_tokens(path: &Path) -> Option<CompactScan> {
    scan_compact_boundaries_with_chunk(path, 64 * 1024 * 1024)
}

/// Has the compaction point fallen by more than 30% from one compaction to
/// the next? That is a smaller effective window (a settings change, a model
/// change), and it means the lane compacts far more often from then on.
pub fn compact_window_shrank(scan: &CompactScan) -> bool {
    crate::api::launch_context::window_shrank(scan.pre_tokens_prev, scan.pre_tokens_last)
}

pub(super) fn scan_compact_boundaries_with_chunk(path: &Path, chunk: u64) -> Option<CompactScan> {
    use std::io::{Read, Seek, SeekFrom};
    static CACHE: std::sync::Mutex<Option<std::collections::HashMap<PathBuf, (u64, CompactScan)>>> =
        std::sync::Mutex::new(None);

    let path = path.to_path_buf();
    let len = std::fs::metadata(&path).ok()?.len();
    let mut guard = CACHE.lock().ok()?;
    let cache = guard.get_or_insert_with(std::collections::HashMap::new);
    let (mut offset, mut scan) = cache.get(&path).copied().unwrap_or((0, CompactScan::default()));
    if offset > len {
        // Rotated or replaced: the cached count describes a file that no
        // longer exists. Start over rather than report a number for it.
        offset = 0;
        scan = CompactScan::default();
    }
    if len > offset {
        // CHUNKED TO EOF, not one bounded read. The first draft did a single
        // `take(CHUNK)` and stopped, which on a 324MB transcript scanned the
        // first 64MB and returned that partial count as if it were the answer:
        // this lane read 30 against a hand count of 75. It was caught only
        // because the live endpoint disagreed with the census that motivated
        // the feature — a truncated scan is indistinguishable from a healthy
        // low number, which is the exact failure the whole feature exists to
        // stop reporting (ethos rule 4).
        //
        // A marker cannot straddle a chunk boundary: the offset only ever
        // advances to the last complete LINE, so the next chunk re-reads from
        // there. The cap is a memory bound per iteration, never a scan bound.
        let chunk = chunk.max(4096);
        let mut f = std::fs::File::open(&path).ok()?;
        f.seek(SeekFrom::Start(offset)).ok()?;
        loop {
            let remaining = len.saturating_sub(offset);
            if remaining == 0 {
                break;
            }
            let mut buf = Vec::with_capacity(remaining.min(chunk) as usize);
            (&f).take(chunk).read_to_end(&mut buf).ok()?;
            if buf.is_empty() {
                break;
            }
            let scanned = match buf.iter().rposition(|b| *b == b'\n') {
                Some(i) => i + 1,
                // No complete line in this chunk. Leave the offset where it is
                // so the record is counted once it terminates, and stop rather
                // than spin: without this break a trailing fragment loops.
                None => break,
            };
            for line in buf[..scanned].split(|b| *b == b'\n') {
                let hits = line
                    .windows(COMPACT_BOUNDARY_MARKER.len())
                    .filter(|w| *w == COMPACT_BOUNDARY_MARKER)
                    .count() as u32;
                if hits == 0 {
                    continue;
                }
                scan.count += hits;
                // A boundary line whose metadata does not parse still counts
                // as a generation; it just carries no size.
                let pre = serde_json::from_slice::<Value>(line)
                    .ok()
                    .and_then(|v| v.pointer("/compactMetadata/preTokens").and_then(Value::as_u64));
                if pre.is_some() {
                    scan.pre_tokens_prev = scan.pre_tokens_last;
                    scan.pre_tokens_last = pre;
                }
            }
            offset += scanned as u64;
            if scanned < buf.len() {
                // The chunk ended mid-line; re-read from the line boundary.
                f.seek(SeekFrom::Start(offset)).ok()?;
            }
        }
        cache.insert(path, (offset, scan));
    }
    Some(scan)
}

/// A lane is worth recycling somewhere around here. Deliberately a number in
/// a payload rather than an automatic action: a conversation is the lane's
/// accumulated work and deciding it is spent belongs to its owner (ethos
/// rule 8). amux reports; the human presses the button.
pub const GENERATIONS_WARN_AT: u32 = 20;

/// The rename cascade's table-by-table migration, hoisted to a const so it can
/// be EXECUTED by a test rather than paraphrased by one (ethos rule 7: a test
/// that restates the list is green whichever columns the shipped path
/// actually touches).
/// What a RENAME must do with a table keyed by a session name (AMUX-4033).
pub enum RenameDisposition {
    /// The rows are the lane's own state and must follow it. Orphaning them
    /// silently changes the worker's behaviour under a cosmetic rename.
    Migrate,
    /// An append-only record of what happened UNDER THAT NAME. Rewriting it
    /// would falsify history, so it deliberately keeps the old name. The string
    /// is why, because "not in the list" and "deliberately excluded" look
    /// identical to the next reader.
    KeepForAudit(&'static str),
}

/// EVERY session-name field, and its disposition. A bare table name means its
/// `session` column; any differently-named field is written as `table.column`.
///
/// THE LIST USED TO BE THE BUG. The cascade carried two hand-maintained arrays,
/// and a table added later simply never joined them — no error, no warning, the
/// rows just stopped being addressable. Measured 2026-09-02 while renaming
/// `leadership-coaching`: 12 of 21 session-keyed tables were uncovered,
/// including `token_ledger` (the lane's whole cost history) and
/// Telegram's chat links (chat routing, so messages would address a dead name).
///
/// `tests/rename_covers_every_session_table.rs` enumerates the schema BUILT FROM
/// MIGRATIONS and fails on any session-name field missing here, so the next one
/// cannot join that gap quietly — the same argument AF-328 made for the issues
/// fixture.
pub const SESSION_SCOPED_FIELDS: &[(&str, RenameDisposition)] = &[
    ("goal_samples", RenameDisposition::Migrate),
    ("directives", RenameDisposition::Migrate),
    // The owner's permission to release an App (app_cicd.rs) stays with the worker.
    ("app_release_workers", RenameDisposition::Migrate),
    ("app_lands.requested_by", RenameDisposition::KeepForAudit("who asked for a land, under the name it had then")),
    ("app_releases.requested_by", RenameDisposition::KeepForAudit("who asked for a release, under the name it had then")),
    // -- the lane's own state: must follow the rename --
    ("issues", RenameDisposition::Migrate),
    ("issues.reviewer", RenameDisposition::Migrate),
    ("issues.shepherd", RenameDisposition::Migrate),
    ("issues.requested_by", RenameDisposition::Migrate),
    ("issues.callback_session", RenameDisposition::Migrate),
    // RR-0052: the lease holder is the lane's own live claim. Left on the old
    // name, a renamed lane becomes a NON-holder of the card it is working, and
    // with AMUX_LEASE_ENFORCE on it is refused on its own card until the
    // reaper reclaims it.
    ("issues.lease_owner", RenameDisposition::Migrate),
    ("schedules", RenameDisposition::Migrate),
    // 0199: a pin made for a worker is that worker's; it follows the rename.
    ("pinned_notes", RenameDisposition::Migrate),
    ("session_gates", RenameDisposition::Migrate),
    ("saved_messages", RenameDisposition::Migrate),
    ("steering_queue", RenameDisposition::Migrate),
    ("steering_history", RenameDisposition::Migrate),
    ("share_tokens", RenameDisposition::Migrate),
    ("cmd_history", RenameDisposition::Migrate),
    ("message_pins", RenameDisposition::Migrate),
    ("token_ledger", RenameDisposition::Migrate),
    // Skill invocations are counted per lane on the Skills page; they follow it.
    ("skill_usage", RenameDisposition::Migrate),
    ("task_windows", RenameDisposition::Migrate),
    ("mdai_runs", RenameDisposition::Migrate),
    ("board_drive_nudge_state", RenameDisposition::Migrate),
    // The per-card budget is live state, not history: it records how many
    // nudges a card has already drawn and when the next one is admitted.
    // Stranded on the old name, a renamed lane reads an empty budget and the
    // two self-re-arming nudges start over from zero, which is the exact
    // behaviour 0082_nudge_budget.sql exists to bound. Migrate, like the
    // sibling board_drive_nudge_state above it.
    ("board_drive_nudge_budget", RenameDisposition::Migrate),
    ("dictation_history", RenameDisposition::Migrate),
    ("reclaim_quarantine", RenameDisposition::Migrate),
    ("send_dedup", RenameDisposition::Migrate),
    // An unresolved overlap is live coordination, not historical attribution:
    // its owner authorization, completion/deployment guard, and pending
    // callback must continue to address the renamed worker.
    (
        "board_overlap_coordination.owner_session",
        RenameDisposition::Migrate,
    ),
    ("board_overlap_members", RenameDisposition::Migrate),
    (
        "board_overlap_callbacks.target_session",
        RenameDisposition::Migrate,
    ),
    // -- history written under the old name: keeps it, on purpose --
    (
        "session_events",
        RenameDisposition::KeepForAudit(
            "the rename journal entry links the old and new name, so the audit \
             trail stays readable across the rename",
        ),
    ),
    (
        "logs",
        RenameDisposition::KeepForAudit("a log line records who emitted it at the time"),
    ),
    (
        "guard_verdicts",
        RenameDisposition::KeepForAudit(
            "AF-127 outcome rows exist to measure a false-positive rate over time; \
             rewriting the actor would re-attribute past verdicts",
        ),
    ),
    (
        "reclaim_scans",
        RenameDisposition::KeepForAudit("a scan is a dated observation, not live state"),
    ),
    (
        "social_posts",
        RenameDisposition::KeepForAudit("a post records which worker published it at the time"),
    ),
    (
        "social_queue",
        RenameDisposition::KeepForAudit("a queued post records which worker asked for it at the time"),
    ),
    (
        "worker_resource_samples",
        RenameDisposition::KeepForAudit("a sample is a dated measurement of the processes under that name"),
    ),
    (
        "standing_approval_uses",
        RenameDisposition::KeepForAudit(
            "a use records which lane an approval answered at the time (AMUX-5270)",
        ),
    ),
    (
        "_amux_request_log.amux_session",
        RenameDisposition::KeepForAudit("the caller name records who made the request at the time"),
    ),
    (
        "board_overlap_coordination.resolved_by_session",
        RenameDisposition::KeepForAudit(
            "the resolver name attributes a completed reconciliation decision at the time",
        ),
    ),
];
