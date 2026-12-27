//! An operating-system boundary at the customer line (governance PR 17; plan
//! sections 4.3 and 7).
//!
//! PR 16 hands each agent CLI its OWN sandbox. That protects the user from the
//! agent; it does not keep one customer's files away from another customer's
//! worker on the same host. This module does: a worker in a BOUNDARY group runs
//! its agent CLI inside a mount namespace that contains its group's folders and
//! nothing else of the user's home.
//!
//! **The marker (one source, A10).** `AMUX_CAP_ISOLATION=boundary`, read through
//! `capabilities::layers` like every other capability, so it is owner-only for
//! free (the `AMUX_CAP_` prefix, scope.rs) and set at the worker, a group, or the
//! whole server. Set on a group, every worker in that group shares the group's
//! folders; set on a worker or globally, the worker gets its own folder.
//!
//! **What the worker sees.**
//!
//! | Path | Inside the boundary |
//! |---|---|
//! | the worker's folder, its boundary group's folders, `AMUX_CAP_FOLDERS` grants | read-write |
//! | the rest of the user's home | absent (an empty tmpfs) |
//! | amux's home | absent, except the hooks, the TLS certificate (not its key), the worker's rules and sandbox files, the trace folder, uploads and its own status-events folder |
//! | `~/.claude` | read-write, but `~/.claude/projects` holds only this worker's project |
//! | `/tmp` | a private folder per boundary; `/var/tmp` is an empty tmpfs |
//! | `/usr`, `/etc`, binaries on `PATH` | read-only |
//! | network | shared (A2); `AMUX_CAP_NETWORK` is enforced by the CLI sandbox (PR 16) |
//!
//! The amux CLI inside reaches the server over loopback with the worker's own
//! token (PR 1 and PR 3), which travels in the environment, not a file.
//!
//! **Runners.** `bwrap` (unprivileged user namespaces; measured working on the
//! sandbox host 2026-11-11) is the default on Linux. `docker` when
//! `AMUX_ISOLATION_RUNNER=docker`, the daemon answers, and
//! `AMUX_ISOLATION_IMAGE` names an image that carries the agent CLI. Anything
//! else is reported `unavailable` with the reason: never faked.
//!
//! **`AMUX_CUSTOMER_ISOLATION` (A11).** `report` (default) computes and records
//! the plan at each launch and wraps nothing; `enforce` wraps boundary workers,
//! and REFUSES to launch a boundary worker when no runner is available (a
//! boundary that silently is not one is worse than a refused start); `off`
//! does nothing. Only workers whose layers set the marker are ever touched, so
//! a fault here cannot stop a worker outside a boundary. A running worker is
//! never changed: the plan applies at its next launch.
//!
//! Published apps (PR 5) a boundary worker starts are its child processes, so
//! they run inside the same namespace and see the same files.

use axum::{
    extract::{Path as AxPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const MODE_ENV: &str = "AMUX_CUSTOMER_ISOLATION";
pub const KEY: &str = "AMUX_CAP_ISOLATION";
pub const RUNNER_ENV: &str = "AMUX_ISOLATION_RUNNER";
pub const IMAGE_ENV: &str = "AMUX_ISOLATION_IMAGE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Report,
    Enforce,
    Off,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Report => "report",
            Mode::Enforce => "enforce",
            Mode::Off => "off",
        }
    }
}

pub fn mode() -> Mode {
    match std::env::var(MODE_ENV).unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "enforce" => Mode::Enforce,
        "off" | "0" | "false" => Mode::Off,
        _ => Mode::Report,
    }
}

// ── Boundary ────────────────────────────────────────────────────────────────

/// Where a worker's boundary comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boundary {
    /// `worker <name>`, `group <g>` or `global amux.env`.
    pub layer: String,
    /// The group whose folders the boundary shares, when set on a group.
    pub group: Option<String>,
}

fn is_on(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "boundary" | "1" | "on" | "true" | "yes")
}

/// The worker's boundary, from the most specific layer that sets the marker.
/// The most specific layer wins, so a worker can opt out of its group's
/// boundary with `AMUX_CAP_ISOLATION=none`.
pub fn boundary_for(home: &Path, lane: &str) -> Option<Boundary> {
    let l = super::capabilities::layers(home, lane, KEY).into_iter().next()?;
    if !is_on(&l.value) {
        return None;
    }
    let group = l.layer.strip_prefix("group ").map(String::from);
    Some(Boundary { layer: l.layer, group })
}

// ── Runner ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Runner {
    Bwrap,
    Docker { image: String },
    Unavailable(String),
}

impl Runner {
    pub fn name(&self) -> &'static str {
        match self {
            Runner::Bwrap => "bwrap",
            Runner::Docker { .. } => "docker",
            Runner::Unavailable(_) => "unavailable",
        }
    }
}

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

fn probe(bin: &str, args: &[&str]) -> bool {
    std::process::Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

static RUNNER_CACHE: std::sync::Mutex<Option<(std::time::Instant, Runner)>> = std::sync::Mutex::new(None);

/// The runner this host can use, MEASURED: bwrap must actually start a
/// namespace, docker must answer. Cached for a minute.
pub fn runner() -> Runner {
    if let Ok(c) = RUNNER_CACHE.lock() {
        if let Some((at, r)) = c.as_ref() {
            if at.elapsed().as_secs() < 60 {
                return r.clone();
            }
        }
    }
    let wanted = std::env::var(RUNNER_ENV).unwrap_or_default();
    let image = std::env::var(IMAGE_ENV).unwrap_or_default();
    let r = runner_with(
        std::env::consts::OS,
        wanted.trim(),
        image.trim(),
        &on_path,
        &|| probe("bwrap", &["--ro-bind", "/", "/", "--dev", "/dev", "--unshare-pid", "true"]),
        &|| probe("docker", &["info"]),
    );
    if let Ok(mut c) = RUNNER_CACHE.lock() {
        *c = Some((std::time::Instant::now(), r.clone()));
    }
    r
}

pub fn runner_with(
    os: &str,
    wanted: &str,
    image: &str,
    has: &dyn Fn(&str) -> bool,
    bwrap_works: &dyn Fn() -> bool,
    docker_answers: &dyn Fn() -> bool,
) -> Runner {
    if wanted.eq_ignore_ascii_case("docker") {
        if !has("docker") {
            return Runner::Unavailable("AMUX_ISOLATION_RUNNER=docker but docker is not installed".into());
        }
        if image.is_empty() {
            return Runner::Unavailable(format!("AMUX_ISOLATION_RUNNER=docker needs {IMAGE_ENV}, an image that carries the agent CLI"));
        }
        if !docker_answers() {
            return Runner::Unavailable("docker is installed but its daemon does not answer this user".into());
        }
        return Runner::Docker { image: image.to_string() };
    }
    if os != "linux" {
        return Runner::Unavailable(format!("no namespace runner on {os}; set {RUNNER_ENV}=docker with an image"));
    }
    if !has("bwrap") {
        return Runner::Unavailable("bwrap is not installed".into());
    }
    if !bwrap_works() {
        return Runner::Unavailable("bwrap is installed but could not start a namespace (unprivileged user namespaces off?)".into());
    }
    Runner::Bwrap
}

// ── Plan ────────────────────────────────────────────────────────────────────

/// One mount and the fact it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// `rw`, `ro`, `hide` (empty tmpfs) or `tmp` (private /tmp source).
    pub kind: &'static str,
    pub path: String,
    pub source: String,
    /// What is seen at `path`, when it is not `path` itself: a worker's own copy.
    pub from: Option<String>,
}

