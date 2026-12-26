//! /api/metrics + /api/debug/fleet (Phase 9, Invariants 34/40).
//!
//! Queue depth is a health signal (Invariant 34): a growing command queue
//! or dead-letter count is the fleet telling you delivery is failing, and
//! it must be readable where people already look (ethos rule 4) — one
//! endpoint, no log spelunking.

use super::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::json;
use std::path::PathBuf;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", axum::routing::get(metrics))
        .route("/host", axum::routing::get(host))
        .route("/host/history", axum::routing::get(host_history))
        .route("/host/series", axum::routing::get(super::host_series::series))
        .route("/host/moment", axum::routing::get(super::host_series::moment))
        .route("/host/pressure", axum::routing::get(host_pressure))
        .route("/host/action", axum::routing::post(host_action))
        .route("/fleet", axum::routing::get(fleet))
        .route("/telemetry", axum::routing::get(telemetry))
        .route("/replay", axum::routing::get(replay))
        .route("/workers", axum::routing::get(worker_resources))
        .route("/workers/live", axum::routing::get(worker_resources_live))
        .route("/workers/priority", axum::routing::get(worker_priority))
}

/// The full host-analysis script, embedded at compile time so the running
/// binary always carries the exact bytes from the commit it was built at (no
/// drift, no repo-relative path to resolve from ~/.local/bin), and so the same
/// bytes are runnable standalone from any checkout. `../../../../` climbs
/// api → src → amux-server → crates → repo root.
const HOST_ANALYSIS_SH: &str = include_str!("../../../../scripts/host-analysis.sh");

/// GET /api/metrics/host — full host-machine analysis: OS, CPU/load, memory,
/// swap, disk (on the DATA volume, per the collect_system_metrics comment),
/// uptime, top processes by CPU and RSS, and fleet process counts.
///
/// The body is produced by `scripts/host-analysis.sh` (embedded above) so the
/// Metrics tab renders precisely what the standalone script prints — one
/// cross-platform source of truth. Stamped with the measured/n_considered
/// contract (ethos rule 4): host fields go null when a probe cannot run on a
/// platform, so a reader must be able to tell "measured and fine" from "the
/// probe never ran". `n_considered` is the total process population the top-N
/// lists were ranked from.
async fn host() -> Response {
    match tokio::task::spawn_blocking(run_host_analysis).await {
        Ok(Ok(v)) => {
            let n = v
                .get("process_counts")
                .and_then(|p| p.get("total"))
                .and_then(|t| t.as_u64())
                .unwrap_or(0) as usize;
            Json(crate::api::measured::measured(v, n)).into_response()
        }
        Ok(Err(why)) => Json(crate::api::measured::unmeasured(json!({}), &why)).into_response(),
        Err(e) => Json(crate::api::measured::unmeasured(
            json!({}),
            &format!("host-analysis task panicked: {e}"),
        ))
        .into_response(),
    }
}

/// Run the embedded script by piping it to `bash -s` on stdin and parsing its
/// JSON. No temp file (nothing to leave behind, nothing for a concurrent writer
/// to truncate mid-read), and no on-disk script at all. The script is ~10 KB —
/// well under the OS pipe buffer — so writing it in full before reading stdout
/// cannot deadlock.
pub(crate) fn run_host_analysis() -> Result<serde_json::Value, String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let bash = if std::path::Path::new("/bin/bash").exists() {
        "/bin/bash"
    } else {
        "bash"
    };
    let mut child = Command::new(bash)
        .arg("-s")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn bash: {e}"))?;
    child
        .stdin
        .take()
        .ok_or_else(|| "bash stdin unavailable".to_string())?
        .write_all(HOST_ANALYSIS_SH.as_bytes())
        .map_err(|e| format!("write script to bash: {e}"))?;
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait for bash: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "host-analysis.sh exited {}: {}",
            out.status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into()),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("host-analysis.sh output was not valid JSON: {e}"))
}

#[derive(serde::Deserialize)]
pub struct HistoryQuery {
    since_h: Option<f64>,
    limit: Option<usize>,
}

/// GET /api/metrics/host/history — the recorded series behind
/// /api/metrics/host: one row per sample of the same analysis, written by
/// `runtime_jobs::host_metrics`.
///
/// Every host instrument amux had was a spot read, so "free disk fell 151 GB
/// overnight, when?" had no answer (DESKT-39, 2026-09-15). This is that
/// answer's source.
///
/// `unmeasured_samples` counts rows whose probe FAILED, and those rows are in
/// `samples` with `measured: false` and `why_unmeasured`. A reader must be able
/// to tell a quiet machine from a probe that never ran, which is the same
/// contract the live endpoint carries (ethos rule 4). `interval_secs` travels
/// with the answer so an empty window reads as "nothing sampled yet, samples
/// land every N seconds" rather than as a flat zero.
/// GET /api/metrics/host/pressure — the host guard's latest sample: level
/// (ok/strained/critical) with its reasons and raw readings, worker tool
/// processes judged runaways (and whether each was reniced), and how many
/// automated ticks each loop skipped at critical. `measured:false` with
/// `why_unmeasured` before the first tick or when every probe failed.
async fn host_pressure() -> Response {
    match crate::runtime_jobs::host_guard::current() {
        Some(p) => Json(serde_json::to_value(&p).unwrap_or_default()).into_response(),
        None => Json(json!({
            "measured": false,
            "n_considered": 0,
            "why_unmeasured": "the host guard has not completed a tick yet (or is disabled by AMUX_HOST_GUARD_SECS=0)",
            "level": null,
        }))
        .into_response(),
    }
}

/// POST /api/metrics/host/action — owner actions on processes surfaced by
/// the host pressure modal: `renice` (lower priority) for unattributed
/// processes amux does not own.
///
/// Body: `{"action":"renice","pid":1234}`.
/// Workers are managed through their own lifecycle endpoints; this is for
/// everything else the modal shows (apps, detached processes).
async fn host_action(Json(body): Json<serde_json::Value>) -> Response {
    let action = body["action"].as_str().unwrap_or("");
    let pid = body["pid"].as_u64().unwrap_or(0) as u32;
    if pid == 0 {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"pid is required"}))).into_response();
    }
    let server_pid = std::process::id();
    if pid == server_pid || pid == 1 {
        return (StatusCode::FORBIDDEN, Json(json!({"error":"cannot act on this process"}))).into_response();
    }
    match action {
        "renice" => {
            match crate::runtime_jobs::host_guard::renice(pid) {
                Ok(()) => {
                    tracing::info!(target: "amux::host_action", verdict = "host_action_renice", pid, "owner reniced process via dashboard");
                    Json(json!({"ok":true,"action":"renice","pid":pid})).into_response()
                }
                Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":e,"action":"renice","pid":pid}))).into_response(),
            }
        }
        _ => (StatusCode::BAD_REQUEST, Json(json!({"error":"unknown action","known":["renice"]}))).into_response(),
    }
}