impl Mount {
    fn origin(&self) -> &str {
        self.from.as_deref().unwrap_or(&self.path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub boundary: Boundary,
    pub mounts: Vec<Mount>,
    pub work_dir: String,
}

fn user_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn split_list(v: &str) -> Vec<String> {
    v.split([',', ';', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

fn expand(hd: &Path, raw: &str) -> PathBuf {
    let raw = raw.trim();
    let p = if raw == "~" {
        hd.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        hd.join(rest)
    } else {
        PathBuf::from(raw)
    };
    super::capabilities::normalize(&p)
}

/// `s` as the name of a folder. Two that would come out the same do not: one boundary would have the other's.
pub(crate) fn safe_name(s: &str) -> String {
    use sha2::Digest;
    let plain: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    if plain == s { plain } else { format!("{plain}-{}", &hex::encode(sha2::Sha256::digest(s.as_bytes()))[..12]) }
}

/// The folder that is `/tmp` inside the boundary.
/// One worker's, in a group too: Claude Code keeps a socket in /tmp that types into the agent it belongs to.
pub fn private_tmp(home: &Path, lane: &str) -> PathBuf {
    home.join("isolation").join(safe_name(&format!("worker-{lane}"))).join("tmp")
}

/// Whether this worker's CLI runs a sandbox inside ours, and so needs what sealed_calls.rs refuses the others. Its settings
/// file does not say: in `report`, the default, it is written with the sandbox off and handed to nobody.
/// Only for the launch of the CLI itself: a shell schedule of the same worker runs no such sandbox.
fn makes_its_own_sandbox(mode: super::cli_sandbox::Mode, inner: &str, p: &Plan) -> bool {
    mode == super::cli_sandbox::Mode::Enforce && !inner.starts_with(SHELL_JOB) && p.mounts.iter().any(|m| m.path.ends_with(".claude-settings.json"))
}

/// How a command the server runs for a worker starts, a shell schedule among them.
const SHELL_JOB: &str = "exec /bin/bash -o pipefail -c ";

fn attachments(home: &Path, lane: &str) -> PathBuf {
    home.join("isolation").join(safe_name(&format!("worker-{lane}"))).join("uploads")
}

/// Before each start: a mount whose folder is not there is left out, and what is attached later would never be seen.
fn make_attachments(home: &Path, lane: &str) {
    if let Err(e) = std::fs::create_dir_all(attachments(&super::capabilities::normalize(home), lane)) {
        tracing::warn!(session = %lane, error = %e, verdict = "customer_isolation_mount_missing", "this worker's folder of attachments could not be created");
    }
}

/// The files a message to a sealed worker names in the uploads folder, copied to the one that worker sees. Its message then
/// names a file that is there, and nobody else's is.
pub(crate) fn share_attachments(home: &Path, lane: &str, text: &str) {
    if sealed(home, lane) {
        copy_attachments(home, lane, text);
    }
}

fn copy_attachments(home: &Path, lane: &str, text: &str) {
    let (all, mine) = (home.join("uploads"), attachments(home, lane));
    let lead = format!("{}/", all.to_string_lossy());
    for part in text.split(&lead).skip(1) {
        let name: String = part.chars().take_while(|c| !c.is_whitespace() && !"/\"'`<>|".contains(*c)).collect();
        // A sentence may end right after the name. A name that starts with a dot is an upload that is not finished.
        let name = [name.as_str(), name.trim_end_matches(['.', ',', ')', ']', ':', ';', '?', '!'])].into_iter()
            .find(|n| !n.is_empty() && !n.starts_with('.') && std::fs::symlink_metadata(all.join(n)).is_ok_and(|m| m.is_file()));
        let Some(name) = name else { continue };
        if mine.join(name).exists() {
            continue;
        }
        if let Err(error) = std::fs::create_dir_all(&mine).and_then(|()| std::fs::copy(all.join(name), mine.join(name))) {
            tracing::warn!(session = %lane, %error, measured = true, n_considered = 1, verdict = "sealed_attachment_not_shared",
                "a file attached to a sealed worker's message could not be given to it");
        }
    }
}

/// Directories on `path_env` that live under `roots`, plus the real homes of
/// the agent CLIs found there (a symlink into `~/.local/share/claude/...`).
fn path_mounts(path_env: &str, roots: &[&Path]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let under = |p: &Path| roots.iter().any(|r| p.starts_with(r));
    for d in std::env::split_paths(path_env) {
        if d.as_os_str().is_empty() || !d.is_dir() {
            continue;
        }
        if under(&d) && !out.contains(&d) && !roots.iter().any(|r| r.starts_with(&d)) {
            out.push(d.clone());
        }
        for bin in ["claude", "codex", "gemini", "amux", "node", "python3"] {
            let f = d.join(bin);
            if let Ok(real) = f.canonicalize() {
                if let Some(parent) = real.parent() {
                    // The version folder (e.g. ~/.local/share/claude/versions/x)
                    // and, for node installs, its prefix with lib/.
                    let top = if parent.ends_with("bin") { parent.parent().unwrap_or(parent) } else { parent };
                    let top = top.to_path_buf();
                    // Never a home, or a folder a home is in: a program at ~/bin would have shown all of it.
                    let top = if roots.iter().any(|r| r.starts_with(&top)) { parent.to_path_buf() } else { top };
                    if under(&top) && !out.contains(&top) && !roots.iter().any(|r| r.starts_with(&top)) {
                        out.push(top);
                    }
                }
            }
        }
    }
    out
}

/// The mounts for `lane` launching in `work_dir`. `hd` is the user's home,
/// `path_env` the PATH the CLI will run with.
pub fn plan_in(home: &Path, lane: &str, work_dir: &Path, hd: &Path, path_env: &str) -> Option<Plan> {
    let boundary = boundary_for(home, lane)?;
    let mut mounts: Vec<Mount> = Vec::new();
    let mut push = |kind: &'static str, p: &Path, source: String| {
        let path = p.to_string_lossy().into_owned();
        if !mounts.iter().any(|m| m.kind == kind && m.path == path) {
            mounts.push(Mount { kind, path, source, from: None });
        }
    };
    let own = super::capabilities::normalize(work_dir);
    let home_n = super::capabilities::normalize(home);

    // What disappears.
    push("hide", hd, "the user's home: absent except what is mounted below".into());
    if !home_n.starts_with(hd) {
        push("hide", &home_n, "amux's home: absent except what is mounted below".into());
    }
    push("tmp", &private_tmp(home, lane), "/tmp, this worker's own".into());
    push("hide", Path::new("/var/tmp"), "/var/tmp: empty".into());
    // The system's sockets. Through the user manager's (`systemd-run --user`) a worker started a program outside
    // the boundary, which read the owner's proof (measured on Ubuntu 24.04, 2026-12-25). A read-only mount does
    // not stop a connect, so they are not there. /etc/resolv.conf points into this one folder.
    push("hide", Path::new("/run"), "/run: the system's sockets, absent".into());
    push("ro", Path::new("/run/systemd/resolve"), "where /etc/resolv.conf points".into());

    // What the CLI needs to run.
    for d in path_mounts(path_env, &[hd, &home_n]) {
        push("ro", &d, "a PATH directory or the real home of an agent CLI".into());
    }
    for f in [".gitconfig", ".profile", ".bashrc"] {
        let p = hd.join(f);
        if p.exists() {
            push("ro", &p, format!("~/{f}: shell and git configuration"));
        }
    }
    // The agent CLI's state is the worker's own copy. One folder shared by all let a worker plant a hook, or a
    // command in the settings, that ran as every other worker.
    let ch = hd.join(".claude");
    push("rw", &ch, "~/.claude: this worker's own CLI state".into());
    for f in ["settings.json", "settings.local.json", "CLAUDE.md", "keybindings.json", "skills", "commands", "agents", "plugins", "hooks"] {
        if ch.join(f).exists() {
            push("ro", &ch.join(f), format!("~/.claude/{f}: the owner's, for every worker"));
        }
    }
    if ch.join(".credentials.json").exists() {
        push("rw", &ch.join(".credentials.json"), "the agent CLI's sign-in, which it renews".into());
    }
    push("hide", &ch.join("projects"), "other workers' Claude transcripts".into());
    let proj = ch.join("projects").join(super::session_verbs::project_name(&own.to_string_lossy()));
    push("rw", &proj, "this worker's own Claude transcripts".into());
    let cj = hd.join(".claude.json");
    if cj.exists() {
        push("rw", &cj, "~/.claude.json: this worker's own copy".into());
    }

    // amux's own files the worker uses, and nothing else of amux's home.
    for (rel, why) in [
        ("hooks", "the status and boundary hooks"),
        ("tls/cert.pem", "the server's certificate, so the CLI and its exporter can verify loopback (not the key)"),
        ("bin", "this server's own amux CLI"),
        ("boundaries.toml", "the owner's boundary overrides"),
        ("trace", "trace ids of deliveries (ids only)"),
    ] {
        let p = home_n.join(rel);
        if p.exists() {
            push("ro", &p, format!("~/.amux/{rel}: {why}"));
        }
    }
    // Hook scripts installed at the top of amux's home (native-status.py):
    // Claude's settings run them by absolute path. Scripts, not secrets.
    if let Ok(rd) = std::fs::read_dir(&home_n) {
        let mut scripts: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && matches!(p.extension().and_then(|x| x.to_str()), Some("py" | "sh")))
            .collect();
        scripts.sort();
        for p in scripts {
            let n = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
            push("ro", &p, format!("~/.amux/{n}: a hook script Claude's settings run"));
        }
    }
    for (rel, why) in [
        (format!("rules/{lane}.md"), "this worker's rules"),
        (format!("sandbox/{lane}.claude-settings.json"), "this worker's CLI sandbox settings (PR 16)"),
    ] {
        let p = home_n.join(&rel);
        if p.exists() {
            push("ro", &p, format!("~/.amux/{rel}: {why}"));
        }
    }
    push("rw", &home_n.join("status-events").join(lane), "this worker's status events".into());

    // What the worker works on.
    push("rw", &own, "the worker's own folder".into());
    if let Some(g) = &boundary.group {
        for (w, dir) in super::capabilities::worker_folders(home) {
            if w != lane && super::scope::session_tags_of(home, &w).iter().any(|t| t == g) {
                push("rw", &dir, format!("{w}'s folder: same boundary group {g}"));
            }
        }
    }
    for l in super::capabilities::layers(home, lane, super::capabilities::FOLDERS_KEY) {
        for g in split_list(&l.value) {
            if g == "*" {
                continue;
            }
            push("rw", &expand(hd, &g), format!("{} {g} ({})", super::capabilities::FOLDERS_KEY, l.layer));
        }
    }
    for m in mounts.iter_mut().filter(|m| m.kind == "rw") {
        let mine = home_n.join("isolation").join("cli").join(safe_name(lane));
        if Path::new(&m.path) == ch {
            m.from = Some(mine.join("claude").to_string_lossy().into_owned());
        } else if Path::new(&m.path) == cj {
            m.from = Some(mine.join("claude.json").to_string_lossy().into_owned());
        }
    }
    // Where every message says an attachment is, and there only the ones sent to this worker (share_attachments).
    mounts.push(Mount { kind: "ro", path: home_n.join("uploads").to_string_lossy().into_owned(), source: "files attached to this worker's own messages".into(),
        from: Some(attachments(&home_n, lane).to_string_lossy().into_owned()) });
    Some(Plan { boundary, mounts, work_dir: own.to_string_lossy().into_owned() })
}

pub fn plan(home: &Path, lane: &str, work_dir: &Path) -> Option<Plan> {
    let mut p = plan_in(home, lane, work_dir, &user_home(), &std::env::var("PATH").unwrap_or_default())?;
    if super::model_relay::on() {
        without_sign_in(&mut p);
    }
    Some(p)
}

/// The agent CLI's login is the account's. A worker that reaches its model through the relay has no use for it.
fn without_sign_in(p: &mut Plan) {
    p.mounts.retain(|m| !m.path.ends_with("/.claude/.credentials.json"));
}

/// The bwrap arguments for `plan`. Order matters: the root goes in read-only,
/// the hidden trees are emptied, then the allowed paths are bound back in,
/// parents before children.
pub fn bwrap_args(plan: &Plan) -> Vec<String> {
    let mut a: Vec<String> = ["--die-with-parent", "--unshare-pid", "--unshare-ipc", "--unshare-uts",
        "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"]
        .iter().map(|s| s.to_string()).collect();
    let depth = |p: &str| Path::new(p).components().count();
    let mut hides: Vec<&Mount> = plan.mounts.iter().filter(|m| m.kind == "hide").collect();
    hides.sort_by_key(|m| depth(&m.path));
    let top_hides: Vec<&Mount> = hides.iter().copied().filter(|m| !m.path.contains("/.claude/")).collect();
    for m in &top_hides {
        a.extend(["--tmpfs".into(), m.path.clone()]);
    }
    for m in plan.mounts.iter().filter(|m| m.kind == "tmp") {
        a.extend(["--bind".into(), m.path.clone(), "/tmp".into()]);
    }
    // Binds and the nested hides, by depth, so a child lands on its parent.
    let mut rest: Vec<&Mount> = plan.mounts.iter()
        .filter(|m| m.kind == "rw" || m.kind == "ro" || (m.kind == "hide" && m.path.contains("/.claude/")))
        .filter(|m| m.kind == "hide" || Path::new(m.origin()).exists())
        .collect();
    rest.sort_by_key(|m| (depth(&m.path), m.kind == "hide"));
    for m in rest {
        match m.kind {
            "rw" => a.extend(["--bind".into(), m.origin().to_string(), m.path.clone()]),
            "ro" => a.extend(["--ro-bind".into(), m.origin().to_string(), m.path.clone()]),
            _ => a.extend(["--tmpfs".into(), m.path.clone()]),
        }
    }
    a.extend(["--chdir".into(), plan.work_dir.clone()]);
    a
}

/// The docker arguments for `plan` (runner `docker`): the same mounts as
/// volumes, host networking, the caller's uid, the worker's environment.
pub fn docker_args(plan: &Plan, image: &str) -> Vec<String> {
    // `-it` is docker's stdin plus tty, written as one flag: a bare quoted -t reads
    // as a tmux target to tests/tmux_target_audit.rs.
    let mut a: Vec<String> = ["run", "--rm", "-it", "--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--pids-limit", "2048", "--network", "host"].iter().map(|s| s.to_string()).collect();
    #[cfg(unix)]
    {
        a.extend(["--user".into(), format!("{}:{}", nix_uid(), nix_gid())]);
    }
    for m in plan.mounts.iter().filter(|m| (m.kind == "rw" || m.kind == "ro") && !m.path.starts_with("/run/") && Path::new(m.origin()).exists()) {
        let suffix = if m.kind == "ro" { ":ro" } else { "" };
        a.extend(["-v".into(), format!("{}:{}{suffix}", m.origin(), m.path)]);
    }
    for m in plan.mounts.iter().filter(|m| m.kind == "tmp") {
        a.extend(["-v".into(), format!("{}:/tmp", m.path)]);
    }
    // The worker's own variables, passed by name so no value is in argv.
    for k in ["AMUX_WORKER_TOKEN", "AMUX_SESSION", "AMUX_WORKER", "AMUX_URL", "AMUX_HOME", "HOME", "PATH",
              "ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN", "AMUX_STATUS_WORKER", "AMUX_STATUS_RUN_ID",
              "AMUX_STATUS_HOME", "AMUX_STATUS_URL", "OTEL_EXPORTER_OTLP_HEADERS", "AMUX_ISOLATED_WORKER"] {
        a.extend(["-e".into(), k.into()]);
    }
    a.extend(["-w".into(), plan.work_dir.clone(), image.to_string()]);
    a
}

#[cfg(unix)]
fn nix_uid() -> u32 {
    // SAFETY: getuid/getgid have no preconditions.
    unsafe { libc::getuid() }
}
#[cfg(unix)]
fn nix_gid() -> u32 {
    unsafe { libc::getgid() }
}

// ── Launch ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Not in a boundary group: untouched.
    NotBoundary,
    Off,
    /// Plan recorded, nothing wrapped.
    Reported { runner: String },
    Wrapped { runner: String },
    /// Enforce, a boundary worker, and no runner: the start is refused.
    Refused(String),
}

fn outcome_str(o: &Outcome) -> (&'static str, String) {
    match o {
        Outcome::NotBoundary => ("not_boundary", String::new()),
        Outcome::Off => ("off", String::new()),
        Outcome::Reported { runner } => ("reported", format!("plan recorded; would run under {runner}")),
        Outcome::Wrapped { runner } => ("wrapped", runner.clone()),
        Outcome::Refused(w) => ("refused", w.clone()),
    }
}

/// Wrap `inner` (the provider command line) for `lane`. `Ok(None)`: launch as
/// is. `Ok(Some(cmd))`: launch this instead. `Err(why)`: do not launch.
pub fn wrap_with(
    home: &Path,
    lane: &str,
    _work_dir: &Path,
    inner: &str,
    mode: Mode,
    rn: &Runner,
    plan_of: impl FnOnce() -> Option<Plan>,
) -> (Result<Option<String>, String>, Outcome, Option<Plan>) {
    if mode == Mode::Off {
        return (Ok(None), Outcome::Off, None);
    }
    let Some(mut p) = plan_of() else {
        return (Ok(None), Outcome::NotBoundary, None);
    };
    if mode == Mode::Report {
        return (Ok(None), Outcome::Reported { runner: rn.name().into() }, Some(p));
    }
    let q = super::session_verbs::sh_quote;
    let relay = super::model_relay::wanted();
    let inner = &if relay {
        without_sign_in(&mut p);
        format!("{}{inner}", super::model_relay::launch_prefix(lane))
    } else {
        inner.to_string()
    };
    prepare(&p);
    if relay {
        if let Some(at) = key_traces(&p, super::model_relay::key_for(home, lane).as_deref()) {
            counters::bump("refused_key_trace");
            let msg = format!("refusing to start {lane}: {at} holds part of the model key, and a sealed worker could read it there. Take it out of that file.");
            return (Err(msg), Outcome::Refused("a file it can read holds part of the model key".into()), Some(p));
        }
    }
    match rn {
        Runner::Bwrap => {
            make_attachments(home, lane);
            for m in p.mounts.iter().filter(|m| m.kind == "tmp" || (m.kind == "rw" && !Path::new(&m.path).exists())) {
                // The private /tmp and the worker's own status and transcript
                // folders are created; a missing work folder is not invented.
                if m.kind == "tmp" || m.path.contains("/status-events/") || m.path.contains("/.claude/projects/") {
                    if let Err(e) = std::fs::create_dir_all(&m.path) {
                        tracing::warn!(error = %e, verdict = "customer_isolation_mount_missing", "a private folder for the boundary could not be created");
                    }
                }
            }
            // A network of its own (sealed_net.rs). Git and anything else run from outside this server get one with no way out.
            let mut enter: Vec<String> = vec![];
            let mut own_net = vec![];
            if super::sealed_net::wanted() {
                own_net.push("--unshare-net".to_string());
                if tokio::runtime::Handle::try_current().is_ok() {
                    let ready = super::sealed_net::serve(home, lane).and_then(|()| std::env::current_exe().map_err(|e| e.to_string()));
                    let exe = match ready {
                        Ok(exe) => exe,
                        Err(why) => return (Err(refusal_message(lane, &p.boundary.layer, &why)), Outcome::Refused(why), Some(p)),
                    };
                    enter = super::sealed_net::enter(&exe, makes_its_own_sandbox(super::cli_sandbox::mode(), inner, &p)).iter().map(|s| q(s)).collect();
                    let folder = super::sealed_net::folder(home, lane).to_string_lossy().into_owned();
                    p.mounts.push(Mount { kind: "ro", path: super::sealed_net::INSIDE.into(), source: "this worker's ways out: amux, its model, the proxy".into(), from: Some(folder) });
                    p.mounts.push(Mount { kind: "ro", path: exe.to_string_lossy().into_owned(), source: "amux's own program, which carries them".into(), from: None });
                }
            }
            let args: Vec<String> = bwrap_args(&p).into_iter().chain(own_net).map(|s| q(&s)).collect();
            // The names go before bwrap starts: with them only unset inside, its first process still showed them all.
            let drop: String = secret_names(home, lane, relay).iter().map(|k| format!("-u {} ", q(k))).collect();
            // And of the rest, only what is on the list: a name nobody thought of stays out.
            let cmd = format!("env {} {drop}bwrap {} -- {}{}/bin/sh -c {}", only_these(&passed_names(home, lane)), args.join(" "), enter.join(" "), if enter.is_empty() { "" } else { " " }, q(inner));
            (Ok(Some(cmd)), Outcome::Wrapped { runner: "bwrap".into() }, Some(p))
        }
        Runner::Docker { image } => {
            if let Err(e) = std::fs::create_dir_all(private_tmp(home, lane)) {
                tracing::warn!(error = %e, verdict = "customer_isolation_mount_missing", "the boundary's private tmp could not be created");
            }
            let mut args = docker_args(&p, image);
            if relay {
                while let Some(i) = args.windows(2).position(|w| w[0] == "-e" && super::model_relay::MODEL_KEYS.contains(&w[1].as_str())) {
                    args.drain(i..i + 2);
                }
            }
            let args: Vec<String> = args.iter().map(|s| q(s)).collect();
            let cmd = format!("docker {} /bin/sh -c {}", args.join(" "), q(inner));
            (Ok(Some(cmd)), Outcome::Wrapped { runner: "docker".into() }, Some(p))
        }
        Runner::Unavailable(why) => {
            let msg = refusal_message(lane, &p.boundary.layer, why);
            (Err(msg), Outcome::Refused(why.clone()), Some(p))
        }
    }
}

fn refusal_message(lane: &str, layer: &str, why: &str) -> String {
    format!(
        "refusing to start {lane}: it is inside a customer boundary ({layer}) and {MODE_ENV}=enforce, \
         but no isolation runner is available here ({why}). Install bwrap, set {RUNNER_ENV}=docker \
         with {IMAGE_ENV}, or set {MODE_ENV}=report to launch it unwrapped."
    )
}

/// Whether `/start` must refuse `lane` before it answers. `/start` launches
/// in the background and answers 202, so a refusal found only inside the
/// launch reached the caller as "starting" and nothing ever started. The
/// launch still checks again through [`wrap`]; this asks the same two
/// questions up front.
pub fn start_refusal(home: &Path, lane: &str) -> Option<String> {
    if mode() != Mode::Enforce {
        return None;
    }
    let b = boundary_for(home, lane)?;
    match runner() {
        Runner::Unavailable(why) => Some(refusal_message(lane, &b.layer, &why)),
        _ => None,
    }
}

/// The launch hook: `session_verbs` calls this with the final provider line.
pub fn wrap(home: &Path, lane: &str, work_dir: &Path, inner: &str) -> Result<Option<String>, String> {
    let m = mode();
    // Only a boundary worker pays for the runner probe.
    if m == Mode::Off || boundary_for(home, lane).is_none() {
        let o = if m == Mode::Off { Outcome::Off } else { Outcome::NotBoundary };
        record(home, lane, &o, None);
        return Ok(None);
    }
    let rn = runner();
    let (r, o, p) = wrap_with(home, lane, work_dir, inner, m, &rn, || plan(home, lane, work_dir));
    record(home, lane, &o, p.as_ref());
    r
}

/// The worker's own copies, made before its first launch and refreshed when the owner's change.
fn prepare(p: &Plan) {
    for m in p.mounts.iter() {
        let Some(from) = m.from.as_deref().map(Path::new) else { continue };
        let (real, newer) = (Path::new(&m.path), |a: &Path, b: &Path| {
            let t = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
            t(a) > t(b)
        });
        let made = if real.is_file() {
            from.parent().map(std::fs::create_dir_all).transpose()
                .and_then(|_| if !from.exists() || newer(real, from) { std::fs::copy(real, from).map(|_| ()) } else { Ok(()) })
        } else {
            std::fs::create_dir_all(from)
        };
        if let Err(e) = made {
            tracing::warn!(error = %e, path = %from.display(), verdict = "customer_isolation_mount_missing", "a worker's own copy could not be made");
        }
    }
}

/// Claude Code keeps the end of each API key somebody approved in ~/.claude.json, and older ones kept a whole key there. A
/// worker that never holds a key needs neither, so its own copy loses them. Then: whether any of the CLI's files this worker
/// can read still holds the end of `key`, and which.
fn key_traces(p: &Plan, key: Option<&str>) -> Option<String> {
    let mut files: Vec<PathBuf> = vec![];
    for m in &p.mounts {
        let at = Path::new(m.origin());
        if m.path.ends_with("/.claude.json") {
            let read = std::fs::read_to_string(at).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok());
            if let Some(mut v) = read {
                let had = v.as_object_mut().map(|o| ["customApiKeyResponses", "primaryApiKey"].iter().filter(|k| o.remove(**k).is_some()).count()).unwrap_or(0);
                // Only ever its own copy: `from` is set for it, and the owner's file is not touched.
                if had > 0 && m.from.is_some() {
                    if let Err(e) = std::fs::write(at, v.to_string()) {
                        tracing::warn!(error = %e, verdict = "customer_isolation_mount_missing", "a worker's own copy could not be made");
                    }
                }
            }
            files.push(at.into());
        } else if m.path.contains("/.claude/") && at.is_file() {
            files.push(at.into());
        } else if m.path.ends_with("/.claude") {
            files.extend(std::fs::read_dir(at).into_iter().flatten().flatten().map(|e| e.path()).filter(|f| f.is_file()));
        }
    }
    let end = key.filter(|k| k.len() >= 24 && k.is_ascii()).map(|k| &k[k.len() - 16..])?;
    files.into_iter().find(|f| std::fs::read(f).is_ok_and(|b| b.windows(end.len()).any(|w| w == end.as_bytes()))).map(|f| f.display().to_string())
}

/// Names in this server's environment that are not the worker's: its own keys, and the way to the system's
/// sockets. A key the worker's own settings name stays. What an agent CLI signs in with goes, wherever it is set, when the
/// worker reaches its model through the relay (model_relay.rs), and stays when it does not.
fn secret_names(home: &Path, lane: &str, relay: bool) -> Vec<String> {
    use super::model_relay::MODEL_KEYS as CLI;
    let mut out: Vec<String> = ["AMUX_AUTH_TOKEN", "AMUX_TOKEN", "DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR", "SSH_AUTH_SOCK", "INVOCATION_ID",
        "JOURNAL_STREAM", "MANAGERPID", "SYSTEMD_EXEC_PID", "MEMORY_PRESSURE_WATCH", "MEMORY_PRESSURE_WRITE"].iter().map(|s| s.to_string()).collect();
    if relay {
        out.extend(CLI.iter().map(|s| s.to_string()));
    }
    let load = |p: &Path| super::session_verbs::EnvFile::load(p);
    let own: Vec<_> = crate::environment::scope_env_layers(home, lane).iter().map(|p| load(p)).collect();
    for k in load(&home.join("server.env")).keys() {
        if super::worker_identity::credential_like(&k) && !CLI.contains(&k.as_str()) && !own.iter().any(|f| f.get(&k).is_some()) && !out.contains(&k)
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            out.push(k);
        }
    }
    out
}