/// GET /api/metrics/telemetry — fleet status-channel coverage (MSG-69352
/// item 1). For every running worker: the health of its status channel, the
/// authority of the rule that decided its status, and `agent_state` (which
/// is `unknown` when only a screen guess remains). `coverage_pct` counts
/// `healthy` over workers whose provider has hooks, so a fleet silently
/// falling back to screen-reading shows as a number, not as wrong labels.
async fn telemetry(State(state): State<AppState>) -> Response {
    let sessions = match crate::api::sessions_legacy::legacy_sessions_values(state.store.clone()).await {
        Ok(v) => v,
        Err(e) => {
            return Json(json!({"measured": false, "n_considered": 0,
                "why_unmeasured": format!("sessions could not be built: {e}")})).into_response()
        }
    };
    let mut counts = serde_json::Map::new();
    let mut workers = Vec::new();
    let (mut hooked, mut healthy) = (0usize, 0usize);
    for s in &sessions {
        if s["running"] != true || s["archived"] == true {
            continue;
        }
        let health = s["telemetry"]["health"].as_str().unwrap_or("unmeasured").to_string();
        *counts.entry(health.clone()).or_insert(json!(0)) =
            json!(counts.get(&health).and_then(|v| v.as_u64()).unwrap_or(0) + 1);
        if health != "unsupported" {
            hooked += 1;
            if health == "healthy" {
                healthy += 1;
            }
        }
        workers.push(json!({
            "name": s["name"], "status": s["status"], "agent_state": s["agent_state"],
            "turn_state": s["turn_state"], "activity": s["activity"],
            "authority": s["status_authority"], "decided_by": s["status_evidence"]["source"],
            "telemetry": s["telemetry"], "last_progress_at": s["last_progress_at"],
        }));
    }
    Json(json!({
        "measured": true,
        "n_considered": workers.len(),
        "counts": counts,
        "coverage_pct": (healthy * 1000).checked_div(hooked).map(|v| v as f64 / 10.0),
        "workers": workers,
    }))
    .into_response()
}

async fn host_history(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<HistoryQuery>,
) -> Response {
    let since_h = q.since_h.unwrap_or(24.0).clamp(0.0, 24.0 * 90.0);
    let limit = q.limit.unwrap_or(500).clamp(1, 5000);
    let cutoff = chrono::Utc::now().timestamp() - (since_h * 3600.0) as i64;
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => {
            return Json(crate::api::measured::unmeasured(
                json!({}),
                &format!("store unavailable: {e}"),
            ))
            .into_response()
        }
    };
    let mut stmt = match conn.prepare(
        "SELECT ts, measured, why_unmeasured, cpu_count, load1, load_per_core, mem_total_mb, \
         mem_used_mb, mem_percent, mem_pressure, swap_used_mb, swap_total_mb, disk_free_gb, \
         disk_total_gb, proc_total, sample FROM host_metrics WHERE ts >= ?1 ORDER BY ts DESC LIMIT ?2",
    ) {
        Ok(s) => s,
        Err(e) => {
            return Json(crate::api::measured::unmeasured(
                json!({}),
                &format!("host_metrics unreadable: {e}"),
            ))
            .into_response()
        }
    };
    let rows = stmt.query_map(rusqlite::params![cutoff, limit as i64], |r| {
        Ok(json!({
            "ts": r.get::<_, i64>(0)?,
            "measured": r.get::<_, i64>(1)? != 0,
            "why_unmeasured": r.get::<_, Option<String>>(2)?,
            "cpu_count": r.get::<_, Option<i64>>(3)?,
            "load1": r.get::<_, Option<f64>>(4)?,
            "load_per_core": r.get::<_, Option<f64>>(5)?,
            "mem_total_mb": r.get::<_, Option<f64>>(6)?,
            "mem_used_mb": r.get::<_, Option<f64>>(7)?,
            "mem_percent": r.get::<_, Option<f64>>(8)?,
            "mem_pressure": r.get::<_, Option<String>>(9)?,
            "swap_used_mb": r.get::<_, Option<f64>>(10)?,
            "swap_total_mb": r.get::<_, Option<f64>>(11)?,
            "disk_free_gb": r.get::<_, Option<f64>>(12)?,
            "disk_total_gb": r.get::<_, Option<f64>>(13)?,
            "proc_total": r.get::<_, Option<i64>>(14)?,
            "rates": crate::runtime_jobs::host_metrics::series(&r.get::<_, String>(15)?),
        }))
    });
    let samples: Vec<serde_json::Value> = match rows {
        Ok(it) => it.filter_map(|r| r.ok()).collect(),
        Err(e) => {
            return Json(crate::api::measured::unmeasured(
                json!({}),
                &format!("host_metrics query failed: {e}"),
            ))
            .into_response()
        }
    };
    let unmeasured = samples
        .iter()
        .filter(|s| s.get("measured").and_then(|m| m.as_bool()) == Some(false))
        .count();
    let newest = samples
        .first()
        .and_then(|s| s.get("ts").and_then(|t| t.as_i64()));
    let oldest = samples
        .last()
        .and_then(|s| s.get("ts").and_then(|t| t.as_i64()));
    let n = samples.len();
    Json(crate::api::measured::measured(
        json!({
            "since_h": since_h,
            "limit": limit,
            "interval_secs": crate::runtime_jobs::host_metrics::tick_secs(),
            "sample_count": n,
            "unmeasured_samples": unmeasured,
            "newest_ts": newest,
            "oldest_ts": oldest,
            "samples": samples,
        }),
        n,
    ))
    .into_response()
}

/// GET /api/metrics/replay — audit replay (RR-0111a): fold the event journal
/// to HEAD and compare against the live tables. Divergences come back NAMED
/// (entity + fields + both values), horizon entities are reported instead of
/// fabricated, and every list cap announces itself in the body.
async fn replay(State(state): State<AppState>) -> Response {
    let store = state.store.clone();
    let joined = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let conn = store.read()?;
        Ok(crate::db::replay::verify_replay(&conn)?)
    })
    .await;
    let report = match joined {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    match serde_json::to_value(&report) {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

fn count(conn: &rusqlite::Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap_or(-1)
}

// ---- system metrics (shell-command based, matching Python's non-psutil fallback) ----

fn cmd_output(program: &str, args: &[&str]) -> Option<String> {
    let resolved = resolve_bin(program);
    std::process::Command::new(resolved)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// launchd gives a minimal PATH; resolve common binaries to full paths.
fn resolve_bin(name: &str) -> &str {
    match name {
        "sysctl" => "/usr/sbin/sysctl",
        "vm_stat" => "/usr/bin/vm_stat",
        "hostname" => "/bin/hostname",
        "df" => "/bin/df",
        "ps" => "/bin/ps",
        "pgrep" => "/usr/bin/pgrep",
        // rmux is the `tmux` on this process's PATH; tmux itself does not have its workers.
        "tmux" if crate::rmux::active() => "tmux",
        "tmux" => {
            if std::path::Path::new("/usr/local/bin/tmux").exists() {
                "/usr/local/bin/tmux"
            } else if std::path::Path::new("/opt/homebrew/bin/tmux").exists() {
                "/opt/homebrew/bin/tmux"
            } else {
                "tmux"
            }
        }
        other => other,
    }
}

/// `/proc/loadavg` -> the three load averages.
pub(crate) fn parse_proc_loadavg(text: &str) -> Vec<f64> {
    text.split_whitespace()
        .take(3)
        .filter_map(|s| s.parse::<f64>().ok())
        .map(|v| (v * 100.0).round() / 100.0)
        .collect()
}

/// `/proc/meminfo` -> (MemTotal, MemAvailable, SwapTotal, SwapFree) in kB.
/// MemAvailable is what the kernel says can be handed out without swapping;
/// "used" is total minus that, the same definition `free` uses.
pub(crate) fn parse_proc_meminfo(text: &str) -> Option<(u64, u64, u64, u64)> {
    let mut m = std::collections::HashMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if let Some(n) = v.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()) {
                m.insert(k.trim(), n);
            }
        }
    }
    let total = *m.get("MemTotal")?;
    let avail = m.get("MemAvailable").copied().or_else(|| m.get("MemFree").copied())?;
    Some((total, avail, *m.get("SwapTotal").unwrap_or(&0), *m.get("SwapFree").unwrap_or(&0)))
}

fn linux_system_metrics(sys: &mut serde_json::Map<String, serde_json::Value>) {
    let mb = |kb: u64| (kb as f64 / 1024.0 * 10.0).round() / 10.0;
    if let Ok(t) = std::fs::read_to_string("/proc/loadavg") {
        let nums = parse_proc_loadavg(&t);
        if !nums.is_empty() {
            sys.insert("load_avg".into(), json!(nums));
        }
    }
    if let Some((total, avail, swap_total, swap_free)) =
        std::fs::read_to_string("/proc/meminfo").ok().as_deref().and_then(parse_proc_meminfo)
    {
        let used = total.saturating_sub(avail);
        sys.insert("ram_total_mb".into(), json!(mb(total)));
        sys.insert("ram_used_mb".into(), json!(mb(used)));
        sys.insert(
            "ram_percent".into(),
            json!(if total > 0 { (used as f64 / total as f64 * 1000.0).round() / 10.0 } else { 0.0 }),
        );
        sys.insert("swap_total_mb".into(), json!(mb(swap_total)));
        sys.insert("swap_used_mb".into(), json!(mb(swap_total.saturating_sub(swap_free))));
    }
    if let Some(up) = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|t| t.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()))
    {
        sys.insert("uptime_seconds".into(), json!(up as i64));
    }
}