/// What of this server's environment a sealed worker gets, as an extended regular expression over whole names: a terminal's own,
/// who the worker is and how it reaches amux, the way out, and how its agent CLI, git and reports are set up.
const PASSED: &str = "PATH|HOME|USER|LOGNAME|SHELL|PWD|TMPDIR|LANG|LANGUAGE|LC_[A-Z]+|TZ|TERM|COLORTERM|TERM_PROGRAM|TERM_PROGRAM_VERSION|COLUMNS|LINES|EDITOR|VISUAL|PAGER|\
(HTTP|HTTPS|NO|ALL)_PROXY|(http|https|no|all)_proxy|SSL_CERT_FILE|SSL_CERT_DIR|NODE_EXTRA_CA_CERTS|\
AMUX_SESSION|AMUX_WORKER|AMUX_WORKER_TOKEN|AMUX_URL|AMUX_HOME|AMUX_ISOLATED_WORKER|AMUX_STATUS_[A-Z_]+|\
(CC|CLAUDE|ANTHROPIC|OTEL|GIT|DISABLE)_[A-Z0-9_]+|IS_SANDBOX";

/// PASSED, and what the owner set for this worker, its groups or everyone, by name.
fn passed_names(home: &Path, lane: &str) -> String {
    let mut out = PASSED.to_string();
    for f in crate::environment::scope_env_layers(home, lane).iter().map(|p| super::session_verbs::EnvFile::load(p)) {
        for k in f.keys() {
            if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                out.push('|');
                out.push_str(&k);
            }
        }
    }
    out
}

/// `-u NAME` for each name in the environment this runs in that is not one of `names`. Asked there, since the shell that starts a
/// worker adds to what this server has. A line inside a value can look like a name: unsetting one that is not there does nothing.
fn only_these(names: &str) -> String {
    format!("$(env | sed -n 's/^\\([A-Za-z_][A-Za-z0-9_]*\\)=.*/\\1/p' | grep -vxE {} | sed 's/^/-u /')", super::session_verbs::sh_quote(names))
}

/// Whether `lane` runs sealed: inside a boundary that is enforced.
pub fn sealed(home: &Path, lane: &str) -> bool {
    mode() == Mode::Enforce && boundary_for(home, lane).is_some()
}

/// Why a program this server cannot start inside the boundary is not started for `lane` at all.
pub fn unsealed_refusal(lane: &str, what: &str) -> Option<String> {
    if !sealed(&crate::config::amux_home(), lane) {
        return None;
    }
    counters::bump("unsealed_refused");
    tracing::warn!(session = lane, what, measured = true, n_considered = 1, verdict = "customer_isolation_unsealed_refused",
        "a boundary worker's program was not started, because it would run outside the boundary");
    Some(format!("{lane} is inside a customer boundary, and {what} cannot be started inside one yet"))
}

/// The most one file handed over by a sealed worker may hold: an email's attachments are smaller than this.
const COPY_MAX: u64 = 64 * 1024 * 1024;

/// This server's own copy of a file `lane` names in a request, taken now. Whoever approves the request and whatever is sent
/// later get these bytes: the worker cannot change them, and a link it made leads nowhere (security, 2026-12-26: a link named
/// report.pdf had the server read its database for a worker).
pub fn take_copy(home: &Path, lane: &str, raw: &str) -> Result<PathBuf, String> {
    let (p, path) = named_by(home, lane, raw)?;
    // Beside the home's other folders and not in a hidden one: what is offered from there may be shown.
    copy_for(&p, &path, &user_home().join("amux-sent").join(safe_name(lane)))
}

/// The same file opened to be looked at and not kept: in a folder `lane` was given, and never through a link.
pub fn open_named(home: &Path, lane: &str, raw: &str) -> Result<std::fs::File, String> {
    let (p, path) = named_by(home, lane, raw)?;
    if !seen(&p, &path) {
        return Err("it is not in a folder this worker has".into());
    }
    open_plainly(&p, &path)
}

fn named_by(home: &Path, lane: &str, raw: &str) -> Result<(Plan, PathBuf), String> {
    let work = super::session_verbs::EnvFile::load(&home.join("sessions").join(format!("{lane}.env"))).get("CC_DIR")
        .map(|d| expand(&user_home(), d.trim().trim_matches('"')));
    let p = work.and_then(|w| plan(home, lane, &w)).ok_or("this worker has no folder of its own")?;
    let raw = raw.trim();
    let named = raw.strip_prefix("~/").map(|rest| user_home().join(rest)).unwrap_or_else(|| PathBuf::from(raw));
    Ok((p, as_written(&named)))
}

/// `p` with `.` and `..` folded and nothing looked up. `capabilities::normalize` follows links on the way, so a link in the
/// path would be gone before anything here could refuse it.
fn as_written(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

fn copy_for(p: &Plan, path: &Path, to: &Path) -> Result<PathBuf, String> {
    use std::io::{Read, Write};
    use std::os::unix::fs::OpenOptionsExt;
    if !seen(p, path) {
        return Err("it is not in a folder this worker has".into());
    }
    let name = path.file_name().ok_or("it is not a file")?;
    let f = open_plainly(p, path)?;
    let m = f.metadata().map_err(|e| e.to_string())?;
    if !m.is_file() {
        return Err("it is not a file (a folder cannot be handed over from inside a boundary)".into());
    }
    if m.len() > COPY_MAX {
        return Err(format!("it is larger than {} MB", COPY_MAX >> 20));
    }
    let dir = to.join(ulid::Ulid::new().to_string());
    let made = std::fs::create_dir_all(&dir).and_then(|()| {
        let out = dir.join(name);
        let mut w = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o400).open(&out)?;
        // It may grow while it is read: never past the limit.
        let n = std::io::copy(&mut f.take(COPY_MAX + 1), &mut w)?;
        w.flush()?;
        if n > COPY_MAX { Err(std::io::Error::other("it grew past the limit while it was read")) } else { Ok(out) }
    });
    made.map_err(|e| format!("it could not be copied: {e}"))
}

/// Open `path` for reading, one folder at a time from the outermost folder this worker was given, never through a link.
fn open_plainly(p: &Plan, path: &Path) -> Result<std::fs::File, String> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let root = p.mounts.iter().filter(|m| (m.kind == "rw" || m.kind == "ro") && m.from.is_none() && path.starts_with(&m.path))
        .min_by_key(|m| Path::new(&m.path).components().count()).ok_or("it is not in a folder this worker has")?;
    let rest = path.strip_prefix(&root.path).map_err(|e| e.to_string())?;
    let mut parts = Vec::new();
    for c in rest.components() {
        match c {
            std::path::Component::Normal(n) => parts.push(std::ffi::CString::new(n.as_bytes()).map_err(|_| "it has a name no file can have")?),
            _ => return Err("its path is not a plain one".into()),
        }
    }
    let last = parts.len().checked_sub(1).ok_or("it is a folder")?;
    let mut at: OwnedFd = std::fs::File::open(&root.path).map_err(|e| e.to_string())?.into();
    for (i, n) in parts.iter().enumerate() {
        // O_NONBLOCK: a pipe with nobody writing would hold this request for ever.
        let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | if i == last { libc::O_NONBLOCK } else { libc::O_DIRECTORY };
        // SAFETY: `at` is an open folder, `n` a NUL-terminated name, and the result is checked before it is owned.
        let fd = unsafe { libc::openat(at.as_raw_fd(), n.as_ptr(), flags) };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            return Err(if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) { "a link is in its path".into() } else { e.to_string() });
        }
        // SAFETY: `fd` was just opened here and nothing else owns it.
        at = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    Ok(at.into())
}

fn seen(p: &Plan, path: &Path) -> bool {
    // Its /tmp is not this server's, so no path there means the same file to both.
    if ["/tmp", "/private/tmp", "/proc", "/dev"].iter().any(|t| path.starts_with(t)) && !p.mounts.iter().any(|m| m.kind == "rw" && path.starts_with(&m.path)) {
        return false;
    }
    // In a folder it was given. What the whole machine shows (the system's own files) is not the worker's to hand over.
    p.mounts.iter().filter(|m| m.kind != "tmp" && path.starts_with(&m.path)).max_by_key(|m| Path::new(&m.path).components().count())
        .is_some_and(|m| m.kind != "hide" && m.from.is_none())
}

// ── Git ─────────────────────────────────────────────────────────────────────
//
// A repository's own settings name programs git runs (`core.fsmonitor`, filters, hooks), and this server runs git
// in workers' folders from more than a hundred places. On a server with boundaries `git` is therefore this
// binary: in a folder a sealed worker can write, git runs inside that worker's boundary, where such a program
// reaches nothing the worker does not reach already.

const GIT_SHIM: &str = "sealed-git";

/// Whether the `git` this server finds is the sealed one.
fn git_sealed(home: &Path) -> bool {
    let dir = home.join("isolation").join("bin");
    dir.join("git").is_file() && std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).find(|d| d.join("git").is_file())) == Some(dir)
}

/// Put the sealed `git` first on this server's own PATH. Called once, when settings are loaded.
pub fn install_git(home: &Path) {
    if mode() != Mode::Enforce || !cfg!(target_os = "linux") {
        return;
    }
    let dir = home.join("isolation").join("bin");
    let made = std::env::current_exe().and_then(|exe| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(&dir)?;
        let (tmp, f) = (dir.join(".git.new"), dir.join("git"));
        std::fs::write(&tmp, format!("#!/bin/sh\nexec {} {GIT_SHIM} \"$@\"\n", super::session_verbs::sh_quote(&exe.to_string_lossy())))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&tmp, &f)
    });
    match made {
        Ok(()) => {
            let path = std::env::var("PATH").unwrap_or_default();
            if !std::env::split_paths(&path).any(|d| d == dir) {
                std::env::set_var("PATH", format!("{}:{path}", dir.display()));
            }
        }
        // Settings load before the log does, so this goes to the service's own output; `git_sealed` in
        // /api/contract/counters says it for as long as it is so.
        Err(e) => eprintln!("verdict=customer_isolation_git_unsealed git in a sealed worker's folder runs OUTSIDE its boundary: {e}"),
    }
}

/// Every folder a git command works in: where it runs, what it names, and the repository each belongs to.
fn git_places(cwd: &Path, args: &[String], env: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let mut at: Vec<PathBuf> = vec![cwd.to_path_buf()];
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        let v = match a.as_str() {
            "-C" | "--git-dir" | "--work-tree" => it.peek().map(|s| s.to_string()),
            _ => a.strip_prefix("--git-dir=").or_else(|| a.strip_prefix("--work-tree=")).map(String::from).or_else(|| a.starts_with('/').then(|| a.clone())),
        };
        at.extend(v.map(|v| cwd.join(v)));
    }
    at.extend(["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"].iter().filter_map(|k| env(k)).map(|v| cwd.join(v)));
    let mut out: Vec<PathBuf> = Vec::new();
    for p in at {
        let p = really(&p);
        // A worktree's `.git` is a file naming the repository, which can be in a worker's folder when the worktree is not.
        for d in p.ancestors() {
            if let Ok(s) = std::fs::read_to_string(d.join(".git")) {
                if let Some(g) = s.lines().find_map(|l| l.strip_prefix("gitdir:")) {
                    out.push(really(&d.join(g.trim())));
                }
            }
            if d.join(".git").exists() {
                break;
            }
        }
        out.push(p);
    }
    out
}