pub(crate) fn collect_system_metrics() -> serde_json::Value {
    let hostname = cmd_output("hostname", &[])
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut sys = serde_json::Map::new();
    sys.insert("hostname".into(), json!(hostname));
    sys.insert("psutil".into(), json!(false));

    // Load average
    if let Some(sysctl_out) = cmd_output("sysctl", &["-n", "vm.loadavg"]) {
        // Format: "{ 1.23 4.56 7.89 }"
        let nums: Vec<f64> = sysctl_out
            .trim_matches(|c: char| c == '{' || c == '}' || c.is_whitespace())
            .split_whitespace()
            .filter_map(|s| s.parse::<f64>().ok())
            .map(|v| (v * 100.0).round() / 100.0)
            .collect();
        if !nums.is_empty() {
            sys.insert("load_avg".into(), json!(nums));
        }
    }
    // CPU count
    if let Some(ncpu_s) = cmd_output("sysctl", &["-n", "hw.logicalcpu"]) {
        if let Ok(n) = ncpu_s.trim().parse::<u64>() {
            sys.insert("cpu_count".into(), json!(n));
        }
    }

    // RAM via sysctl + vm_stat (macOS)
    if cfg!(target_os = "macos") {
        if let (Some(memsize_s), Some(vmstat_s)) = (
            cmd_output("sysctl", &["-n", "hw.memsize"]),
            cmd_output("vm_stat", &[]),
        ) {
            if let Ok(total_bytes) = memsize_s.trim().parse::<u64>() {
                let page_size: u64 = cmd_output("sysctl", &["-n", "hw.pagesize"])
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(16384);
                let mut pages = std::collections::HashMap::new();
                for line in vmstat_s.lines() {
                    if let Some(rest) = line.strip_prefix("Pages ") {
                        if let Some((key, val)) = rest.split_once(':') {
                            if let Ok(n) = val.trim().trim_end_matches('.').parse::<u64>() {
                                pages.insert(key.trim().to_string(), n * page_size);
                            }
                        }
                    }
                }
                let free = pages.get("free").unwrap_or(&0) + pages.get("speculative").unwrap_or(&0);
                let used = total_bytes.saturating_sub(free);
                sys.insert(
                    "ram_total_mb".into(),
                    json!((total_bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0),
                );
                sys.insert(
                    "ram_used_mb".into(),
                    json!((used as f64 / 1_048_576.0 * 10.0).round() / 10.0),
                );
                sys.insert(
                    "ram_percent".into(),
                    json!(if total_bytes > 0 {
                        (used as f64 / total_bytes as f64 * 1000.0).round() / 10.0
                    } else {
                        0.0
                    }),
                );
            }
        }
        // Swap
        if let Some(swap_s) = cmd_output("sysctl", &["-n", "vm.swapusage"]) {
            fn parse_mb(s: &str) -> Option<f64> {
                s.trim()
                    .strip_suffix('M')
                    .and_then(|n| n.trim().parse().ok())
            }
            let parts: Vec<&str> = swap_s.split("  ").collect();
            let mut total_mb = 0.0f64;
            let mut used_mb = 0.0f64;
            for part in &parts {
                if let Some(rest) = part.trim().strip_prefix("total = ") {
                    total_mb = parse_mb(rest).unwrap_or(0.0);
                } else if let Some(rest) = part.trim().strip_prefix("used = ") {
                    used_mb = parse_mb(rest).unwrap_or(0.0);
                }
            }
            sys.insert(
                "swap_total_mb".into(),
                json!((total_mb * 10.0).round() / 10.0),
            );
            sys.insert(
                "swap_used_mb".into(),
                json!((used_mb * 10.0).round() / 10.0),
            );
        }
        // Uptime
        if let Some(bt) = cmd_output("sysctl", &["-n", "kern.boottime"]) {
            if let Some(sec_str) = bt.split("sec = ").nth(1).and_then(|s| s.split(',').next()) {
                if let Ok(boot_sec) = sec_str.trim().parse::<i64>() {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    sys.insert("uptime_seconds".into(), json!(now - boot_sec));
                }
            }
        }
    }

    // Linux: /proc. Everything above is macOS-only (sysctl/vm_stat), so on a
    // Linux host this returned no load, no RAM, no swap and no CPU count, and
    // `amux resources` printed "1 cores, 0 GB RAM, memory 0% used" for a 4-core
    // 7.7 GB box while `pressure` in the same response said "load 7.9 on 4
    // cores" (2026-10-26). A gauge that reads empty on half the platforms is
    // trusted as "plenty of headroom", the worst reading it can give.
    if cfg!(target_os = "linux") {
        linux_system_metrics(&mut sys);
    }
    if !sys.contains_key("cpu_count") {
        if let Ok(n) = std::thread::available_parallelism() {
            sys.insert("cpu_count".into(), json!(n.get()));
        }
    }
    let measured: Vec<&str> = ["load_avg", "cpu_count", "ram_total_mb", "swap_total_mb", "uptime_seconds"]
        .into_iter()
        .filter(|k| sys.contains_key(*k))
        .collect();
    if measured.len() < 5 {
        tracing::warn!(os = std::env::consts::OS, measured = ?measured, verdict = "system_metrics_partial",
            "system metrics: some host fields could not be measured on this platform");
    }
    sys.insert("measured_fields".into(), json!(measured));

    // Disk, measured on the volume that actually holds the user's data.
    //
    // This used to run `df -k /` and it was wrong on every modern macOS: `/` is
    // the SEALED READ-ONLY system snapshot (~11GB, essentially static), while
    // everything a user owns lives on `/System/Volumes/Data`. So the gauge read
    // 0.6% used on 2026-08-16 while the data volume was 90% full and writes
    // were failing — a green light on a machine in trouble, which is worse than
    // no gauge because it is trusted (ethos rule 7). Asking statfs about $HOME
    // asks about the right volume by construction, with no mount point to keep
    // in step. Same helper the reclaim scanner reports free space with, so the
    // two can never disagree.
    if let Some((free, total)) = super::reclaim::df_bytes(&super::reclaim::home_dir()) {
        let used = total.saturating_sub(free);
        let pct = if total > 0 {
            used as f64 / total as f64 * 100.0
        } else {
            0.0
        };
        sys.insert(
            "disk_total_gb".into(),
            json!((total as f64 / 1_073_741_824.0 * 10.0).round() / 10.0),
        );
        sys.insert(
            "disk_used_gb".into(),
            json!((used as f64 / 1_073_741_824.0 * 10.0).round() / 10.0),
        );
        sys.insert(
            "disk_free_gb".into(),
            json!((free as f64 / 1_073_741_824.0 * 10.0).round() / 10.0),
        );
        sys.insert("disk_percent".into(), json!((pct * 10.0).round() / 10.0));
        // The comment that used to sit here claimed this was "self-announcing:
        // visible in a log sweep without anyone opening the dashboard". It was
        // not, on both counts, and the claim is why nobody re-checked it
        // (DESKT-21):
        //
        //   1. `collect_system_metrics` runs ONLY when something requests
        //      /api/metrics. Nothing polls it. Measured 2026-08-23: across
        //      36 hours of server-rs.log the string "disk critically full"
        //      appeared ZERO times, at 91.6% full the whole time — and appeared
        //      exactly once, immediately, the moment a human curled the
        //      endpoint. A signal that requires you to already be looking is
        //      the thing this comment promised it was not.
        //   2. `pct >= 90.0` is BELOW this machine's healthy baseline. The data
        //      volume sits at 91.6% with 156 GB free and nothing wrong, so the
        //      moment anything did start polling, this would fire on every
        //      call forever — a detector reporting that the disk exists
        //      (ethos rule 7).
        //
        // Fixing only the cadence would have converted a silent check into
        // continuous noise, so the threshold had to move first. The verdict now
        // comes from `health::disk_state`, which is thresholded on ABSOLUTE free
        // space (one cargo target tree is 10-15 GB) rather than a percentage of
        // a 1.8 TB volume. Sharing that one function is deliberate: a view must
        // share the predicate of the mechanism it describes, or the two drift.
        //
        // The continuously-polled home for this is /health, which now carries
        // `disk` beside `mem`. This stays as the metrics-surface mirror.
        let free_gb = free as f64 / 1_073_741_824.0;
        match crate::api::health::disk_state(Some(free_gb)) {
            "critical" => tracing::warn!(
                disk_percent = pct,
                free_gb,
                state = "critical",
                "disk critically full — under 10 GB free is less than one cargo target \
                 tree; builds and DB writes will start failing (DESKT-21)"
            ),
            "warn" => tracing::warn!(
                disk_percent = pct,
                free_gb,
                state = "warn",
                "disk headroom low — under 50 GB free, a few builds from the 2026-08-10 \
                 ENOSPC (DESKT-21)"
            ),
            _ => {}
        }
    }

    serde_json::Value::Object(sys)
}

fn sessions_dir() -> PathBuf {
    let home = std::env::var("AMUX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".amux"));
    home.join("sessions")
}

fn memory_dir() -> PathBuf {
    let home = std::env::var("AMUX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".amux"));
    home.join("memory")
}

pub(crate) fn collect_session_metrics() -> Vec<serde_json::Value> {
    let sdir = sessions_dir();
    let mdir = memory_dir();
    let entries = match std::fs::read_dir(&sdir) {
        Ok(e) => e,
        Err(_) => return vec![],
    };
    // Discover tmux sessions + pane PIDs
    let tmux_pids = tmux_session_pids();
    // One `ps` for every worker, the tree built in memory. This used to spawn
    // `pgrep -P` per process and `ps -p` per worker: ~1300 spawns, 71s at
    // load 87 on 2026-10-17 (AMUX resources visibility, desktop lane).
    let mut children: std::collections::HashMap<u64, Vec<u64>> = std::collections::HashMap::new();
    let mut stats: std::collections::HashMap<u64, (u64, f64)> = std::collections::HashMap::new();
    for line in cmd_output("ps", &["-axo", "pid=,ppid=,rss=,%cpu="]).unwrap_or_default().lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if let [pid, ppid, rss, cpu, ..] = f[..] {
            if let (Ok(pid), Ok(ppid)) = (pid.parse::<u64>(), ppid.parse::<u64>()) {
                children.entry(ppid).or_default().push(pid);
                stats.insert(pid, (rss.parse().unwrap_or(0), cpu.parse().unwrap_or(0.0)));
            }
        }
    }

    let mut sessions = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().into_owned();
        let Some(name) = fname.strip_suffix(".env") else {
            continue;
        };
        if name.contains(".meta") {
            continue;
        }
        // Check archived
        let content = std::fs::read_to_string(entry.path()).unwrap_or_default();
        if content.lines().any(|l| l.trim() == "CC_ARCHIVED=1") {
            continue;
        }

        let tmux_name = format!("amux-{name}");
        let active = tmux_pids.contains_key(&tmux_name);
        let mut s = json!({
            "name": name,
            "pids": [],
            "cpu_percent": 0.0,
            "rss_mb": 0.0,
            "memory_file_kb": 0.0,
            "tokens_today": 0,
            "last_active": null,
            "active": active,
        });

        // Memory file size
        let mem_file = mdir.join(format!("{name}.md"));
        if let Ok(meta) = std::fs::metadata(&mem_file) {
            s["memory_file_kb"] = json!((meta.len() as f64 / 1024.0 * 10.0).round() / 10.0);
        }

        // Process stats: find all descendant PIDs then ps them
        if active {
            if let Some(pane_pid) = tmux_pids.get(&tmux_name) {
                let all_pids = descendants_of(*pane_pid, &children);
                let mut pids = Vec::new();
                let mut total_rss = 0u64;
                let mut total_cpu = 0.0f64;
                for pid in all_pids {
                    if let Some((rss, cpu)) = stats.get(&pid) {
                        pids.push(pid);
                        total_rss += rss;
                        total_cpu += cpu;
                    }
                }
                if !pids.is_empty() {
                    s["pids"] = json!(pids);
                    s["rss_mb"] = json!((total_rss as f64 / 1024.0 * 10.0).round() / 10.0);
                    s["cpu_percent"] = json!((total_cpu * 10.0).round() / 10.0);
                }
            }
        }

        sessions.push(s);
    }
    sessions
}

/// `root` and everything under it, from a ppid -> children map.
fn descendants_of(root: u64, children: &std::collections::HashMap<u64, Vec<u64>>) -> Vec<u64> {
    let mut out = vec![root];
    let mut i = 0;
    while i < out.len() && out.len() < 100_000 {
        let cur = out[i];
        if let Some(kids) = children.get(&cur) {
            out.extend(kids.iter().copied().filter(|k| *k != cur));
        }
        i += 1;
    }
    out
}

/// Each worker terminal's first pane pid, from ONE tmux call. A call per worker
/// took 0.4 s each at load 100, so 61 of them were most of the 8 to 10 s the
/// Metrics page took to open (owner, 2026-12-25: "it takes forever to load").
fn tmux_session_pids() -> std::collections::HashMap<String, u64> {
    pane_pids(&cmd_output("tmux", &["list-panes", "-a", "-F", "#{session_name} #{window_active} #{pane_pid}"]).unwrap_or_default())
}

/// The first pane of each amux session's active window. Pure.
fn pane_pids(text: &str) -> std::collections::HashMap<String, u64> {
    let mut map = std::collections::HashMap::new();
    for line in text.lines() {
        let mut f = line.split_whitespace();
        if let (Some(name), Some("1"), Some(Ok(pid))) = (f.next(), f.next(), f.next().map(str::parse)) {
            if name.starts_with("amux-") {
                map.entry(name.to_string()).or_insert(pid);
            }
        }
    }
    map
}

fn collect_server_metrics(started: std::time::Instant) -> serde_json::Value {
    json!({
        "pid": std::process::id(),
        "uptime_seconds": started.elapsed().as_secs(),
        "thread_count": cmd_output("ps", &["-M", "-p", &std::process::id().to_string()])
            .map(|s| s.lines().count().saturating_sub(1))
            .unwrap_or(0),
    })
}

#[derive(serde::Deserialize)]
struct MetricsQuery {
    #[serde(default)]
    view: String,
}

/// GET /api/metrics. `?view=page` leaves out the table counts and the route
/// counters, which the Metrics page does not show and which read every row of
/// tables that only grow.
async fn metrics(State(state): State<AppState>, axum::extract::Query(q): axum::extract::Query<MetricsQuery>) -> Response {
    let (began, page) = (std::time::Instant::now(), q.view == "page");
    // Independent readings, each mostly waiting for a program: at the same time.
    let started = state.started;
    let (counts, sys, sess, srv) = tokio::join!(
        tokio::task::spawn_blocking(move || if page { Ok(json!({})) } else { store_counts(&state) }),
        tokio::task::spawn_blocking(collect_system_metrics),
        tokio::task::spawn_blocking(collect_session_metrics),
        tokio::task::spawn_blocking(move || collect_server_metrics(started)),
    );
    let mut body = match counts {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => return (StatusCode::SERVICE_UNAVAILABLE, e).into_response(),
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
    };
    match (sys, sess, srv) {
        (Ok(sys), Ok(sess), Ok(srv)) => {
            body["system"] = sys;
            body["sessions"] = json!(sess);
            body["server"] = srv;
        }
        _ => tracing::warn!(measured = false, n_considered = 0, verdict = "metrics_collect_failed", "a system metrics reading panicked"),
    }
    if !page {
        body["routes"] = crate::api::route_metrics::snapshot();
    }
    let ms = began.elapsed().as_millis() as u64;
    if page && ms > 3000 {
        tracing::warn!(ms, measured = true, n_considered = 1, verdict = "metrics_page_slow", "the Metrics page waited {ms} ms for its readings");
    }
    Json(body).into_response()
}

/// What the store holds, for the full payload. Blocking.
fn store_counts(state: &AppState) -> Result<serde_json::Value, String> {
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return Err(e.to_string()),
    };
    // -1 = "query failed", never silently 0: a metric that cannot be read
    // must not report an empty queue (ethos rule 7).
    Ok(json!({
        "rev": state.store.current_rev().map(|r| r.0).unwrap_or(0),
        "uptime_s": state.started.elapsed().as_secs(),
        "workers": {
            "total": count(&conn, "SELECT COUNT(*) FROM _amux_workers WHERE json_extract(state,'$.deleted_at') IS NULL"),
            "live_sessions": count(&conn, "SELECT COUNT(*) FROM _amux_sessions WHERE ended_at IS NULL"),
        },
        "queues": {
            "commands_queued": count(&conn, "SELECT COUNT(*) FROM _amux_commands WHERE state LIKE '%queued%'"),
            "commands_in_flight": count(&conn, "SELECT COUNT(*) FROM _amux_commands WHERE state LIKE '%dispatched%' OR state LIKE '%delivered%'"),
            "dead_letters": count(&conn, "SELECT COUNT(*) FROM _amux_commands WHERE state LIKE '%dead_lettered%'"),
            // A message to a worker is its cmd_history row (`_amux_messages` was
            // removed, primitive integrity audit 2026-11-26).
            "messages_undelivered": count(&conn, "SELECT COUNT(*) FROM cmd_history WHERE delivery = 'queued' AND delivered_at IS NULL"),
        },
        "board": {
            "open": count(&conn, "SELECT COUNT(*) FROM issues WHERE deleted IS NULL AND COALESCE(archived,0)=0 AND status NOT IN ('done','verified','discarded')"),
            "quarantined": count(&conn, "SELECT COUNT(*) FROM issues WHERE deleted IS NULL AND status = 'quarantined'"),
        },
        // The board's leases (`issues.lease_*`), the ones cards hold. This
        // used to count the orchestrator's `_amux_leases`, always 0 (audit P0).
        "leases": board_leases_json(&conn),
        "turns_recorded": count(&conn, "SELECT COUNT(*) FROM _amux_turns"),
        "events_journal": count(&conn, "SELECT COUNT(*) FROM _amux_state_events"),
    }))
}