/// Where `p` is once every link in it is followed, as git will. What is not there yet is under the last folder that is.
fn really(p: &Path) -> PathBuf {
    let p = super::capabilities::normalize(p);
    let mut missing = vec![];
    let mut at = p.as_path();
    loop {
        if let Ok(r) = std::fs::canonicalize(at) {
            return missing.iter().rev().fold(r, |r, n| r.join(n));
        }
        // A link to nothing is not a folder that is missing: what it names can appear later.
        if std::fs::symlink_metadata(at).is_ok() {
            return PathBuf::from("/dev/null/a-link-to-nothing");
        }
        match (at.parent(), at.file_name()) {
            (Some(up), Some(n)) => {
                missing.push(n);
                at = up;
            }
            _ => return p.clone(),
        }
    }
}

/// The checkout this server made for `lane`, from its own record (fanout_workspace.rs, in a folder no sandbox shows). One that
/// is a link now, or has one in its path, is not the one that was made: a worker can write where some of them are.
fn own_checkout(home: &Path, lane: &str) -> Option<PathBuf> {
    let made = PathBuf::from(crate::fanout_workspace::load(home, lane)?.path);
    (made.is_absolute() && made == super::capabilities::normalize(&made) && really(&made) == made).then_some(made)
}

/// What git in `lane`'s boundary needs beyond the lane's own plan, or why it may not run. A repository's files and git's
/// arguments name places; neither decides what is opened (security, 2026-12-26).
fn git_mounts(home: &Path, lane: &str, p: &Plan, places: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let has: Vec<PathBuf> = p.mounts.iter().filter(|m| (m.kind == "rw" || m.kind == "ro") && m.from.is_none()).map(|m| really(Path::new(&m.path))).collect();
    let made = own_checkout(home, lane);
    let mut add: Vec<PathBuf> = vec![];
    for x in places {
        if has.iter().any(|m| x.starts_with(m)) {
            continue;
        }
        let Some(one) = made.as_ref().filter(|m| x.starts_with(m)) else {
            return Err(format!("{} is not this worker's", x.display()));
        };
        if one.is_dir() && !add.contains(one) {
            add.push(one.clone());
        }
    }
    Ok(add)
}

/// The sealed worker that can write one of `places`, if any.
fn sealed_writer(home: &Path, hd: &Path, places: &[PathBuf]) -> Option<String> {
    for (lane, dir) in super::capabilities::worker_folders(home) {
        if boundary_for(home, &lane).is_none() {
            continue;
        }
        let mut writes = vec![dir];
        for l in super::capabilities::layers(home, &lane, super::capabilities::FOLDERS_KEY) {
            writes.extend(split_list(&l.value).iter().filter(|g| *g != "*").map(|g| expand(hd, g)));
        }
        if writes.iter().map(|w| std::fs::canonicalize(w).unwrap_or_else(|_| w.clone())).any(|w| places.iter().any(|p| p.starts_with(&w))) {
            return Some(lane);
        }
    }
    None
}

/// `amux-server-rs sealed-git ARGS...`, reached through the wrapper above. None for any other arguments.
pub fn main_if_called() -> Option<i32> {
    use std::os::unix::process::CommandExt;
    let mut argv = std::env::args();
    if argv.nth(1)? != GIT_SHIM {
        return None;
    }
    let args: Vec<String> = argv.collect();
    let home = crate::config::amux_home();
    let ours = home.join("isolation").join("bin");
    let path = std::env::var("PATH").unwrap_or_default();
    let rest: Vec<PathBuf> = std::env::split_paths(&path).filter(|d| *d != ours).collect();
    let Some(git) = rest.iter().map(|d| d.join("git")).find(|f| f.is_file()) else {
        eprintln!("git is not installed");
        return Some(127);
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let clean = std::env::join_paths(&rest).unwrap_or_default();
    let places = git_places(&cwd, &args, &|k| std::env::var(k).ok());
    let Some(lane) = (mode() == Mode::Enforce).then(|| sealed_writer(&home, &user_home(), &places)).flatten() else {
        let e = std::process::Command::new(&git).args(&args).env("PATH", clean).exec();
        eprintln!("git could not be started: {e}");
        return Some(126);
    };
    let q = super::session_verbs::sh_quote;
    let line = std::iter::once(q(&git.to_string_lossy())).chain(args.iter().map(|a| q(a))).collect::<Vec<_>>().join(" ");
    // The probe is not repeated for every git command; a runner that is missing fails here, closed.
    let own = super::session_verbs::EnvFile::load(&home.join("sessions").join(format!("{lane}.env"))).get("CC_DIR").map(|d| expand(&user_home(), d.trim().trim_matches('"')));
    let made = own.and_then(|own| plan_in(&home, &lane, &own, &user_home(), &path)).ok_or_else(|| "it has no folder of its own".to_string())
        .and_then(|p| git_mounts(&home, &lane, &p, &places).map(|add| (p, add)));
    let (mut p, add) = match made {
        Ok(x) => x,
        Err(why) => {
            eprintln!("verdict=customer_isolation_git_refused git in {lane}'s folder was not run: {why}");
            return Some(126);
        }
    };
    p.mounts.extend(add.into_iter().map(|x| Mount { kind: "rw", path: x.to_string_lossy().into_owned(), source: "the checkout this server keeps for it".into(), from: None }));
    p.work_dir = really(&cwd).to_string_lossy().into_owned();
    let (cmd, _, _) = wrap_with(&home, &lane, &cwd, &format!("exec {line}"), Mode::Enforce, &Runner::Bwrap, || Some(p));
    let Ok(Some(cmd)) = cmd else {
        eprintln!("git in {lane}'s folder was not run: it is inside a customer boundary that could not be entered");
        return Some(126);
    };
    let e = std::process::Command::new("/bin/sh").args(["-c", &format!("exec {cmd}")]).env("PATH", clean).exec();
    eprintln!("git could not be started: {e}");
    Some(126)
}

/// A command THIS SERVER runs for a worker (its shell schedule, a schedule's check, an event's shell
/// action, a card's verify command), as it has to be run: inside the worker's boundary when it has one.
/// Without this a boundary worker left its boundary by asking amux to run the command instead (found
/// before the first customer server went live, 2026-12-25). `Err` is the reason it may not run at all.
/// `also` is one more folder the command needs, such as the checkout a verify command tests.
pub fn server_command(lane: &str, cmd: &str, also: Option<&Path>) -> Result<String, String> {
    let home = crate::config::amux_home();
    let m = mode();
    if m == Mode::Off || boundary_for(&home, lane).is_none() {
        return Ok(cmd.to_string());
    }
    server_command_in(&home, lane, cmd, also, m, &runner(), &user_home())
}

fn server_command_in(home: &Path, lane: &str, cmd: &str, also: Option<&Path>, m: Mode, rn: &Runner, hd: &Path) -> Result<String, String> {
    // Its folder. A lane that has none, or no longer exists, gets an empty one of its own: never the home.
    let dir = super::session_verbs::EnvFile::load(&home.join("sessions").join(format!("{lane}.env"))).get("CC_DIR")
        .map(|d| expand(hd, d.trim().trim_matches('"')))
        .unwrap_or_else(|| home.join("isolation").join("no-folder"));
    if dir.starts_with(home.join("isolation")) {
        std::fs::create_dir_all(&dir).map_err(|e| format!("no folder to run it in: {e}"))?;
    }
    let (r, o, p) = wrap_with(home, lane, &dir, &format!("{SHELL_JOB}{}", super::session_verbs::sh_quote(cmd)), m, rn, || {
        let mut p = plan_in(home, lane, &dir, hd, &std::env::var("PATH").unwrap_or_default())?;
        if let Some(a) = also {
            p.mounts.push(Mount { kind: "rw", path: super::capabilities::normalize(a).to_string_lossy().into_owned(), source: "the checkout this command is about".into(), from: None });
        }
        // The script an owner's schedule keeps with amux: that one file, by its own name.
        let kept = home.join("schedule-artifacts");
        for w in cmd.split(|c: char| c.is_whitespace() || "'\"|;&()".contains(c)) {
            let f = Path::new(w);
            if f.parent() == Some(kept.as_path()) && f.is_file() {
                p.mounts.push(Mount { kind: "ro", path: w.to_string(), source: "this schedule's script".into(), from: None });
            }
        }
        Some(p)
    });
    let (verdict, detail) = outcome_str(&o);
    counters::bump(verdict);
    tracing::info!(session = lane, verdict = %format!("customer_isolation_{verdict}"), %detail, mounts = p.map(|p| p.mounts.len()).unwrap_or(0),
        measured = true, n_considered = 1, "customer isolation for a command the server runs for a worker");
    r.map(|w| w.unwrap_or_else(|| cmd.to_string()))
}

fn state_path(home: &Path) -> PathBuf {
    home.join("isolation").join("launches.json")
}

fn now_s() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn record(home: &Path, lane: &str, o: &Outcome, p: Option<&Plan>) {
    let (verdict, detail) = outcome_str(o);
    counters::bump(verdict);
    if matches!(o, Outcome::NotBoundary) {
        return;
    }
    tracing::info!(session = lane, verdict = %format!("customer_isolation_{verdict}"), %detail,
        mounts = p.map(|p| p.mounts.len()).unwrap_or(0),
        measured = true, n_considered = 1, "customer isolation at launch (governance PR 17)");
    let path = state_path(home);
    let mut all: BTreeMap<String, Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    all.insert(lane.to_string(), json!({ "status": verdict, "detail": detail, "at": now_s(),
        "mounts": p.map(|p| p.mounts.len()).unwrap_or(0) }));
    if let Some(d) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(d) {
            tracing::warn!(error = %e, verdict = "customer_isolation_state_unsaved", "the isolation launch record folder could not be created");
        }
    }
    if let Err(e) = std::fs::write(&path, serde_json::to_vec_pretty(&all).unwrap_or_default()) {
        tracing::warn!(error = %e, verdict = "customer_isolation_state_unsaved", "the isolation launch record was not saved");
    }
}

fn last_launch(home: &Path, lane: &str) -> Option<Value> {
    std::fs::read_to_string(state_path(home))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get(lane).cloned())
}

// ── View and counters ───────────────────────────────────────────────────────

fn runner_json(rn: &Runner) -> Value {
    match rn {
        Runner::Bwrap => json!({"name": "bwrap", "available": true, "measured": true}),
        Runner::Docker { image } => json!({"name": "docker", "available": true, "image": image, "measured": true}),
        Runner::Unavailable(why) => json!({"name": "unavailable", "available": false, "reason": why, "measured": true}),
    }
}

pub fn view_for(home: &Path, lane: &str, work_dir: &Path) -> Value {
    let m = mode();
    let p = plan(home, lane, work_dir);
    let rn = if p.is_some() { runner() } else { Runner::Unavailable("not measured: the worker is not in a boundary".into()) };
    let status = match (&p, m, &rn) {
        (None, _, _) => "not_boundary",
        (Some(_), Mode::Off, _) => "off",
        (Some(_), Mode::Report, _) => "report_only",
        (Some(_), Mode::Enforce, Runner::Unavailable(_)) => "refused_no_runner",
        (Some(_), Mode::Enforce, _) => "enforced",
    };
    json!({
        "worker": lane,
        "mode": m.as_str(),
        "status": status,
        "boundary": p.as_ref().map(|p| json!({"layer": p.boundary.layer, "group": p.boundary.group})),
        "runner": runner_json(&rn),
        "mounts": p.as_ref().map(|p| p.mounts.iter().map(|x| json!({"kind": x.kind, "path": x.path, "source": x.source})).collect::<Vec<_>>()).unwrap_or_default(),
        "network": "shared with the host (A2); AMUX_CAP_NETWORK is enforced by the CLI sandbox (PR 16)",
        "applies": "at the worker's next launch; a running worker is never changed",
        "last_launch": last_launch(home, lane),
        "measured": true,
        "n_considered": p.as_ref().map(|p| p.mounts.len()).unwrap_or(0),
    })
}

pub async fn view(
    State(_state): State<super::AppState>,
    AxPath(name): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    let home = crate::config::amux_home();
    let human = super::human_proof::proven(&headers).is_some();
    let me = super::capabilities::acting_worker(&home, &headers);
    if !human && me.as_deref() != Some(name.as_str()) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "a worker may read only its own isolation plan", "code": "isolation_view_refused"})),
        )
            .into_response();
    }
    let env = home.join("sessions").join(format!("{name}.env"));
    if !env.exists() {
        return (StatusCode::NOT_FOUND, Json(json!({"error": format!("no worker named {name}")}))).into_response();
    }
    let dir = super::session_verbs::EnvFile::load(&env)
        .get("CC_DIR")
        .map(|d| expand(&user_home(), d))
        .unwrap_or_else(user_home);
    Json(view_for(&home, &name, &dir)).into_response()
}