/// Board lease counts for a metrics payload, with `measured` so a failed read
/// cannot pass for a fleet holding no leases.
fn board_leases_json(conn: &rusqlite::Connection) -> serde_json::Value {
    match crate::db::board_store::board_lease_counts(conn, chrono::Utc::now().timestamp()) {
        Ok(c) => json!({"live": c.live, "expired": c.expired, "total": c.live + c.expired,
            "source": crate::orchestrator::runtime::LEASE_SOURCE, "measured": true}),
        Err(e) => {
            tracing::warn!(error = %e, measured = false, n_considered = 0, verdict = "board_lease_count_failed",
                "metrics: could not count board leases");
            json!({"source": crate::orchestrator::runtime::LEASE_SOURCE, "measured": false, "why_unmeasured": e.to_string()})
        }
    }
}

async fn fleet(State(state): State<AppState>) -> Response {
    let conn = match state.store.read() {
        Ok(c) => c,
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
    };
    // The last published heartbeat + fleet-state events, straight from the
    // journal every consumer shares. STORAGE FORMAT, resolved 2026-08-09
    // after two sessions fixed the same mismatch in opposite directions:
    // the writer (db/mod.rs apply_write) now stores the BARE tag
    // ("fleet_progress"); the `{"kind":"other","data":name}` object form
    // was an accident of a no-op trim_matches, and while it was the format,
    // every `entity_type = '<tag>'` filter (this fn, the RR-0044b dedupe,
    // window_stats) silently matched nothing — a check that could not fail,
    // ethos rule 7. Rows written before the fix still carry the object
    // form, so this reads BOTH.
    let last = |name: &str| -> Option<String> {
        let legacy = serde_json::to_string(&amux_core::revision::EntityType::Other(name.into()))
            .unwrap_or_default();
        conn.query_row(
            "SELECT entity_id FROM _amux_state_events WHERE entity_type IN (?1, ?2)
             ORDER BY rev DESC LIMIT 1",
            [name, legacy.as_str()],
            |r| r.get(0),
        )
        .ok()
    };
    let parse =
        |s: Option<String>| s.and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());

    // Per-provider fleet state (RR-0044b): the dashboard's "Exhausted,
    // resets in 2h 14m, 14 workers parked" card. Derived from the SAME
    // worker rows by the SAME core function the runtime uses to park
    // workers — this view cannot disagree with the mechanism it describes
    // (ethos rule 1).
    let providers: serde_json::Value = {
        use amux_core::provider_fleet::{derive, ProviderState, DEFAULT_RESUME_STAGGER_SECS};
        let stagger = std::env::var("AMUX_RS_RESUME_STAGGER_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_RESUME_STAGGER_SECS);
        match crate::orchestrator::runtime::hydrate_workers(&conn) {
            Ok(workers) => derive(&workers, chrono::Utc::now(), stagger)
                .into_iter()
                .map(|(pid, p)| {
                    let (state, reset_at) = match &p.state {
                        ProviderState::Available => ("available", None),
                        ProviderState::QuotaExhausted { reset_at, .. } => {
                            ("quota_exhausted", reset_at.map(|r| r.to_rfc3339()))
                        }
                        ProviderState::Unknown => ("unknown", None),
                    };
                    (
                        pid.as_str().to_string(),
                        json!({
                            "state": state,
                            "reset_at": reset_at,
                            "workers_parked": p.affected_workers.len(),
                            "workers_total": p.workers.len(),
                        }),
                    )
                })
                .collect::<serde_json::Map<String, serde_json::Value>>()
                .into(),
            // A provider view that cannot be read must say so, never
            // report an empty (healthy-looking) fleet (ethos rule 7).
            Err(e) => json!({ "error": e.to_string() }),
        }
    };

    Json(json!({
        // Measured now, so it is current whether or not the loop publishes a
        // heartbeat (it is off by default; `orchestrator_loop` says which).
        "board_leases": board_leases_json(&conn),
        "orchestrator_loop": match crate::orchestrator::runtime::loop_running() {
            Some(on) => json!({"running": on, "switch": crate::orchestrator::runtime::LOOP_SWITCH, "measured": true}),
            None => json!({"running": null, "switch": crate::orchestrator::runtime::LOOP_SWITCH, "measured": false,
                "why_unmeasured": "this process has not made the boot decision"}),
        },
        "last_heartbeat": parse(last("fleet_progress")),
        "last_fleet_state_change": parse(last("fleet_state")),
        "last_exhaustion_action": parse(last("exhaustion")),
        "providers": providers,
    }))
    .into_response()
}

// ---- per-worker resource metrics -------------------------------------------

#[derive(serde::Deserialize)]
struct WorkerResourcesQuery {
    since_h: Option<f64>,
    limit: Option<usize>,
    session: Option<String>,
}

/// GET /api/metrics/workers — historical per-worker resource samples.
///
/// Query params: `since_h` (default 24, max 168), `limit` (default 1000),
/// `session` (filter to one worker). Returns aggregated per-worker totals
/// and per-sample rows.
async fn worker_resources(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<WorkerResourcesQuery>,
) -> Response {
    let since_h = q.since_h.unwrap_or(24.0).clamp(0.0, 168.0);
    let limit = q.limit.unwrap_or(1000).clamp(1, 10000);
    let session_filter = q.session.clone();

    let result = state.store.read_async(move |conn| {
        let (sql, params): (String, Vec<Box<dyn rusqlite::types::ToSql>>) = if let Some(ref sess) = session_filter {
            (
                "SELECT session, ts, rss_kb, cpu_pct, n_procs, n_threads \
                 FROM worker_resource_samples \
                 WHERE ts >= strftime('%Y-%m-%dT%H:%M:%S','now',?1) AND session = ?2 \
                 ORDER BY ts DESC LIMIT ?3".to_string(),
                vec![
                    Box::new(format!("-{since_h} hours")) as Box<dyn rusqlite::types::ToSql>,
                    Box::new(sess.clone()),
                    Box::new(limit as i64),
                ],
            )
        } else {
            (
                "SELECT session, ts, rss_kb, cpu_pct, n_procs, n_threads \
                 FROM worker_resource_samples \
                 WHERE ts >= strftime('%Y-%m-%dT%H:%M:%S','now',?1) \
                 ORDER BY ts DESC LIMIT ?2".to_string(),
                vec![
                    Box::new(format!("-{since_h} hours")) as Box<dyn rusqlite::types::ToSql>,
                    Box::new(limit as i64),
                ],
            )
        };

        let mut stmt = conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::types::ToSql> = params.iter().map(|p| p.as_ref()).collect();
        let samples: Vec<serde_json::Value> = stmt
            .query_map(param_refs.as_slice(), |r| {
                Ok(json!({
                    "session": r.get::<_, String>(0)?,
                    "ts": r.get::<_, String>(1)?,
                    "rss_kb": r.get::<_, i64>(2)?,
                    "cpu_pct": r.get::<_, f64>(3)?,
                    "n_procs": r.get::<_, i64>(4)?,
                    "n_threads": r.get::<_, i64>(5)?,
                }))
            })?
            .filter_map(|r| r.ok())
            .collect();

        // Summed over EVERY sample in the range, not over `samples`: that list
        // stops at `limit` rows, and with 94 workers sampled every 30 s its
        // 1,000 rows were the last 5 minutes shown as "past 6h" (2026-12-25).
        let mut stmt = conn.prepare(
            "SELECT session, MAX(rss_kb), CAST(AVG(rss_kb) AS INTEGER), MAX(cpu_pct), AVG(cpu_pct), COUNT(*)
               FROM worker_resource_samples
              WHERE ts >= strftime('%Y-%m-%dT%H:%M:%S','now',?1) AND (?2 IS NULL OR session = ?2)
              GROUP BY session ORDER BY 2 DESC",
        )?;
        let mut latest: std::collections::HashMap<&str, &serde_json::Value> = Default::default();
        for s in &samples {
            latest.entry(s["session"].as_str().unwrap_or("")).or_insert(s);
        }
        let mut considered = 0i64;
        let worker_summaries: Vec<serde_json::Value> = stmt
            .query_map(rusqlite::params![format!("-{since_h} hours"), session_filter], |r| {
                let session: String = r.get(0)?;
                let n: i64 = r.get(5)?;
                considered += n;
                let last = latest.get(session.as_str());
                Ok(json!({
                    "latest_rss_kb": last.map(|s| s["rss_kb"].clone()),
                    "latest_cpu_pct": last.map(|s| s["cpu_pct"].clone()),
                    "session": session,
                    "peak_rss_kb": r.get::<_, i64>(1)?,
                    "avg_rss_kb": r.get::<_, i64>(2)?,
                    "peak_cpu_pct": r.get::<_, f64>(3)?,
                    "avg_cpu_pct": r.get::<_, f64>(4)?,
                    "sample_count": n,
                }))
            })?
            .collect::<rusqlite::Result<_>>()?;

        let max_concurrent = crate::runtime_jobs::worker_resources::max_concurrent();
        let max_rss_mb = std::env::var("AMUX_WORKER_MAX_RSS_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);

        Ok(json!({
            "since_h": since_h,
            "limit": limit,
            "measured": true,
            "n_considered": considered,
            "sample_count": samples.len(),
            "worker_count": worker_summaries.len(),
            "max_concurrent_active": if max_concurrent > 0 { json!(max_concurrent) } else { json!(null) },
            "max_rss_mb": if max_rss_mb > 0 { json!(max_rss_mb) } else { json!(null) },
            "workers": worker_summaries,
            "samples": samples,
        }))
    }).await;

    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => Json(json!({
            "measured": false,
            "n_considered": 0,
            "why_unmeasured": format!("worker_resource_samples unreadable: {e}"),
        })).into_response(),
    }
}

/// GET /api/metrics/workers/live — current (live) per-worker resource usage,
/// sampled on demand from ps. No history, just what each worker is using
/// right now.
async fn worker_resources_live() -> Response {
    let (snapshots, mut priorities, star) = tokio::task::spawn_blocking(|| {
        let snapshots = crate::runtime_jobs::worker_resources::latest();
        let (home, at) = (crate::config::amux_home(), chrono::Utc::now().timestamp());
        let priorities: std::collections::HashMap<String, serde_json::Value> = snapshots
            .iter()
            .map(|s| {
                let in_force = crate::runtime_jobs::worker_resources::commands_in_host(&s.session);
                (s.session.clone(), priority_fields(&home, &s.session, at, in_force))
            })
            .collect();
        (snapshots, priorities, crate::runtime_jobs::star_share::describe())
    })
    .await
    .unwrap_or_default();
    let total_rss_kb: u64 = snapshots.iter().map(|s| s.rss_kb).sum();
    let total_cpu: f64 = snapshots.iter().map(|s| s.cpu_pct).sum();
    let n = snapshots.len();
    let mut sorted = snapshots;
    sorted.sort_by_key(|s| std::cmp::Reverse(s.rss_kb));
    let workers: Vec<serde_json::Value> = sorted
        .iter()
        .map(|s| {
            let mut row = json!(s);
            if let (Some(row), Some(serde_json::Value::Object(p))) = (row.as_object_mut(), priorities.remove(&s.session)) {
                row.extend(p);
            }
            row
        })
        .collect();
    let max_conc = crate::runtime_jobs::worker_resources::max_concurrent();
    let max_conc_val = if max_conc > 0 { json!(max_conc) } else { json!(null) };
    Json(json!({
        "measured": true,
        "n_considered": n,
        "total_rss_mb": total_rss_kb as f64 / 1024.0,
        "total_cpu_pct": (total_cpu * 10.0).round() / 10.0,
        "worker_count": n,
        "max_concurrent_active": max_conc_val,
        "workers": workers,
        "star": star,
    }))
    .into_response()
}

/// A worker's priority, the scope layer it comes from (`worker`, `group <name>`,
/// `global`, or null), the epoch second it ends, and whether it reaches the
/// worker's commands: null when no command of its own has been seen.
fn priority_fields(home: &std::path::Path, worker: &str, at: i64, in_force: Option<bool>) -> serde_json::Value {
    let s = crate::tool_host::priority_setting(home, worker, at);
    let why = match in_force {
        Some(true) => None,
        Some(false) => Some(crate::tool_host::unreached_reason(home, worker)),
        None if cfg!(target_os = "macos") => Some("Not measured: no command of this worker has been seen running since it started."),
        None => Some("Not measured: only macOS gives a worker its own share."),
    };
    json!({ "priority": s.priority, "priority_from": s.from, "priority_until": s.until,
            "priority_in_force": in_force, "priority_in_force_why": why, "turns": crate::runtime_jobs::turn_pace::describe(worker) })
}