pub mod counters {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    static C: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
    pub fn bump(key: &str) {
        if let Ok(mut c) = C.lock() {
            *c.entry(key.to_string()).or_default() += 1;
        }
    }
    pub fn snapshot() -> BTreeMap<String, u64> {
        C.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

/// The A5 diagnostic, served in `GET /api/contract/counters` as `customer_isolation`.
pub fn report() -> Value {
    let c = counters::snapshot();
    // The settings say what a new worker gets; the running ones say what they have (sealed_live.rs).
    // Null, never true, when the running ones could not be read.
    let (nets, keys, live) = match super::sealed_live::measured() {
        Some((n, k, v)) => (Some(n), Some(k), v),
        None => (None, None, json!({ "measured": false, "why": "this system has no /proc" })),
    };
    let agrees = |set: bool, running: Option<bool>| if set { json!(running) } else { json!(false) };
    json!({
        "mode": mode().as_str(),
        "measured": true,
        "n_considered": c.values().sum::<u64>(),
        "counts": c,
        // A worker that can drop its name is not held to its list of routes.
        "git_sealed": git_sealed(&crate::config::amux_home()),
        "workers_hold_no_model_key": agrees(super::model_relay::on(), keys),
        "running_workers": live,
        // False while the line above is true: sealed workers have no model.
        "model_relay_listening": super::model_relay::listening(),
        "workers_have_a_network_of_their_own": agrees(mode() == Mode::Enforce && super::sealed_net::wanted() && matches!(runner(), Runner::Bwrap), nets),
        "holds": mode() == Mode::Enforce && super::worker_identity::mode() == super::worker_identity::Mode::Enforce
            && super::loopback_trust::mode() == super::worker_identity::Mode::Enforce,
        "needs": ["AMUX_CUSTOMER_ISOLATION=enforce", "AMUX_WORKER_IDENTITY=enforce", "AMUX_LOOPBACK_TRUST=enforce"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fx {
        _t: tempfile::TempDir,
        home: PathBuf,
        hd: PathBuf,
    }

    #[test]
    fn a_settings_file_alone_does_not_loosen_the_filter_on_system_calls() {
        use crate::api::cli_sandbox::Mode as Cli;
        let with = |path: &str| Plan { boundary: Boundary { layer: "worker".into(), group: None }, work_dir: "/".into(),
            mounts: vec![Mount { kind: "ro", path: path.into(), source: "x".into(), from: None }] };
        let written = with("/h/.amux/sandbox/desk.claude-settings.json");
        assert!(!makes_its_own_sandbox(Cli::Report, "claude", &written) && !makes_its_own_sandbox(Cli::Off, "claude", &written));
        assert!(makes_its_own_sandbox(Cli::Enforce, "claude --model sonnet", &written));
        assert!(!makes_its_own_sandbox(Cli::Enforce, &format!("{SHELL_JOB}'claude'"), &written), "a schedule, whatever it runs");
        assert!(!makes_its_own_sandbox(Cli::Enforce, "claude", &with("/h/x")));
    }

    #[test]
    fn a_worker_sees_the_files_attached_to_its_own_messages_and_no_others() {
        let f = setup();
        let (up, mine) = (f.home.join("uploads"), attachments(&f.home, "contoso"));
        std::fs::create_dir_all(&up).unwrap();
        for n in ["a1-plan.pdf", "b2-other.pdf", ".completed-1.json"] {
            std::fs::write(up.join(n), n).unwrap();
        }
        let at = up.to_string_lossy();
        copy_attachments(&f.home, "contoso", &format!("read @{at}/a1-plan.pdf, then {at}/../amux.db and {at}/.completed-1.json and {at}/gone.pdf"));
        let got: Vec<_> = std::fs::read_dir(&mine).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert_eq!(got, ["a1-plan.pdf"]);
        assert_ne!(mine, attachments(&f.home, "fabrikam"));
        // A worker that was never sent anything has the folder from its first start, or it could not see what comes later.
        let new = attachments(&f.home, "fabrikam");
        assert!(!new.exists());
        let _ = wrap_with(&f.home, "fabrikam", &f.home, "true", Mode::Enforce, &Runner::Bwrap, || {
            Some(Plan { boundary: Boundary { layer: "worker".into(), group: None }, mounts: vec![], work_dir: "/".into() })
        });
        assert!(new.is_dir());
    }

    fn setup() -> Fx {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("amux");
        let hd = t.path().join("user");
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::create_dir_all(home.join("env")).unwrap();
        std::fs::create_dir_all(home.join("hooks")).unwrap();
        std::fs::create_dir_all(home.join("tls")).unwrap();
        std::fs::write(home.join("tls/cert.pem"), "c").unwrap();
        std::fs::write(home.join("tls/key.pem"), "k").unwrap();
        for (w, d, tags) in [("contoso", "customers/contoso", "acme"), ("contoso-2", "customers/contoso/extra", "acme"),
                             ("fabrikam", "customers/fabrikam", "beta"), ("helper", "tools", "amux")] {
            let dir = hd.join(d);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(home.join("sessions").join(format!("{w}.env")),
                format!("CC_DIR={}\nCC_TAGS={tags}\n", dir.display())).unwrap();
        }
        std::fs::write(home.join("env/acme.env"), format!("{KEY}=boundary\n")).unwrap();
        std::fs::write(home.join("env/beta.env"), format!("{KEY}=boundary\n")).unwrap();
        Fx { _t: t, home, hd }
    }

    fn has(p: &Plan, kind: &str, needle: &str) -> bool {
        p.mounts.iter().any(|m| m.kind == kind && m.path.ends_with(needle))
    }

    #[test]
    fn a_boundary_comes_only_from_the_owner_marker_and_the_most_specific_layer_wins() {
        let f = setup();
        assert_eq!(boundary_for(&f.home, "contoso").unwrap().group.as_deref(), Some("acme"));
        assert!(boundary_for(&f.home, "helper").is_none());
        std::fs::write(f.home.join("sessions/contoso.env"),
            format!("CC_DIR={}\nCC_TAGS=acme\n{KEY}=none\n", f.hd.join("customers/contoso").display())).unwrap();
        assert!(boundary_for(&f.home, "contoso").is_none(), "a worker can opt out of its group's boundary");
        assert!(crate::api::scope::is_owner_only_env_key_pub(KEY), "only the owner sets the marker");
    }

    #[test]
    fn the_plan_hides_home_and_amux_and_mounts_only_the_boundary_groups_folders() {
        let f = setup();
        let p = plan_in(&f.home, "contoso", &f.hd.join("customers/contoso"), &f.hd, "").unwrap();
        assert!(p.mounts.iter().any(|m| m.kind == "hide" && Path::new(&m.path) == f.hd), "{p:?}");
        assert!(has(&p, "rw", "customers/contoso"), "{p:?}");
        assert!(has(&p, "rw", "customers/contoso/extra"), "same-group folder: {p:?}");
        assert!(!p.mounts.iter().any(|m| m.path.ends_with("customers/fabrikam")), "another customer is absent: {p:?}");
        assert!(!p.mounts.iter().any(|m| m.path.ends_with("tools")), "a non-boundary worker's folder is absent: {p:?}");
        assert!(has(&p, "ro", "tls/cert.pem"), "{p:?}");
        assert!(!p.mounts.iter().any(|m| m.path.ends_with("key.pem")), "the certificate's key is absent: {p:?}");
        assert!(!p.mounts.iter().any(|m| m.path.ends_with("sessions") || m.path.ends_with("auth_token")), "{p:?}");
        assert!(has(&p, "hide", ".claude/projects"), "{p:?}");
        assert!(p.mounts.iter().any(|m| m.kind == "tmp" && m.path.contains("isolation/worker-") && m.path.ends_with("/tmp")), "{p:?}");
    }

    /// A boundary worker's shell schedule ran outside its boundary: `cat ~/.amux/front-door-owner` in one
    /// was the owner's proof.
    #[test]
    fn a_command_the_server_runs_for_a_boundary_worker_runs_inside_it() {
        let f = setup();
        let run = |lane: &str, m: Mode, rn: &Runner, also: Option<&Path>| server_command_in(&f.home, lane, "cat ~/x | tail -1", also, m, rn, &f.hd);
        let w = run("contoso", Mode::Enforce, &Runner::Bwrap, None).unwrap();
        assert!(w.starts_with("env ") && w.contains(" bwrap ") && w.contains(&*f.hd.to_string_lossy()) && w.contains("pipefail") && w.contains("cat ~/x | tail -1"), "{w}");
        assert!(!w.contains("customers/fabrikam"), "another customer's folder: {w}");
        assert_eq!(run("contoso", Mode::Report, &Runner::Bwrap, None).unwrap(), "cat ~/x | tail -1", "report changes nothing");
        assert!(run("contoso", Mode::Enforce, &Runner::Unavailable("no bwrap".into()), None).is_err(), "no runner: it does not run at all");
        let co = f.hd.join("checkouts/candidate");
        std::fs::create_dir_all(&co).unwrap();
        assert!(run("contoso", Mode::Enforce, &Runner::Bwrap, Some(&co)).unwrap().contains("checkouts/candidate"));
        // The boundary is the whole server's, and the schedule names no worker, or one that is gone.
        std::fs::write(f.home.join("amux.env"), format!("{KEY}=boundary\n")).unwrap();
        for lane in ["", "gone"] {
            let w = run(lane, Mode::Enforce, &Runner::Bwrap, None).unwrap();
            assert!(w.contains(" bwrap ") && !w.contains("customers/"), "{lane:?}: {w}");
        }
        assert!(f.home.join("isolation/no-folder").is_dir(), "the folder it runs in is there");
    }

    /// A hook one worker planted in the shared ~/.claude ran as every other worker.
    #[test]
    fn a_worker_writes_its_own_copy_of_the_clis_state_and_sees_no_file_the_server_should_not_read_for_it() {
        let f = setup();
        std::fs::create_dir_all(f.hd.join(".claude/projects")).unwrap();
        std::fs::write(f.hd.join(".claude/settings.json"), "{}").unwrap();
        std::fs::write(f.hd.join(".claude.json"), "{\"a\":1}").unwrap();
        let wd = f.hd.join("customers/contoso");
        let p = plan_in(&f.home, "contoso", &wd, &f.hd, "").unwrap();
        let state = p.mounts.iter().find(|m| m.path.ends_with("/.claude")).unwrap();
        assert!(state.kind == "rw" && state.origin().contains("isolation/cli/contoso"), "{state:?}");
        assert!(has(&p, "ro", ".claude/settings.json"), "{p:?}");
        prepare(&p);
        assert_eq!(std::fs::read_to_string(f.home.join("isolation/cli/contoso/claude.json")).unwrap(), "{\"a\":1}");
        assert!(!bwrap_args(&p).windows(3).any(|w| w[0] == "--bind" && w[1].ends_with("/.claude")), "the shared state is never writable");
        let at = |p: &Path| super::super::capabilities::normalize(p);
        assert!(seen(&p, &at(&wd.join("report.pdf"))));
        for x in [f.home.join("front-door-owner"), f.home.join("sessions/contoso.env"), f.hd.join("customers/fabrikam/x"), f.hd.join(".claude/projects/other/t"),
            PathBuf::from("/run/user/1000/bus"), PathBuf::from("/proc/self/environ")] {
            assert!(!seen(&p, &at(&x)), "{}", x.display());
        }
    }

    /// Security, 2026-12-26: the CLI's own state held the last characters of an approved key.
    #[test]
    fn a_sealed_workers_files_hold_no_part_of_the_key_and_no_list_of_approved_ones() {
        let f = setup();
        let key = "made-up-for-a-test-0123456789abcdefghijklmnop";
        std::fs::write(f.home.join("server.env"), format!("ANTHROPIC_API_KEY={key}\n")).unwrap();
        std::fs::create_dir_all(f.hd.join(".claude")).unwrap();
        let owners = format!("{{\"customApiKeyResponses\":{{\"approved\":[\"{}\"]}},\"hasCompletedOnboarding\":true,\"primaryApiKey\":\"{key}\"}}", &key[key.len() - 20..]);
        std::fs::write(f.hd.join(".claude.json"), &owners).unwrap();
        let wd = f.hd.join("customers/contoso");
        let start = || wrap_with(&f.home, "contoso", &wd, "claude", Mode::Enforce, &Runner::Bwrap, || plan_in(&f.home, "contoso", &wd, &f.hd, ""));
        for again in 0..2 {
            assert!(start().0.is_ok(), "{again}");
            assert_eq!(std::fs::read_to_string(f.home.join("isolation/cli/contoso/claude.json")).unwrap(), "{\"hasCompletedOnboarding\":true}");
        }
        assert_eq!(std::fs::read_to_string(f.hd.join(".claude.json")).unwrap(), owners, "the owner's own file was changed");
        // Anywhere else the CLI reads: the worker is not started, and the message names the file and not the key.
        for file in [f.hd.join(".claude/settings.json"), f.home.join("isolation/cli/contoso/claude/notes.txt")] {
            std::fs::write(&file, format!("{{\"env\":{{\"X\":\"{key}\"}}}}")).unwrap();
            let (r, o, _) = start();
            let said = r.unwrap_err();
            assert!(said.contains(&*file.file_name().unwrap().to_string_lossy()) && !said.contains(&key[key.len() - 16..]), "{said}");
            assert!(matches!(o, Outcome::Refused(_)));
            std::fs::remove_file(&file).unwrap();
        }
        assert!(start().0.is_ok());
    }

    /// `git status` this server ran in a worker's folder ran the program that folder's own settings name.
    #[test]
    fn git_in_a_sealed_workers_folder_is_found_however_it_is_named() {
        let f = setup();
        let (repo, plain) = (f.hd.join("customers/contoso/repo"), f.hd.join("tools"));
        std::fs::create_dir_all(repo.join(".git/worktrees/w")).unwrap();
        std::fs::create_dir_all(&plain).unwrap();
        let wt = f.home.join("worktrees/w");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", repo.join(".git/worktrees/w").display())).unwrap();
        let r = repo.to_string_lossy().into_owned();
        let none = |_: &str| None;
        let whose = |cwd: &Path, args: &[&str], env: &dyn Fn(&str) -> Option<String>| {
            sealed_writer(&f.home, &f.hd, &git_places(cwd, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), env))
        };
        let c = Some("contoso".to_string());
        assert_eq!(whose(&repo, &["status"], &none), c);
        assert_eq!(whose(&plain, &["-C", &r, "status"], &none), c);
        assert_eq!(whose(&plain, &[&format!("--git-dir={r}/.git"), "log"], &none), c);
        assert_eq!(whose(&plain, &["clone", &r], &none), c);
        assert_eq!(whose(&plain, &["status"], &|k| (k == "GIT_DIR").then(|| format!("{r}/.git"))), c);
        assert_eq!(whose(&wt, &["status"], &none), c, "a worktree kept elsewhere");
        assert_eq!(whose(&plain, &["status"], &none), None);
    }

    /// Security, 2026-12-26: the environment went through but for the names somebody had thought of.
    #[test]
    fn a_name_nobody_thought_of_does_not_reach_a_sealed_worker() {
        let f = setup();
        std::fs::write(f.home.join("sessions/contoso.env"), "CC_DIR=/x\nTHEIR_OWN=1\n").unwrap();
        let out = std::process::Command::new("/bin/sh").arg("-c").arg(format!("env {} env", only_these(&passed_names(&f.home, "contoso"))))
            .env_clear().envs([("PATH", "/usr/bin:/bin"), ("HOME", "/h"), ("AMUX_SESSION", "contoso"), ("THEIR_OWN", "1"), ("LC_ALL", "C"), ("ANTHROPIC_BASE_URL", "u"),
                ("AMUX_LOOPBACK_TRUST", "enforce"), ("SOME_NEW_THING", "a\nPATH=/evil\nHOME"), ("AMUX_SESSION_X", "1"), ("XPATH", "1"), ("GH_PAT", "1")]).output().unwrap();
        let got = String::from_utf8(out.stdout).unwrap();
        let names: std::collections::BTreeSet<&str> = got.lines().filter_map(|l| l.split_once('=')).map(|(k, _)| k).filter(|k| !["PWD", "SHLVL", "_", "__CF_USER_TEXT_ENCODING"].contains(k)).collect();
        assert_eq!(names.into_iter().collect::<Vec<_>>(), ["AMUX_SESSION", "ANTHROPIC_BASE_URL", "HOME", "LC_ALL", "PATH", "THEIR_OWN"], "{got}{}", String::from_utf8_lossy(&out.stderr));
        assert!(got.contains("PATH=/usr/bin:/bin"));
    }

    /// Security, 2026-12-26: a program two folders below a home had the whole home mounted.
    #[test]
    fn a_program_near_a_home_does_not_show_the_home() {
        let f = setup();
        let (hd, home) = (std::fs::canonicalize(&f.hd).unwrap(), std::fs::canonicalize(&f.home).unwrap());
        for d in [hd.join("bin"), home.join("bin"), hd.join(".local/share/node/bin")] {
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("node"), "").unwrap();
        }
        let path = std::env::join_paths([hd.join("bin"), home.join("bin"), hd.join(".local/share/node/bin"), hd.clone()]).unwrap();
        let got = path_mounts(path.to_str().unwrap(), &[&hd, &home]);
        assert!(got.contains(&hd.join("bin")) && got.contains(&home.join("bin")) && got.contains(&hd.join(".local/share/node")), "{got:?}");
        assert!(!got.iter().any(|m| hd.starts_with(m) || home.starts_with(m)), "{got:?}");
        assert_eq!(safe_name("a-b_1"), "a-b_1");
        assert_ne!(safe_name("a b"), safe_name("a/b"));
    }

    /// Security's recipe, 2026-12-26: a `.git` file or an argument that names a folder which is not the worker's.
    #[test]
    fn git_is_given_no_folder_because_a_file_or_an_argument_names_it() {
        let f = setup();
        let hd = std::fs::canonicalize(&f.hd).unwrap();
        let home = std::fs::canonicalize(&f.home).unwrap();
        let (own, other) = (hd.join("customers/contoso"), hd.join("customers/fabrikam"));
        for d in [own.join("repo"), other.join("repo/.git"), home.join("sessions"), home.join("worktrees/w"), home.join("worktrees/x")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let p = plan_in(&home, "contoso", &own, &hd, "").unwrap();
        let git = |cwd: &Path, args: &[&str]| git_mounts(&home, "contoso", &p, &git_places(cwd, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &|_| None));
        let dot = own.join("repo/.git");
        std::fs::create_dir_all(&dot).unwrap();
        assert_eq!(git(&own.join("repo"), &["status"]), Ok(vec![]), "its own repository needs nothing more");
        // A checkout counts by this server's record of making it for this worker, not by where it is.
        let record = |lane: &str, at: &Path| {
            std::fs::create_dir_all(home.join("workspaces")).unwrap();
            let w = crate::fanout_workspace::Workspace { repo: String::new(), path: at.to_string_lossy().into_owned(), branch: String::new(), base: String::new() };
            std::fs::write(home.join("workspaces").join(format!("{lane}.json")), serde_json::to_vec(&w).unwrap()).unwrap();
        };
        assert!(git(&home.join("worktrees/w"), &["status"]).is_err(), "nobody made that one for it");
        record("contoso", &home.join("worktrees/w"));
        record("fabrikam", &home.join("worktrees/x"));
        assert_eq!(git(&home.join("worktrees/w"), &["status"]), Ok(vec![home.join("worktrees/w")]));
        assert!(git(&home.join("worktrees/x"), &["status"]).is_err(), "another worker's checkout");
        assert!(git(&own.join("repo"), &["-C", &home.join("worktrees/x").to_string_lossy(), "status"]).is_err());
        assert!(git(&own.join("repo"), &["clone", &other.join("repo").to_string_lossy()]).is_err());
        assert!(git(&own.join("repo"), &["-C", &home.join("sessions").to_string_lossy(), "status"]).is_err());
        assert!(git(&own.join("repo"), &["-C", &home.join("worktrees").to_string_lossy(), "status"]).is_err());
        std::fs::remove_dir(&dot).unwrap();
        // Named plainly, and through a link whose own path looks like the worker's.
        std::os::unix::fs::symlink(home.join("sessions"), own.join("looks-mine")).unwrap();
        std::os::unix::fs::symlink(hd.join("not-there-yet"), own.join("later")).unwrap();
        for at in [other.join("repo/.git"), home.join("sessions"), own.join("looks-mine"), own.join("later"), own.join("later/x"), "/run".into(), home.join("worktrees"), home.join("worktrees/x")] {
            std::fs::write(&dot, format!("gitdir: {}\n", at.display())).unwrap();
            assert!(git(&own.join("repo"), &["status"]).is_err(), "{}", at.display());
        }
        // Its own checkout, in a folder it can write, swapped for a link after it was made.
        std::fs::remove_file(&dot).unwrap();
        let mine = own.join(".worktrees/contoso");
        std::fs::create_dir_all(mine.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(home.join("sessions"), &mine).unwrap();
        record("contoso", &mine);
        assert!(git(&mine, &["status"]).is_err(), "the recorded path leads somewhere else now");
        assert_eq!(own_checkout(&home, "contoso"), None);
    }

    /// Security's test, 2026-12-26: a link called report.pdf, and a file changed after it was approved.
    #[test]
    fn a_file_a_worker_hands_over_is_copied_then_and_a_link_is_refused() {
        let f = setup();
        let hd = std::fs::canonicalize(&f.hd).unwrap();
        let home = std::fs::canonicalize(&f.home).unwrap();
        let own = hd.join("customers/contoso");
        std::fs::create_dir_all(own.join("out")).unwrap();
        let p = plan_in(&home, "contoso", &own, &hd, "").unwrap();
        let sent = hd.join("amux-sent/contoso");
        std::fs::write(home.join("amux.db"), "the server's").unwrap();
        std::fs::write(own.join("out/report.pdf"), "as approved").unwrap();
        let got = copy_for(&p, &own.join("out/report.pdf"), &sent).unwrap();
        std::fs::remove_file(own.join("out/report.pdf")).unwrap();
        std::os::unix::fs::symlink(home.join("amux.db"), own.join("out/report.pdf")).unwrap();
        assert_eq!((std::fs::read_to_string(&got).unwrap().as_str(), got.file_name().unwrap().to_str().unwrap()), ("as approved", "report.pdf"));
        assert!(got.starts_with(&sent) && !seen(&p, &got), "its worker cannot name the copy");
        std::os::unix::fs::symlink(&home, own.join("dir")).unwrap();
        std::os::unix::fs::symlink(own.join("out"), own.join("even-its-own")).unwrap();
        std::fs::write(own.join("out/ok.txt"), "x").unwrap();
        for (at, why) in [(own.join("out/report.pdf"), "link"), (own.join("dir/amux.db"), "link"), (own.join("even-its-own/ok.txt"), "link"), (own.join("out"), "not a file"),
            (own.join("out/../../fabrikam/x"), "not in a folder"), (home.join("amux.db"), "not in a folder"), ("/etc/hosts".into(), "not in a folder"), (own.join("none"), "No such file"), (own.clone(), "folder")] {
            let said = copy_for(&p, &as_written(&at), &sent).unwrap_err();
            assert!(said.contains(why), "{}: {said}", at.display());
        }
    }

    /// The same for a file that is only looked at, asked the way the pipelines' watch asks.
    #[test]
    fn a_file_a_worker_names_to_be_read_is_never_read_through_a_link() {
        use std::io::Read;
        let f = setup();
        let (hd, home) = (std::fs::canonicalize(&f.hd).unwrap(), std::fs::canonicalize(&f.home).unwrap());
        let own = hd.join("customers/contoso");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(home.join("sessions/contoso.env"), format!("CC_DIR={}\nCC_TAGS=acme\n", own.display())).unwrap();
        std::fs::write(home.join("amux.db"), "the server's").unwrap();
        std::fs::write(own.join("ok.txt"), "its own").unwrap();
        std::os::unix::fs::symlink(home.join("amux.db"), own.join("link.txt")).unwrap();
        let read = |p: &Path| open_named(&home, "contoso", &p.to_string_lossy()).map(|mut f| { let mut s = String::new(); f.read_to_string(&mut s).unwrap(); s });
        assert_eq!(read(&own.join("ok.txt")).as_deref(), Ok("its own"));
        assert!(read(&own.join("link.txt")).unwrap_err().contains("link"));
        assert!(read(&home.join("amux.db")).is_err());
    }

    #[test]
    fn a_folder_grant_is_mounted_and_two_boundaries_get_different_tmps() {
        let f = setup();
        std::fs::write(f.home.join("sessions/contoso.env"),
            format!("CC_DIR={}\nCC_TAGS=acme\nAMUX_CAP_FOLDERS={}\n", f.hd.join("customers/contoso").display(),
                f.hd.join("shared").display())).unwrap();
        let a = plan_in(&f.home, "contoso", &f.hd.join("customers/contoso"), &f.hd, "").unwrap();
        assert!(a.mounts.iter().any(|m| m.kind == "rw" && m.path.ends_with("shared") && m.source.contains("AMUX_CAP_FOLDERS")), "{a:?}");
        let b = plan_in(&f.home, "fabrikam", &f.hd.join("customers/fabrikam"), &f.hd, "").unwrap();
        let tmp = |p: &Plan| p.mounts.iter().find(|m| m.kind == "tmp").unwrap().path.clone();
        assert_ne!(tmp(&a), tmp(&b));
    }

    #[test]
    fn bwrap_args_empty_the_home_before_binding_and_bind_parents_before_children() {
        let f = setup();
        let p = plan_in(&f.home, "contoso", &f.hd.join("customers/contoso"), &f.hd, "").unwrap();
        let a = bwrap_args(&p);
        let pos = |flag: &str, path: &str| a.windows(2).position(|w| w[0] == flag && w[1] == path);
        let hd = f.hd.to_string_lossy().into_owned();
        let own = super::super::capabilities::normalize(&f.hd.join("customers/contoso")).to_string_lossy().into_owned();
        let child = super::super::capabilities::normalize(&f.hd.join("customers/contoso/extra")).to_string_lossy().into_owned();
        let hide = pos("--tmpfs", &hd).expect("home emptied");
        let bind = pos("--bind", &own).expect("own folder bound");
        let bind_child = pos("--bind", &child).expect("same-group folder bound");
        assert!(hide < bind && bind < bind_child, "{a:?}");
        assert!(a.iter().any(|x| x == "--unshare-pid"));
        assert_eq!(a.last().map(String::as_str), Some(own.as_str()), "chdir to the work folder");
    }

    #[test]
    fn report_wraps_nothing_enforce_wraps_and_a_missing_runner_refuses() {
        let f = setup();
        let wd = f.hd.join("customers/contoso");
        let pl = || plan_in(&f.home, "contoso", &wd, &f.hd, "");
        let (r, o, _) = wrap_with(&f.home, "contoso", &wd, "claude", Mode::Report, &Runner::Bwrap, pl);
        assert_eq!((r, o), (Ok(None), Outcome::Reported { runner: "bwrap".into() }));
        let (r, o, _) = wrap_with(&f.home, "contoso", &wd, "claude --x", Mode::Enforce, &Runner::Bwrap, pl);
        let cmd = r.unwrap().unwrap();
        assert!(cmd.starts_with("env $(env | sed ") && cmd.contains(" -u AMUX_AUTH_TOKEN ") && cmd.contains(" bwrap ") && cmd.ends_with("claude --x'"), "{cmd}");
        assert!(cmd.contains("-u DBUS_SESSION_BUS_ADDRESS ") && cmd.contains("--tmpfs /run"), "{cmd}");
        assert!(cmd.contains(" --unshare-net -- /bin/sh -c "), "outside the server there is no way out at all: {cmd}");
        assert_eq!(o, Outcome::Wrapped { runner: "bwrap".into() });
        // Its model through the relay, and nothing the account signs in with: not in its settings' environment either.
        let sign_in = f.hd.join(".claude/.credentials.json");
        std::fs::create_dir_all(sign_in.parent().unwrap()).unwrap();
        std::fs::write(&sign_in, "{}").unwrap();
        std::fs::write(f.home.join("amux.env"), "ANTHROPIC_API_KEY=sk-everyones\nOPENAI_API_KEY=sk-other\n").unwrap();
        for rn in [Runner::Bwrap, Runner::Docker { image: "i".into() }] {
            let cmd = wrap_with(&f.home, "contoso", &wd, "claude --x", Mode::Enforce, &rn, pl).0.unwrap().unwrap();
            assert!(cmd.contains("export ANTHROPIC_BASE_URL=http://127.0.0.1:") && cmd.contains("/contoso ANTHROPIC_AUTH_TOKEN=\"$AMUX_WORKER_TOKEN\"; claude --x"), "{cmd}");
            assert!(!cmd.contains(".credentials.json") && !cmd.contains("sk-") && !cmd.contains("-e' 'ANTHROPIC_API_KEY") && !cmd.contains("-e ANTHROPIC_API_KEY"), "{cmd}");
        }
        assert!(cmd.contains("-u ANTHROPIC_API_KEY ") && cmd.contains("-u CLAUDE_CODE_OAUTH_TOKEN ") && cmd.contains("-u OPENAI_API_KEY "), "{cmd}");
        let (r, o, _) = wrap_with(&f.home, "contoso", &wd, "claude", Mode::Enforce,
            &Runner::Unavailable("bwrap is not installed".into()), pl);
        assert!(r.unwrap_err().contains("refusing to start contoso"));
        assert!(matches!(o, Outcome::Refused(_)));
    }

    /// Security, 2026-12-26: a sealed worker called the customer's app on loopback and said it was the owner.
    #[tokio::test]
    async fn a_sealed_worker_has_a_network_of_its_own_with_its_own_sockets_and_nobody_elses() {
        let f = setup();
        let start = |lane: &str| wrap_with(&f.home, lane, &f.hd.join("customers/contoso"), "claude", Mode::Enforce, &Runner::Bwrap,
            || plan_in(&f.home, "contoso", &f.hd.join("customers/contoso"), &f.hd, ""));
        let (r, _, p) = start("contoso");
        let (cmd, p) = (r.unwrap().unwrap(), p.unwrap());
        assert!(cmd.contains(" --unshare-net -- ") && cmd.contains(" sealed-net /run/amux-net ") && cmd.contains(" -- /bin/sh -c "), "{cmd}");
        let own = super::super::sealed_net::folder(&f.home, "contoso");
        assert!(own.join("api").exists() && own.join("model").exists() && own.join("proxy").exists());
        let at: Vec<_> = p.mounts.iter().filter(|m| m.origin().contains("/net/") || m.path == "/run/amux-net").collect();
        assert!(at.len() == 1 && at[0].kind == "ro" && at[0].origin() == own.to_string_lossy(), "{at:?}");
        let other = start("fabrikam").0.unwrap().unwrap();
        assert!(!other.contains(&*own.to_string_lossy()) && other.contains("/net/fabrikam"), "{other}");
    }

    #[test]
    fn a_worker_outside_any_boundary_is_never_wrapped_even_when_no_runner_exists() {
        let f = setup();
        let wd = f.hd.join("tools");
        let (r, o, _) = wrap_with(&f.home, "helper", &wd, "claude", Mode::Enforce,
            &Runner::Unavailable("none".into()), || plan_in(&f.home, "helper", &wd, &f.hd, ""));
        assert_eq!((r, o), (Ok(None), Outcome::NotBoundary));
        let (r, o, _) = wrap_with(&f.home, "contoso", &wd, "claude", Mode::Off, &Runner::Bwrap, || unreachable!());
        assert_eq!((r, o), (Ok(None), Outcome::Off));
    }

    #[test]
    fn the_runner_is_measured_never_assumed() {
        let yes = |_: &str| true;
        assert_eq!(runner_with("linux", "", "", &yes, &|| true, &|| false), Runner::Bwrap);
        assert!(matches!(runner_with("linux", "", "", &yes, &|| false, &|| false), Runner::Unavailable(_)));
        assert!(matches!(runner_with("macos", "", "", &yes, &|| true, &|| true), Runner::Unavailable(_)));
        assert!(matches!(runner_with("linux", "docker", "", &yes, &|| true, &|| true), Runner::Unavailable(_)));
        assert!(matches!(runner_with("linux", "docker", "img", &yes, &|| true, &|| false), Runner::Unavailable(_)));
        assert_eq!(runner_with("macos", "docker", "img", &yes, &|| false, &|| true), Runner::Docker { image: "img".into() });
    }
}