#[derive(serde::Deserialize)]
struct PriorityQuery {
    #[serde(default)]
    worker: String,
}

/// GET /api/metrics/workers/priority?worker=NAME: the priority fields of one
/// worker, running or not. The live view lists only workers that are running.
async fn worker_priority(axum::extract::Query(q): axum::extract::Query<PriorityQuery>) -> Response {
    if !crate::api::session_verbs::valid_session_name(&q.worker) {
        return (
            StatusCode::BAD_REQUEST,
            Json(crate::api::measured::unmeasured(json!({ "error": "worker must name a worker" }), "no worker was named")),
        )
            .into_response();
    }
    let in_force = crate::runtime_jobs::worker_resources::commands_in_host(&q.worker);
    let fields = priority_fields(&crate::config::amux_home(), &q.worker, chrono::Utc::now().timestamp(), in_force);
    Json(crate::api::measured::measured(fields, 1)).into_response()
}

#[cfg(test)]
mod tests {
    use crate::api::{router, AppState};
    use crate::db::{SharedStore, Store, WriteOutcome};
    use amux_core::worker::{WorkerConfig, WorkerState};
    use axum::body::Body;
    use axum::http::Request;
    use chrono::Utc;
    use std::sync::Arc;
    use tower::ServiceExt;

    /// The embedded host-analysis script runs and produces the shape the Metrics
    /// tab and `measured` stamp depend on. Exercises the SHIPPED bytes
    /// (include_str! + `bash -s`), not a paraphrase (ethos rule 7): a broken
    /// script or a renamed key fails here rather than as a blank panel.
    #[test]
    fn host_analysis_runs_and_returns_the_expected_shape() {
        let v = super::run_host_analysis().expect("host-analysis.sh should run and emit JSON");
        for k in [
            "cpu",
            "memory",
            "disk",
            "top_cpu",
            "top_mem",
            "process_counts",
            "verdicts",
        ] {
            assert!(v.get(k).is_some(), "missing key {k}: {v}");
        }
        // Measurable on any supported host (macOS or Linux CI).
        assert!(
            v["cpu"]["count"].as_u64().unwrap_or(0) >= 1,
            "cpu.count: {v}"
        );
        assert!(
            v["disk"]["total_gb"].as_f64().unwrap_or(0.0) > 0.0,
            "disk.total_gb: {v}"
        );
        // n_considered is drawn from this, so it must be a real population.
        assert!(
            v["process_counts"]["total"].as_u64().unwrap_or(0) >= 1,
            "process_counts.total: {v}"
        );
        for dim in ["cpu", "memory", "disk"] {
            let s = v["verdicts"][dim].as_str().unwrap_or("");
            assert!(
                ["ok", "warn", "critical", "unknown"].contains(&s),
                "verdict {dim} = {s:?}: {v}"
            );
        }
    }

    /// Regression guard for the wrong-volume disk gauge.
    ///
    /// `df -k /` on APFS measures the sealed read-only system snapshot, which
    /// is ~11GB and never moves, so the dashboard reported 0.6% used while the
    /// data volume was 90% full. The tell is cheap and specific: the system
    /// snapshot is tiny, so a `disk_total_gb` in that range means the reading
    /// came from the wrong volume again.
    /// Linux hosts report load, RAM, swap and cores from /proc. They used to
    /// report none of them, and `amux resources` printed "1 cores, 0 GB RAM"
    /// for a 4-core 7.7 GB box under load 7.9 (2026-10-26).
    #[test]
    fn proc_parsers_read_linux_load_and_memory() {
        assert_eq!(super::parse_proc_loadavg("7.94 6.12 5.03 3/812 99\n"), vec![7.94, 6.12, 5.03]);
        let mi = "MemTotal:        8041924 kB\nMemFree:          312000 kB\nMemAvailable:    2041924 kB\nSwapTotal:       2097148 kB\nSwapFree:        1048574 kB\n";
        assert_eq!(super::parse_proc_meminfo(mi), Some((8_041_924, 2_041_924, 2_097_148, 1_048_574)));
        // An older kernel without MemAvailable falls back to MemFree rather than
        // reporting nothing.
        assert_eq!(super::parse_proc_meminfo("MemTotal: 100 kB\nMemFree: 40 kB\n"), Some((100, 40, 0, 0)));
        assert_eq!(super::parse_proc_meminfo("garbage"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_host_metrics_are_measured() {
        let sys = super::collect_system_metrics();
        assert!(sys["cpu_count"].as_u64().unwrap_or(0) >= 1, "{sys}");
        assert!(sys["ram_total_mb"].as_f64().unwrap_or(0.0) > 0.0, "{sys}");
        assert_eq!(sys["load_avg"].as_array().map(|a| a.len()), Some(3), "{sys}");
        let measured: Vec<&str> = sys["measured_fields"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert!(measured.contains(&"ram_total_mb") && measured.contains(&"load_avg"), "{measured:?}");
    }

    #[test]
    fn disk_metrics_measure_the_data_volume_not_the_sealed_system_snapshot() {
        let sys = super::collect_system_metrics();
        let total = sys["disk_total_gb"]
            .as_f64()
            .expect("disk_total_gb present");
        let used = sys["disk_used_gb"].as_f64().expect("disk_used_gb present");
        let pct = sys["disk_percent"].as_f64().expect("disk_percent present");

        // The data volume on any real machine dwarfs the ~11GB system snapshot.
        assert!(
            total > 50.0,
            "disk_total_gb = {total} — that is the sealed system volume, not the data volume"
        );
        assert!(used <= total, "used ({used}) cannot exceed total ({total})");

        // And it must agree with statfs on $HOME, which is where user data is.
        let (free, statfs_total) =
            crate::api::reclaim::df_bytes(&crate::api::reclaim::home_dir()).expect("statfs");
        let statfs_total_gb = statfs_total as f64 / 1_073_741_824.0;
        assert!(
            (total - statfs_total_gb).abs() < 1.0,
            "metrics reports {total} GB total but statfs on $HOME reports {statfs_total_gb} GB"
        );
        let expect_pct = (statfs_total - free) as f64 / statfs_total as f64 * 100.0;
        assert!(
            (pct - expect_pct).abs() < 1.0,
            "metrics reports {pct}% used but the data volume is at {expect_pct}%"
        );
    }

    fn app() -> (axum::Router, SharedStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("amux-test.db")).unwrap());
        let state = AppState {
            store: store.clone(),
            started: std::time::Instant::now(),
            build_hash: "test".into(),
            auth_token: None,
            reconciled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        (router(state), store, dir)
    }

    fn seed_worker(store: &SharedStore, n: u128, provider: &str, state: WorkerState) {
        let id = amux_core::ids::WorkerId::from_ulid(ulid::Ulid::from_parts(1_700_000_000_000, n));
        let provider = provider.to_string();
        store
            .write(move |conn| {
                let row = crate::db::queries::WorkerRow::new(
                    &id,
                    &WorkerConfig {
                        worker_type: Default::default(),
                        display_name: format!("w{n}"),
                        name_aliases: vec![],
                        cwd: "/tmp".into(),
                        provider: amux_core::provider::ProviderId(provider.clone()),
                        model: None,
                        backend: amux_core::session::BackendId::herdr(),
                        environment: Default::default(),
                        permissions: vec![],
                        group: None,
                    },
                    "2026-01-01T00:00:00Z",
                );
                crate::db::queries::insert_worker(conn, &row)?;
                crate::db::queries::update_worker_state(
                    conn,
                    id.as_str(),
                    &state,
                    "2026-01-01T00:00:00Z",
                )?;
                Ok(WriteOutcome {
                    applied: true,
                    events: vec![],
                })
            })
            .unwrap();
    }

    #[test]
    fn a_workers_priority_says_which_layer_set_it_and_when_it_ends() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("sessions")).unwrap();
        std::fs::write(d.path().join("amux.env"), "AMUX_WORKER_PRIORITY=low\n").unwrap();
        std::fs::write(d.path().join("sessions/w.env"), "AMUX_WORKER_PRIORITY=high\nAMUX_WORKER_PRIORITY_UNTIL=2000\n").unwrap();
        let at = |t| {
            let v = super::priority_fields(d.path(), "w", t, None);
            assert_eq!(v["priority_in_force"], serde_json::Value::Null, "nothing seen is null, never true");
            serde_json::json!([v["priority"], v["priority_from"], v["priority_until"]])
        };
        assert_eq!(at(1999), serde_json::json!(["high", "worker", 2000]));
        assert_eq!(at(2000), serde_json::json!(["low", "global", null]));
        let v = super::priority_fields(d.path(), "w", 1999, Some(false));
        assert_eq!(v["priority_in_force"], false);
        assert!(v["priority_in_force_why"].as_str().unwrap().contains("restart it when it has a break"), "{v}");
        assert_eq!(super::priority_fields(d.path(), "w", 1999, Some(true))["priority_in_force_why"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn the_priority_route_answers_for_a_worker_and_refuses_a_path() {
        let (app, _store, _dir) = app();
        for (q, code) in [("no-such-worker", 200), ("..%2Fx", 400), ("", 400)] {
            let req = Request::builder().uri(format!("/api/metrics/workers/priority?worker={q}")).body(Body::empty()).unwrap();
            assert_eq!(app.clone().oneshot(req).await.unwrap().status().as_u16(), code, "worker={q}");
        }
    }

    #[test]
    fn one_tmux_listing_gives_each_worker_its_first_active_pane() {
        let got = super::pane_pids("amux-a 0 5\namux-a 1 10\namux-a 1 11\nother 1 20\namux-b-c 1 30\namux-d 1 x\n");
        assert_eq!(got, [("amux-a".to_string(), 10), ("amux-b-c".to_string(), 30)].into());
    }

    #[tokio::test]
    async fn the_page_view_leaves_out_what_the_page_does_not_show() {
        let (app, _store, _dir) = app();
        for (uri, full) in [("/api/metrics", true), ("/api/metrics?view=page", false)] {
            let res = app.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), axum::http::StatusCode::OK, "{uri}");
            let v: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
            for k in ["system", "sessions", "server"] {
                assert!(!v[k].is_null(), "{uri}: {k}");
            }
            for k in ["queues", "events_journal", "routes"] {
                assert_eq!(!v[k].is_null(), full, "{uri}: {k}");
            }
        }
    }

    /// RC-13: per-route request counters appear on the metrics endpoint.
    /// Peaks cover the whole range asked for: not the newest rows alone, and
    /// not everything since midnight.
    #[tokio::test]
    async fn worker_peaks_cover_the_range_and_no_more() {
        let (app, store, _d) = app();
        store
            .write(|c| {
                for (ago, rss) in [("-9 hours", 900), ("-5 hours", 500), ("-1 minutes", 100)] {
                    c.execute(
                        "INSERT INTO worker_resource_samples (session, ts, rss_kb, cpu_pct)
                         VALUES ('w', strftime('%Y-%m-%dT%H:%M:%S','now',?1), ?2, 10.0)",
                        rusqlite::params![ago, rss],
                    )?;
                }
                Ok(WriteOutcome { applied: true, events: vec![] })
            })
            .unwrap();
        let req = Request::get("/api/metrics/workers?since_h=6&limit=1").body(Body::empty()).unwrap();
        let res = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["samples"].as_array().unwrap().len(), 1);
        assert_eq!(v["n_considered"], 2);
        assert_eq!(v["workers"][0]["peak_rss_kb"], 500, "{v}");
        assert_eq!(v["workers"][0]["latest_rss_kb"], 100);
    }

    #[tokio::test]
    async fn metrics_endpoint_exposes_per_route_request_counters() {
        let (app, _store, _dir) = app();
        for _ in 0..3 {
            let _ = app
                .clone()
                .oneshot(Request::builder().uri("/api/rc13zz/none/x").body(Body::empty()).unwrap())
                .await
                .unwrap();
        }
        let res = app
            .clone()
            .oneshot(Request::builder().uri("/api/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let by = &v["routes"]["by_route"];
        // Unique label: no other test touches /api/rc13zz, so the count is exact.
        assert_eq!(
            by["GET /api/rc13zz/*"].as_u64(),
            Some(3),
            "three GETs under /api/rc13zz/ must be counted exactly: {v}"
        );
    }

    /// RC-13 review: non-/api paths are not counted, so they cannot use up the
    /// label cap or leak ids into /api/metrics.
    #[tokio::test]
    async fn non_api_paths_are_not_counted_and_api_route_keeps_its_label() {
        let (app, _store, _dir) = app();
        for i in 0..300 {
            let _ = app
                .clone()
                .oneshot(Request::builder().uri(format!("/pub/rc13id{i}/a/b")).body(Body::empty()).unwrap())
                .await
                .unwrap();
        }
        let _ = app
            .clone()
            .oneshot(Request::builder().uri("/api/sessions").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let res = app
            .clone()
            .oneshot(Request::builder().uri("/api/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let by = v["routes"]["by_route"].as_object().unwrap();
        assert!(by.keys().all(|k| !k.contains("rc13id") && !k.contains("/pub")), "{v}");
        assert!(by["GET /api/sessions"].as_u64().unwrap_or(0) >= 1, "{v}");
    }

    /// RR-0044b metrics shape: /api/metrics/fleet reports per-provider
    /// {state, reset_at, workers_parked, workers_total}, from the same
    /// derivation the runtime parks with.
    #[tokio::test]
    async fn fleet_metrics_report_per_provider_state() {
        let (app, store, _dir) = app();
        let reset = Utc::now() + chrono::Duration::hours(2);
        seed_worker(
            &store,
            31,
            "claude",
            WorkerState::RateLimited {
                reset_at: Some(reset),
            },
        );
        seed_worker(
            &store,
            32,
            "claude",
            WorkerState::Idle { since: Utc::now() },
        );
        seed_worker(&store, 33, "codex", WorkerState::Idle { since: Utc::now() });

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/metrics/fleet")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        let claude = &v["providers"]["claude"];
        assert_eq!(claude["state"], "quota_exhausted", "{v}");
        assert_eq!(claude["reset_at"], reset.to_rfc3339(), "{v}");
        assert_eq!(claude["workers_parked"], 1, "{v}");
        assert_eq!(claude["workers_total"], 2, "{v}");

        let codex = &v["providers"]["codex"];
        assert_eq!(codex["state"], "available", "{v}");
        assert_eq!(codex["reset_at"], serde_json::Value::Null, "{v}");
        assert_eq!(codex["workers_parked"], 0, "{v}");
        assert_eq!(codex["workers_total"], 1, "{v}");
    }

    /// The `last()` lookups must find what the runtime writes (the stored
    /// entity_type is serde-encoded JSON, not the bare name — this test
    /// fails against the bare-name query that shipped originally).
    #[tokio::test]
    async fn fleet_metrics_surface_the_last_heartbeat() {
        let (app, store, _dir) = app();
        let rt = crate::orchestrator::runtime::Runtime {
            store: store.clone(),
            backends: vec![],
            tick_secs: 3,
            heartbeat_every: 1,
            breaker: amux_core::circuit::FleetCircuitBreaker {
                window_budget_tokens: u64::MAX,
                window_secs: 3600,
                min_progress_per_window: 0,
                max_failures_per_window: 1000,
            },
            fleet_state: std::sync::Mutex::new(amux_core::circuit::FleetState::Normal),
            protocol: None,
            pickup_unowned: false,
            resume_stagger_secs: 5,
        };
        rt.tick_once(true).await.unwrap(); // heartbeat tick

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/metrics/fleet")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            v["last_heartbeat"].is_object(),
            "heartbeat published by the runtime must be readable here: {v}"
        );
    }
}
